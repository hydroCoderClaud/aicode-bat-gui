use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    aead::{Aead, KeyInit},
    XChaCha20Poly1305, XNonce,
};
use rand::{rngs::OsRng, RngCore};
use std::path::Path;
use std::sync::Arc;
use zeroize::Zeroizing;

const VAULT_MAGIC: &[u8; 8] = b"ZYSAKEY1";
const DATA_MAGIC: &[u8; 8] = b"ZYSAENC1";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
const KEY_LEN: usize = 32;
const CHECK_TEXT: &[u8] = b"zysAITools vault key check v1";
const EXPORT_MAGIC: &[u8; 8] = b"ZYSAEXP1";

#[derive(Clone)]
pub struct VaultKey(Arc<Zeroizing<[u8; KEY_LEN]>>);

impl VaultKey {
    pub fn create(password: &str, metadata_path: &Path) -> Result<Self, String> {
        if password.trim().chars().count() < 12 {
            return Err("主密码至少需要 12 个字符".into());
        }

        let mut salt = [0_u8; SALT_LEN];
        OsRng.fill_bytes(&mut salt);
        let key = derive_key(password, &salt)?;

        let mut nonce = [0_u8; NONCE_LEN];
        OsRng.fill_bytes(&mut nonce);
        let cipher = XChaCha20Poly1305::new_from_slice(&key[..])
            .map_err(|_| "初始化加密器失败".to_string())?;
        let encrypted_check = cipher
            .encrypt(XNonce::from_slice(&nonce), CHECK_TEXT)
            .map_err(|_| "生成主密码校验数据失败".to_string())?;

        let mut metadata =
            Vec::with_capacity(VAULT_MAGIC.len() + SALT_LEN + NONCE_LEN + encrypted_check.len());
        metadata.extend_from_slice(VAULT_MAGIC);
        metadata.extend_from_slice(&salt);
        metadata.extend_from_slice(&nonce);
        metadata.extend_from_slice(&encrypted_check);
        write_atomic(metadata_path, &metadata)?;

        Ok(Self(Arc::new(key)))
    }

    pub fn unlock(password: &str, metadata_path: &Path) -> Result<Self, String> {
        let metadata =
            std::fs::read(metadata_path).map_err(|e| format!("读取加密库信息失败：{e}"))?;
        let header_len = VAULT_MAGIC.len() + SALT_LEN + NONCE_LEN;
        if metadata.len() <= header_len || !metadata.starts_with(VAULT_MAGIC) {
            return Err("加密库信息格式无效，已停止读取".into());
        }

        let salt_start = VAULT_MAGIC.len();
        let nonce_start = salt_start + SALT_LEN;
        let salt = &metadata[salt_start..nonce_start];
        let nonce = &metadata[nonce_start..header_len];
        let encrypted_check = &metadata[header_len..];
        let key = derive_key(password, salt)?;
        let cipher = XChaCha20Poly1305::new_from_slice(&key[..])
            .map_err(|_| "初始化加密器失败".to_string())?;
        let check = Zeroizing::new(
            cipher
                .decrypt(XNonce::from_slice(nonce), encrypted_check)
                .map_err(|_| "主密码不正确，或加密库信息已损坏".to_string())?,
        );
        if check.as_slice() != CHECK_TEXT {
            return Err("主密码校验失败".into());
        }

        Ok(Self(Arc::new(key)))
    }

    pub fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        let mut nonce = [0_u8; NONCE_LEN];
        OsRng.fill_bytes(&mut nonce);
        let cipher = XChaCha20Poly1305::new_from_slice(&self.0[..])
            .map_err(|_| "初始化加密器失败".to_string())?;
        let encrypted = cipher
            .encrypt(XNonce::from_slice(&nonce), plaintext)
            .map_err(|_| "数据加密失败".to_string())?;

        let mut output = Vec::with_capacity(DATA_MAGIC.len() + NONCE_LEN + encrypted.len());
        output.extend_from_slice(DATA_MAGIC);
        output.extend_from_slice(&nonce);
        output.extend_from_slice(&encrypted);
        Ok(output)
    }

    pub fn decrypt(&self, input: &[u8]) -> Result<Zeroizing<Vec<u8>>, String> {
        let header_len = DATA_MAGIC.len() + NONCE_LEN;
        if input.len() <= header_len || !input.starts_with(DATA_MAGIC) {
            return Err("加密数据格式无效".into());
        }
        let nonce_start = DATA_MAGIC.len();
        let nonce_end = nonce_start + NONCE_LEN;
        let cipher = XChaCha20Poly1305::new_from_slice(&self.0[..])
            .map_err(|_| "初始化解密器失败".to_string())?;
        cipher
            .decrypt(
                XNonce::from_slice(&input[nonce_start..nonce_end]),
                &input[nonce_end..],
            )
            .map(Zeroizing::new)
            .map_err(|_| "数据校验失败，文件可能已损坏或主密码不匹配".into())
    }
}

pub fn encrypt_export(password: &str, plaintext: &[u8]) -> Result<Vec<u8>, String> {
    if password.trim().chars().count() < 12 {
        return Err("主密码至少需要 12 个字符".into());
    }
    let mut salt = [0_u8; SALT_LEN];
    let mut nonce = [0_u8; NONCE_LEN];
    OsRng.fill_bytes(&mut salt);
    OsRng.fill_bytes(&mut nonce);
    let key = derive_key(password, &salt)?;
    let cipher = XChaCha20Poly1305::new_from_slice(&key[..])
        .map_err(|_| "初始化迁移包加密器失败".to_string())?;
    let encrypted = cipher
        .encrypt(XNonce::from_slice(&nonce), plaintext)
        .map_err(|_| "加密迁移包失败".to_string())?;

    let mut output =
        Vec::with_capacity(EXPORT_MAGIC.len() + SALT_LEN + NONCE_LEN + encrypted.len());
    output.extend_from_slice(EXPORT_MAGIC);
    output.extend_from_slice(&salt);
    output.extend_from_slice(&nonce);
    output.extend_from_slice(&encrypted);
    Ok(output)
}

pub fn decrypt_export(password: &str, package: &[u8]) -> Result<Zeroizing<Vec<u8>>, String> {
    let header_len = EXPORT_MAGIC.len() + SALT_LEN + NONCE_LEN;
    if package.len() <= header_len || !package.starts_with(EXPORT_MAGIC) {
        return Err("迁移包格式无效或版本不支持".into());
    }
    let salt_start = EXPORT_MAGIC.len();
    let nonce_start = salt_start + SALT_LEN;
    let ciphertext_start = nonce_start + NONCE_LEN;
    let key = derive_key(password, &package[salt_start..nonce_start])?;
    let cipher = XChaCha20Poly1305::new_from_slice(&key[..])
        .map_err(|_| "初始化迁移包解密器失败".to_string())?;
    cipher
        .decrypt(
            XNonce::from_slice(&package[nonce_start..ciphertext_start]),
            &package[ciphertext_start..],
        )
        .map(Zeroizing::new)
        .map_err(|_| "迁移包密码不正确，或文件已损坏".into())
}

pub fn is_encrypted(bytes: &[u8]) -> bool {
    bytes.starts_with(DATA_MAGIC)
}

pub fn file_is_encrypted(path: &Path) -> Result<bool, String> {
    if !path.is_file() {
        return Ok(false);
    }
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("打开 {} 失败：{e}", path.display()))?;
    let mut magic = [0_u8; DATA_MAGIC.len()];
    match std::io::Read::read_exact(&mut file, &mut magic) {
        Ok(()) => Ok(&magic == DATA_MAGIC),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(format!("读取 {} 文件头失败：{error}", path.display())),
    }
}

pub fn read_or_migrate(
    path: &Path,
    key: &VaultKey,
) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let bytes = Zeroizing::new(
        std::fs::read(path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?,
    );
    if is_encrypted(&bytes) {
        return key.decrypt(&bytes).map(Some);
    }

    // Legacy files are only rewritten after the caller has parsed and validated this payload.
    Ok(Some(bytes))
}

pub fn write_encrypted(path: &Path, key: &VaultKey, plaintext: &[u8]) -> Result<(), String> {
    let encrypted = key.encrypt(plaintext)?;
    write_atomic(path, &encrypted)
}

pub fn encrypt_legacy_file(path: &Path, key: &VaultKey) -> Result<(), String> {
    let bytes = Zeroizing::new(
        std::fs::read(path).map_err(|e| format!("读取旧文件 {} 失败：{e}", path.display()))?,
    );
    if is_encrypted(&bytes) {
        let _verified_plaintext = key.decrypt(&bytes)?;
        return Ok(());
    }
    write_encrypted(path, key, &bytes)
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_atomic_inner(path, bytes, false)
}

pub(crate) fn write_atomic_durable(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_atomic_inner(path, bytes, true)
}

fn write_atomic_inner(path: &Path, bytes: &[u8], durable: bool) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录 {} 失败：{e}", parent.display()))?;
    }
    let mut temp_name = path.as_os_str().to_owned();
    temp_name.push(".tmp-zysaitools");
    let temp = std::path::PathBuf::from(temp_name);
    let prepared = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(bytes)?;
        if durable {
            file.sync_all()?;
        }
        Ok(())
    })();
    if let Err(error) = prepared {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("写入临时文件 {} 失败：{error}", temp.display()));
    }
    replace_file(&temp, path)
}

#[cfg(windows)]
fn replace_file(source: &Path, destination: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    let source_wide: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let destination_wide: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let succeeded = unsafe {
        MoveFileExW(
            source_wide.as_ptr(),
            destination_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if succeeded == 0 {
        let error = std::io::Error::last_os_error();
        let _ = std::fs::remove_file(source);
        return Err(format!("替换 {} 失败：{error}", destination.display()));
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(source: &Path, destination: &Path) -> Result<(), String> {
    if let Err(error) = std::fs::rename(source, destination) {
        let _ = std::fs::remove_file(source);
        return Err(format!("替换 {} 失败：{error}", destination.display()));
    }
    Ok(())
}

fn derive_key(password: &str, salt: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>, String> {
    let params = Params::new(64 * 1024, 3, 1, Some(KEY_LEN))
        .map_err(|e| format!("设置 Argon2id 参数失败：{e}"))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0_u8; KEY_LEN]);
    argon
        .hash_password_into(password.as_bytes(), salt, &mut key[..])
        .map_err(|e| format!("派生加密密钥失败：{e}"))?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_data_round_trips_and_rejects_wrong_key() {
        let temp = std::env::temp_dir().join(format!("zys-vault-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp).unwrap();
        let metadata = temp.join("vault.key");
        let key = VaultKey::create("a sufficiently long passphrase", &metadata).unwrap();
        let encrypted = key.encrypt(b"private data").unwrap();
        assert!(is_encrypted(&encrypted));
        assert_eq!(key.decrypt(&encrypted).unwrap().as_slice(), b"private data");

        let wrong_key = VaultKey::create(
            "another sufficiently long passphrase",
            &temp.join("other.key"),
        )
        .unwrap();
        assert!(wrong_key.decrypt(&encrypted).is_err());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn metadata_rejects_wrong_password_and_tampered_ciphertext() {
        let temp = std::env::temp_dir().join(format!("zys-vault-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp).unwrap();
        let metadata = temp.join("vault.key");
        let key = VaultKey::create("a sufficiently long passphrase", &metadata).unwrap();
        assert!(VaultKey::unlock("incorrect passphrase", &metadata).is_err());
        assert!(VaultKey::unlock("a sufficiently long passphrase", &metadata).is_ok());

        let mut bytes = std::fs::read(&metadata).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&metadata, bytes).unwrap();
        assert!(VaultKey::unlock("a sufficiently long passphrase", &metadata).is_err());
        drop(key);
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn export_package_uses_same_password_independently_of_vault_salt() {
        let password = "a sufficiently long passphrase";
        let package = encrypt_export(password, b"portable data").unwrap();
        assert_eq!(
            decrypt_export(password, &package).unwrap().as_slice(),
            b"portable data"
        );
        assert!(decrypt_export("wrong sufficiently long password", &package).is_err());
    }
}
