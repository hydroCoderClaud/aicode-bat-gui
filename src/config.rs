// 配置文件结构定义
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{HashMap, BTreeMap};
use zeroize::Zeroize;
use crate::secure_store::{self, VaultKey};

/// AICLI 只服务 Claude Code，启动命令与环境变量名固定
pub const CLAUDE_COMMAND: &str = "claude";
const ENV_BASE_URL:   &str = "ANTHROPIC_BASE_URL";
const ENV_AUTH_TOKEN: &str = "ANTHROPIC_AUTH_TOKEN";
const ENV_API_KEY:    &str = "ANTHROPIC_API_KEY";
const ENV_PROXY:      &str = "HTTPS_PROXY";

/// 历史遗留的工具定义。AICLI 已收敛为 Claude 专用，此结构不再参与启动逻辑，
/// 仅用于读写 JSON 时原样保留旧配置数据。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tool {
    pub vendor: String,
    pub command: String,
    pub env_base_url: String,
    pub env_auth_token: String,
    pub env_api_key: String,
    pub env_proxy: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub tool: String,
    pub base_url: String,
    pub key: String,
    pub key_type: String,
    pub proxy: String,
    pub extra_env: BTreeMap<String, String>,
    pub command_args: String,
}

impl Drop for Config {
    fn drop(&mut self) {
        self.base_url.zeroize();
        self.key.zeroize();
        self.proxy.zeroize();
        self.command_args.zeroize();
        for value in self.extra_env.values_mut() {
            value.zeroize();
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CodexEndpointSettings {
    pub model: String,
    pub effort: String,
    pub catalog: String,
    pub efforts: Vec<String>,
    pub name: String,
    pub base_url: String,
    pub model_efforts: BTreeMap<String, String>,
    /// 手工设置的档位列表，刷新远程目录时按模型 ID 恢复。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub model_effort_options: BTreeMap<String, Vec<String>>,
    pub online_catalog: bool,
    pub imported_base_url: String,
    /// Codex 格式模型目录内容，和端点配置一起加密保存。
    pub catalog_json: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CodexProviderKeys {
    pub keys: BTreeMap<String, CodexKeyEntry>,
    pub selected: String,
}

/// 加密保存的单端点配置镜像。端点名称决定文件名，provider ID 保持稳定。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CodexEndpointFile {
    pub provider: String,
    pub settings: CodexEndpointSettings,
    pub keys: CodexProviderKeys,
}

impl Default for CodexEndpointFile {
    fn default() -> Self {
        Self { provider: String::new(), settings: CodexEndpointSettings::default(), keys: CodexProviderKeys::default() }
    }
}

impl CodexProviderKeys {
    pub fn add(&mut self, name: String, key: String) -> String {
        if let Some((id, _)) = self.keys.iter().find(|(_, entry)| entry.key == key) {
            return id.clone();
        }
        let id = uuid::Uuid::new_v4().to_string();
        self.keys.insert(id.clone(), CodexKeyEntry { key, source: name });
        if self.selected.is_empty() {
            self.selected = id.clone();
        }
        id
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Global {
    pub last_directory: String,
    pub default_config: String,
    #[serde(default)]
    pub backup_directory: String,  // 额外的备份目录，为空则只备份到程序目录下的 backup/
    #[serde(default = "default_vault_lock_timeout_minutes")]
    pub vault_lock_timeout_minutes: Option<u32>, // None = 不自动锁定
    // ── Codex 换 Key（第三个 tab）────────────────────────────────────────
    #[serde(default)]
    pub codex_old_key: String,      // 仅用于一次性导入旧数据，迁移后不再写出
    #[serde(default)]
    pub codex_new_key: String,      // 仅用于一次性导入旧数据，迁移后不再写出
    #[serde(default)]
    pub codex_auth_path: String,    // 为空 = %USERPROFILE%\.codex\auth.json
    #[serde(default)]
    pub codex_process_name: String, // 为空 = ChatGPT.exe
    #[serde(default)]
    pub codex_app_id: String,       // 为空 = OpenAI.Codex_2p2nqsd0c76g0!App
    #[serde(default)]
    pub codex_config_path: String,  // 为空 = %USERPROFILE%\.codex\config.toml
    #[serde(default, deserialize_with = "deserialize_key_history")]
    pub codex_key_history: Vec<CodexKeyEntry>, // Key 记录列表（最新在前），仅保存在本机配置里
    #[serde(default)]
    pub codex_deepseek_key: String, // 加密保存在本软件数据中，不写入模板文件
    #[serde(default)]
    pub codex_acc_model: String, // Codex ACC 端点的默认模型
    #[serde(default)]
    pub codex_acc_effort: String, // Codex ACC 端点的默认推理档位
    #[serde(default)]
    pub codex_deepseek_model: String, // Codex DeepSeek 端点的默认模型
    #[serde(default)]
    pub codex_deepseek_effort: String, // Codex DeepSeek 端点的默认推理档位
    #[serde(default)]
    pub codex_endpoints: BTreeMap<String, CodexEndpointSettings>,
    #[serde(default)]
    pub codex_provider_keys: BTreeMap<String, CodexProviderKeys>,
    #[serde(default)]
    pub codex_provider_keys_migrated: bool,
}

impl Global {
    pub fn import_codex_keys(&mut self, acc_current: Option<&str>, deepseek_current: Option<&str>) {
        if self.codex_provider_keys_migrated {
            return;
        }
        let acc = self.codex_provider_keys.entry("acc".into()).or_default();
        for (name, key) in [
            ("原当前 Key", acc_current.unwrap_or(&self.codex_old_key)),
            ("原替换 Key", &self.codex_new_key),
        ] {
            if !key.trim().is_empty() {
                acc.add(name.into(), key.trim().into());
            }
        }
        for (index, entry) in self.codex_key_history.iter().enumerate() {
            if !entry.key.trim().is_empty() {
                let name = if entry.source.trim().is_empty() {
                    format!("历史 Key {}", index + 1)
                } else {
                    entry.source.clone()
                };
                acc.add(name, entry.key.trim().into());
            }
        }
        let key = deepseek_current.filter(|key| !key.trim().is_empty());
        let deepseek = self.codex_provider_keys.entry("deepseek".into()).or_default();
        for key in [key.unwrap_or_default(), &self.codex_deepseek_key] {
            if !key.trim().is_empty() {
                deepseek.add("原 DeepSeek Key".into(), key.trim().into());
            }
        }
        self.codex_provider_keys_migrated = true;
    }
}

impl Drop for Global {
    fn drop(&mut self) {
        self.codex_old_key.zeroize();
        self.codex_new_key.zeroize();
        self.codex_deepseek_key.zeroize();
    }
}

fn default_vault_lock_timeout_minutes() -> Option<u32> {
    Some(15)
}

/// Key 记录条目：key + 来源/备注
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CodexKeyEntry {
    pub key: String,
    #[serde(default)]
    pub source: String,
}

impl Drop for CodexKeyEntry {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

/// 兼容旧配置：Key 记录曾经是纯字符串数组
fn deserialize_key_history<'de, D>(deserializer: D) -> Result<Vec<CodexKeyEntry>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawEntry {
        Legacy(String),
        Entry(CodexKeyEntry),
    }

    let raw = Vec::<RawEntry>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .map(|item| match item {
            RawEntry::Legacy(key) => CodexKeyEntry {
                key,
                source: String::new(),
            },
            RawEntry::Entry(entry) => entry,
        })
        .collect())
}

fn default_env_hints() -> String {
    "ANTHROPIC_MODEL=Claude - 覆盖默认模型\n\
     ANTHROPIC_DEFAULT_OPUS_MODEL=Claude - 映射 Opus 到指定模型\n\
     ANTHROPIC_DEFAULT_SONNET_MODEL=Claude - 映射 Sonnet 到指定模型\n\
     ANTHROPIC_DEFAULT_HAIKU_MODEL=Claude - 映射 Haiku 到指定模型\n\
     CLAUDE_AUTOCOMPACT_PCT_OVERRIDE=Claude - 上下文压缩触发百分比（0-100）"
        .to_string()
}

/// 配置文件写入锁：避免并发 save 交错写出半截 JSON。
static CONFIG_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LauncherConfigData {
    pub global: Global,
    pub tools: Vec<Tool>,
    pub configs: Vec<Config>,
    #[serde(default = "default_env_hints")]
    pub env_hints: String,
}

/// 配置管理器
pub struct ConfigManager {
    pub data: LauncherConfigData,
    pub config_path: String,
    pub endpoint_load_warnings: Vec<String>,
    vault_key: Option<VaultKey>,
}

impl ConfigManager {
    pub fn new(config_path: String) -> Self {
        Self {
            data: LauncherConfigData {
                global: Global {
                    last_directory: String::new(),
                    default_config: String::new(),
                    backup_directory: String::new(),
                    vault_lock_timeout_minutes: default_vault_lock_timeout_minutes(),
                    codex_old_key: String::new(),
                    codex_new_key: String::new(),
                    codex_auth_path: String::new(),
                    codex_process_name: String::new(),
                    codex_app_id: String::new(),
                    codex_config_path: String::new(),
                    codex_key_history: Vec::new(),
                    codex_deepseek_key: String::new(),
                    codex_acc_model: String::new(),
                    codex_acc_effort: String::new(),
                    codex_deepseek_model: String::new(),
                    codex_deepseek_effort: String::new(),
                    codex_endpoints: BTreeMap::new(),
                    codex_provider_keys: BTreeMap::new(),
                    codex_provider_keys_migrated: false,
                },
                tools: vec![],
                configs: vec![],
                env_hints: default_env_hints(),
            },
            config_path,
            endpoint_load_warnings: Vec::new(),
            vault_key: None,
        }
    }

    pub fn unlock(&mut self, vault_key: VaultKey) -> Result<(), String> {
        self.endpoint_load_warnings.clear();
        let path = std::path::Path::new(&self.config_path);
        let was_encrypted = secure_store::file_is_encrypted(path)?;
        let bytes = secure_store::read_or_migrate(path, &vault_key)?;
        if let Some(bytes) = bytes {
            self.data = serde_json::from_slice(&bytes)
                .map_err(|e| format!("解析 {} 失败：{e}", self.config_path))?;
        }
        let had_endpoint_files = self.load_codex_endpoint_files(&vault_key)?;
        let pruned_legacy_hints = self.prune_legacy_env_hints();
        self.vault_key = Some(vault_key);
        if was_encrypted && !pruned_legacy_hints && (had_endpoint_files || self.data.global.codex_endpoints.is_empty()) {
            Ok(())
        } else {
            self.save()
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let vault_key = self.vault_key.as_ref()
            .ok_or_else(|| "加密库尚未解锁，不能保存配置".to_string())?;
        let content = zeroize::Zeroizing::new(
            serde_json::to_vec_pretty(&self.data).map_err(|e| format!("序列化失败：{}", e))?,
        );
        let _guard = CONFIG_WRITE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        secure_store::write_encrypted(
            std::path::Path::new(&self.config_path),
            vault_key,
            content.as_slice(),
        )?;
        self.sync_codex_endpoint_files(vault_key)
    }

    /// 在直接写入主配置后，把端点加密文件同步到同样的内容并清理陈旧文件。
    pub fn sync_endpoint_files(&self) -> Result<(), String> {
        let vault_key = self
            .vault_key
            .as_ref()
            .ok_or_else(|| "加密库尚未解锁，不能保存配置".to_string())?;
        let _guard = CONFIG_WRITE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.sync_codex_endpoint_files(vault_key)
    }

    fn sync_codex_endpoint_files(&self, vault_key: &VaultKey) -> Result<(), String> {
        let directory = std::path::Path::new(&self.config_path)
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("codex-endpoints");
        std::fs::create_dir_all(&directory)
            .map_err(|error| format!("创建端点配置目录失败：{error}"))?;

        let mut expected = std::collections::HashSet::new();
        for (provider, settings) in &self.data.global.codex_endpoints {
            if provider == "acc" { continue; }
            let display_name = if settings.name.trim().is_empty() { provider } else { settings.name.trim() };
            let stem = endpoint_file_stem(display_name);
            let base_filename = format!("{stem}.json.enc");
            let mut filename = if expected.contains(&base_filename) {
                format!("{stem}-{}.json.enc", endpoint_file_stem(provider))
            } else { base_filename };
            let mut suffix = 2;
            while expected.contains(&filename) {
                filename = format!("{stem}-{suffix}.json.enc");
                suffix += 1;
            }
            expected.insert(filename.clone());
            let profile = CodexEndpointFile {
                provider: provider.clone(),
                settings: settings.clone(),
                keys: self.data.global.codex_provider_keys.get(provider).cloned().unwrap_or_default(),
            };
            let bytes = zeroize::Zeroizing::new(
                serde_json::to_vec_pretty(&profile).map_err(|error| format!("序列化端点配置失败：{error}"))?,
            );
            secure_store::write_encrypted(&directory.join(&filename), vault_key, bytes.as_slice())?;
        }

        let entries = std::fs::read_dir(&directory)
            .map_err(|error| format!("读取端点配置目录失败：{error}"))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("读取端点配置项失败：{error}"))?;
            let path = entry.path();
            let filename = entry.file_name().to_string_lossy().into_owned();
            if filename.ends_with(".json.enc") && !expected.contains(&filename) {
                std::fs::remove_file(&path).map_err(|error| format!("清理旧端点配置失败：{error}"))?;
            }
        }
        Ok(())
    }

    fn load_codex_endpoint_files(&mut self, vault_key: &VaultKey) -> Result<bool, String> {
        let directory = std::path::Path::new(&self.config_path)
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("codex-endpoints");
        if !directory.is_dir() { return Ok(false); }
        let mut loaded = std::collections::HashSet::new();
        for entry in std::fs::read_dir(&directory)
            .map_err(|error| format!("读取端点配置目录失败：{error}"))?
        {
            let Ok(entry) = entry else {
                self.endpoint_load_warnings.push("读取一个端点配置目录项失败，已跳过".into());
                continue;
            };
            let path = entry.path();
            if !entry.file_name().to_string_lossy().ends_with(".json.enc") { continue; }
            let profile = std::fs::read(&path)
                .map_err(|error| format!("读取文件失败：{error}"))
                .and_then(|bytes| vault_key.decrypt(&bytes).map_err(|error| format!("解密失败：{error}")))
                .and_then(|plain| serde_json::from_slice::<CodexEndpointFile>(&plain)
                    .map_err(|error| format!("解析失败：{error}")));
            let profile = match profile {
                Ok(profile) => profile,
                Err(error) => {
                    self.endpoint_load_warnings.push(format!(
                        "端点配置文件 {} {error}，已回退使用主配置中的副本",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    ));
                    continue;
                }
            };
            if profile.provider.is_empty() || profile.provider == "acc" { continue; }
            let CodexEndpointFile { provider, settings, keys: profile_keys } = profile;
            loaded.insert(provider.clone());
            if !self.data.global.codex_endpoints.contains_key(&provider) {
                self.data.global.codex_endpoints.insert(provider.clone(), settings);
            }
            let keys = self.data.global.codex_provider_keys.entry(provider).or_default();
            if keys.keys.is_empty() {
                *keys = profile_keys;
            }
        }
        Ok(self.data.global.codex_endpoints.keys()
            .filter(|provider| provider.as_str() != "acc")
            .all(|provider| loaded.contains(provider)))
    }

    pub fn vault_key(&self) -> Result<VaultKey, String> {
        self.vault_key
            .clone()
            .ok_or_else(|| "加密库尚未解锁".to_string())
    }

    // --- configs 操作 ---
    pub fn add_config(&mut self, mut config: Config) -> Result<(), String> {
        if config.id.is_empty() {
            config.id = uuid::Uuid::new_v4().to_string()[..8].to_string();
        }
        self.data.configs.push(config);
        if let Err(error) = self.save() {
            self.data.configs.pop();
            return Err(error);
        }
        Ok(())
    }

    pub fn update_config(&mut self, config_id: &str, updated: Config) -> Result<(), String> {
        let Some(index) = self.data.configs.iter().position(|config| config.id == config_id) else {
            return Err(format!("找不到配置：{config_id}"));
        };
        let previous = std::mem::replace(&mut self.data.configs[index], updated);
        if let Err(error) = self.save() {
            self.data.configs[index] = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn delete_config(&mut self, config_id: &str) -> Result<(), String> {
        let Some(index) = self.data.configs.iter().position(|config| config.id == config_id) else {
            return Err(format!("找不到配置：{config_id}"));
        };
        let removed = self.data.configs.remove(index);
        if let Err(error) = self.save() {
            self.data.configs.insert(index, removed);
            return Err(error);
        }
        Ok(())
    }

    pub fn move_config_up(&mut self, id: &str) {
        if let Some(pos) = self.data.configs.iter().position(|c| c.id == id) {
            if pos > 0 {
                self.data.configs.swap(pos, pos - 1);
                let _ = self.save();
            }
        }
    }

    pub fn move_config_down(&mut self, id: &str) {
        if let Some(pos) = self.data.configs.iter().position(|c| c.id == id) {
            if pos + 1 < self.data.configs.len() {
                self.data.configs.swap(pos, pos + 1);
                let _ = self.save();
            }
        }
    }

    /// 旧版本的常用环境变量提示里含非 Claude CLI 的条目，这里清理掉
    fn prune_legacy_env_hints(&mut self) -> bool {
        let hints = &self.data.env_hints;
        if !hints.contains("OPENAI_MODEL") && !hints.contains("GEMINI_MODEL") {
            return false;
        }
        let cleaned = hints
            .lines()
            .filter(|l| !l.contains("OPENAI_MODEL") && !l.contains("GEMINI_MODEL"))
            .collect::<Vec<_>>()
            .join("\n");
        self.data.env_hints = cleaned;
        true
    }

    pub fn find_config(&self, config_id: &str) -> Option<&Config> {
        self.data.configs.iter().find(|c| c.id == config_id)
    }

    // --- global 操作 ---
    pub fn find_default_config(&self) -> Option<&Config> {
        let cfg_id = &self.data.global.default_config;
        if !cfg_id.is_empty() {
            if let Some(c) = self.find_config(cfg_id) {
                return Some(c);
            }
        }
        self.data.configs.first()
    }

    // --- 构建环境 ---
    /// 固定注入 Claude Code 的环境变量
    pub fn build_api_env(&self, config: &Config) -> HashMap<String, String> {
        let mut api_env = HashMap::new();

        if !config.base_url.is_empty() {
            api_env.insert(ENV_BASE_URL.to_string(), config.base_url.clone());
        }
        if !config.key.is_empty() {
            let env_key = if config.key_type == "auth_token" { ENV_AUTH_TOKEN } else { ENV_API_KEY };
            api_env.insert(env_key.to_string(), config.key.clone());
        }
        if !config.proxy.is_empty() {
            api_env.insert(ENV_PROXY.to_string(), config.proxy.clone());
        }

        for (k, v) in &config.extra_env {
            api_env.insert(k.clone(), v.clone());
        }

        api_env
    }

    /// 启动命令固定为 claude，配置里的 tool 字段仅作历史记录
    pub fn build_command(&self, config: &Config) -> String {
        if config.command_args.is_empty() {
            CLAUDE_COMMAND.to_string()
        } else {
            format!("{} {}", CLAUDE_COMMAND, config.command_args)
        }
    }
}

fn endpoint_file_stem(name: &str) -> String {
    let stem = name.trim().chars().map(|character| {
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
            character.to_ascii_lowercase()
        } else if character.is_whitespace() {
            '-'
        } else {
            '_'
        }
    }).collect::<String>();
    let stem = stem.trim_matches(['-', '_', '.']);
    if stem.is_empty() { "endpoint".into() } else { stem.into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> LauncherConfigData {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn migrates_legacy_string_key_history() {
        let data = parse(
            r#"{"global":{"last_directory":"","default_config":"","backup_directory":"",
                "codex_key_history":["sk-a","sk-b"]},"tools":[],"configs":[]}"#,
        );
        assert_eq!(data.global.codex_key_history.len(), 2);
        assert_eq!(data.global.codex_key_history[0].key, "sk-a");
        assert_eq!(data.global.codex_key_history[0].source, "");
        assert_eq!(data.global.codex_key_history[1].key, "sk-b");
        assert_eq!(data.global.vault_lock_timeout_minutes, Some(15));
    }

    #[test]
    fn reads_key_history_entries_with_source() {
        let data = parse(
            r#"{"global":{"last_directory":"","default_config":"","backup_directory":"",
                "codex_key_history":[{"key":"sk-a","source":"账号A"}]},"tools":[],"configs":[]}"#,
        );
        assert_eq!(data.global.codex_key_history[0].key, "sk-a");
        assert_eq!(data.global.codex_key_history[0].source, "账号A");
    }





    #[test]
    fn corrupt_endpoint_file_falls_back_to_main_config_on_unlock() {
        let dir = std::env::temp_dir().join(format!("config-endpoint-corrupt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher_config.json");
        let vault_key = VaultKey::create("a sufficiently long passphrase", &dir.join(".vault")).unwrap();
        let mut manager = ConfigManager::new(path.to_string_lossy().into_owned());
        manager.vault_key = Some(vault_key.clone());
        manager.data.global.codex_endpoints.insert("kimi".into(), CodexEndpointSettings {
            name: "kimi".into(),
            base_url: "https://api.moonshot.cn/v1".into(),
            ..Default::default()
        });
        manager.save().unwrap();

        let files = std::fs::read_dir(dir.join("codex-endpoints")).unwrap()
            .filter_map(|entry| entry.ok()).map(|entry| entry.path()).collect::<Vec<_>>();
        assert_eq!(files.len(), 1);
        std::fs::write(&files[0], b"corrupted-ciphertext").unwrap();

        let mut reloaded = ConfigManager::new(path.to_string_lossy().into_owned());
        reloaded.unlock(vault_key).unwrap();
        assert_eq!(reloaded.endpoint_load_warnings.len(), 1);
        assert_eq!(reloaded.data.global.codex_endpoints["kimi"].base_url, "https://api.moonshot.cn/v1");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn main_config_wins_over_stale_endpoint_sidecar() {
        let dir = std::env::temp_dir().join(format!("config-endpoint-stale-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher_config.json");
        let vault_key = VaultKey::create("a sufficiently long passphrase", &dir.join(".vault")).unwrap();
        let mut manager = ConfigManager::new(path.to_string_lossy().into_owned());
        manager.vault_key = Some(vault_key.clone());
        manager.data.global.codex_endpoints.insert(
            "kimi".into(),
            CodexEndpointSettings {
                name: "kimi".into(),
                base_url: "https://current.example/v1".into(),
                ..Default::default()
            },
        );
        manager.save().unwrap();

        let stale = CodexEndpointFile {
            provider: "kimi".into(),
            settings: CodexEndpointSettings {
                name: "kimi".into(),
                base_url: "https://stale.example/v1".into(),
                ..Default::default()
            },
            keys: CodexProviderKeys::default(),
        };
        let bytes = serde_json::to_vec(&stale).unwrap();
        secure_store::write_encrypted(
            &dir.join("codex-endpoints").join("kimi.json.enc"),
            &vault_key,
            &bytes,
        )
        .unwrap();

        let mut reloaded = ConfigManager::new(path.to_string_lossy().into_owned());
        reloaded.unlock(vault_key).unwrap();
        assert_eq!(
            reloaded.data.global.codex_endpoints["kimi"].base_url,
            "https://current.example/v1"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }


    #[test]
    fn migrates_legacy_config_to_encrypted_storage() {
        let dir = std::env::temp_dir().join(format!("config-migrate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher_config.json");
        std::fs::write(
            &path,
            r#"{"global":{"last_directory":"","default_config":"","codex_new_key":"sk-private"},"tools":[],"configs":[]}"#,
        )
        .unwrap();
        let key = VaultKey::create("a sufficiently long passphrase", &dir.join("vault.key"))
            .unwrap();
        let mut manager = ConfigManager::new(path.to_string_lossy().into_owned());
        manager.unlock(key.clone()).unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert!(secure_store::is_encrypted(&bytes));
        assert!(!String::from_utf8_lossy(&bytes).contains("sk-private"));
        let data: LauncherConfigData = serde_json::from_slice(&key.decrypt(&bytes).unwrap()).unwrap();
        assert_eq!(data.global.codex_new_key, "sk-private");
        let mut reopened = ConfigManager::new(path.to_string_lossy().into_owned());
        reopened.unlock(key.clone()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn imports_legacy_provider_keys_once_and_preserves_provider_boundaries() {
        let mut global: Global = serde_json::from_str(r#"{
            "last_directory":"","default_config":"",
            "codex_old_key":"legacy-current","codex_new_key":"acc-spare",
            "codex_key_history":["acc-spare",{"key":"acc-other","source":"Other"}],
            "codex_deepseek_key":"ds-saved"
        }"#).unwrap();
        global.import_codex_keys(Some("acc-live"), Some("ds-live"));
        let acc = &global.codex_provider_keys["acc"];
        assert_eq!(acc.keys.len(), 3);
        assert_eq!(acc.keys[&acc.selected].key, "acc-live");
        let ds = &global.codex_provider_keys["deepseek"];
        assert_eq!(ds.keys.len(), 2);
        assert_eq!(ds.keys[&ds.selected].key, "ds-live");
        global.import_codex_keys(Some("changed-outside"), None);
        assert_eq!(global.codex_provider_keys["acc"].keys.len(), 3);
    }
}
