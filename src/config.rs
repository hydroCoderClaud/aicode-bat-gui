// 配置文件结构定义
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{HashMap, BTreeMap};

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Global {
    pub last_directory: String,
    pub default_config: String,
    #[serde(default)]
    pub backup_directory: String,  // 额外的备份目录，为空则只备份到程序目录下的 backup/
    // ── Codex 换 Key（第三个 tab）────────────────────────────────────────
    #[serde(default)]
    pub codex_old_key: String,      // 界面上的「当前 key」：auth.json 里正在使用的 key
    #[serde(default)]
    pub codex_new_key: String,      // 界面上的「替换为 key」：待写入 auth.json 的 key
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
}

/// Key 记录条目：key + 来源/备注
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CodexKeyEntry {
    pub key: String,
    #[serde(default)]
    pub source: String,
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

/// auth.json 已经变成「替换为」的 key，说明上一次对调的界面状态没来得及落盘：
/// 把「当前 key / 替换为」对调回来，返回是否发生了调整。
pub fn reconcile_codex_key_slots(old_key: &mut String, new_key: &mut String, current: &str) -> bool {
    let current = current.trim();
    if current.is_empty() {
        return false;
    }
    if new_key.trim() == current && old_key.trim() != current {
        let previous_old = std::mem::take(old_key);
        *old_key = current.to_string();
        *new_key = previous_old;
        true
    } else {
        false
    }
}

/// 让「当前 key」始终跟随 auth.json：先修正上次没来得及落盘的对调，
/// 再把「当前 key」对齐到真实值。返回是否改动了配置。
pub fn adopt_codex_current_key(old_key: &mut String, new_key: &mut String, current: &str) -> bool {
    let mut changed = reconcile_codex_key_slots(old_key, new_key, current);
    let current = current.trim();
    if !current.is_empty() && old_key.trim() != current {
        *old_key = current.to_string();
        changed = true;
    }
    changed
}

/// 配置文件写入锁：UI 线程与后台线程（换 Key / 换模型）都会写 launcher_config.json，
/// 必须串行化，避免两份 write 交错写出半截 JSON。
static CONFIG_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 原子写：先写同目录临时文件，再 rename 覆盖。中途崩溃也不会留下半截 JSON。
fn write_json_atomic(path: &str, content: &str) -> Result<(), String> {
    let target = std::path::Path::new(path);
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建目录 {} 失败：{}", parent.display(), e))?;
        }
    }

    let tmp = target.with_extension("json.tmp-aicode");
    std::fs::write(&tmp, content)
        .map_err(|e| format!("写入 {} 失败：{}", tmp.display(), e))?;
    match std::fs::rename(&tmp, target) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(format!("写入 {} 失败：{}", path, e))
        }
    }
}

/// 后台线程用：把「当前 key / 替换为」直接写成指定值。
/// 绝对赋值，重复执行结果一致，避免「换了 key 但界面状态没保存」。
pub fn set_codex_key_slots(config_path: &str, old_key: &str, new_key: &str) -> Result<(), String> {
    let _guard = CONFIG_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let text = std::fs::read_to_string(config_path)
        .map_err(|e| format!("读取 {} 失败：{}", config_path, e))?;
    let mut data: LauncherConfigData = serde_json::from_str(&text)
        .map_err(|e| format!("解析 {} 失败：{}", config_path, e))?;
    data.global.codex_old_key = old_key.to_string();
    data.global.codex_new_key = new_key.to_string();
    let content =
        serde_json::to_string_pretty(&data).map_err(|e| format!("序列化失败：{}", e))?;
    write_json_atomic(config_path, &content)
}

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
}

impl ConfigManager {
    pub fn new(config_path: String) -> Self {
        let mut manager = Self {
            data: LauncherConfigData {
                global: Global {
                    last_directory: String::new(),
                    default_config: String::new(),
                    backup_directory: String::new(),
                    codex_old_key: String::new(),
                    codex_new_key: String::new(),
                    codex_auth_path: String::new(),
                    codex_process_name: String::new(),
                    codex_app_id: String::new(),
                    codex_config_path: String::new(),
                    codex_key_history: Vec::new(),
                },
                tools: vec![],
                configs: vec![],
                env_hints: default_env_hints(),
            },
            config_path,
        };
        manager.load();
        manager
    }

    pub fn load(&mut self) {
        if std::path::Path::new(&self.config_path).exists() {
            if let Ok(content) = std::fs::read_to_string(&self.config_path) {
                if let Ok(data) = serde_json::from_str(&content) {
                    self.data = data;
                }
            }
        }
        self.prune_legacy_env_hints();
    }

    pub fn save(&self) -> Result<(), String> {
        let content = serde_json::to_string_pretty(&self.data)
            .map_err(|e| format!("序列化失败：{}", e))?;
        let _guard = CONFIG_WRITE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        write_json_atomic(&self.config_path, &content)
    }

    // --- configs 操作 ---
    pub fn add_config(&mut self, mut config: Config) {
        if config.id.is_empty() {
            config.id = uuid::Uuid::new_v4().to_string()[..8].to_string();
        }
        self.data.configs.push(config);
        let _ = self.save();
    }

    pub fn update_config(&mut self, config_id: &str, updated: Config) {
        for (i, c) in self.data.configs.iter_mut().enumerate() {
            if c.id == config_id {
                self.data.configs[i] = updated;
                let _ = self.save();
                return;
            }
        }
    }

    pub fn delete_config(&mut self, config_id: &str) {
        self.data.configs.retain(|c| c.id != config_id);
        let _ = self.save();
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
    fn prune_legacy_env_hints(&mut self) {
        let hints = &self.data.env_hints;
        if !hints.contains("OPENAI_MODEL") && !hints.contains("GEMINI_MODEL") {
            return;
        }
        let cleaned = hints
            .lines()
            .filter(|l| !l.contains("OPENAI_MODEL") && !l.contains("GEMINI_MODEL"))
            .collect::<Vec<_>>()
            .join("\n");
        self.data.env_hints = cleaned;
        let _ = self.save();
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
    fn reconciles_interrupted_key_swap() {
        let mut old = "sk-a".to_string();
        let mut new = "sk-b".to_string();
        // auth.json 已经切到「替换为」的 key，说明上次对调的界面状态丢了
        assert!(reconcile_codex_key_slots(&mut old, &mut new, "sk-b"));
        assert_eq!(old, "sk-b");
        assert_eq!(new, "sk-a");
        // 已经校正后不应再次对调
        assert!(!reconcile_codex_key_slots(&mut old, &mut new, "sk-b"));
        assert_eq!(old, "sk-b");
        assert_eq!(new, "sk-a");
    }

    #[test]
    fn does_not_reconcile_unknown_key() {
        let mut old = "sk-a".to_string();
        let mut new = "sk-b".to_string();
        assert!(!reconcile_codex_key_slots(&mut old, &mut new, "sk-c"));
        assert!(!reconcile_codex_key_slots(&mut old, &mut new, ""));
        assert_eq!(old, "sk-a");
        assert_eq!(new, "sk-b");
    }

    #[test]
    fn adopts_auth_key_when_slots_are_stale() {
        let mut old = "sk-a".to_string();
        let mut new = "sk-b".to_string();
        // auth.json 里是第三个 key：把「当前 key」对齐到真实值，「替换为」保持不变
        assert!(adopt_codex_current_key(&mut old, &mut new, "sk-c"));
        assert_eq!(old, "sk-c");
        assert_eq!(new, "sk-b");
        // 已经一致时不再改动
        assert!(!adopt_codex_current_key(&mut old, &mut new, "sk-c"));
    }

    #[test]
    fn adopt_prefers_reconcile_before_alignment() {
        let mut old = "sk-a".to_string();
        let mut new = "sk-b".to_string();
        // auth.json 已是「替换为」的 key：先对调（newkey 记成 sk-a），再把当前 key 对齐
        assert!(adopt_codex_current_key(&mut old, &mut new, "sk-b"));
        assert_eq!(old, "sk-b");
        assert_eq!(new, "sk-a");
    }

    #[test]
    fn set_codex_key_slots_is_idempotent() {
        let dir =
            std::env::temp_dir().join(format!("config-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launcher_config.json");
        std::fs::write(
            &path,
            r#"{"global":{"last_directory":"","default_config":""},"tools":[],"configs":[]}"#,
        )
        .unwrap();

        let path_str = path.to_string_lossy().to_string();
        set_codex_key_slots(&path_str, "sk-new", "sk-old").unwrap();
        set_codex_key_slots(&path_str, "sk-new", "sk-old").unwrap();

        let data: LauncherConfigData =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(data.global.codex_old_key, "sk-new");
        assert_eq!(data.global.codex_new_key, "sk-old");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
