// Codex（ChatGPT 桌面版）换模型：备份 → 关闭进程 → 合并写入 ~/.codex/config.toml → 重新拉起
//
// 设计原则（重要）：
//  1. config.toml 是「用户文件」，绝不整文件覆盖。只合并写入模型相关的三处：
//       model / model_provider / [model_providers.deepseek]
//     其余 [projects.*]、[mcp_servers.*]、[plugins.*]、[desktop.*]、notify 等原样保留。
//  2. 每次切换前，把 config.toml、models.json、auth.json 一起备份到
//     <备份目录>/codex_model/<时间戳>/，并写入 meta.json 与 sha256。
//     备份失败立即中止，绝不出现「切换成功但没有退路」。
//  3. 写入走临时文件 + 原子改名；回读校验失败会从本次备份自动回滚。
//
// 模板（仅提供 DeepSeek 的 provider 片段）默认放在程序目录（exe 同级），
// 找不到时回退到 %USERPROFILE%\.codex\ 下的同名文件：
//   config.deepseek.toml —— [model_providers.deepseek] 片段 + model = deepseek-flash
use crate::codex::{self, Logger};
use crate::secure_store::{self, VaultKey};
use std::path::{Path, PathBuf};
use std::time::Duration;
use zeroize::Zeroizing;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ModelKind {
    Gpt,
    Deepseek,
}

impl ModelKind {
    pub const ALL: [ModelKind; 2] = [ModelKind::Gpt, ModelKind::Deepseek];

    pub fn label(self) -> &'static str {
        match self {
            ModelKind::Gpt => "ACC",
            ModelKind::Deepseek => "DeepSeek",
        }
    }

    pub fn template_file(self) -> &'static str {
        match self {
            ModelKind::Gpt => "config.gpt.toml",
            ModelKind::Deepseek => "config.deepseek.toml",
        }
    }

    /// 该端点对应的 `model_provider` 值
    pub fn provider_key(self) -> &'static str {
        match self {
            ModelKind::Gpt => GPT_FALLBACK_PROVIDER,
            ModelKind::Deepseek => PROVIDER_KEY,
        }
    }

    /// DeepSeek 需要模板提供 provider 片段；ACC 的 provider 段本来就在 config.toml 里，不需要模板。
    pub fn needs_template(self) -> bool {
        self == ModelKind::Deepseek
    }
}

/// 后台线程 → UI 的事件
pub enum Event {
    Log(String),
    Done(Outcome),
}

pub struct Outcome {
    /// config.toml 是否已成功合并写入并校验通过
    pub success: bool,
    /// ChatGPT 是否确认重新启动
    pub launch_ok: bool,
    /// 本次使用的模型名
    pub model: String,
    /// 本次是否为「还原备份」操作
    pub restored: bool,
    /// 本次切换前配置文件的备份目录（失败时用于回滚提示）
    pub backup_dir: Option<PathBuf>,
    pub log: Vec<String>,
}

/// 模板自检结果，用于在界面上展示
#[derive(Clone)]
pub struct TemplateInfo {
    pub kind: ModelKind,
    pub path: PathBuf,
    /// 模板里的 model 字段；模板不可用时为空
    pub model: String,
    /// 不可用/需要提醒的原因；为空表示模板可用
    pub warning: String,
}

/// 一份切换前备份的元信息
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub dir: PathBuf,
    pub stamp: String,
    /// 切换前后的模型名（便于用户辨认该还原到哪一版）
    pub from_model: String,
    pub to_model: String,
    /// 切换前后的 provider 与推理档位（界面上显示成「ACC · grok-4.7 · 低 → DeepSeek · …」）
    pub from_provider: String,
    pub to_provider: String,
    pub from_effort: String,
    pub to_effort: String,
    /// 备份里实际保存了哪些文件
    pub files: Vec<String>,
}

// ── 常量 ────────────────────────────────────────────────────────────────────

const PROVIDER_KEY: &str = "deepseek";
const DEEPSEEK_MODEL: &str = "deepseek-flash";
/// 切换前 model 为空/读不到时，用来回退的 GPT 默认模型
const GPT_FALLBACK_MODEL: &str = "gpt-6.1-sol";
const GPT_FALLBACK_PROVIDER: &str = "acc";
/// GPT 的默认推理档（切回 GPT 且原值不可用时使用）
const GPT_FALLBACK_EFFORT: &str = "high";
/// DeepSeek 的默认推理档（切过去且没有可恢复的历史档位时使用）。
/// 不用 `max`：从 ACC 带过来的 `max` 会被 DeepSeek 接受，看起来像"默认就是 max"。
const DEEPSEEK_FALLBACK_EFFORT: &str = "low";
/// DeepSeek 官方支持的档位；历史值不在此列时按默认档处理
const DEEPSEEK_EFFORTS: [&str; 4] = ["none", "low", "high", "max"];
/// 备份保留份数
const MAX_SNAPSHOTS: usize = 20;
/// [desktop] 下的推理档位白名单键（TOML 裸键允许连字符）
const DESKTOP_EFFORTS_KEY: &str = "enabled-reasoning-efforts";

// ── 路径 ────────────────────────────────────────────────────────────────────

/// 展开开头的 `~`（Rust 的 PathBuf 不会自动展开，Codex 也不保证展开）
fn expand_tilde(raw: &str) -> PathBuf {
    let raw = raw.trim();
    if raw == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

pub fn default_config_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".codex")
        .join("config.toml")
}

pub fn resolve_config_path(configured: &str) -> PathBuf {
    let configured = configured.trim();
    if configured.is_empty() {
        default_config_path()
    } else {
        expand_tilde(configured)
    }
}

/// config.toml 同目录下的 models.json / auth.json
pub fn sibling_path(config_path: &Path, name: &str) -> PathBuf {
    config_path
        .parent()
        .map(|p| p.join(name))
        .unwrap_or_else(|| PathBuf::from(name))
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn app_template_path(kind: ModelKind) -> PathBuf {
    exe_dir().join(kind.template_file())
}

/// 模板查找顺序：程序目录 → 用户目录\.codex\
pub fn template_candidates(kind: ModelKind) -> Vec<PathBuf> {
    let name = kind.template_file();
    let mut candidates = vec![exe_dir().join(name)];
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".codex").join(name));
    }
    candidates
}

pub fn resolve_template(kind: ModelKind) -> Result<PathBuf, String> {
    let candidates = template_candidates(kind);
    for path in &candidates {
        if path.is_file() {
            return Ok(path.clone());
        }
    }
    let tried = candidates
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join("、");
    Err(format!(
        "未找到 {}，已查找：{}",
        kind.template_file(),
        tried
    ))
}

// ── 模板里的 DeepSeek key ───────────────────────────────────────────────────

const TOKEN_KEY: &str = "experimental_bearer_token";

fn is_token_line(line: &str) -> bool {
    line.trim_start().starts_with(TOKEN_KEY)
}

/// 从模板文本里解析 `experimental_bearer_token = "sk-..."`
pub fn parse_token(text: &str) -> Option<String> {
    for line in text.lines() {
        if is_token_line(line) {
            if let Some((_, value)) = line.split_once('=') {
                let v = value.trim().trim_matches('"').trim_matches('\'');
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// 替换模板文本里的 token 行，保留其余内容与缩进；找不到该行返回 None
#[cfg(test)]
pub fn replace_token(text: &str, token: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len() + token.len());
    let mut replaced = false;
    for line in text.lines() {
        if is_token_line(line) {
            let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
            out.push_str(&format!("{indent}{TOKEN_KEY} = \"{token}\""));
            replaced = true;
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    if replaced {
        Some(out)
    } else {
        None
    }
}

/// Remove the legacy plaintext token after it has been migrated into the encrypted app data.
pub fn remove_template_token(kind: ModelKind) -> Result<Option<PathBuf>, String> {
    let path = app_template_path(kind);
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    let mut removed = false;
    let updated = text
        .lines()
        .filter(|line| {
            if is_token_line(line) {
                removed = true;
                false
            } else {
                true
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    if removed {
        secure_store::write_atomic(&path, updated.as_bytes())?;
        Ok(Some(path))
    } else {
        Ok(None)
    }
}

// ── 备份目录 ────────────────────────────────────────────────────────────────

/// 快照根目录：<备份目录>/codex_model/
pub fn snapshot_root(backup_dir: &Path) -> PathBuf {
    backup_dir.join("codex_model")
}

/// 每次切换前存放三份文件 + meta.json 的新目录
fn new_snapshot_dir(root: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(root)
        .map_err(|e| format!("创建备份目录 {} 失败：{}", root.display(), e))?;
    let stamp = crate::local_timestamp();
    let mut dir = root.join(&stamp);
    let mut seq = 2;
    while dir.exists() {
        dir = root.join(format!("{}_{}", stamp, seq));
        seq += 1;
    }
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("创建备份目录 {} 失败：{}", dir.display(), e))?;
    Ok(dir)
}

/// 用 sha256 记录备份完整性；回滚前用同一算法校验
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{:02x}", b)).collect()
}

struct SnapshotMeta {
    created: String,
    from_model: String,
    from_provider: String,
    /// 切换前 model_catalog_json 的值（空 = 原本没有这个键）
    from_catalog: String,
    /// 切换前 [desktop].enabled-reasoning-efforts 的值（空 = 原本没有）
    from_desktop_efforts: String,
    /// 切换前 model_reasoning_effort 的值
    from_effort: String,
    /// 切换后 model_reasoning_effort 的值
    to_effort: String,
    to_model: String,
    to_provider: String,
    files: Vec<String>,
    app_version: String,
}

fn write_meta(dir: &Path, meta: &SnapshotMeta) -> Result<(), String> {
    let json = serde_json::json!({
        "created": meta.created,
        "from_model": meta.from_model,
        "from_provider": meta.from_provider,
        "from_catalog": meta.from_catalog,
        "from_desktop_efforts": meta.from_desktop_efforts,
        "from_effort": meta.from_effort,
        "to_effort": meta.to_effort,
        "to_model": meta.to_model,
        "to_provider": meta.to_provider,
        "files": meta.files,
        "app_version": meta.app_version,
    });
    let text = serde_json::to_string_pretty(&json)
        .map_err(|e| format!("序列化 meta.json 失败：{}", e))?;
    std::fs::write(dir.join("meta.json"), text)
        .map_err(|e| format!("写入 meta.json 失败：{}", e))
}

fn read_meta(dir: &Path) -> Option<SnapshotMeta> {
    let text = std::fs::read_to_string(dir.join("meta.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let files = v
        .get("files")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Some(SnapshotMeta {
        created: get("created"),
        from_model: get("from_model"),
        from_provider: get("from_provider"),
        from_catalog: get("from_catalog"),
        from_desktop_efforts: get("from_desktop_efforts"),
        from_effort: get("from_effort"),
        to_effort: get("to_effort"),
        to_model: get("to_model"),
        to_provider: get("to_provider"),
        files,
        app_version: get("app_version"),
    })
}

/// 切换前备份：config.toml、models.json、auth.json 全部复制一份。
/// 只要有一个需要备份的文件复制失败就返回错误，调用方必须中止切换。
#[cfg(test)]
fn backup_before_switch(
    config_path: &Path,
    root: &Path,
    meta: &SnapshotMeta,
    logger: &mut Logger,
) -> Result<PathBuf, String> {
    backup_before_switch_with_key(config_path, root, meta, None, logger)
}

fn backup_before_switch_with_key(
    config_path: &Path,
    root: &Path,
    meta: &SnapshotMeta,
    vault_key: Option<&VaultKey>,
    logger: &mut Logger,
) -> Result<PathBuf, String> {
    let dir = new_snapshot_dir(root)?;

    let candidates = [
        ("config.toml", config_path.to_path_buf()),
        ("models.json", sibling_path(config_path, "models.json")),
        ("auth.json", sibling_path(config_path, "auth.json")),
        (
            ".codex-global-state.json",
            sibling_path(config_path, ".codex-global-state.json"),
        ),
    ];

    let mut saved: Vec<String> = Vec::new();
    for (label, src) in candidates.iter() {
        if !src.is_file() {
            logger.step(format!("{} 不存在，跳过备份", src.display()));
            continue;
        }
        // 一次读入内存：既避免「读两次之间源文件被改写」的竞态（ChatGPT 运行中会重写
        // config.toml），也把 5 次全量读降为 2 次。
        let bytes = Zeroizing::new(
            std::fs::read(src)
                .map_err(|e| format!("读取 {} 失败：{}（本次切换已中止）", src.display(), e))?,
        );
        let dest = dir.join(label);
        let stored = match vault_key {
            Some(key) => key.encrypt(&bytes)
                .map_err(|e| format!("加密备份 {} 失败：{}（本次切换已中止）", src.display(), e))?,
            None => bytes.to_vec(),
        };
        secure_store::write_atomic(&dest, &stored)
            .map_err(|e| format!("备份 {} 失败：{}（本次切换已中止）", src.display(), e))?;

        // 复制后立即回读校验，避免拿到半个文件
        let copied = std::fs::read(&dest)
            .map_err(|e| format!("回读备份 {} 失败：{}", dest.display(), e))?;
        let verified = match vault_key {
            Some(key) => key.decrypt(&copied)?,
            None => Zeroizing::new(copied),
        };
        if verified != bytes {
            return Err(format!(
                "备份 {} 后校验失败（内容不一致，本次切换已中止）",
                src.display()
            ));
        }
        let hash = sha256_hex(&bytes);
        std::fs::write(dir.join(format!("{}.sha256", label)), &hash)
            .map_err(|e| format!("写入 {}.sha256 失败：{}", label, e))?;
        saved.push(label.to_string());
        logger.step(format!("已备份 {} → {}", src.display(), dest.display()));
    }

    if !saved.iter().any(|f| f == "config.toml") {
        return Err(format!(
            "{} 不存在，没有可备份的配置，本次切换已中止",
            config_path.display()
        ));
    }

    let final_meta = SnapshotMeta {
        created: meta.created.clone(),
        from_model: meta.from_model.clone(),
        from_provider: meta.from_provider.clone(),
        from_catalog: meta.from_catalog.clone(),
        from_desktop_efforts: meta.from_desktop_efforts.clone(),
        from_effort: meta.from_effort.clone(),
        to_effort: meta.to_effort.clone(),
        to_model: meta.to_model.clone(),
        to_provider: meta.to_provider.clone(),
        files: saved,
        app_version: meta.app_version.clone(),
    };
    write_meta(&dir, &final_meta)?;
    logger.step(format!("备份完成（{}），可随时还原", dir.display()));
    Ok(dir)
}

/// 用备份里的 config.toml 覆盖目标文件：写入前先把当前文件另存，避免丢当前状态。
#[cfg(test)]
fn restore_from_snapshot(
    snapshot_dir: &Path,
    config_path: &Path,
    root: &Path,
    logger: &mut Logger,
) -> Result<(), String> {
    restore_from_snapshot_with_key(snapshot_dir, config_path, root, None, logger)
}

fn restore_from_snapshot_with_key(
    snapshot_dir: &Path,
    config_path: &Path,
    root: &Path,
    vault_key: Option<&VaultKey>,
    logger: &mut Logger,
) -> Result<(), String> {
    let bytes = read_valid_snapshot_config(snapshot_dir, vault_key)?;

    if config_path.exists() {
        let dir = new_snapshot_dir(root)?;
        let bytes = Zeroizing::new(
            std::fs::read(config_path)
                .map_err(|e| format!("还原前读取当前配置失败：{}", e))?,
        );
        let dest = dir.join("config.toml");
        let saved = match vault_key {
            Some(key) => key.encrypt(&bytes)?,
            None => bytes.to_vec(),
        };
        secure_store::write_atomic(&dest, &saved)
            .map_err(|e| format!("还原前备份当前配置失败：{}", e))?;

        // 也写 meta.json：否则列表里只剩时间戳，看不出这是哪一版
        let text = String::from_utf8_lossy(&bytes);
        let cur_model = parse_model(&text).unwrap_or_default();
        let cur_provider = find_top_level_value(&text, "model_provider")
            .unwrap_or("")
            .to_string();
        let cur_effort = find_top_level_value(&text, "model_reasoning_effort")
            .unwrap_or("")
            .to_string();
        let meta = SnapshotMeta {
            created: dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            from_model: cur_model.clone(),
            from_provider: cur_provider.clone(),
            from_catalog: String::new(),
            from_effort: cur_effort.clone(),
            from_desktop_efforts: String::new(),
            to_model: cur_model,
            to_provider: cur_provider,
            to_effort: cur_effort,
            files: vec!["config.toml".to_string()],
            app_version: env!("CARGO_PKG_VERSION").to_string(),
        };
        write_meta(&dir, &meta)?;
        logger.step(format!("已把当前配置另存到 {}", dir.display()));
    }

    write_config_atomic(config_path, &bytes)?;

    let after = std::fs::read(config_path).map_err(|e| format!("回读失败：{}", e))?;
    if after.as_slice() != bytes.as_slice() {
        return Err("还原后回读校验失败：文件与备份不一致".into());
    }
    logger.step("✅ 已还原本地备份");
    Ok(())
}

fn read_valid_snapshot_config(
    snapshot_dir: &Path,
    vault_key: Option<&VaultKey>,
) -> Result<Zeroizing<Vec<u8>>, String> {
    #[derive(serde::Deserialize)]
    struct SnapshotModel {
        model: Option<String>,
    }

    let src = snapshot_dir.join("config.toml");
    if !src.is_file() {
        return Err(format!("备份 {} 里没有 config.toml", snapshot_dir.display()));
    }
    let stored = Zeroizing::new(std::fs::read(&src).map_err(|e| format!("读取备份失败：{}", e))?);
    let bytes = match vault_key {
        Some(key) if secure_store::is_encrypted(&stored) => key.decrypt(&stored)?,
        _ => stored,
    };
    if let Ok(expected) = std::fs::read_to_string(snapshot_dir.join("config.toml.sha256")) {
        if sha256_hex(&bytes) != expected.trim() {
            return Err("备份文件的 sha256 与记录不一致，已中止（备份可能已损坏）".into());
        }
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|error| format!("备份里的 config.toml 不是有效 UTF-8：{}", error))?;
    let snapshot = toml_edit::de::from_str::<SnapshotModel>(text)
        .map_err(|e| format!("备份里的 config.toml 无法解析：{}", e))?;
    if snapshot.model.as_deref().unwrap_or("").trim().is_empty() {
        return Err("备份里的 config.toml 没有 model 字段，已中止".into());
    }
    Ok(bytes)
}

/// 列出所有可用快照，新的在前
pub fn list_snapshots(root: &Path) -> Vec<Snapshot> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut items: Vec<Snapshot> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.join("config.toml").is_file())
        .filter_map(|dir| {
            let stamp = dir.file_name()?.to_string_lossy().into_owned();
            let meta = read_meta(&dir);
            Some(Snapshot {
                stamp,
                from_model: meta
                    .as_ref()
                    .map(|m| m.from_model.clone())
                    .unwrap_or_default(),
                to_model: meta
                    .as_ref()
                    .map(|m| m.to_model.clone())
                    .unwrap_or_default(),
                from_provider: meta
                    .as_ref()
                    .map(|m| m.from_provider.clone())
                    .unwrap_or_default(),
                to_provider: meta
                    .as_ref()
                    .map(|m| m.to_provider.clone())
                    .unwrap_or_default(),
                from_effort: meta
                    .as_ref()
                    .map(|m| m.from_effort.clone())
                    .unwrap_or_default(),
                to_effort: meta.map(|m| m.to_effort).unwrap_or_default(),
                files: std::fs::read_dir(&dir)
                    .map(|rd| {
                        rd.filter_map(|e| e.ok())
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .collect()
                    })
                    .unwrap_or_default(),
                dir,
            })
        })
        .collect();
    items.sort_by(|a, b| b.stamp.cmp(&a.stamp));
    items
}

/// 读取当前 config 的 `model_provider`（小写；读不到返回空串）
#[allow(dead_code)]
pub fn current_provider(config_path: &Path) -> String {
    std::fs::read_to_string(config_path)
        .ok()
        .and_then(|t| {
            find_top_level_value(&t, "model_provider").map(|s| s.trim().to_ascii_lowercase())
        })
        .unwrap_or_default()
}

/// 快照列表里一侧的展示文案：「ACC · grok-4.7 · 高」
/// provider/模型/档位缺哪个就跳过哪个，全缺时返回空串。
pub fn snapshot_side_label(provider: &str, model: &str, effort: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let p = provider.trim();
    if !p.is_empty() {
        parts.push(
            match p.to_ascii_lowercase().as_str() {
                "acc" | "gpt" => "ACC".to_string(),
                "deepseek" => "DeepSeek".to_string(),
                other => other.to_string(),
            },
        );
    }
    let m = model.trim();
    if !m.is_empty() {
        parts.push(m.to_string());
    }
    let e = effort.trim();
    if !e.is_empty() {
        parts.push(effort_label(e).to_string());
    }
    parts.join(" · ")
}

/// 档位名的中文短标签（与界面一致）
fn effort_label(effort: &str) -> &str {
    match effort.trim().to_ascii_lowercase().as_str() {
        "none" => "无",
        "low" => "轻度",
        "medium" => "中",
        "high" => "高",
        "xhigh" => "很高",
        "ultra" => "极高",
        "max" => "Max",
        "persistent" => "持续",
        _ => effort,
    }
}

/// 只保留最近 MAX_SNAPSHOTS 份
fn prune_snapshots(root: &Path, logger: &mut Logger) {
    let items = list_snapshots(root);
    if items.len() <= MAX_SNAPSHOTS {
        return;
    }
    for stale in &items[MAX_SNAPSHOTS..] {
        match std::fs::remove_dir_all(&stale.dir) {
            Ok(()) => logger.step(format!("已清理旧备份 {}", stale.dir.display())),
            Err(e) => logger.step(format!("清理旧备份 {} 失败：{}", stale.dir.display(), e)),
        }
    }
}

pub(crate) fn enforce_snapshot_retention(root: &Path) -> Vec<String> {
    let mut sink = Vec::new();
    let mut progress = |line| sink.push(line);
    let mut logger = Logger::new(&mut progress);
    prune_snapshots(root, &mut logger);
    sink.into_iter()
        .filter(|line| line.starts_with("清理旧备份") && line.contains("失败"))
        .collect()
}

// ── 合并写入 ────────────────────────────────────────────────────────────────

/// 「切到 DeepSeek 之前」记录的 GPT 配置，切回时用它恢复原样
#[derive(Debug, Clone, Default)]
struct Remembered {
    model: String,
    provider: String,
    catalog: Option<String>,
    desktop_efforts: Option<String>,
    /// 切换前 model_reasoning_effort 的值（切回 GPT 时恢复）
    effort: Option<String>,
    /// 目标 provider 上次使用的档位（切到 DeepSeek 时恢复）
    target_effort: Option<String>,
}

/// 合并后的结果
#[derive(Debug)]
struct Merged {
    text: String,
    model: String,
    provider: String,
    /// 本次新增了 [model_providers.deepseek]
    added_provider: bool,
    /// 切回 ACC 时是否因缺少记录而使用了常量兜底（用于提示，避免静默降级）
    used_fallback_model: bool,
    /// 切换前的 model / model_provider（GPT 回切就是用它）
    prev_model: String,
    prev_provider: String,
    /// 切换前 model_catalog_json 的值（None = 原本没有这个键）
    prev_catalog: Option<String>,
    /// 切换前 [desktop].enabled-reasoning-efforts 的 JSON 文本（None = 原本没有）
    prev_desktop_efforts: Option<String>,
    /// 切换前 model_reasoning_effort 的值
    prev_effort: Option<String>,
}

fn set_str(doc: &mut toml_edit::DocumentMut, key: &str, value: &str) {
    // 已有该键：只替换值，保留原有位置和行尾注释
    if let Some(item) = doc.get_mut(key) {
        *item = toml_edit::value(value);
        return;
    }
    // 原本没有这个键：插到文档最前面（在第一个表头之前），符合官方模板习惯
    let prefix = format!("{} = \"{}\"\n", key, value);
    let existing = doc.to_string();
    match format!("{}{}", prefix, existing).parse::<toml_edit::DocumentMut>() {
        Ok(d) => *doc = d,
        Err(_) => {
            // 兜底：作为顶层键插入
            doc.insert(key, toml_edit::value(value));
        }
    }
}

/// 取出模板里的 DeepSeek 配置：优先 [model_providers.deepseek]，没有就用整份文件。
fn extract_provider_section(template_text: &str) -> Result<toml_edit::DocumentMut, String> {
    let doc = template_text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| format!("DeepSeek 模板不是合法的 TOML：{}", e))?;

    let has_section = doc
        .get("model_providers")
        .and_then(|t| t.get(PROVIDER_KEY))
        .is_some();
    if has_section {
        return Ok(doc);
    }

    // 模板可能只写 provider 内部键（没有表头），包一层再解析
    let wrapped = format!("[model_providers.{}]\n{}", PROVIDER_KEY, template_text);
    wrapped
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| format!("DeepSeek 模板不是合法的 TOML：{}", e))
}

/// 取模板 [desktop] 里的推理档位白名单
fn template_desktop_efforts(
    template: &toml_edit::DocumentMut,
) -> Option<Vec<String>> {
    let arr = template
        .get("desktop")
        .and_then(|t| t.get(DESKTOP_EFFORTS_KEY))
        .and_then(|v| v.as_array())?;
    let items: Vec<String> = arr
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    if items.is_empty() {
        None
    } else {
        Some(items)
    }
}

/// 写入 [desktop] 下的某个键（表不存在则创建）
fn set_desktop_key(
    doc: &mut toml_edit::DocumentMut,
    key: &str,
    value: toml_edit::Item,
) -> Result<(), String> {
    if doc.get("desktop").is_none() {
        doc.insert("desktop", toml_edit::Item::Table(toml_edit::Table::new()));
    }
    let table = doc
        .get_mut("desktop")
        .and_then(|v| v.as_table_mut())
        .ok_or_else(|| "config.toml 里的 [desktop] 不是一个表".to_string())?;
    table.insert(key, value);
    Ok(())
}

/// 把模板里的 provider 段写进目标文档（已有则整体替换，保证 base_url 等一致）
fn apply_provider_section(
    doc: &mut toml_edit::DocumentMut,
    template: &toml_edit::DocumentMut,
) -> Result<bool, String> {
    let provider_item = template
        .get("model_providers")
        .and_then(|t| t.get(PROVIDER_KEY))
        .cloned();
    let Some(provider_item) = provider_item else {
        return Err(
            "DeepSeek 模板里没有 [model_providers.deepseek] 配置段，请检查模板文件".to_string(),
        );
    };

    if let Some(table) = provider_item.as_table() {
        let base_url = table.get("base_url").and_then(|v| v.as_str()).unwrap_or("");
        if base_url.trim().is_empty() {
            return Err("DeepSeek 模板的 [model_providers.deepseek] 缺少 base_url".to_string());
        }
    }

    if doc.get("model_providers").is_none() {
        doc.insert("model_providers", toml_edit::Item::Table(toml_edit::Table::new()));
    }
    let Some(mp) = doc.get_mut("model_providers").and_then(|v| v.as_table_mut()) else {
        return Err("config.toml 里的 model_providers 不是一个表".to_string());
    };
    let existed = mp.contains_key(PROVIDER_KEY);
    mp.insert(PROVIDER_KEY, provider_item);
    Ok(!existed)
}

fn inject_deepseek_token(template_text: &str, token: &str) -> Result<String, String> {
    if token.trim().is_empty() {
        return Err("加密配置中没有 DeepSeek Token".into());
    }
    let mut template = extract_provider_section(template_text)?;
    let provider = template
        .get_mut("model_providers")
        .and_then(|providers| providers.as_table_mut())
        .and_then(|providers| providers.get_mut(PROVIDER_KEY))
        .and_then(|provider| provider.as_table_mut())
        .ok_or_else(|| "DeepSeek 模板缺少 provider 配置表".to_string())?;
    provider.insert(TOKEN_KEY, toml_edit::value(token));
    Ok(template.to_string())
}

/// 纯合并：只改 model / model_provider / model_catalog_json / [model_providers.deepseek]，
/// 其余配置原样保留。
///
/// `remembered` 是「切到 DeepSeek 之前」记录的 (model, provider, catalog)，切回 GPT 时优先使用。
/// 它不能从当前文件取——当前文件的 model 已经是 deepseek-flash 了。
fn merge_model(
    current_text: &str,
    template_text: Option<&str>,
    kind: ModelKind,
    remembered: Option<&Remembered>,
    catalog_path: Option<&Path>,
) -> Result<Merged, String> {
    let mut doc = current_text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| format!("当前 config.toml 无法解析：{}", e))?;

    let prev_model = doc
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let prev_provider = doc
        .get("model_provider")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let prev_catalog = doc
        .get("model_catalog_json")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let prev_effort = doc
        .get("model_reasoning_effort")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let prev_desktop_efforts = doc
        .get("desktop")
        .and_then(|t| t.get(DESKTOP_EFFORTS_KEY))
        .map(|v| v.to_string().trim().to_string())
        .filter(|s| !s.is_empty());

    let (model, provider, added_provider, used_fallback_model) = match kind {
        ModelKind::Deepseek => {
            let text = template_text
                .ok_or_else(|| "缺少 DeepSeek 模板".to_string())?;
            let template = extract_provider_section(text)?;
            let added = apply_provider_section(&mut doc, &template)?;

            // 关键 1：桌面版通过 model_catalog_json 认识自定义模型。
            // 缺这个键，界面模型列表里就只有内置 GPT，永远切不过去。
            let catalog = catalog_path.ok_or_else(|| {
                "无法确定 models.json 路径，切到 DeepSeek 需要它来声明模型".to_string()
            })?;
            let catalog_str = catalog.to_string_lossy().to_string();
            set_str(&mut doc, "model_catalog_json", &catalog_str);

            // 关键 2：桌面版的推理档位下拉框由 [desktop].enabled-reasoning-efforts 决定。
            // 缺这个键时只会显示当前一档（high），看起来像「只有 high」。
            if let Some(mut efforts) = template_desktop_efforts(&template) {
                // 关键：none（界面上叫 Off）必须留在允许池里，否则被过滤掉，
                // 请求会回落到模型默认档（high），「关闭思考」就失效。
                if !efforts.iter().any(|e| e == "none") {
                    efforts.insert(0, "none".to_string());
                }
                let mut arr = toml_edit::Array::new();
                for e in &efforts {
                    arr.push(e.as_str());
                }
                set_desktop_key(&mut doc, DESKTOP_EFFORTS_KEY, toml_edit::value(arr))?;
            }

            // 恢复该 provider 上次使用的档位（例如 none）。
            // 没有历史值、或历史值不是 DeepSeek 支持的档位时，回落到 low——
            // 不能沿用当前值：从 ACC 带过来的 max/high 会让用户误以为默认档就是它。
            let effort = remembered
                .and_then(|r| r.target_effort.as_deref())
                .map(str::trim)
                .filter(|e| DEEPSEEK_EFFORTS.contains(e))
                .unwrap_or(DEEPSEEK_FALLBACK_EFFORT);
            set_str(&mut doc, "model_reasoning_effort", effort);

            (
                DEEPSEEK_MODEL.to_string(),
                PROVIDER_KEY.to_string(),
                added,
                false,
            )
        }
        ModelKind::Gpt => {
            // 切回 GPT：优先用「切到 DeepSeek 之前」记录下的模型名，
            // 而不是当前文件里的值（那是 deepseek-flash）。
            let from_record = remembered
                .map(|r| r.model.trim().to_string())
                .filter(|m| !m.is_empty() && !is_provider_of(m))
                .or_else(|| {
                    let m = prev_model.trim();
                    if m.is_empty() || is_provider_of(m) {
                        None
                    } else {
                        Some(m.to_string())
                    }
                });

            // 记录缺失时才用常量兜底，并把这一事实回传给调用方记日志，避免静默降级
            let used_fallback_model = from_record.is_none();
            let remembered_model =
                from_record.unwrap_or_else(|| GPT_FALLBACK_MODEL.to_string());

            let remembered_provider = remembered
                .map(|r| r.provider.trim().to_string())
                .filter(|p| !p.is_empty() && !is_provider_of(p))
                .or_else(|| {
                    let p = prev_provider.trim();
                    if p.is_empty() || is_provider_of(p) {
                        None
                    } else {
                        Some(p.to_string())
                    }
                })
                .unwrap_or_else(|| GPT_FALLBACK_PROVIDER.to_string());

            // 切回 GPT：恢复切换前的 model_catalog_json（原本没有就删掉），
            // 否则 GPT 也会被指向 DeepSeek 的模型目录。
            let restored_catalog = remembered
                .and_then(|r| r.catalog.clone())
                .filter(|c| !c.trim().is_empty())
                .or_else(|| prev_catalog.clone().filter(|c| !c.contains("models.json")));
            match restored_catalog {
                Some(value) => set_str(&mut doc, "model_catalog_json", &value),
                None => {
                    doc.as_table_mut().remove("model_catalog_json");
                }
            }

            // 同理恢复推理档位白名单
            let restored_efforts = remembered
                .and_then(|r| r.desktop_efforts.clone())
                .filter(|s| !s.trim().is_empty());
            match restored_efforts {
                Some(json) => {
                    if let Ok(arr) = json.parse::<toml_edit::Value>() {
                        set_desktop_key(&mut doc, DESKTOP_EFFORTS_KEY, toml_edit::Item::Value(arr))?;
                    }
                }
                None => {
                    if let Some(table) = doc.get_mut("desktop").and_then(|v| v.as_table_mut()) {
                        table.remove(DESKTOP_EFFORTS_KEY);
                    }
                }
            }

            // 切回 GPT：恢复切换前的 model_reasoning_effort。
            // 若记录的缺失、或当前值是 DeepSeek 专用的 none，则回落到 GPT 默认 high，
            // 避免把「关闭思考」这种 DeepSeek 语义带给 GPT。
            let restored_effort = remembered
                .and_then(|r| r.effort.clone())
                .filter(|e| !e.trim().is_empty() && !is_disable_effort(e));
            match restored_effort {
                Some(e) => set_str(&mut doc, "model_reasoning_effort", &e),
                None => match prev_effort.as_deref() {
                    Some(e) if !is_disable_effort(e) => {}
                    _ => set_str(&mut doc, "model_reasoning_effort", GPT_FALLBACK_EFFORT),
                },
            }

            (
                remembered_model,
                remembered_provider,
                false,
                used_fallback_model,
            )
        }
    };

    set_str(&mut doc, "model", &model);
    set_str(&mut doc, "model_provider", &provider);

    let text = doc.to_string();

    // 合并结果必须能重新解析，且模型相关键正确
    let check = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|e| format!("合并结果无法解析：{}", e))?;
    if check.get("model").and_then(|v| v.as_str()) != Some(model.as_str()) {
        return Err("合并后 model 未生效".to_string());
    }
    if check.get("model_provider").and_then(|v| v.as_str()) != Some(provider.as_str()) {
        return Err("合并后 model_provider 未生效".to_string());
    }
    let providers = check.get("model_providers").and_then(|t| t.as_table());
    let has_provider = providers.map(|t| t.contains_key(&provider)).unwrap_or(false);
    if !has_provider {
        return Err(format!(
            "合并后 [model_providers.{}] 不存在（当前文件里没有该 provider）",
            provider
        ));
    }

    // DeepSeek 必须真的写入了 model_catalog_json，且文件存在
    if kind == ModelKind::Deepseek {
        let written = check
            .get("model_catalog_json")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if written.trim().is_empty() {
            return Err("合并后 model_catalog_json 未写入（桌面版将看不到 DeepSeek 模型）".to_string());
        }
        let p = PathBuf::from(written);
        if !p.is_file() {
            return Err(format!(
                "model_catalog_json 指向的文件不存在：{}（需要先准备好 models.json）",
                p.display()
            ));
        }
    }

    Ok(Merged {
        text,
        model,
        provider,
        added_provider,
        used_fallback_model,
        prev_model,
        prev_provider,
        prev_catalog,
        prev_desktop_efforts,
        prev_effort,
    })
}

/// 从合并后的 config 文本里读 model_reasoning_effort
fn merged_doc_effort(text: &str) -> String {
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return String::new();
    };
    doc.get("model_reasoning_effort")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn is_provider_of(provider: &str) -> bool {
    provider.eq_ignore_ascii_case(PROVIDER_KEY)
}

/// 是否为「关闭思考」这类 DeepSeek 专用档位（GPT 不接受）
fn is_disable_effort(effort: &str) -> bool {
    matches!(effort.trim(), "none" | "off" | "false" | "disabled")
}

// ── TOML 片段读取（只处理单行键值，用于展示）────────────────────────────────

fn strip_quotes(value: &str) -> &str {
    let value = value.trim();
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let quoted = (bytes[0] == b'"' && bytes[value.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[value.len() - 1] == b'\'');
        if quoted {
            return &value[1..value.len() - 1];
        }
    }
    value
}

/// 取顶层（第一个表之前）的某个键值，不会被 [model_providers.x] 里的同名键干扰
fn find_top_level_value<'a>(text: &'a str, wanted: &str) -> Option<&'a str> {
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            break;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == wanted {
            return Some(strip_quotes(value));
        }
    }
    None
}

/// 从 config.toml 文本里取顶层的 `model = "..."`，不会误取 provider 内的键
pub fn parse_model(text: &str) -> Option<String> {
    let value = find_top_level_value(text, "model")?;
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

pub fn current_model(configured: &str) -> Result<String, String> {
    let path = resolve_config_path(configured);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("读取 {} 失败：{}", path.display(), e))?;
    parse_model(&text).ok_or_else(|| format!("{} 中没有找到 model 字段", path.display()))
}

/// 读取 config.toml 里的推理档位，缺省 high
fn current_effort(config_path: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(config_path) else {
        return "high".to_string();
    };
    find_top_level_value(&text, "model_reasoning_effort")
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "high".to_string())
}

/// 判断「当前配置已经处于目标状态」，用于界面禁用重复切换。
///
/// 判定不只看 provider：关键项缺失时仍视为「未就绪」，
/// 否则用户本想用这次点击修复配置，却被误判成「无需切换」。
pub fn is_already_active(configured: &str, kind: ModelKind) -> bool {
    let path = resolve_config_path(configured);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return false;
    };

    let provider = doc
        .get("model_provider")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let model = doc.get("model").and_then(|v| v.as_str()).unwrap_or("");

    match kind {
        ModelKind::Deepseek => {
            if !provider.eq_ignore_ascii_case(PROVIDER_KEY) || model != DEEPSEEK_MODEL {
                return false;
            }
            // catalog 必须指向真实存在的文件
            let catalog = doc
                .get("model_catalog_json")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if catalog.trim().is_empty() || !PathBuf::from(catalog).is_file() {
                return false;
            }
            // 允许池必须含 none，否则界面不会出现「无」档
            let has_none = doc
                .get("desktop")
                .and_then(|t| t.get(DESKTOP_EFFORTS_KEY))
                .and_then(|v| v.as_array())
                .map(|a| a.iter().any(|x| x.as_str() == Some("none")))
                .unwrap_or(false);
            if !has_none {
                return false;
            }
            doc.get("model_providers")
                .and_then(|t| t.get(PROVIDER_KEY))
                .and_then(|t| t.get("base_url"))
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        }
        ModelKind::Gpt => {
            if !provider.eq_ignore_ascii_case(GPT_FALLBACK_PROVIDER) {
                return false;
            }
            if model.trim().is_empty() || is_provider_of(model) {
                return false;
            }
            // ACC 不应残留 DeepSeek 的 catalog
            if doc.get("model_catalog_json").is_some() {
                return false;
            }
            doc.get("model_providers")
                .and_then(|t| t.get(GPT_FALLBACK_PROVIDER))
                .is_some()
        }
    }
}

/// 校验 DeepSeek 模板：必须能解析、有 base_url，不能是占位符。
///
/// 注意：GPT 不再读取模板（切回时用切换前记录的模型名），所以这里只处理 DeepSeek；
/// 误传 GPT 时返回 Ok，避免把「缺 deepseek 段」这种无关警告显示在 GPT 卡片上。
fn validate_template(kind: ModelKind, text: &str) -> Result<String, String> {
    if !kind.needs_template() {
        return Ok(GPT_FALLBACK_MODEL.to_string());
    }

    let doc = extract_provider_section(text)?;
    let provider = doc
        .get("model_providers")
        .and_then(|t| t.get(PROVIDER_KEY))
        .ok_or_else(|| "模板里没有 [model_providers.deepseek]".to_string())?;
    let base_url = provider
        .get("base_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if base_url.is_empty() {
        return Err("模板的 [model_providers.deepseek] 缺少 base_url".into());
    }
    if base_url.contains('<') || base_url.contains("你的") {
        return Err("模板的 base_url 仍是占位符，请先改成真实地址".into());
    }
    if let Some(wire) = provider.get("wire_api").and_then(|v| v.as_str()) {
        if wire != "responses" {
            return Err(format!(
                "模板的 wire_api 是 {:?}，Codex 需要 responses",
                wire
            ));
        }
    }
    let model = doc
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| DEEPSEEK_MODEL.to_string());
    Ok(model)
}

pub fn inspect_template(kind: ModelKind) -> TemplateInfo {
    // GPT 不需要模板：切回时用的是「切换到 DeepSeek 之前」记录的模型名。
    // 因此不去读 config.gpt.toml，也不做 DeepSeek 那套校验，避免误导性警告。
    if !kind.needs_template() {
        return TemplateInfo {
            kind,
            path: PathBuf::new(),
            model: String::new(),
            warning: String::new(),
        };
    }

    match resolve_template(kind) {
        Err(e) => TemplateInfo {
            kind,
            path: PathBuf::new(),
            model: String::new(),
            warning: e,
        },
        Ok(path) => match std::fs::read_to_string(&path) {
            Err(e) => TemplateInfo {
                kind,
                path,
                model: String::new(),
                warning: format!("读取模板失败：{}", e),
            },
            Ok(text) => TemplateInfo {
                kind,
                path,
                model: parse_model(&text).unwrap_or_else(|| DEEPSEEK_MODEL.to_string()),
                warning: validate_template(kind, &text).err().unwrap_or_default(),
            },
        },
    }
}

// ── 原子写入 ────────────────────────────────────────────────────────────────

/// 先写临时文件再原子改名；绝不退回「直接整体重写目标文件」
fn write_config_atomic(path: &Path, content: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录 {} 失败：{}", parent.display(), e))?;
    }

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".into());
    let tmp = path.with_file_name(format!("{}.aicode-tmp", file_name));

    std::fs::write(&tmp, content)
        .map_err(|e| format!("写入临时文件 {} 失败：{}", tmp.display(), e))?;

    let mut last_err = String::new();
    for _ in 0..15 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = e.to_string();
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }

    let _ = std::fs::remove_file(&tmp);
    Err(format!(
        "替换 {} 失败：{}（临时文件已清理，原文件未改动）",
        path.display(),
        last_err
    ))
}

/// 桌面版在 `.codex-global-state.json` 的 atom 里保存**最近使用过的**模型配置
/// （`composer-recent-model-configurations-v1`，形如 [{model, reasoningEffort}]）。
///
/// 注意：它**不是**「当前选中」的唯一来源——实测当前模型（如 grok-4.7）并不会出现在这里，
/// 真正决定新会话默认值的是 `config.toml` 的 model/provider，界面标签则由
/// 「当前模型 id 能否在当前目录里解析出来」决定。这里写入的作用是把目标模型
/// 放进最近使用列表，属于锦上添花，不能当作切换生效的依据。
///
/// 注意：atom 的键带身份维度后缀（如 `electron-owner-atoms:signed-out`、
/// `electron-owner-atoms:<account-id>`），不能写死某个后缀——否则登录后同步会静默失效。
const OWNER_ATOMS_PREFIX: &str = "electron-owner-atoms";
const RECENT_MODELS_ATOM: &str = "composer-recent-model-configurations-v1";

/// 把「模型 + 档位」写进一个 atom 表
fn upsert_recent_model(atoms: &mut serde_json::Map<String, serde_json::Value>, model: &str, effort: &str) {
    let entry = serde_json::json!({
        "model": model,
        "reasoningEffort": effort,
        "serviceTier": serde_json::Value::Null,
    });

    match atoms.get_mut(RECENT_MODELS_ATOM) {
        Some(serde_json::Value::Array(items)) => {
            items.retain(|x| x.get("model").and_then(|m| m.as_str()) != Some(model));
            items.insert(0, entry);
            if items.len() > 20 {
                items.truncate(20);
            }
        }
        _ => {
            atoms.insert(RECENT_MODELS_ATOM.to_string(), serde_json::json!([entry]));
        }
    }
}

/// 把桌面版的模型选择同步成 `model`/`effort`。
/// 失败只记日志、不影响切换本身（配置已经改好，用户仍可在界面里手动选）。
fn sync_composer_selection(
    config_path: &Path,
    model: &str,
    effort: &str,
    logger: &mut Logger,
) {
    let state = sibling_path(config_path, ".codex-global-state.json");
    if !state.is_file() {
        logger.step("未找到桌面版状态文件，跳过模型选择同步");
        return;
    }

    let text = match std::fs::read_to_string(&state) {
        Ok(t) => t,
        Err(e) => {
            logger.step(format!("⚠ 读取桌面版状态失败，跳过同步：{}", e));
            return;
        }
    };
    let mut root: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            logger.step(format!("⚠ 桌面版状态不是合法 JSON，跳过同步：{}", e));
            return;
        }
    };

    let Some(root_obj) = root.as_object_mut() else {
        logger.step("桌面版状态结构异常，跳过模型选择同步");
        return;
    };

    // 遍历所有 owner atoms 段（signed-out / 具体账号 id 都可能存在）
    let keys: Vec<String> = root_obj
        .keys()
        .filter(|k| k.starts_with(OWNER_ATOMS_PREFIX))
        .cloned()
        .collect();

    let mut updated = 0usize;
    if keys.is_empty() {
        // 全新安装或结构不同：按历史行为补一个 signed-out 段
        let mut atoms = serde_json::Map::new();
        upsert_recent_model(&mut atoms, model, effort);
        root_obj.insert(
            format!("{}:signed-out", OWNER_ATOMS_PREFIX),
            serde_json::Value::Object(atoms),
        );
        updated = 1;
    } else {
        for key in &keys {
            if let Some(atoms) = root_obj.get_mut(key).and_then(|v| v.as_object_mut()) {
                upsert_recent_model(atoms, model, effort);
                updated += 1;
            }
        }
    }

    if updated == 0 {
        logger.step("桌面版状态里没有可用的 atom 段，跳过模型选择同步");
        return;
    }

    let rendered = match serde_json::to_string(&root) {
        Ok(s) => s,
        Err(e) => {
            logger.step(format!("⚠ 序列化桌面版状态失败：{}", e));
            return;
        }
    };
    if let Err(e) = write_bytes_atomic(&state, rendered.as_bytes()) {
        logger.step(format!("⚠ 写入桌面版状态失败：{}", e));
        return;
    }
    logger.step(format!(
        "已同步桌面版模型选择：{}（{}），共 {} 个身份段",
        model, effort, updated
    ));
}

/// 通用的「临时文件 + 原子改名」写入
fn write_bytes_atomic(path: &Path, content: &[u8]) -> Result<(), String> {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "out.tmp".into());
    let tmp = path.with_file_name(format!("{}.aicode-tmp", file_name));
    std::fs::write(&tmp, content).map_err(|e| format!("写临时文件失败：{}", e))?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(format!("替换 {} 失败：{}", path.display(), e))
        }
    }
}

fn relaunch(app: &str, image: &str, logger: &mut Logger) -> bool {
    logger.step("正在重新拉起 ChatGPT…");
    match codex::start_app(app, image, logger) {
        Ok(()) => true,
        Err(e) => {
            logger.step(format!("⚠ 重新拉起失败：{}", e));
            false
        }
    }
}

// ── 主流程 ──────────────────────────────────────────────────────────────────

pub fn run_switch(
    kind: ModelKind,
    config_path: &str,
    deepseek_token: &str,
    vault_key: &VaultKey,
    process_name: &str,
    app_id: &str,
    backup_dir: &Path,
    // 需要一并迁移到目标端点的会话 id（可为空）
    migrate_ids: &[String],
    progress: &mut dyn FnMut(String),
) -> Outcome {
    let mut logger = Logger::new(progress);

    macro_rules! done {
        ($success:expr, $launch:expr, $model:expr, $snap:expr) => {
            return Outcome {
                success: $success,
                launch_ok: $launch,
                model: $model,
                restored: false,
                backup_dir: $snap,
                log: std::mem::take(&mut logger.lines),
            }
        };
    }

    logger.step(format!("准备切换到 {} 模型", kind.label()));

    let target = resolve_config_path(config_path);
    logger.step(format!("目标文件：{}", target.display()));

    // 0) 读取当前配置；不存在则视为空配置（仅 DeepSeek 能凭空建立）
    let current = match std::fs::read(&target) {
        Ok(bytes) => String::from_utf8(bytes)
            .map_err(|_| format!("{} 不是 UTF-8 文本", target.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("读取 {} 失败：{}", target.display(), e)),
    };
    let current = match current {
        Ok(text) => text,
        Err(e) => {
            logger.step(format!("❌ {}", e));
            done!(false, false, String::new(), None);
        }
    };

    // 1) 读模板（只有 DeepSeek 需要）
    let template_text = if kind.needs_template() {
        match resolve_template(kind) {
            Ok(path) => match std::fs::read_to_string(&path) {
                Ok(text) => {
                    if let Err(e) = validate_template(kind, &text) {
                        logger.step(format!("❌ {}", e));
                        done!(false, false, String::new(), None);
                    }
                    logger.step(format!("模板：{}", path.display()));
                    match inject_deepseek_token(&text, deepseek_token) {
                        Ok(template) => Some(template),
                        Err(error) => {
                            logger.step(format!("❌ {}", error));
                            done!(false, false, String::new(), None);
                        }
                    }
                }
                Err(e) => {
                    logger.step(format!("❌ 读取模板 {} 失败：{}", path.display(), e));
                    done!(false, false, String::new(), None);
                }
            },
            Err(e) => {
                logger.step(format!("❌ {}", e));
                done!(false, false, String::new(), None);
            }
        }
    } else {
        None
    };

    // 2) 先做纯合并（不碰磁盘），合并失败则什么都不会发生
    //    切回 GPT 时，模型名取「切到 DeepSeek 之前」记录的值（来自最近快照的 meta.json）
    let root = snapshot_root(backup_dir);
    let remembered = if kind == ModelKind::Gpt {
        // ① 优先「切到 DeepSeek 之前」记录的原值
        let found = remembered_gpt_config(&root).or_else(|| {
            // ② 记录缺失时，退而使用最近一次切到 ACC 时的模型名
            last_acc_model(&root).map(|m| Remembered {
                model: m,
                provider: GPT_FALLBACK_PROVIDER.to_string(),
                ..Default::default()
            })
        });
        if let Some(r) = &found {
            logger.step(format!(
                "恢复到切换前的配置：{}（provider {}）",
                r.model, r.provider
            ));
        }
        found
    } else {
        // 切到 DeepSeek：恢复它上次使用的档位（可能是 none）
        let eff = remembered_effort_for(&root, PROVIDER_KEY);
        if let Some(e) = &eff {
            logger.step(format!("恢复 DeepSeek 上次的推理档位：{}", e));
        }
        eff.map(|e| Remembered {
            target_effort: Some(e),
            ..Default::default()
        })
    };
    let remembered_ref = remembered.as_ref();

    // DeepSeek 需要 models.json 声明模型，桌面版才会在列表里显示 deepseek-flash
    let catalog = sibling_path(&target, "models.json");
    let catalog_opt = if kind == ModelKind::Deepseek {
        if !catalog.is_file() {
            logger.step(format!("❌ 未找到模型目录：{}", catalog.display()));
            logger.step("缺少 models.json，桌面版不会显示 DeepSeek 模型，本次已中止");
            done!(false, false, String::new(), None);
        }
        logger.step(format!("模型目录：{}", catalog.display()));
        Some(catalog.as_path())
    } else {
        None
    };

    let merged = match merge_model(
        &current,
        template_text.as_deref(),
        kind,
        remembered_ref,
        catalog_opt,
    ) {
        Ok(m) => m,
        Err(e) => {
            logger.step(format!("❌ {}", e));
            logger.step("本次未修改任何文件");
            done!(false, false, String::new(), None);
        }
    };
    logger.step(format!(
        "{} → {}（model_provider：{} → {}）",
        if merged.prev_model.is_empty() {
            "（无）"
        } else {
            merged.prev_model.as_str()
        },
        merged.model,
        if merged.prev_provider.is_empty() {
            "（无）"
        } else {
            merged.prev_provider.as_str()
        },
        merged.provider
    ));
    if merged.added_provider {
        logger.step(format!("将新增 [model_providers.{}]（不删除原有 provider）", merged.provider));
    }
    if merged.used_fallback_model {
        logger.step(format!(
            "⚠ 未找到切换前的 ACC 模型记录，暂用 {}；若不符合预期，请在 ChatGPT 里重新选择一次",
            GPT_FALLBACK_MODEL
        ));
    }

    // 目标配置与现状一致：无需关闭/备份/重启，只同步一次界面选择即可
    if merged.text == current {
        logger.step("config.toml 已是目标配置，跳过关闭与重启");
        let effort = current_effort(&target);
        sync_composer_selection(&target, &merged.model, &effort, &mut logger);
        done!(true, true, merged.model, None);
    }

    // 3) 进程信息
    let image = {
        let s = process_name.trim();
        if s.is_empty() {
            codex::DEFAULT_PROCESS_NAME
        } else {
            s
        }
    }
    .to_string();
    let app = {
        let s = app_id.trim();
        if s.is_empty() {
            codex::DEFAULT_APP_ID
        } else {
            s
        }
    }
    .to_string();
    logger.step(format!("进程：{}，启动入口：{}", image, app));

    #[cfg(not(windows))]
    {
        logger.step("❌ 关闭/拉起进程目前仅支持 Windows");
        done!(false, false, merged.model, None);
    }

    // 4) 先备份，备份失败就停在这里（此时 ChatGPT 还开着，什么都没变）
    let meta = SnapshotMeta {
        created: crate::local_timestamp(),
        from_model: merged.prev_model.clone(),
        from_provider: merged.prev_provider.clone(),
        from_catalog: merged.prev_catalog.clone().unwrap_or_default(),
        from_desktop_efforts: merged.prev_desktop_efforts.clone().unwrap_or_default(),
        from_effort: merged.prev_effort.clone().unwrap_or_default(),
        to_effort: merged_doc_effort(&merged.text),
        to_model: merged.model.clone(),
        to_provider: merged.provider.clone(),
        files: Vec::new(),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
    };
    let snapshot = match backup_before_switch_with_key(
        &target,
        &root,
        &meta,
        Some(vault_key),
        &mut logger,
    ) {
        Ok(dir) => dir,
        Err(e) => {
            logger.step(format!("❌ {}", e));
            logger.step("🧯 已中止：配置未改动，ChatGPT 未关闭");
            done!(false, false, merged.model, None);
        }
    };

    // 5) 关闭 ChatGPT（含 codex.exe 等子进程）
    //
    // 顺序：先确认关闭 → 再写配置 → 最后拉起。
    // 之所以强调「确认关闭」：ChatGPT 在启动时把 config.toml 读进内存，
    // 如果它还在运行（温和 taskkill 对它是无效的，实测会报 "can only be terminated
    // forcefully"），那么写配置后它仍用旧配置；而随后的「拉起」又会因为进程本来就活着
    // 而被误判为启动成功，导致界面一直停留在旧模型。
    if let Err(e) = codex::stop_process(&image, &mut logger) {
        logger.step(format!("❌ {}", e));
        logger.step("配置未改动；可稍后重试");
        done!(false, false, merged.model, Some(snapshot));
    }

    // 5.5) 迁移选中的旧会话：先备份数据库，再整体更新。
    // 放在「关闭之后、写配置之前」：此时数据库没有写入者，备份一致；
    // 迁移失败可以干净地中止（config 还没动）。
    if !migrate_ids.is_empty() {
        let db_plaintext = std::env::temp_dir().join(format!(
            "zysaitools-state-backup-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        if let Err(e) = crate::codex_threads::backup_db(&target, &db_plaintext) {
            let _ = std::fs::remove_file(&db_plaintext);
            logger.step(format!("❌ 备份会话数据库失败：{e}"));
            logger.step("已中止：config 未改动，正在重新拉起 ChatGPT…");
            let launch_ok = relaunch(&app, &image, &mut logger);
            done!(false, launch_ok, merged.model, Some(snapshot));
        }
        let db_bytes = match std::fs::read(&db_plaintext) {
            Ok(bytes) => Zeroizing::new(bytes),
            Err(error) => {
                logger.step(format!("❌ 读取会话数据库备份失败：{error}"));
                let _ = std::fs::remove_file(&db_plaintext);
                let launch_ok = relaunch(&app, &image, &mut logger);
                done!(false, launch_ok, merged.model, Some(snapshot));
            }
        };
        let db_backup = snapshot.join("state_5.sqlite");
        if let Err(error) = secure_store::write_encrypted(&db_backup, vault_key, &db_bytes) {
            logger.step(format!("❌ 加密会话数据库备份失败：{error}"));
            let _ = std::fs::remove_file(&db_plaintext);
            let launch_ok = relaunch(&app, &image, &mut logger);
            done!(false, launch_ok, merged.model, Some(snapshot));
        }
        let _ = std::fs::remove_file(&db_plaintext);
        logger.step(format!("已备份会话数据库 → {}", db_backup.display()));
        match crate::codex_threads::migrate(
            &target,
            &merged.provider,
            &merged.model,
            migrate_ids,
        ) {
            Ok(n) if n > 0 => logger.step(format!(
                "✅ 已迁移 {n} 条会话到 {} / {}",
                merged.provider, merged.model
            )),
            Ok(_) => logger.step("⚠ 选中的会话没有匹配到任何记录（可能已被删除）"),
            Err(e) => {
                logger.step(format!("❌ 迁移会话失败：{e}"));
                logger.step("已中止：config 未改动，正在重新拉起 ChatGPT…");
                let launch_ok = relaunch(&app, &image, &mut logger);
                done!(false, launch_ok, merged.model, Some(snapshot));
            }
        }
    }

    let original = std::fs::read(&target).ok();

    // 6) 合并写入 + 回读校验，失败自动用本次备份回滚
    let applied = (|| -> Result<(), String> {
        if merged.text == current {
            logger.step("config.toml 已是对应配置，跳过写入");
            return Ok(());
        }
        write_config_atomic(&target, merged.text.as_bytes())?;
        let after = std::fs::read_to_string(&target)
            .map_err(|e| format!("回读 {} 失败：{}", target.display(), e))?;
        if after != merged.text {
            return Err("回读校验失败：文件内容与预期不一致".to_string());
        }
        logger.step("✅ config.toml 已合并写入并校验通过");
        Ok(())
    })();

    if let Err(e) = applied {
        logger.step(format!("❌ {}", e));
        let changed = match (&original, std::fs::read(&target).ok()) {
            (Some(o), Some(c)) => *o != c,
            (Some(_), None) => true,
            _ => false,
        };
        if changed {
            let backup_file = snapshot.join("config.toml");
            match std::fs::copy(&backup_file, &target) {
                Ok(_) => logger.step(format!("↩ 已从本次备份回滚：{}", backup_file.display())),
                Err(e2) => logger.step(format!(
                    "⚠ 自动回滚失败（{}），请手动把 {} 复制回 {}",
                    e2,
                    backup_file.display(),
                    target.display()
                )),
            }
        }
        let launch_ok = relaunch(&app, &image, &mut logger);
        done!(false, launch_ok, merged.model, Some(snapshot));
    }

    prune_snapshots(&root, &mut logger);

    // 7) 写入后再确认一次：如果 ChatGPT 又活过来了（例如被外部方式启动），
    //    此刻它读的是新配置，无需再打断；只记录一下便于排查。
    if codex::process_running(&image) {
        logger.step("⚠ 写入后检测到 ChatGPT 在运行，若界面仍是旧模型请手动重开一次");
    }

    // 7) 同步桌面版的模型选择（界面标签看的是它自己的状态，不看 config.toml）
    let effort = current_effort(&target);
    sync_composer_selection(&target, &merged.model, &effort, &mut logger);

    // 记录配置落盘时间，用来校验「拉起后的进程确实读过新配置」
    let written_at = std::fs::metadata(&target)
        .and_then(|m| m.modified())
        .unwrap_or_else(|_| std::time::SystemTime::now());

    // 8) 重新拉起 ChatGPT
    let launch_ok = match codex::start_app(&app, &image, &mut logger) {
        Ok(()) => {
            logger.step(format!("✅ 已使用 {} 模型启动 ChatGPT", kind.label()));
            // 校验：新起的进程必须在配置写入之后才启动，否则它读的是旧配置
            match codex::latest_process_start(&image) {
                Some(started) if started + Duration::from_secs(2) < written_at => {
                    logger.step(
                        "⚠ ChatGPT 进程比配置更早启动，可能仍在用旧配置；\
                         若界面仍显示旧模型，请手动退出 ChatGPT 再重新打开。",
                    );
                    false
                }
                _ => true,
            }
        }
        Err(e) => {
            logger.step(format!("⚠ {}", e));
            false
        }
    };

    done!(true, launch_ok, merged.model, Some(snapshot))
}

/// 从快照记录里找出「切到 DeepSeek 之前」的 GPT 配置（model, provider, catalog）。
/// 取最近一份 `to_provider == deepseek` 且 `from_provider` 不是 deepseek 的快照。
fn remembered_gpt_config(root: &Path) -> Option<Remembered> {
    let entries = std::fs::read_dir(root).ok()?;
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs.iter().rev() {
        let Some(meta) = read_meta(dir) else { continue };
        if !meta.to_provider.eq_ignore_ascii_case(PROVIDER_KEY) {
            continue;
        }
        if is_provider_of(&meta.from_provider) || meta.from_model.trim().is_empty() {
            continue;
        }
        return Some(Remembered {
            model: meta.from_model,
            provider: meta.from_provider,
            catalog: if meta.from_catalog.trim().is_empty() {
                None
            } else {
                Some(meta.from_catalog)
            },
            desktop_efforts: if meta.from_desktop_efforts.trim().is_empty() {
                None
            } else {
                Some(meta.from_desktop_efforts)
            },
            effort: if meta.from_effort.trim().is_empty() {
                None
            } else {
                Some(meta.from_effort)
            },
            target_effort: None,
        });
    }
    None
}

/// 最近一次切到 ACC 时实际使用的模型名（从快照 meta 的 to_model 取）。
/// 用于「from_* 记录缺失」时避免直接掉到写死的常量。
fn last_acc_model(root: &Path) -> Option<String> {
    let entries = std::fs::read_dir(root).ok()?;
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs.iter().rev() {
        let Some(meta) = read_meta(dir) else { continue };
        if !meta.to_provider.eq_ignore_ascii_case(GPT_FALLBACK_PROVIDER) {
            continue;
        }
        let m = meta.to_model.trim();
        if !m.is_empty() && !is_provider_of(m) {
            return Some(m.to_string());
        }
    }
    None
}

/// 找某个 provider 上次**实际使用**的推理档位（用于切回时恢复）。
///
/// 取「离开该 provider 那一次快照」的 `from_effort`，因为那是它当时真实生效的值：
/// 用户在界面里改过档位后再切走，这里才抓得到；而 `to_effort` 只是我们切进来时写的，
/// 可能是一个过期的默认值（历史 bug 里曾把 ACC 的 max 带进 DeepSeek）。
fn remembered_effort_for(root: &Path, provider: &str) -> Option<String> {
    let entries = std::fs::read_dir(root).ok()?;
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs.iter().rev() {
        let Some(meta) = read_meta(dir) else { continue };
        if !meta.from_provider.eq_ignore_ascii_case(provider) {
            continue;
        }
        let e = meta.from_effort.trim();
        if !e.is_empty() {
            return Some(e.to_string());
        }
    }
    None
}

/// 还原某一份切换前备份：先另存当前配置，再用备份覆盖并校验，最后重启 ChatGPT
pub fn run_restore_snapshot(
    snapshot: &Path,
    config_path: &str,
    process_name: &str,
    app_id: &str,
    backup_dir: &Path,
    vault_key: &VaultKey,
    progress: &mut dyn FnMut(String),
) -> Outcome {
    let mut logger = Logger::new(progress);

    macro_rules! done {
        ($success:expr, $launch:expr, $model:expr) => {
            return Outcome {
                success: $success,
                launch_ok: $launch,
                model: $model,
                restored: true,
                backup_dir: Some(snapshot.to_path_buf()),
                log: std::mem::take(&mut logger.lines),
            }
        };
    }

    let target = resolve_config_path(config_path);
    logger.step(format!("准备还原：{}", snapshot.display()));
    logger.step(format!("目标文件：{}", target.display()));

    let image = {
        let s = process_name.trim();
        if s.is_empty() {
            codex::DEFAULT_PROCESS_NAME
        } else {
            s
        }
    }
    .to_string();
    let app = {
        let s = app_id.trim();
        if s.is_empty() {
            codex::DEFAULT_APP_ID
        } else {
            s
        }
    }
    .to_string();

    // 先校验备份再动进程
    if !snapshot.join("config.toml").is_file() {
        logger.step("❌ 备份里没有 config.toml");
        done!(false, false, String::new());
    }
    if let Err(error) = read_valid_snapshot_config(snapshot, Some(vault_key)) {
        logger.step(format!("❌ 备份校验失败：{error}"));
        logger.step("已中止：ChatGPT 未关闭，config.toml 未改动");
        done!(false, false, String::new());
    }

    #[cfg(not(windows))]
    {
        logger.step("❌ 关闭/拉起进程目前仅支持 Windows");
        done!(false, false, String::new());
    }

    if let Err(e) = codex::stop_process(&image, &mut logger) {
        logger.step(format!("❌ {}", e));
        done!(false, false, String::new());
    }

    let root = snapshot_root(backup_dir);
    if let Err(e) = restore_from_snapshot_with_key(
        snapshot,
        &target,
        &root,
        Some(vault_key),
        &mut logger,
    ) {
        logger.step(format!("❌ {}", e));
        let launch_ok = relaunch(&app, &image, &mut logger);
        done!(false, launch_ok, String::new());
    }

    let model = current_model(config_path).unwrap_or_default();

    // 还原后同步桌面版的模型选择：否则 config 已回滚，界面仍显示旧模型/custom。
    // 只改选择项，不整份覆盖 .codex-global-state.json（里面还有项目顺序等无关状态）。
    let effort = current_effort(&target);
    sync_composer_selection(&target, &model, &effort, &mut logger);

    // 还原同样会产生新快照（还原前的当前配置），一并纳入数量上限
    prune_snapshots(&root, &mut logger);

    let launch_ok = match codex::start_app(&app, &image, &mut logger) {
        Ok(()) => true,
        Err(e) => {
            logger.step(format!("⚠ {}", e));
            false
        }
    };
    done!(true, launch_ok, model)
}

// ── 单元测试（不触碰真实 config.toml）──────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;


    /// 测试用的 models.json（真实存在，供 model_catalog_json 校验）
    fn cat() -> PathBuf {
        let p = std::env::temp_dir().join("aicode-test-models.json");
        let _ = std::fs::write(&p, "{\"models\":[]}");
        p
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("codex-model-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 一份贴近真实、带大量「与模型无关」配置的 config.toml
    const RICH_CONFIG: &str = r#"model_provider = "acc"
model = "gpt-6.2-sol"
model_reasoning_effort = "high"
preferred_auth_method = "apikey"

notify = [ "C:\\Program Files\\WindowsApps\\OpenAI.Codex\\codex-computer-use.exe", "turn-ended" ]

[model_providers.acc]
name = "acc"
base_url = "https://aicode.cat"
wire_api = "responses"
requires_openai_auth = true

[desktop]
sansFontSize = 14

[mcp_servers.gitnexus]
command = "cmd"
args = ["/c", "npx", "-y", "gitnexus@latest", "mcp"]

[mcp_servers.node_repl.env]
CODEX_HOME = 'C:\Users\demo\.codex'

[windows]
sandbox = "elevated"

[projects.'c:\workspace\demo']
trust_level = "trusted"

[projects.'g:\develop\finance']
trust_level = "trusted"
"#;

    const DEEPSEEK_TEMPLATE: &str = r#"model = "deepseek-flash"

[model_providers.deepseek]
name = "deepseek"
base_url = "https://api.deepseek.com/"
wire_api = "responses"
experimental_bearer_token = "sk-test"
"#;

    #[test]
    fn parses_top_level_model_only() {
        let text = "# model = \"commented-out\"\n\
                    model_provider = \"acc\"\n\
                    model = 'gpt-6.1-sol'\n\
                    [model_providers.acc]\n\
                    model = \"should-not-win\"\n";
        assert_eq!(parse_model(text).as_deref(), Some("gpt-6.1-sol"));
    }

    #[test]
    fn ignores_other_model_keys() {
        let text = "model_provider = \"deepseek\"\nmodel_reasoning_effort = \"high\"\n";
        assert_eq!(parse_model(text), None);
    }

    #[test]
    fn strips_both_quote_styles() {
        assert_eq!(strip_quotes(" \"abc\" "), "abc");
        assert_eq!(strip_quotes(" 'abc' "), "abc");
        assert_eq!(strip_quotes("abc"), "abc");
    }

    #[test]
    fn gpt_template_never_warns_about_deepseek() {
        // 回归：GPT 不需要模板，绝不能报「缺少 [model_providers.deepseek]」
        let info = inspect_template(ModelKind::Gpt);
        assert_ne!(info.kind, ModelKind::Deepseek);
        assert!(
            info.warning.is_empty(),
            "GPT 卡片不应出现模板警告，实际：{}",
            info.warning
        );
        assert!(validate_template(ModelKind::Gpt, "whatever").is_ok());
    }

    #[test]
    fn deepseek_template_still_validated() {
        // DeepSeek 仍然要严格校验：缺 base_url 必须报错
        let text = "[model_providers.deepseek]\nname = \"deepseek\"\n";
        let err = validate_template(ModelKind::Deepseek, text).unwrap_err();
        assert!(err.contains("base_url"), "unexpected: {err}");
    }

    #[test]
    fn rejects_template_without_base_url() {
        let text = "[model_providers.deepseek]\nname = \"deepseek\"\n";
        let err = validate_template(ModelKind::Deepseek, text).unwrap_err();
        assert!(err.contains("base_url"), "unexpected: {err}");
    }

    #[test]
    fn rejects_template_with_wrong_wire_api() {
        let text = "[model_providers.deepseek]\nbase_url = \"https://api.deepseek.com\"\nwire_api = \"chat\"\n";
        let err = validate_template(ModelKind::Deepseek, text).unwrap_err();
        assert!(err.contains("responses"), "unexpected: {err}");
    }

    #[test]
    fn accepts_valid_template() {
        assert_eq!(
            validate_template(ModelKind::Deepseek, DEEPSEEK_TEMPLATE).unwrap(),
            "deepseek-flash"
        );
    }

    /// 核心验收：GPT → DeepSeek → GPT 之后，除模型三处外逐行不变
    #[test]
    fn round_trip_keeps_unrelated_config() {
        let to_ds =
            merge_model(RICH_CONFIG, Some(DEEPSEEK_TEMPLATE), ModelKind::Deepseek, None, Some(cat().as_path())).unwrap();
        assert_eq!(to_ds.model, "deepseek-flash");
        assert_eq!(to_ds.provider, "deepseek");
        assert!(to_ds.added_provider);

        // 真实流程：切到 DeepSeek 时记录了「切换前」的模型名，切回时用它
        let back = merge_model(
            &to_ds.text,
            None,
            ModelKind::Gpt,
            Some(&Remembered {
                model: to_ds.prev_model.clone(),
                provider: to_ds.prev_provider.clone(),
                catalog: to_ds.prev_catalog.clone(),
                desktop_efforts: to_ds.prev_desktop_efforts.clone(),
                // 真实流程里 meta.json 会记录切换前的档位；切到 DeepSeek 会把档位改成
                // 它自己的默认值（low），所以切回时必须靠这份记录还原，否则会被当成
                // 「用户原本就是 low」。
                effort: Some("high".into()),
                target_effort: None,
            }),
            Some(cat().as_path()),
        )
        .unwrap();
        assert_eq!(back.model, "gpt-6.2-sol", "应沿用切换前的模型名");
        assert_eq!(back.provider, "acc");

        // 逐行比对：只允许 model 行不同，以及新增的 [model_providers.deepseek] 段。
        // 保留 deepseek provider 段是刻意设计——下次切换不用重新写，且不影响 acc。
        let skip_sections = ["model_providers.deepseek"];
        let filtered = |text: &str| -> Vec<String> {
            let mut out = Vec::new();
            let mut skip = false;
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with('[') {
                    skip = skip_sections
                        .iter()
                        .any(|s| trimmed.starts_with(&format!("[{}]", s)));
                }
                if !skip {
                    out.push(line.to_string());
                }
            }
            out
        };

        let original = filtered(RICH_CONFIG);
        let result = filtered(&back.text);
        assert_eq!(
            original.len(),
            result.len(),
            "行数变化说明有多余内容被增删\n--- before ---\n{}\n--- after ---\n{}",
            RICH_CONFIG,
            back.text
        );
        for (a, b) in original.iter().zip(result.iter()) {
            if a.starts_with("model =") {
                continue;
            }
            assert_eq!(a, b, "非模型行被改动");
        }
        // DeepSeek provider 段保留，不影响 acc
        assert!(back.text.contains("[model_providers.acc]"));
        assert!(back.text.contains("[model_providers.deepseek]"));
        assert!(back.text.contains("[projects.'c:\\workspace\\demo']"));
        assert!(back.text.contains("[mcp_servers.gitnexus]"));
        assert!(back.text.contains("[windows]"));
    }

    #[test]
    fn snapshot_side_label_formats() {
        assert_eq!(
            snapshot_side_label("acc", "grok-4.7", "high"),
            "ACC · grok-4.7 · 高"
        );
        assert_eq!(
            snapshot_side_label("deepseek", "deepseek-flash", "none"),
            "DeepSeek · deepseek-flash · 无"
        );
        assert_eq!(snapshot_side_label("", "", ""), "");
        // 未知档位原样输出
        assert_eq!(snapshot_side_label("acc", "x", "weird"), "ACC · x · weird");
    }

    #[test]
    fn remembered_effort_uses_from_effort_of_leaving_snapshot() {
        let dir = temp_dir();
        let root = dir.join("snaps");
        let snap = root.join("20260101_000000");
        std::fs::create_dir_all(&snap).unwrap();
        write_meta(
            &snap,
            &SnapshotMeta {
                created: "20260101_000000".into(),
                from_model: "deepseek-flash".into(),
                from_provider: "deepseek".into(),
                from_catalog: String::new(),
                from_desktop_efforts: String::new(),
                // 离开 DeepSeek 时实际生效的是 none
                from_effort: "none".into(),
                to_model: "grok-4.7".into(),
                to_provider: "acc".into(),
                // 但当时切进来时写的是 max —— 旧实现会错误地恢复这个
                to_effort: "max".into(),
                files: Vec::new(),
                app_version: "test".into(),
            },
        )
        .unwrap();

        assert_eq!(
            remembered_effort_for(&root, "deepseek").as_deref(),
            Some("none"),
            "应取离开该 provider 时的实际档位，而不是切进来时写的默认值"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deepseek_defaults_effort_to_low() {
        let cat = cat();
        let acc_with_max = "model_provider = \"acc\"\n\
                            model = \"gpt-6.2-sol\"\n\
                            model_reasoning_effort = \"max\"\n\n\
                            [model_providers.acc]\n\
                            base_url = \"https://aicode.cat\"\n";

        // 没有历史档位：不能沿用 ACC 的 max，应回落 low
        let merged = merge_model(
            acc_with_max,
            Some(DEEPSEEK_TEMPLATE),
            ModelKind::Deepseek,
            None,
            Some(cat.as_path()),
        )
        .unwrap();
        let doc = merged.text.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(
            doc.get("model_reasoning_effort").and_then(|v| v.as_str()),
            Some("low"),
            "切到 DeepSeek 时默认档位应为 low：\n{}",
            merged.text
        );

        // 有历史档位（none）：仍然恢复历史值
        let remembered = Remembered {
            model: "gpt-6.2-sol".into(),
            provider: "acc".into(),
            catalog: None,
            desktop_efforts: None,
            effort: Some("max".into()),
            target_effort: Some("none".into()),
        };
        let merged = merge_model(
            acc_with_max,
            Some(DEEPSEEK_TEMPLATE),
            ModelKind::Deepseek,
            Some(&remembered),
            Some(cat.as_path()),
        )
        .unwrap();
        let doc = merged.text.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(
            doc.get("model_reasoning_effort").and_then(|v| v.as_str()),
            Some("none")
        );

        // 历史值不在 DeepSeek 支持列表里（medium）→ 也回落 low
        let remembered = Remembered {
            model: "gpt-6.2-sol".into(),
            provider: "acc".into(),
            catalog: None,
            desktop_efforts: None,
            effort: None,
            target_effort: Some("medium".into()),
        };
        let merged = merge_model(
            acc_with_max,
            Some(DEEPSEEK_TEMPLATE),
            ModelKind::Deepseek,
            Some(&remembered),
            Some(cat.as_path()),
        )
        .unwrap();
        let doc = merged.text.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(
            doc.get("model_reasoning_effort").and_then(|v| v.as_str()),
            Some("low")
        );
    }

    #[test]
    fn deepseek_writes_model_catalog_json() {
        let cat = cat();
        let to_ds = merge_model(
            RICH_CONFIG,
            Some(DEEPSEEK_TEMPLATE),
            ModelKind::Deepseek,
            None,
            Some(cat.as_path()),
        )
        .unwrap();

        // 必须写入绝对路径的 model_catalog_json，桌面版才认识 deepseek-flash
        let doc = to_ds.text.parse::<toml_edit::DocumentMut>().unwrap();
        let written = doc
            .get("model_catalog_json")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert_eq!(written, cat.to_string_lossy());
        assert!(to_ds.prev_catalog.is_none(), "原配置没有该键，应记录为 None");

        // 切回 GPT 时应删掉这个键，恢复原状
        let back = merge_model(
            &to_ds.text,
            None,
            ModelKind::Gpt,
            Some(&Remembered {
                model: to_ds.prev_model.clone(),
                provider: to_ds.prev_provider.clone(),
                catalog: None,
                desktop_efforts: None,
                effort: None,
                target_effort: None,
            }),
            Some(cat.as_path()),
        )
        .unwrap();
        assert!(
            !back.text.contains("model_catalog_json"),
            "切回 GPT 后不应残留 model_catalog_json：\n{}",
            back.text
        );
    }

    #[test]
    fn deepseek_merges_desktop_reasoning_efforts() {
        let template = "model = \"deepseek-flash\"\n\
                        [model_providers.deepseek]\n\
                        base_url = \"https://api.deepseek.com/\"\n\
                        wire_api = \"responses\"\n\
                        [desktop]\n\
                        enabled-reasoning-efforts = [\"low\", \"high\", \"max\"]\n";
        let cat = cat();
        let to_ds = merge_model(
            RICH_CONFIG,
            Some(template),
            ModelKind::Deepseek,
            None,
            Some(cat.as_path()),
        )
        .unwrap();

        let doc = to_ds.text.parse::<toml_edit::DocumentMut>().unwrap();
        let arr = doc
            .get("desktop")
            .and_then(|t| t.get("enabled-reasoning-efforts"))
            .and_then(|v| v.as_array())
            .expect("应写入 [desktop].enabled-reasoning-efforts");
        let got: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
        // 必须保留 none（界面上的 Off），否则会被客户端过滤、回落到 high
        assert_eq!(got, vec!["none", "low", "high", "max"]);

        // 原有 desktop 其他键必须保留
        assert_eq!(
            doc.get("desktop")
                .and_then(|t| t.get("sansFontSize"))
                .and_then(|v| v.as_integer()),
            Some(14)
        );

        // 切回 GPT：该键应被移除
        let back = merge_model(
            &to_ds.text,
            None,
            ModelKind::Gpt,
            Some(&Remembered {
                model: to_ds.prev_model.clone(),
                provider: to_ds.prev_provider.clone(),
                catalog: None,
                desktop_efforts: None,
                effort: None,
                target_effort: None,
            }),
            Some(cat.as_path()),
        )
        .unwrap();
        assert!(
            !back.text.contains("enabled-reasoning-efforts"),
            "切回 GPT 后不应残留推理档位键：\n{}",
            back.text
        );
        assert!(
            back.text.contains("sansFontSize = 14"),
            "desktop 其他键不应丢失"
        );
    }

    #[test]
    fn syncs_desktop_composer_selection() {
        let dir = temp_dir();
        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, RICH_CONFIG).unwrap();
        let state = dir.join(".codex-global-state.json");
        std::fs::write(
            &state,
            r#"{"electron-owner-atoms:signed-out":{"composer-recent-model-configurations-v1":[{"model":"gpt-6.2-sol","reasoningEffort":"high","serviceTier":null}]},"other":1}"#,
        )
        .unwrap();

        let mut sink = |_: String| {};
        {
            let mut logger = Logger::new(&mut sink);
            sync_composer_selection(&cfg, "deepseek-flash", "high", &mut logger);
        }

        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
        let arr = v["electron-owner-atoms:signed-out"]["composer-recent-model-configurations-v1"]
            .as_array()
            .unwrap();
        assert_eq!(arr[0]["model"], "deepseek-flash", "应把目标模型放到最前");
        assert_eq!(arr[0]["reasoningEffort"], "high");
        // 其他 atom / 顶层键不能丢
        assert_eq!(v["other"], 1);
        assert!(
            arr.iter().any(|x| x["model"] == "gpt-6.2-sol"),
            "原有 GPT 选择应保留在列表里"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn composer_sync_is_noop_without_state_file() {
        let dir = temp_dir();
        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, RICH_CONFIG).unwrap();
        let mut sink = |_: String| {};
        let mut logger = Logger::new(&mut sink);
        // 不应 panic、不应创建文件
        sync_composer_selection(&cfg, "deepseek-flash", "high", &mut logger);
        assert!(!dir.join(".codex-global-state.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gpt_restores_reasoning_effort() {
        let cur = "model = \"deepseek-flash\"\n\
                   model_provider = \"deepseek\"\n\
                   model_reasoning_effort = \"none\"\n\
                   [model_providers.deepseek]\n\
                   base_url = \"https://api.deepseek.com\"\n\
                   [model_providers.acc]\n\
                   base_url = \"https://aicode.cat\"\n";

        // 没有记录时：DeepSeek 专用的 none 不能带给 GPT，回落默认 high
        let m = merge_model(cur, None, ModelKind::Gpt, None, Some(cat().as_path())).unwrap();
        assert!(
            m.text.contains("model_reasoning_effort = \"high\""),
            "切回 GPT 应回落 high：\n{}",
            m.text
        );

        // 有记录时：用切换前记录的值
        let remembered = Remembered {
            model: "gpt-6.2-sol".into(),
            provider: "acc".into(),
            catalog: None,
            desktop_efforts: None,
            effort: Some("medium".into()),
            target_effort: None,
        };
        let m2 = merge_model(cur, None, ModelKind::Gpt, Some(&remembered), Some(cat().as_path()))
            .unwrap();
        assert!(
            m2.text.contains("model_reasoning_effort = \"medium\""),
            "应使用记录的档位：\n{}",
            m2.text
        );
    }

    #[test]
    fn sync_updates_all_owner_atom_sections() {
        let dir = temp_dir();
        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, RICH_CONFIG).unwrap();
        let state = dir.join(".codex-global-state.json");
        let one = r#"{"model":"gpt-6.2-sol","reasoningEffort":"high","serviceTier":null}"#;
        let json = format!(
            r#"{{"electron-owner-atoms:signed-out":{{"composer-recent-model-configurations-v1":[{one}]}},"electron-owner-atoms:acct-1":{{"composer-recent-model-configurations-v1":[{one}]}}}}"#
        );
        std::fs::write(&state, json).unwrap();

        let mut sink = |_: String| {};
        {
            let mut logger = Logger::new(&mut sink);
            sync_composer_selection(&cfg, "deepseek-flash", "none", &mut logger);
        }

        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
        for key in [
            "electron-owner-atoms:signed-out",
            "electron-owner-atoms:acct-1",
        ] {
            let arr = v[key]["composer-recent-model-configurations-v1"]
                .as_array()
                .unwrap_or_else(|| panic!("{key} 缺少 atom"));
            assert_eq!(arr[0]["model"], "deepseek-flash", "{key} 未同步");
            assert_eq!(arr[0]["reasoningEffort"], "none", "{key} 档位未同步");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_saves_current_config_with_meta() {
        let dir = temp_dir();
        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, RICH_CONFIG).unwrap();
        let root = snapshot_root(&dir.join("backup"));
        let meta = SnapshotMeta {
            created: "t".into(),
            from_model: "gpt-6.2-sol".into(),
            from_provider: "acc".into(),
            from_catalog: String::new(),
            from_effort: String::new(),
            from_desktop_efforts: String::new(),
            to_model: "deepseek-flash".into(),
            to_provider: "deepseek".into(),
            to_effort: String::new(),
            files: Vec::new(),
            app_version: String::new(),
        };
        let mut sink = |_: String| {};
        let snap = {
            let mut logger = Logger::new(&mut sink);
            backup_before_switch(&cfg, &root, &meta, &mut logger).unwrap()
        };

        std::fs::write(
            &cfg,
            "model = \"deepseek-flash\"\nmodel_provider = \"deepseek\"\n",
        )
        .unwrap();
        {
            let mut logger = Logger::new(&mut sink);
            restore_from_snapshot(&snap, &cfg, &root, &mut logger).unwrap();
        }

        let all = list_snapshots(&root);
        assert_eq!(all.len(), 2, "还原前应另存一份");
        let pre = all
            .iter()
            .find(|s| s.stamp != snap.file_name().unwrap().to_string_lossy())
            .expect("应能找到还原前另存的快照");
        assert!(
            pre.files.iter().any(|f| f == "meta.json"),
            "还原前另存的快照应写入 meta.json，实际：{:?}",
            pre.files
        );
        assert_eq!(pre.from_model, "deepseek-flash", "应记录还原前的模型");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn last_acc_model_reads_latest_acc_snapshot() {
        let dir = temp_dir();
        let root = snapshot_root(&dir.join("backup"));
        std::fs::create_dir_all(&root).unwrap();
        let mk = |name: &str, to_provider: &str, to_model: &str| {
            let d = root.join(name);
            std::fs::create_dir_all(&d).unwrap();
            let meta = SnapshotMeta {
                created: name.into(),
                from_model: String::new(),
                from_provider: String::new(),
                from_catalog: String::new(),
                from_effort: String::new(),
                from_desktop_efforts: String::new(),
                to_model: to_model.into(),
                to_provider: to_provider.into(),
                to_effort: String::new(),
                files: Vec::new(),
                app_version: String::new(),
            };
            write_meta(&d, &meta).unwrap();
        };
        mk("20260101_000000", "acc", "gpt-6.1-sol");
        mk("20260102_000000", "deepseek", "deepseek-flash");

        assert_eq!(last_acc_model(&root).as_deref(), Some("gpt-6.1-sol"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_state_detects_deepseek_and_acc() {
        let dir = temp_dir();
        let cfg = dir.join("config.toml");
        let models = dir.join("models.json");
        std::fs::write(&models, "{}").unwrap();

        // DeepSeek 完整状态
        let ds = format!(
            r#"model_provider = "deepseek"
model = "deepseek-flash"
model_catalog_json = '{}'

[model_providers.deepseek]
base_url = "https://api.deepseek.com/"
wire_api = "responses"

[desktop]
enabled-reasoning-efforts = ["none", "low", "high", "max"]
"#,
            models.to_string_lossy().replace('\\', "\\\\")
        );
        std::fs::write(&cfg, &ds).unwrap();
        assert!(is_already_active(cfg.to_str().unwrap(), ModelKind::Deepseek));
        assert!(!is_already_active(cfg.to_str().unwrap(), ModelKind::Gpt));

        // 缺 none 档 → 不算就绪（否则用户点它是为了修复）
        let no_none = ds.replace(r#"["none", "low", "high", "max"]"#, r#"["low", "high", "max"]"#);
        std::fs::write(&cfg, &no_none).unwrap();
        assert!(!is_already_active(cfg.to_str().unwrap(), ModelKind::Deepseek));

        // catalog 指向不存在的文件 → 不算就绪
        let missing_catalog = ds.replace(
            &models.to_string_lossy().replace('\\', "\\\\"),
            r"C:\\no\\such\\models.json",
        );
        std::fs::write(&cfg, &missing_catalog).unwrap();
        assert!(!is_already_active(cfg.to_str().unwrap(), ModelKind::Deepseek));

        // ACC 状态
        let acc = r#"model_provider = "acc"
model = "gpt-6.2-sol"
model_reasoning_effort = "high"

[model_providers.acc]
base_url = "https://aicode.cat"
"#;
        std::fs::write(&cfg, acc).unwrap();
        assert!(is_already_active(cfg.to_str().unwrap(), ModelKind::Gpt));
        assert!(!is_already_active(cfg.to_str().unwrap(), ModelKind::Deepseek));

        // ACC 残留 catalog → 不算就绪（必须放在所有表之前才是顶层键）
        let acc_with_catalog = acc.replacen(
            "model_reasoning_effort = \"high\"",
            "model_reasoning_effort = \"high\"\nmodel_catalog_json = 'x'",
            1,
        );
        std::fs::write(&cfg, acc_with_catalog).unwrap();
        assert!(!is_already_active(cfg.to_str().unwrap(), ModelKind::Gpt));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deepseek_rejects_missing_catalog_file() {
        let missing = std::env::temp_dir().join("aicode-no-such-models.json");
        let err = merge_model(
            RICH_CONFIG,
            Some(DEEPSEEK_TEMPLATE),
            ModelKind::Deepseek,
            None,
            Some(missing.as_path()),
        )
        .unwrap_err();
        assert!(err.contains("不存在"), "unexpected: {err}");
    }

    #[test]
    fn deepseek_keeps_existing_provider_untouched() {
        let to_ds =
            merge_model(RICH_CONFIG, Some(DEEPSEEK_TEMPLATE), ModelKind::Deepseek, None, Some(cat().as_path())).unwrap();
        assert!(to_ds.text.contains("base_url = \"https://aicode.cat\""));
        assert!(to_ds.text.contains("[mcp_servers.node_repl.env]"));
        assert!(to_ds.text.contains("CODEX_HOME"));
    }

    #[test]
    fn gpt_falls_back_when_previous_missing() {
        let empty = "model_provider = \"deepseek\"\n[model_providers.deepseek]\nbase_url = \"https://api.deepseek.com\"\n[model_providers.acc]\nbase_url = \"https://aicode.cat\"\n";
        let merged = merge_model(empty, None, ModelKind::Gpt, None, Some(cat().as_path())).unwrap();
        assert_eq!(merged.model, GPT_FALLBACK_MODEL);
        assert_eq!(merged.provider, "acc");
    }

    #[test]
    fn gpt_uses_remembered_over_current_deepseek_value() {
        // 当前文件是 deepseek-flash，但记录了切换前是 gpt-6.2-sol
        let current = "model = \"deepseek-flash\"\nmodel_provider = \"deepseek\"\n\
                       [model_providers.deepseek]\nbase_url = \"https://api.deepseek.com\"\n\
                       [model_providers.acc]\nbase_url = \"https://aicode.cat\"\n";
        let merged =
            merge_model(current, None, ModelKind::Gpt, Some(&Remembered { model: "gpt-6.2-sol".into(), provider: "acc".into(), catalog: None, desktop_efforts: None, effort: None, target_effort: None }), Some(cat().as_path())).unwrap();
        assert_eq!(merged.model, "gpt-6.2-sol");
        assert_eq!(merged.provider, "acc");
    }

    #[test]
    fn gpt_errors_when_provider_missing() {
        let text = "model = \"gpt-6.2-sol\"\nmodel_provider = \"acc\"\n";
        let err = merge_model(text, None, ModelKind::Gpt, None, Some(cat().as_path())).unwrap_err();
        assert!(err.contains("model_providers.acc"), "unexpected: {err}");
    }

    #[test]
    fn template_without_header_is_wrapped() {
        let text = "base_url = \"https://api.deepseek.com\"\nwire_api = \"responses\"\n";
        let merged = merge_model(RICH_CONFIG, Some(text), ModelKind::Deepseek, None, Some(cat().as_path())).unwrap();
        assert!(merged.text.contains("[model_providers.deepseek]"));
    }

    #[test]
    fn remembers_gpt_config_from_snapshot_meta() {
        let dir = temp_dir();
        let root = snapshot_root(&dir.join("backup"));
        std::fs::create_dir_all(&root).unwrap();

        let mk = |name: &str, from_m: &str, from_p: &str, to_m: &str, to_p: &str| {
            let d = root.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("config.toml"), "model = \"x\"\n").unwrap();
            let meta = SnapshotMeta {
                created: name.into(),
                from_model: from_m.into(),
                from_provider: from_p.into(),
                from_catalog: String::new(),
                from_desktop_efforts: String::new(),
                from_effort: String::new(),
                to_effort: String::new(),
                to_model: to_m.into(),
                to_provider: to_p.into(),
                files: vec![],
                app_version: String::new(),
            };
            write_meta(&d, &meta).unwrap();
        };
        // 较早：gpt-6.2-sol → deepseek
        mk("20260101_000000", "gpt-6.2-sol", "acc", "deepseek-flash", "deepseek");
        // 较新：本来就是 deepseek → deepseek（不该被选中）
        mk("20260102_000000", "deepseek-flash", "deepseek", "deepseek-flash", "deepseek");

        let found = remembered_gpt_config(&root).expect("应能找到切换前的 GPT 配置");
        assert_eq!(found.model, "gpt-6.2-sol");
        assert_eq!(found.provider, "acc");
        assert!(found.catalog.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn backups_config_models_auth_together() {
        let dir = temp_dir();
        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, RICH_CONFIG).unwrap();
        std::fs::write(dir.join("models.json"), "{\"models\":[]}").unwrap();
        std::fs::write(dir.join("auth.json"), "{\"OPENAI_API_KEY\":\"sk-x\"}").unwrap();

        let root = snapshot_root(&dir.join("backup"));
        let meta = SnapshotMeta {
            created: "t".into(),
            from_model: "gpt-6.2-sol".into(),
            from_provider: "acc".into(),
            from_catalog: String::new(),
            from_desktop_efforts: String::new(),
            from_effort: String::new(),
            to_effort: String::new(),
            to_model: "deepseek-flash".into(),
            to_provider: "deepseek".into(),
            files: Vec::new(),
            app_version: "0.1.0".into(),
        };
        let mut sink = |_: String| {};
        let mut logger = Logger::new(&mut sink);
        let snap = backup_before_switch(&cfg, &root, &meta, &mut logger).unwrap();

        for name in ["config.toml", "models.json", "auth.json"] {
            assert!(snap.join(name).is_file(), "缺少备份文件 {name}");
            assert!(snap.join(format!("{name}.sha256")).is_file(), "缺少校验文件 {name}");
        }
        assert_eq!(
            std::fs::read_to_string(snap.join("config.toml")).unwrap(),
            RICH_CONFIG
        );
        let meta = read_meta(&snap).expect("meta.json 缺失");
        assert_eq!(meta.from_model, "gpt-6.2-sol");
        assert_eq!(meta.files.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_fails_when_config_missing() {
        let dir = temp_dir();
        let root = snapshot_root(&dir.join("backup"));
        let meta = SnapshotMeta {
            created: "t".into(),
            from_model: String::new(),
            from_provider: String::new(),
            from_catalog: String::new(),
            from_desktop_efforts: String::new(),
            from_effort: String::new(),
            to_effort: String::new(),
            to_model: String::new(),
            to_provider: String::new(),
            files: Vec::new(),
            app_version: String::new(),
        };
        let mut sink = |_: String| {};
        let mut logger = Logger::new(&mut sink);
        let err =
            backup_before_switch(&dir.join("nope.toml"), &root, &meta, &mut logger).unwrap_err();
        assert!(err.contains("已中止"), "unexpected: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_recovers_exact_bytes_and_keeps_current_copy() {
        let dir = temp_dir();
        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, RICH_CONFIG).unwrap();
        let root = snapshot_root(&dir.join("backup"));

        let meta = SnapshotMeta {
            created: "t".into(),
            from_model: "gpt-6.2-sol".into(),
            from_provider: "acc".into(),
            from_catalog: String::new(),
            from_desktop_efforts: String::new(),
            from_effort: String::new(),
            to_effort: String::new(),
            to_model: "deepseek-flash".into(),
            to_provider: "deepseek".into(),
            files: Vec::new(),
            app_version: String::new(),
        };
        let mut sink = |_: String| {};
        let snap = {
            let mut logger = Logger::new(&mut sink);
            backup_before_switch(&cfg, &root, &meta, &mut logger).unwrap()
        };

        // 模拟一次切换，然后还原
        let merged = merge_model(RICH_CONFIG, Some(DEEPSEEK_TEMPLATE), ModelKind::Deepseek, None, Some(cat().as_path()))
            .unwrap()
            .text;
        std::fs::write(&cfg, &merged).unwrap();
        assert_ne!(std::fs::read_to_string(&cfg).unwrap(), RICH_CONFIG);

        {
            let mut logger = Logger::new(&mut sink);
            restore_from_snapshot(&snap, &cfg, &root, &mut logger).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), RICH_CONFIG);
        // 还原前应先把 DeepSeek 版本另存
        let all = list_snapshots(&root);
        assert_eq!(all.len(), 2, "还原前应另存一份当前配置");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_then_sync_updates_desktop_selection() {
        let dir = temp_dir();
        let cfg = dir.join("config.toml");
        let state = dir.join(".codex-global-state.json");
        std::fs::write(&cfg, RICH_CONFIG).unwrap();
        std::fs::write(
            &state,
            r#"{"electron-owner-atoms:signed-out":{"composer-recent-model-configurations-v1":[{"model":"deepseek-flash","reasoningEffort":"none","serviceTier":null}]}}"#,
        )
        .unwrap();

        let root = snapshot_root(&dir.join("backup"));
        let meta = SnapshotMeta {
            created: "t".into(),
            from_model: "gpt-6.2-sol".into(),
            from_provider: "acc".into(),
            from_catalog: String::new(),
            from_effort: String::new(),
            to_effort: String::new(),
            from_desktop_efforts: String::new(),
            to_model: "deepseek-flash".into(),
            to_provider: "deepseek".into(),
            files: Vec::new(),
            app_version: String::new(),
        };
        let mut sink = |_: String| {};
        let snap = {
            let mut logger = Logger::new(&mut sink);
            backup_before_switch(&cfg, &root, &meta, &mut logger).unwrap()
        };

        // 模拟切到 DeepSeek
        std::fs::write(&cfg, "model = \"deepseek-flash\"\nmodel_provider = \"deepseek\"\n").unwrap();

        // 还原 + 同步界面选择
        {
            let mut logger = Logger::new(&mut sink);
            restore_from_snapshot(&snap, &cfg, &root, &mut logger).unwrap();
        }
        let model = current_model(cfg.to_str().unwrap()).unwrap();
        let effort = current_effort(&cfg);
        {
            let mut logger = Logger::new(&mut sink);
            sync_composer_selection(&cfg, &model, &effort, &mut logger);
        }

        assert_eq!(model, "gpt-6.2-sol");
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
        let arr = v["electron-owner-atoms:signed-out"]["composer-recent-model-configurations-v1"]
            .as_array()
            .unwrap();
        assert_eq!(arr[0]["model"], "gpt-6.2-sol", "还原后界面选择应同步为还原后的模型");
        assert_ne!(arr[0]["reasoningEffort"], "none", "不应保留 DeepSeek 的 none");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_rejects_corrupted_backup() {
        let dir = temp_dir();
        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, RICH_CONFIG).unwrap();
        let root = snapshot_root(&dir.join("backup"));
        let meta = SnapshotMeta {
            created: "t".into(),
            from_model: String::new(),
            from_provider: String::new(),
            from_catalog: String::new(),
            from_desktop_efforts: String::new(),
            from_effort: String::new(),
            to_effort: String::new(),
            to_model: String::new(),
            to_provider: String::new(),
            files: Vec::new(),
            app_version: String::new(),
        };
        let mut sink = |_: String| {};
        let snap = {
            let mut logger = Logger::new(&mut sink);
            backup_before_switch(&cfg, &root, &meta, &mut logger).unwrap()
        };
        std::fs::write(snap.join("config.toml"), "model = \"tampered\"\n").unwrap();

        let mut logger = Logger::new(&mut sink);
        let err = restore_from_snapshot(&snap, &cfg, &root, &mut logger).unwrap_err();
        assert!(err.contains("sha256"), "unexpected: {err}");
        // 目标文件未被动过
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), RICH_CONFIG);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_snapshot_encrypts_sensitive_files_and_restores_them() {
        let dir = temp_dir();
        let config = dir.join("config.toml");
        let backup_root = snapshot_root(&dir.join("backup"));
        let models = dir.join("models.json");
        let auth = dir.join("auth.json");
        std::fs::write(&config, RICH_CONFIG).unwrap();
        std::fs::write(&models, "{\"models\":[]}").unwrap();
        std::fs::write(&auth, "{\"OPENAI_API_KEY\":\"sk-private\"}").unwrap();
        let vault_key = VaultKey::create("a sufficiently long passphrase", &dir.join(".vault"))
            .unwrap();
        let meta = SnapshotMeta {
            created: "test".into(),
            from_model: String::new(),
            from_provider: String::new(),
            from_catalog: String::new(),
            from_desktop_efforts: String::new(),
            from_effort: String::new(),
            to_effort: String::new(),
            to_model: String::new(),
            to_provider: String::new(),
            files: Vec::new(),
            app_version: env!("CARGO_PKG_VERSION").into(),
        };
        let mut sink = |_: String| {};
        let mut logger = Logger::new(&mut sink);
        let snapshot = backup_before_switch_with_key(
            &config,
            &backup_root,
            &meta,
            Some(&vault_key),
            &mut logger,
        )
        .unwrap();
        let encrypted_auth = std::fs::read(snapshot.join("auth.json")).unwrap();
        assert!(secure_store::is_encrypted(&encrypted_auth));
        assert!(!String::from_utf8_lossy(&encrypted_auth).contains("sk-private"));
        assert_eq!(
            vault_key.decrypt(&encrypted_auth).unwrap().as_slice(),
            std::fs::read(&auth).unwrap().as_slice()
        );

        std::fs::write(&config, "model = \"changed\"\n").unwrap();
        restore_from_snapshot_with_key(
            &snapshot,
            &config,
            &backup_root,
            Some(&vault_key),
            &mut logger,
        )
        .unwrap();
        assert_eq!(std::fs::read(&config).unwrap(), RICH_CONFIG.as_bytes());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_keeps_latest_snapshots() {
        let dir = temp_dir();
        let root = snapshot_root(&dir.join("backup"));
        std::fs::create_dir_all(&root).unwrap();
        for i in 0..(MAX_SNAPSHOTS + 3) {
            let d = root.join(format!("20260101_0000{:02}", i));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("config.toml"), "model = \"gpt\"\n").unwrap();
        }
        let mut sink = |_: String| {};
        let mut logger = Logger::new(&mut sink);
        prune_snapshots(&root, &mut logger);
        assert_eq!(list_snapshots(&root).len(), MAX_SNAPSHOTS);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn current_model_reads_file() {
        let dir = temp_dir();
        let target = dir.join("config.toml");
        std::fs::write(&target, RICH_CONFIG).unwrap();
        let model = current_model(target.to_str().unwrap()).unwrap();
        assert_eq!(model, "gpt-6.2-sol");
        assert!(current_model(dir.join("missing.toml").to_str().unwrap()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expands_tilde() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(expand_tilde("~/.codex/config.toml"), home.join(".codex/config.toml"));
        assert_eq!(expand_tilde("~\\x.toml"), home.join("x.toml"));
        assert_eq!(expand_tilde("C:\\x\\y.toml"), PathBuf::from("C:\\x\\y.toml"));
    }

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// 手动验证：编译一个空转的假 ChatGPT.exe，验证 备份 → 关闭 → 合并 → 拉起 链路。
    /// 运行：cargo test -- --ignored --nocapture
    #[cfg(windows)]
    #[test]
    #[ignore = "manual live test: spawns and kills a dummy process"]
    fn live_switch_model_with_dummy_process() {
        use std::process::Command;

        let dir = temp_dir();
        let exe = dir.join("FakeCodexModel.exe");
        let src = dir.join("dummy.rs");
        std::fs::write(
            &src,
            "fn main() { std::thread::sleep(std::time::Duration::from_secs(120)); }",
        )
        .unwrap();
        let status = Command::new("rustc")
            .args(["--edition", "2021", "-O", "-o"])
            .arg(&exe)
            .arg(&src)
            .status()
            .expect("rustc 不可用");
        assert!(status.success(), "假进程编译失败");

        let mut dummy = Command::new(&exe).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(800));
        assert!(codex::process_running("FakeCodexModel.exe"), "假进程没有起来");

        let target = dir.join("config.toml");
        std::fs::write(&target, RICH_CONFIG).unwrap();
        std::fs::write(dir.join("models.json"), "{}").unwrap();

        let mut lines = Vec::new();
        let vault_key = VaultKey::create("a sufficiently long passphrase", &dir.join(".vault"))
            .unwrap();
        let outcome = run_switch(
            ModelKind::Deepseek,
            target.to_str().unwrap(),
            "sk-test",
            &vault_key,
            "FakeCodexModel.exe",
            exe.to_str().unwrap(),
            &dir.join("backup"),
            &[],
            &mut |m| lines.push(m),
        );
        assert!(outcome.success, "执行失败：{:?}", outcome.log);
        assert!(outcome.launch_ok, "未能拉起假进程：{:?}", outcome.log);
        let written = std::fs::read_to_string(&target).unwrap();
        assert!(written.contains("model = \"deepseek-flash\""));
        assert!(written.contains("[projects.'c:\\workspace\\demo']"));
        assert!(outcome.backup_dir.as_ref().unwrap().join("config.toml").is_file());

        let _ = dummy.wait();
        let _ = Command::new("taskkill")
            .args(["/F", "/IM", "FakeCodexModel.exe"])
            .output();
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn token_parse_and_replace_roundtrip() {
        let text = "[model_providers.deepseek]\nname = \"deepseek\"\nexperimental_bearer_token = \"sk-old\"\n";
        assert_eq!(parse_token(text).as_deref(), Some("sk-old"));
        let out = replace_token(text, "sk-new").expect("应替换 token 行");
        assert_eq!(parse_token(&out).as_deref(), Some("sk-new"));
        assert!(out.contains("name = \"deepseek\""));
        assert!(replace_token("[other]\nkey = 1\n", "sk").is_none());
    }

    #[test]
    fn model_switch_injects_token_from_encrypted_app_data() {
        let injected = inject_deepseek_token(DEEPSEEK_TEMPLATE, "sk-private").unwrap();
        assert_eq!(parse_token(&injected).as_deref(), Some("sk-private"));
        assert!(!DEEPSEEK_TEMPLATE.contains("sk-private"));
    }
}

/// 快照列表用的紧凑标签：`ACC · 6.2-sol → DS · ds-flash`
pub fn snapshot_compact_label(provider: &str, model: &str) -> String {
    let p = match provider.trim().to_ascii_lowercase().as_str() {
        "acc" | "gpt" => "ACC".to_string(),
        "deepseek" => "DS".to_string(),
        "" => String::new(),
        other => other.to_string(),
    };
    let m = model.trim();
    let short = if let Some(rest) = m.strip_prefix("gpt-") {
        rest.to_string()
    } else if let Some(rest) = m.strip_prefix("deepseek-") {
        format!("ds-{rest}")
    } else {
        m.to_string()
    };
    if p.is_empty() {
        short
    } else if short.is_empty() {
        p
    } else {
        format!("{p} · {short}")
    }

}
