// 密码助手：数据结构与管理器
use serde::{Deserialize, Serialize};
use crate::secure_store::{self, VaultKey};
use zeroize::Zeroize;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeychainEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// 有序键值对 [[key, value], ...]
    pub fields: Vec<(String, String)>,
}

impl Drop for KeychainData {
    fn drop(&mut self) {
        for entry in &mut self.entries {
            entry.name.zeroize();
            for tag in &mut entry.tags {
                tag.zeroize();
            }
            for (name, value) in &mut entry.fields {
                name.zeroize();
                value.zeroize();
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeychainData {
    pub entries: Vec<KeychainEntry>,
}

pub struct KeychainManager {
    pub data: KeychainData,
    pub config_path: String,
    vault_key: Option<VaultKey>,
}

impl KeychainManager {
    pub fn new(config_path: String) -> Self {
        Self {
            data: KeychainData { entries: vec![] },
            config_path,
            vault_key: None,
        }
    }

    pub fn unlock(&mut self, vault_key: VaultKey) -> Result<(), String> {
        let path = std::path::Path::new(&self.config_path);
        let was_encrypted = secure_store::file_is_encrypted(path)?;
        let bytes = secure_store::read_or_migrate(path, &vault_key)?;
        if let Some(bytes) = bytes {
            self.data = serde_json::from_slice(&bytes)
                .map_err(|e| format!("解析密码库 {} 失败：{e}", self.config_path))?;
        }
        self.vault_key = Some(vault_key);
        if was_encrypted {
            Ok(())
        } else {
            self.save()
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let vault_key = self.vault_key.as_ref()
            .ok_or_else(|| "加密库尚未解锁，不能保存密码数据".to_string())?;
        let content = zeroize::Zeroizing::new(
            serde_json::to_vec_pretty(&self.data).map_err(|e| format!("序列化失败：{}", e))?,
        );
        secure_store::write_encrypted(
            std::path::Path::new(&self.config_path),
            vault_key,
            content.as_slice(),
        )
    }

    pub fn add_entry(&mut self, mut entry: KeychainEntry) -> Result<(), String> {
        if entry.id.is_empty() {
            entry.id = uuid::Uuid::new_v4().to_string()[..8].to_string();
        }
        self.data.entries.push(entry);
        if let Err(error) = self.save() {
            self.data.entries.pop();
            return Err(error);
        }
        Ok(())
    }

    pub fn update_entry(&mut self, id: &str, updated: KeychainEntry) -> Result<(), String> {
        let Some(index) = self.data.entries.iter().position(|entry| entry.id == id) else {
            return Err(format!("找不到密码记录：{id}"));
        };
        let previous = std::mem::replace(&mut self.data.entries[index], updated);
        if let Err(error) = self.save() {
            self.data.entries[index] = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn delete_entry(&mut self, id: &str) -> Result<(), String> {
        let Some(index) = self.data.entries.iter().position(|entry| entry.id == id) else {
            return Err(format!("找不到密码记录：{id}"));
        };
        let removed = self.data.entries.remove(index);
        if let Err(error) = self.save() {
            self.data.entries.insert(index, removed);
            return Err(error);
        }
        Ok(())
    }

    pub fn find_entry(&self, id: &str) -> Option<&KeychainEntry> {
        self.data.entries.iter().find(|e| e.id == id)
    }

    /// 大小写不敏感搜索，匹配 name、tags、fields 的 key 和 value
    pub fn search(&self, query: &str, filter_tag: &str) -> Vec<&KeychainEntry> {
        let q = query.to_lowercase();
        self.data.entries.iter().filter(|e| {
            // 标签筛选
            if !filter_tag.is_empty() && !e.tags.iter().any(|t| t == filter_tag) {
                return false;
            }
            // 空搜索词 → 显示全部（已通过标签筛选）
            if q.is_empty() {
                return true;
            }
            // 匹配 name
            if e.name.to_lowercase().contains(&q) {
                return true;
            }
            // 匹配 tags
            if e.tags.iter().any(|t| t.to_lowercase().contains(&q)) {
                return true;
            }
            // 匹配 fields key/value
            if e.fields.iter().any(|(k, v)| {
                k.to_lowercase().contains(&q) || v.to_lowercase().contains(&q)
            }) {
                return true;
            }
            false
        }).collect()
    }

    /// 收集所有已使用的标签（去重）
    pub fn all_tags(&self) -> Vec<String> {
        let mut tags: Vec<String> = self.data.entries.iter()
            .flat_map(|e| e.tags.iter().cloned())
            .collect();
        tags.sort();
        tags.dedup();
        tags
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_legacy_keychain_to_encrypted_storage() {
        let dir = std::env::temp_dir().join(format!("keychain-migrate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("keychain.json");
        std::fs::write(
            &path,
            r#"{"entries":[{"id":"a1","name":"例子","fields":[["token","sk-private"]]}]}"#,
        )
        .unwrap();
        let key = VaultKey::create("a sufficiently long passphrase", &dir.join("vault.key"))
            .unwrap();
        let mut manager = KeychainManager::new(path.to_string_lossy().into_owned());
        manager.unlock(key.clone()).unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert!(secure_store::is_encrypted(&bytes));
        assert!(!String::from_utf8_lossy(&bytes).contains("sk-private"));
        let data: KeychainData = serde_json::from_slice(&key.decrypt(&bytes).unwrap()).unwrap();
        assert_eq!(data.entries[0].fields[0].1, "sk-private");
        let mut reopened = KeychainManager::new(path.to_string_lossy().into_owned());
        reopened.unlock(key.clone()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
