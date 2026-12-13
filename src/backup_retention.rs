use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const RETAIN_BACKUP_SETS: usize = 20;

/// Prune files produced by timestamp-based backup writers, grouped by timestamp.
/// Only files with one of the supplied suffixes are considered.
pub fn prune_timestamped_files(directory: &Path, suffixes: &[String]) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };

    let mut groups: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(stamp) = backup_timestamp(name) else {
            continue;
        };
        if suffixes.iter().any(|suffix| name.ends_with(suffix)) {
            groups.entry(stamp.to_string()).or_default().push(path);
        }
    }

    let stale_count = groups.len().saturating_sub(RETAIN_BACKUP_SETS);
    let mut warnings = Vec::new();
    for (_, paths) in groups.into_iter().take(stale_count) {
        for path in paths {
            if let Err(error) = std::fs::remove_file(&path) {
                warnings.push(format!("删除旧备份 {} 失败：{error}", path.display()));
            }
        }
    }
    warnings
}

/// Prune timestamp-prefixed backup directories such as pre-encryption_<timestamp>.
pub fn prune_prefixed_directories(directory: &Path, prefix: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };

    let mut paths: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let name = path.file_name()?.to_str()?.to_string();
            let timestamp = name.strip_prefix(prefix)?;
            is_timestamp(timestamp).then(|| (name, path))
        })
        .collect();
    paths.sort_by(|left, right| left.0.cmp(&right.0));

    let stale_count = paths.len().saturating_sub(RETAIN_BACKUP_SETS);
    let mut warnings = Vec::new();
    for (_, path) in paths.into_iter().take(stale_count) {
        if let Err(error) = std::fs::remove_dir_all(&path) {
            warnings.push(format!("删除旧备份 {} 失败：{error}", path.display()));
        }
    }
    warnings
}

fn backup_timestamp(name: &str) -> Option<&str> {
    let bytes = name.as_bytes();
    if bytes.len() < 17 || bytes[15] != b'_' || !is_timestamp_bytes(&bytes[..15]) {
        return None;
    }
    Some(&name[..15])
}

fn is_timestamp(value: &str) -> bool {
    is_timestamp_bytes(value.as_bytes())
}

fn is_timestamp_bytes(bytes: &[u8]) -> bool {
    bytes.len() == 15
        && bytes.get(8) == Some(&b'_')
        && bytes[..8]
            .iter()
            .chain(&bytes[9..15])
            .all(u8::is_ascii_digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("zys-backup-retention-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn prunes_old_timestamped_sets_without_touching_unrelated_files() {
        let directory = temp_dir();
        std::fs::create_dir_all(&directory).unwrap();
        for day in 1..=RETAIN_BACKUP_SETS + 2 {
            let stamp = format!("202601{day:02}_120000");
            std::fs::write(
                directory.join(format!("{stamp}_launcher_config.json")),
                b"config",
            )
            .unwrap();
            std::fs::write(
                directory.join(format!("{stamp}_keychain.json")),
                b"keychain",
            )
            .unwrap();
        }
        std::fs::write(directory.join("notes.txt"), b"keep").unwrap();

        let warnings = prune_timestamped_files(
            &directory,
            &["_launcher_config.json".into(), "_keychain.json".into()],
        );

        assert!(warnings.is_empty());
        let backups = std::fs::read_dir(&directory)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .ends_with("_launcher_config.json")
            })
            .count();
        assert_eq!(backups, RETAIN_BACKUP_SETS);
        assert!(directory.join("notes.txt").is_file());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn prunes_old_prefixed_directories_and_keeps_other_directories() {
        let directory = temp_dir();
        std::fs::create_dir_all(&directory).unwrap();
        for day in 1..=RETAIN_BACKUP_SETS + 1 {
            std::fs::create_dir(directory.join(format!("pre-encryption_202601{day:02}_120000")))
                .unwrap();
        }
        std::fs::create_dir(directory.join("codex_model")).unwrap();

        let warnings = prune_prefixed_directories(&directory, "pre-encryption_");

        assert!(warnings.is_empty());
        let retained = std::fs::read_dir(&directory)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("pre-encryption_")
            })
            .count();
        assert_eq!(retained, RETAIN_BACKUP_SETS);
        assert!(directory.join("codex_model").is_dir());
        let _ = std::fs::remove_dir_all(directory);
    }
}
