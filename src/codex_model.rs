//! Codex 桌面模型切换，包含预检、备份、配置与会话事务恢复、重启及失败回滚。
//! DeepSeek 使用独立模板；其他兼容端点沿用 config.toml 中已声明的 provider 和认证设置。

use crate::codex::{self, Logger};
use crate::codex_threads::{self, ModelFields, SessionChange};
use crate::config::{CodexEndpointSettings, Global};
use crate::secure_store::{self, VaultKey};
use std::path::{Path, PathBuf};
use std::time::Duration;
use zeroize::Zeroizing;

/// 后台线程 → UI 的事件
pub enum Event {
    Log(String),
    KeyApplied { provider: String, id: String },
    Done(Outcome),
}

pub struct Outcome {
    /// config.toml 是否已成功合并写入并校验通过
    pub success: bool,
    /// ChatGPT 是否确认重新启动
    pub launch_ok: bool,
    /// 本次使用的模型名
    pub model: String,
    /// 本次是否为自动恢复/回滚操作
    pub restored: bool,
    pub already_running: bool,
    /// 本次实际迁移的会话条数
    pub migrated: usize,
    /// 本次切换前配置文件的备份目录（失败时用于回滚提示）
    pub backup_dir: Option<PathBuf>,
    pub log: Vec<String>,
}

/// 一份切换前备份的元信息
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct Snapshot {
    pub dir: PathBuf,
    pub stamp: String,
    /// 切换前后的模型名（便于日志与失败回滚排查）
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
const ACC_PROVIDER: &str = "acc";
const MAX_SNAPSHOTS: usize = 20;
/// [desktop] 下的推理档位白名单键（TOML 裸键允许连字符）
const DESKTOP_EFFORTS_KEY: &str = "enabled-reasoning-efforts";

pub const DEFAULT_ACC_MODEL: &str = "gpt-6.3-astra";
pub const DEFAULT_ACC_EFFORT: &str = "high";
pub const DEFAULT_DEEPSEEK_MODEL: &str = DEEPSEEK_MODEL;
pub const DEFAULT_DEEPSEEK_EFFORT: &str = "low";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub provider: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitchTarget {
    pub endpoint: Endpoint,
    pub settings: CodexEndpointSettings,
    /// 界面当前解析到的模型可用档位（ACC 无目录文件，需要靠它做启动前校验）。
    pub available_efforts: Option<Vec<String>>,
}

/// 清除与端点地址绑定的目录和模型档位缓存。
pub fn invalidate_catalog(settings: &mut CodexEndpointSettings) {
    settings.catalog.clear();
    settings.catalog_json.clear();
    settings.online_catalog = false;
    settings.model_efforts.clear();
    settings.model_effort_options.clear();
}

pub const STANDARD_EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];

pub fn endpoints(path: &Path) -> Vec<Endpoint> {
    let mut list = vec![
        Endpoint {
            provider: ACC_PROVIDER.into(),
            label: "ACC".into(),
        },
        Endpoint {
            provider: PROVIDER_KEY.into(),
            label: "DeepSeek".into(),
        },
    ];
    let doc = read_doc(path);
    if let Some(providers) = doc
        .as_ref()
        .and_then(|doc| doc.get("model_providers"))
        .and_then(|item| item.as_table_like())
    {
        for (provider, item) in providers.iter() {
            if list.iter().any(|endpoint| endpoint.provider == provider) {
                continue;
            }
            let label = item
                .get("name")
                .and_then(|name| name.as_str())
                .unwrap_or(provider);
            list.push(Endpoint {
                provider: provider.into(),
                label: label.into(),
            });
        }
    }
    list
}

pub fn capture_provider_addresses(path: &Path, global: &mut Global) {
    let Some(doc) = read_doc(path) else { return };
    let Some(providers) = doc.get("model_providers").and_then(toml_edit::Item::as_table_like) else { return };
    for (id, provider) in providers.iter() {
        let Some(address) = provider.get("base_url").and_then(toml_edit::Item::as_str) else { continue };
        if validate_endpoint_url(address).is_ok() {
            let current_settings = endpoint_settings(global, path, id);
            let settings = global.codex_endpoints.entry(id.to_string()).or_insert(current_settings);
            settings.imported_base_url = address.into();
        }
    }
}

pub fn read_legacy_deepseek_key(path: &Path) -> Option<Zeroizing<String>> {
    let text = Zeroizing::new(std::fs::read_to_string(path).ok()?);
    let doc = text.parse::<toml_edit::DocumentMut>().ok()?;
    let key = doc.get("model_providers")?.get(PROVIDER_KEY)?.get(TOKEN_KEY)?.as_str()?;
    Some(Zeroizing::new(key.to_owned()))
}

fn read_doc(path: &Path) -> Option<toml_edit::DocumentMut> {
    std::fs::read_to_string(path).ok()?.parse().ok()
}

fn provider_config_value<'a>(
    doc: &'a toml_edit::DocumentMut,
    provider: &str,
    key: &str,
) -> Option<&'a str> {
    let providers = doc.get("model_providers")?.as_table_like()?;
    providers
        .iter()
        .find(|(id, _)| id.eq_ignore_ascii_case(provider))
        .and_then(|(_, item)| item.get(key))
        .and_then(toml_edit::Item::as_str)
}

pub fn endpoint_settings(global: &Global, path: &Path, provider: &str) -> CodexEndpointSettings {
    let saved = global.codex_endpoints.get(provider);
    let mut settings = saved.cloned().unwrap_or_default();
    let doc = read_doc(path);
    let current_matches = doc.as_ref().is_some_and(|doc| {
        doc.get("model_provider")
            .and_then(toml_edit::Item::as_str)
            .is_some_and(|current| current.trim().eq_ignore_ascii_case(provider))
    });
    let (legacy_model, legacy_effort, default_model, default_effort) = match provider {
        ACC_PROVIDER => (
            &*global.codex_acc_model,
            &*global.codex_acc_effort,
            DEFAULT_ACC_MODEL,
            DEFAULT_ACC_EFFORT,
        ),
        PROVIDER_KEY => (
            &*global.codex_deepseek_model,
            &*global.codex_deepseek_effort,
            DEFAULT_DEEPSEEK_MODEL,
            DEFAULT_DEEPSEEK_EFFORT,
        ),
        _ => ("", "", "", DEFAULT_ACC_EFFORT),
    };
    if settings.model.trim().is_empty() {
        settings.model = if !legacy_model.trim().is_empty() {
            legacy_model.trim().to_string()
        } else if current_matches {
            doc.as_ref()
                .and_then(|doc| doc.get("model").and_then(toml_edit::Item::as_str))
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .unwrap_or(default_model)
                .to_string()
        } else {
            default_model.to_string()
        };
    }
    if settings.effort.trim().is_empty() {
        settings.effort = if !legacy_effort.trim().is_empty() {
            legacy_effort.trim().to_string()
        } else if current_matches {
            doc.as_ref()
                .and_then(|doc| doc.get("model_reasoning_effort").and_then(toml_edit::Item::as_str))
                .map(str::trim)
                .filter(|effort| !effort.is_empty())
                .unwrap_or(default_effort)
                .to_string()
        } else {
            default_effort.to_string()
        };
    }
    if let Some(base_url) = doc
        .as_ref()
        .and_then(|doc| provider_config_value(doc, provider, "base_url"))
        .map(str::trim)
        .filter(|url| validate_endpoint_url(url).is_ok())
    {
        settings.imported_base_url = base_url.to_string();
    }
    if current_matches && saved.is_none() && provider != PROVIDER_KEY {
        if let Some(doc) = doc.as_ref() {
            settings.catalog = doc
                .get("model_catalog_json")
                .and_then(toml_edit::Item::as_str)
                .unwrap_or("")
                .to_string();
            settings.efforts = template_desktop_efforts(doc).unwrap_or_default();
        }
    }
    if provider != ACC_PROVIDER && settings.catalog_json.trim().is_empty() {
        let legacy_path = if settings.catalog.trim().is_empty() && provider == PROVIDER_KEY {
            Some(sibling_path(path, "models.json"))
        } else if settings.catalog.trim().is_empty() {
            None
        } else {
            Some(expand_tilde(&settings.catalog))
        };
        if let Some(legacy_path) = legacy_path {
            if let Ok(text) = std::fs::read_to_string(legacy_path) {
                if read_catalog_json(&text).is_ok() {
                    settings.catalog_json = text;
                }
            }
        }
    }
    settings
}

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogModel {
    pub name: String,
    pub efforts: Vec<String>,
    pub default_effort: String,
}

pub fn fetch_openai_model_catalog(base_url: &str, key: &str) -> Result<Vec<CatalogModel>, String> {
    let base = url::Url::parse(base_url.trim()).map_err(|_| "端点地址格式无效".to_owned())?;
    if !matches!(base.scheme(), "http" | "https") || base.host().is_none() {
        return Err("端点地址必须是 HTTP 或 HTTPS 地址".into());
    }
    let mut endpoint = base;
    let path = endpoint.path().trim_end_matches('/');
    let path = if path.ends_with("/models") {
        path.to_owned()
    } else if path.ends_with("/v1") {
        format!("{path}/models")
    } else {
        format!("{path}/v1/models")
    };
    endpoint.set_path(&path);
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(8)))
        .max_redirects(0)
        .build()
        .new_agent();
    let mut response = agent.get(endpoint.as_str()).header("Authorization", &format!("Bearer {key}"))
        .call().map_err(|error| format!("读取模型目录失败：{error}"))?;
    let value: serde_json::Value = response.body_mut().read_json()
        .map_err(|error| format!("模型目录响应不是有效 JSON：{error}"))?;
    parse_openai_model_catalog(value)
}

fn parse_effort_values(value: Option<&serde_json::Value>) -> Vec<String> {
    let Some(serde_json::Value::Array(items)) = value else {
        return Vec::new();
    };
    let mut efforts = Vec::new();
    for level in items {
        let effort = level
            .as_str()
            .or_else(|| level.get("effort").and_then(serde_json::Value::as_str))
            .or_else(|| level.get("reasoning_effort").and_then(serde_json::Value::as_str))
            .or_else(|| level.get("level").and_then(serde_json::Value::as_str));
        if let Some(effort) = effort.map(str::trim).filter(|effort| !effort.is_empty()) {
            if !efforts.iter().any(|existing| existing == effort) {
                efforts.push(effort.to_owned());
            }
        }
    }
    efforts
}

fn parse_default_effort(item: &serde_json::Value) -> String {
    ["default_reasoning_level", "default_effort", "effort"]
        .iter()
        .find_map(|key| item.get(*key).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn parse_openai_model_catalog(value: serde_json::Value) -> Result<Vec<CatalogModel>, String> {
    let items = value.get("data").and_then(serde_json::Value::as_array)
        .or_else(|| value.get("models").and_then(serde_json::Value::as_array))
        .ok_or_else(|| "模型目录响应缺少 data 列表".to_owned())?;
    let models = items.iter().filter_map(|item| {
        let name = item.get("id")?.as_str()?.trim();
        if name.is_empty() {
            return None;
        }
        let mut efforts = parse_effort_values(item.get("supported_reasoning_levels"));
        if efforts.is_empty() {
            efforts = parse_effort_values(item.get("supported_reasoning_efforts"));
        }
        if efforts.is_empty() {
            efforts = parse_effort_values(item.get("effort"));
        }
        Some(CatalogModel {
            name: name.to_owned(),
            efforts,
            default_effort: parse_default_effort(item),
        })
    }).collect::<Vec<_>>();
    if models.is_empty() { return Err("模型目录中没有可用模型".into()); }
    Ok(models)
}

pub fn read_catalog(path: &Path) -> Result<Vec<CatalogModel>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("读取模型目录 {} 失败：{error}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("模型目录 {} 格式错误：{error}", path.display()))?;
    parse_catalog_value(value, &path.display().to_string())
}

pub fn read_catalog_json(text: &str) -> Result<Vec<CatalogModel>, String> {
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| format!("模型目录 JSON 格式错误：{error}"))?;
    parse_catalog_value(value, "端点配置")
}

fn parse_catalog_value(value: serde_json::Value, source: &str) -> Result<Vec<CatalogModel>, String> {
    let items = value
        .get("models")
        .and_then(|v| v.as_array())
        .or_else(|| value.get("data").and_then(|v| v.as_array()))
        .or_else(|| value.as_array())
        .ok_or_else(|| format!("{source}缺少模型列表"))?;
    let models: Vec<_> = items
        .iter()
        .filter_map(|item| {
            let name = ["slug", "id", "model"]
                .iter()
                .filter_map(|key| item.get(key).and_then(|v| v.as_str()))
                .find(|name| !name.trim().is_empty())?
                .to_string();
            let mut efforts = parse_effort_values(item.get("supported_reasoning_levels"));
            if efforts.is_empty() {
                efforts = parse_effort_values(item.get("supported_reasoning_efforts"));
            }
            if efforts.is_empty() {
                efforts = parse_effort_values(item.get("effort"));
            }
            let default_effort = parse_default_effort(item);
            Some(CatalogModel {
                name,
                efforts,
                default_effort,
            })
        })
        .collect();
    if models.is_empty() {
        return Err(format!("{source}没有可用的模型"));
    }
    Ok(models)
}

pub fn encode_catalog(models: &[CatalogModel]) -> Result<String, String> {
    let models = models.iter().map(|model| serde_json::json!({
        "slug": model.name,
        "supported_reasoning_levels": model.efforts.iter().map(|effort| serde_json::json!({"effort": effort})).collect::<Vec<_>>(),
        "default_reasoning_level": model.default_effort,
    })).collect::<Vec<_>>();
    serde_json::to_string_pretty(&serde_json::json!({"models": models}))
        .map_err(|error| format!("序列化模型目录失败：{error}"))
}

pub fn apply_model_effort_options(models: &mut [CatalogModel], settings: &CodexEndpointSettings) {
    for model in models {
        if let Some(options) = settings.model_effort_options.get(&model.name).filter(|options| !options.is_empty()) {
            model.efforts.clone_from(options);
            if !options.contains(&model.default_effort) {
                model.default_effort.clone_from(&options[0]);
            }
        }
    }
}

pub fn target_catalog(path: &Path, target: &SwitchTarget) -> Option<PathBuf> {
    if target.endpoint.provider == ACC_PROVIDER {
        return None;
    }
    let configured = target.settings.catalog.trim();
    if target.endpoint.provider == PROVIDER_KEY {
        let candidate = if !configured.is_empty() {
            sibling_path(path, "").join(expand_tilde(configured))
        } else {
            sibling_path(path, "models.json")
        };
        return candidate.is_file().then_some(candidate);
    }
    if target.settings.online_catalog || configured.is_empty() {
        return None;
    }
    let candidate = sibling_path(path, "").join(expand_tilde(configured));
    candidate.is_file().then_some(candidate)
}

fn endpoint_file_component(provider: &str) -> String {
    let safe = provider.chars().filter(|character| character.is_ascii_alphanumeric() || *character == '-' || *character == '_').collect::<String>();
    if safe.is_empty() { "endpoint".into() } else { safe }
}

fn materialize_catalog(path: &Path, target: &SwitchTarget) -> Result<Option<PathBuf>, String> {
    if target.endpoint.provider == ACC_PROVIDER || target.settings.catalog_json.trim().is_empty() {
        return Ok(target_catalog(path, target));
    }
    let content = codex_catalog_content(target)?;
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(&content);
    let suffix = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect::<String>();
    let provider = endpoint_file_component(&target.endpoint.provider);
    let catalog = sibling_path(path, &format!("zysaitools-models-{provider}-{suffix}.json"));
    secure_store::write_atomic(&catalog, &content)?;
    Ok(Some(catalog))
}

fn codex_catalog_content(target: &SwitchTarget) -> Result<Vec<u8>, String> {
    use serde_json::{json, Value};

    let raw: Value = serde_json::from_str(&target.settings.catalog_json)
        .map_err(|error| format!("模型目录 JSON 格式错误：{error}"))?;
    let entries = raw.get("models").and_then(Value::as_array)
        .or_else(|| raw.get("data").and_then(Value::as_array))
        .or_else(|| raw.as_array())
        .ok_or("端点配置缺少模型列表")?;
    let mut models = Vec::new();
    for entry in entries.iter().filter_map(Value::as_object) {
        let Some(slug) = ["slug", "id", "model"].iter()
            .filter_map(|field| entry.get(*field).and_then(Value::as_str))
            .find(|name| !name.trim().is_empty()) else { continue };
        let mut model = entry.clone();
        model.insert("slug".into(), json!(slug));
        for (field, value) in [
            ("display_name", json!(slug)),
            ("description", Value::Null),
            ("shell_type", json!("unified_exec")),
            ("visibility", json!("list")),
            ("supported_in_api", json!(true)),
            ("priority", json!(99)),
            ("support_verbosity", json!(false)),
            ("truncation_policy", json!({"mode": "bytes", "limit": 10000})),
            ("experimental_supported_tools", json!([])),
            ("base_instructions", json!("You are a helpful coding assistant.")),
        ] {
            model.entry(field.to_owned()).or_insert(value);
        }

        let levels = entry
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .or_else(|| entry.get("supported_reasoning_efforts").and_then(Value::as_array));
        let mut presets: Vec<_> = levels.into_iter().flatten().filter_map(|level| {
            let effort = level
                .as_str()
                .or_else(|| level.get("effort").and_then(Value::as_str))
                .or_else(|| level.get("reasoning_effort").and_then(Value::as_str))
                .or_else(|| level.get("level").and_then(Value::as_str))?;
            if effort.trim().is_empty() { return None; }
            let description = level.get("description").and_then(Value::as_str)
                .unwrap_or_else(|| effort_label(effort));
            Some(json!({"effort": effort, "description": description}))
        }).collect();
        if presets.is_empty() {
            if let Some(effort) = entry.get("effort").and_then(Value::as_str).filter(|effort| !effort.trim().is_empty()) {
                presets.push(json!({"effort": effort, "description": effort_label(effort)}));
            }
        }
        if presets.is_empty() {
            presets = target_efforts(target, None, None).iter()
                .map(|effort| json!({"effort": effort, "description": effort_label(effort)}))
                .collect();
        }
        let mut efforts = presets.iter().filter_map(|preset| preset["effort"].as_str());
        let first = efforts.next().ok_or("端点配置缺少可用推理等级")?;
        let default = entry.get("default_reasoning_level").and_then(Value::as_str)
            .or_else(|| entry.get("default_effort").and_then(Value::as_str))
            .or_else(|| entry.get("effort").and_then(Value::as_str))
            .filter(|default| *default == first || efforts.any(|effort| effort == *default))
            .unwrap_or(first);
        model.insert("default_reasoning_level".into(), json!(default));
        model.insert("supported_reasoning_levels".into(), json!(presets));
        models.push(model);
    }
    if models.is_empty() {
        return Err("端点配置没有可用的模型".into());
    }
    serde_json::to_vec_pretty(&json!({"models": models}))
        .map_err(|error| format!("序列化 Codex 模型目录失败：{error}"))
}

pub fn validate_api_key(key: &str) -> Result<(), String> {
    if key.is_empty()
        || key.len() > 2560
        || key.chars().any(char::is_whitespace)
        || key.chars().any(char::is_control)
    {
        return Err("Key 必须为 1–2560 个不含空白或控制字符的字符".into());
    }
    Ok(())
}

pub fn validate_endpoint_url(url: &str) -> Result<(), String> {
    let parsed = url::Url::parse(url).map_err(|_| "端点地址格式无效")?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host().is_none() || !parsed.username().is_empty() || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err("请填写不含登录信息或片段的 HTTP 或 HTTPS 端点地址".into());
    }
    Ok(())
}

pub fn target_efforts(
    target: &SwitchTarget,
    model: Option<&CatalogModel>,
    allowed: Option<&[String]>,
) -> Vec<String> {
    let mut efforts = if let Some(model) = model.filter(|model| !model.efforts.is_empty()) {
        model.efforts.clone()
    } else if !target.settings.efforts.is_empty() {
        target.settings.efforts.clone()
    } else {
        STANDARD_EFFORTS
            .iter()
            .map(|effort| (*effort).into())
            .collect()
    };
    let has_explicit_model_efforts = model.is_some_and(|model| !model.efforts.is_empty());
    if let Some(allowed) = allowed {
        if !has_explicit_model_efforts {
            efforts.retain(|effort| allowed.contains(effort));
        }
    }
    let mut seen = std::collections::HashSet::new();
    efforts.retain(|effort| seen.insert(effort.clone()));
    efforts
}

pub fn preferred_effort(settings: &CodexEndpointSettings, model: Option<&CatalogModel>, choices: &[String]) -> String {
    settings.model_efforts.get(&settings.model)
        .filter(|level| choices.contains(level))
        .or_else(|| model.map(|model| &model.default_effort).filter(|level| choices.contains(level)))
        .or_else(|| choices.first())
        .cloned().unwrap_or_default()
}

/// Use the Codex cache as a display hint only for the active ACC configuration.
pub fn acc_catalog_cache(path: &Path) -> Option<Vec<CatalogModel>> {
    if !current_provider(path).eq_ignore_ascii_case(ACC_PROVIDER) {
        return None;
    }
    read_catalog(&sibling_path(path, "models_cache.json")).ok()
}

pub fn target_allowed(target: &SwitchTarget) -> Option<Vec<String>> {
    if !target.settings.efforts.is_empty() {
        return Some(target.settings.efforts.clone());
    }
    None
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

const DEEPSEEK_TEMPLATE_FILE: &str = "config.deepseek.toml";

pub fn app_template_path() -> PathBuf {
    exe_dir().join(DEEPSEEK_TEMPLATE_FILE)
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

/// Remove the legacy plaintext token after it has been migrated into the encrypted app data.
pub fn remove_template_token() -> Result<Option<PathBuf>, String> {
    let path = app_template_path();
    if !path.is_file() {
        return Ok(None);
    }
    let text =
        std::fs::read_to_string(&path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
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

#[derive(Debug)]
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
    let text =
        serde_json::to_string_pretty(&json).map_err(|e| format!("序列化 meta.json 失败：{}", e))?;
    std::fs::write(dir.join("meta.json"), text).map_err(|e| format!("写入 meta.json 失败：{}", e))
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
    backup_before_switch_with_key(config_path, root, meta, None, None, logger)
}

fn backup_before_switch_with_key(
    config_path: &Path,
    root: &Path,
    meta: &SnapshotMeta,
    vault_key: Option<&VaultKey>,
    auth_path: Option<&Path>,
    logger: &mut Logger,
) -> Result<PathBuf, String> {
    let dir = new_snapshot_dir(root)?;
    let auth_file = auth_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| sibling_path(config_path, "auth.json"));

    let candidates = [
        ("config.toml", config_path.to_path_buf()),
        ("models.json", sibling_path(config_path, "models.json")),
        ("auth.json", auth_file),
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
            Some(key) => key
                .encrypt(&bytes)
                .map_err(|e| format!("加密备份 {} 失败：{}（本次切换已中止）", src.display(), e))?,
            None => bytes.to_vec(),
        };
        secure_store::write_atomic(&dest, &stored)
            .map_err(|e| format!("备份 {} 失败：{}（本次切换已中止）", src.display(), e))?;

        // 复制后立即回读校验，避免拿到半个文件
        let copied =
            std::fs::read(&dest).map_err(|e| format!("回读备份 {} 失败：{}", dest.display(), e))?;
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
    logger.step(format!("备份完成（{}），用于失败回滚", dir.display()));
    Ok(dir)
}

#[cfg(test)]
fn restore_from_snapshot(
    snapshot: &Path,
    path: &Path,
    root: &Path,
    logger: &mut Logger,
) -> Result<(), String> {
    let key = VaultKey::create(
        "a sufficiently long passphrase",
        &path.with_extension("test-vault"),
    )?;
    restore_from_snapshot_with_key(snapshot, path, root, &key, logger)
}

#[cfg(test)]
fn restore_from_snapshot_with_key(
    snapshot: &Path,
    path: &Path,
    root: &Path,
    key: &VaultKey,
    logger: &mut Logger,
) -> Result<(), String> {
    let bytes = read_valid_snapshot_config(snapshot, Some(key))?;
    let after = std::str::from_utf8(&bytes)
        .map_err(|error| error.to_string())?
        .to_string();
    restore_switch_data(path, after, &[], None, root, key, logger, || Ok(()))?;
    Ok(())
}

#[cfg(test)]
fn verify_snapshot_file_sha(
    snapshot_dir: &Path,
    label: &str,
    bytes: &[u8],
) -> Result<(), String> {
    if let Ok(expected) = std::fs::read_to_string(snapshot_dir.join(format!("{label}.sha256"))) {
        if sha256_hex(bytes) != expected.trim() {
            return Err(format!(
                "备份文件 {label} 的 sha256 与记录不一致，已中止（备份可能已损坏）"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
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
        return Err(format!(
            "备份 {} 里没有 config.toml",
            snapshot_dir.display()
        ));
    }
    let stored = Zeroizing::new(std::fs::read(&src).map_err(|e| format!("读取备份失败：{}", e))?);
    let bytes = match vault_key {
        Some(key) if secure_store::is_encrypted(&stored) => key.decrypt(&stored)?,
        _ => stored,
    };
    verify_snapshot_file_sha(snapshot_dir, "config.toml", &bytes)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|error| format!("备份里的 config.toml 不是有效 UTF-8：{}", error))?;
    let snapshot = toml_edit::de::from_str::<SnapshotModel>(text)
        .map_err(|e| format!("备份里的 config.toml 无法解析：{}", e))?;
    if snapshot.model.as_deref().unwrap_or("").trim().is_empty() {
        return Err("备份里的 config.toml 没有 model 字段，已中止".into());
    }
    Ok(bytes)
}

fn snapshot_stamp_key(stamp: &str) -> (String, u32) {
    let mut parts = stamp.splitn(3, '_');
    let date = parts.next().unwrap_or("");
    let time = parts.next().unwrap_or("");
    let seq = parts
        .next()
        .and_then(|part| part.parse::<u32>().ok())
        .unwrap_or(1);
    (format!("{date}_{time}"), seq)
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
    items.sort_by(|a, b| snapshot_stamp_key(&b.stamp).cmp(&snapshot_stamp_key(&a.stamp)));
    items
}

/// 读取当前 config 的 `model_provider`（小写；读不到返回空串）
#[allow(dead_code)]
pub fn current_provider(config_path: &Path) -> String {
    read_doc(config_path)
        .and_then(|doc| {
            doc.get("model_provider")
                .and_then(|item| item.as_str())
                .map(|provider| provider.trim().to_ascii_lowercase())
        })
        .unwrap_or_default()
}

/// 快照列表里一侧的展示文案：「ACC · grok-4.7 · 高」
/// provider/模型/档位缺哪个就跳过哪个，全缺时返回空串。
#[cfg(test)]
pub fn snapshot_side_label(provider: &str, model: &str, effort: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let p = provider.trim();
    if !p.is_empty() {
        parts.push(match p.to_ascii_lowercase().as_str() {
            "acc" | "gpt" => "ACC".to_string(),
            "deepseek" => "DeepSeek".to_string(),
            other => other.to_string(),
        });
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
pub fn effort_label(effort: &str) -> &str {
    match effort.trim().to_ascii_lowercase().as_str() {
        "none" => "无",
        "minimal" => "极简",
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

fn set_str(doc: &mut toml_edit::DocumentMut, key: &str, value: &str) {
    if let Some(existing) = doc.get_mut(key).and_then(|item| item.as_value_mut()) {
        if existing.as_str() != Some(value) {
            let mut updated = toml_edit::Value::from(value);
            *updated.decor_mut() = existing.decor().clone();
            *existing = updated;
        }
    } else {
        doc.insert(key, toml_edit::value(value));
    }
}


/// 取模板 [desktop] 里的推理档位白名单
fn template_desktop_efforts(template: &toml_edit::DocumentMut) -> Option<Vec<String>> {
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

fn reset_catalog_efforts(doc: &mut toml_edit::DocumentMut) {
    if let Some(desktop) = doc.get_mut("desktop").and_then(toml_edit::Item::as_table_like_mut) {
        desktop.remove(DESKTOP_EFFORTS_KEY);
        if desktop.is_empty() {
            doc.as_table_mut().remove("desktop");
        }
    }
}

fn enable_catalog_efforts(
    doc: &mut toml_edit::DocumentMut,
    models: &[CatalogModel],
) -> Result<(), String> {
    // Codex 桌面端将模型可用档位与此全局列表取交集。
    const DEFAULT: &[&str] = &["low", "medium", "high", "xhigh", "ultra", "persistent"];
    const DESKTOP_OPTIONS: &[&str] = &[
        "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "persistent",
    ];
    let existing = doc.get("desktop").and_then(|table| table.get(DESKTOP_EFFORTS_KEY));
    let mut enabled = match existing {
        Some(value) => value.as_array().ok_or("Codex 桌面端推理档位设置应为数组")?.clone(),
        None => DEFAULT.iter().copied().collect(),
    };
    let before = enabled.len();
    for effort in models.iter().flat_map(|model| &model.efforts) {
        if DESKTOP_OPTIONS.contains(&effort.as_str())
            && !enabled.iter().any(|item| item.as_str() == Some(effort))
        {
            enabled.push(effort.as_str());
        }
    }
    if enabled.len() == before {
        return Ok(());
    }
    if doc.get("desktop").is_none() {
        doc.insert("desktop", toml_edit::Item::Table(toml_edit::Table::new()));
    }
    let table = doc
        .get_mut("desktop")
        .and_then(|v| v.as_table_like_mut())
        .ok_or_else(|| "config.toml 里的 [desktop] 不是一个表".to_string())?;
    table.insert(DESKTOP_EFFORTS_KEY, toml_edit::value(enabled));
    Ok(())
}



// ── TOML 片段读取（只处理单行键值，用于展示）────────────────────────────────




pub fn current_model(configured: &str) -> Result<String, String> {
    let path = resolve_config_path(configured);
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("读取 {} 失败：{error}", path.display()))?;
    let doc = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| format!("解析 {} 失败：{error}", path.display()))?;
    doc.get("model")
        .and_then(|item| item.as_str())
        .filter(|model| !model.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("{} 中没有找到 model 字段", path.display()))
}



fn write_config_atomic(path: &Path, content: &[u8]) -> Result<(), String> {
    for attempt in 0..15 {
        match secure_store::write_atomic_durable(path, content) {
            Ok(()) => return Ok(()),
            Err(error) if attempt == 14 => return Err(error),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
    unreachable!()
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
fn upsert_recent_model(
    atoms: &mut serde_json::Map<String, serde_json::Value>,
    model: &str,
    effort: &str,
) {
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
fn sync_composer_selection(config_path: &Path, model: &str, effort: &str, logger: &mut Logger) {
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

const SESSION_UNDO_FILE: &str = "session-changes.json";
const SNAPSHOT_SOURCE: &str = "config-source";
#[derive(serde::Serialize, serde::Deserialize)]
struct CredentialChange {
    #[serde(default)]
    auth_path: Option<PathBuf>,
    before: Option<String>,
    after: Option<String>,
}

impl Drop for CredentialChange {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.before.zeroize();
        self.after.zeroize();
    }
}

impl CredentialChange {
    fn current(&self) -> Result<Option<Zeroizing<String>>, String> {
        let Some(path) = &self.auth_path else { return Ok(None) };
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(Zeroizing::new(text))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("读取 {} 失败：{error}", path.display())),
        }
    }

    fn acc(path: &Path, selected: &str) -> Result<Option<Self>, String> {
        let original = Zeroizing::new(std::fs::read_to_string(path)
            .map_err(|error| format!("读取 {} 失败：{error}", path.display()))?);
        let Some(updated) = codex::updated_acc_auth(&original, selected)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            auth_path: Some(path.to_owned()),
            before: Some(original.to_string()),
            after: Some(updated),
        }))
    }

    fn apply(&self, undo: bool) -> Result<(), String> {
        let (from, to) = if undo { (&self.after, &self.before) } else { (&self.before, &self.after) };
        let current = self.current()?;
        let current = current.as_ref().map(|key| key.as_str());
        if current == to.as_deref() {
            return Ok(());
        }
        if current != from.as_deref() {
            return Err("auth.json 在操作期间已被其他程序修改".into());
        }
        let path = self.auth_path.as_ref().ok_or("缺少认证文件路径")?;
        match to {
            Some(expected) => {
                secure_store::write_atomic_durable(path, expected.as_bytes())?;
                if self.current()?.as_ref().map(|text| text.as_str()) != Some(expected.as_str()) {
                    return Err("auth.json 回读校验失败".into());
                }
            }
            None => {
                remove_file_if_present(path)?;
            }
        }
        Ok(())
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PendingSwitch {
    before: Option<Vec<u8>>,
    after: String,
    changes: Vec<SessionChange>,
    snapshot: PathBuf,
    #[serde(default)]
    credential: Option<CredentialChange>,
}

impl Drop for PendingSwitch {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.before.zeroize();
        self.after.zeroize();
    }
}

fn pending_path(config: &Path) -> PathBuf {
    let mut name = config.as_os_str().to_os_string();
    name.push(".zysaitools-model-switch");
    PathBuf::from(name)
}

pub fn has_pending_switch(config: &Path) -> bool {
    pending_path(config).is_file()
}

fn read_optional_config(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("读取 {} 失败：{error}", path.display())),
    }
}

fn remove_file_if_present(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("移除 {} 失败：{error}", path.display())),
    }
}

fn read_protected<T: serde::de::DeserializeOwned>(
    path: &Path,
    key: &VaultKey,
) -> Result<T, String> {
    let stored =
        std::fs::read(path).map_err(|error| format!("读取 {} 失败：{error}", path.display()))?;
    let plain = key.decrypt(&stored)?;
    serde_json::from_slice(&plain).map_err(|error| format!("解析 {} 失败：{error}", path.display()))
}

fn write_protected(
    path: &Path,
    key: &VaultKey,
    value: &impl serde::Serialize,
) -> Result<(), String> {
    let plain = Zeroizing::new(serde_json::to_vec(value).map_err(|error| error.to_string())?);
    let encrypted = key.encrypt(&plain)?;
    secure_store::write_atomic_durable(path, &encrypted)
}

fn write_verified_config(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_config_atomic(path, bytes)?;
    if read_optional_config(path)?.as_deref() != Some(bytes) {
        return Err("config.toml 回读内容与预期不一致".into());
    }
    Ok(())
}

/// 返回因后续被修改而保留现状的会话数。
fn rollback_pending(path: &Path, pending: &PendingSwitch) -> Result<usize, String> {
    let actual = read_optional_config(path)?;
    if actual != pending.before && actual.as_deref() != Some(pending.after.as_bytes()) {
        return Err("config.toml 在切换期间被其他程序修改；保留当前配置与恢复记录".into());
    }
    if actual != pending.before {
        match pending.before.as_deref() {
            Some(original) => write_verified_config(path, original)?,
            None => remove_file_if_present(path)?,
        }
    }
    if let Some(change) = &pending.credential {
        change.apply(true)?;
    }
    let undo = codex_threads::plan_undo(path, &pending.changes)?;
    let skipped = pending.changes.len().saturating_sub(undo.len());
    if !undo.is_empty() {
        codex_threads::apply_changes(path, &undo, false)?;
    }
    remove_file_if_present(&pending.snapshot.join(SESSION_UNDO_FILE))?;
    remove_file_if_present(&pending_path(path))?;
    Ok(skipped)
}

/// 先写可恢复记录，再变更 TOML 和会话。调用方在全部成功或恢复完成后才拉起客户端。
#[cfg(test)]
fn apply_switch(
    path: &Path,
    pending: &PendingSwitch,
    key: &VaultKey,
    write: impl FnOnce(&Path, &[u8]) -> Result<(), String>,
) -> Result<usize, String> {
    apply_switch_checked(path, pending, key, write, || Ok(()))
}

fn apply_switch_checked(
    path: &Path,
    pending: &PendingSwitch,
    key: &VaultKey,
    write: impl FnOnce(&Path, &[u8]) -> Result<(), String>,
    verify: impl FnOnce() -> Result<(), String>,
) -> Result<usize, String> {
    if read_optional_config(path)? != pending.before {
        return Err("config.toml 在备份后发生变化，请刷新后重试".into());
    }
    let record = pending_path(path);
    if record.exists() {
        return Err("有一次模型切换待恢复".into());
    }
    write_protected(&record, key, pending)?;
    let result = (|| {
        if let Some(change) = &pending.credential {
            change.apply(false)?;
        }
        if pending.before.as_deref() != Some(pending.after.as_bytes()) {
            write(path, pending.after.as_bytes())?;
        }
        let changed = codex_threads::apply_changes(path, &pending.changes, false)?;
        if !pending.changes.is_empty() {
            write_protected(
                &pending.snapshot.join(SESSION_UNDO_FILE),
                key,
                &pending.changes,
            )?;
        }
        verify()?;
        // 删除恢复记录后，本次切换才算完成。
        remove_file_if_present(&record)?;
        Ok(changed)
    })();
    result.map_err(|error: String| match rollback_pending(path, pending) {
        Ok(skipped) if skipped > 0 => format!("{error}。已恢复切换前的配置与会话（{skipped} 条会话随后被修改，已保留现状）"),
        Ok(_) => format!("{error}。已恢复切换前的配置与会话"),
        Err(rollback) => format!("{error}。自动恢复失败：{rollback}。下次切换或点击「恢复未完成的切换」时将再次尝试恢复"),
    })
}

fn recover_switch(
    path: &Path,
    key: &VaultKey,
    image: &str,
    logger: &mut Logger,
) -> Result<(), String> {
    let record = pending_path(path);
    if !record
        .try_exists()
        .map_err(|error| format!("读取恢复记录失败：{error}"))?
    {
        return Ok(());
    }
    let pending = read_protected::<PendingSwitch>(&record, key)?;
    logger.step("检测到上次中断的切换，正在恢复切换前的配置和会话");
    codex::stop_process(image, logger)?;
    let skipped = rollback_pending(path, &pending)?;
    if skipped > 0 {
        logger.step(format!("⚠ {skipped} 条会话在切换后被修改，已保留当前设置"));
    }
    logger.step("✅ 已恢复上次切换前的状态");
    Ok(())
}

fn backup_sessions(path: &Path, snapshot: &Path, key: &VaultKey) -> Result<(), String> {
    let plain_path = std::env::temp_dir().join(format!(
        "zysaitools-state-backup-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    let result = (|| {
        codex_threads::backup_db(path, &plain_path)?;
        let bytes = Zeroizing::new(
            std::fs::read(&plain_path).map_err(|error| format!("读取会话备份失败：{error}"))?,
        );
        secure_store::write_encrypted(&snapshot.join("state_5.sqlite"), key, &bytes)
    })();
    let cleanup = remove_file_if_present(&plain_path);
    result.and(cleanup)
}

fn snapshot_source(path: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(path)
        .or_else(|error| {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(error);
            }
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            Ok(std::fs::canonicalize(parent)?.join(path.file_name().unwrap_or_default()))
        })
        .map_err(|error: std::io::Error| {
            format!("无法确定配置文件路径 {}：{error}", path.display())
        })
}

fn mark_snapshot_source(path: &Path, snapshot: &Path, key: &VaultKey) -> Result<(), String> {
    write_protected(
        &snapshot.join(SNAPSHOT_SOURCE),
        key,
        &snapshot_source(path)?,
    )
}

#[cfg(test)]
fn check_snapshot_source(path: &Path, snapshot: &Path, key: &VaultKey) -> Result<(), String> {
    let source = snapshot.join(SNAPSHOT_SOURCE);
    if source.is_file() {
        let expected = read_protected::<PathBuf>(&source, key)?;
        if expected != snapshot_source(path)? {
            return Err("该备份属于另一个 Codex 配置文件".into());
        }
    }
    Ok(())
}

#[cfg(test)]
fn prepare_target(
    path: &Path,
    current: &str,
    target: &SwitchTarget,
    token: &str,
) -> Result<(String, SnapshotMeta), String> {
    prepare_target_with_auth(path, current, target, token)
}

fn configure_provider(
    doc: &mut toml_edit::DocumentMut,
    target: &SwitchTarget,
    key: &str,
) -> Result<(), String> {
    use toml_edit::{value, Item, Table};

    let id = target.endpoint.provider.as_str();
    if doc.get("model_providers").is_none() {
        doc.insert("model_providers", Item::Table(Table::new()));
    }
    let providers = doc.get_mut("model_providers").and_then(Item::as_table_like_mut)
        .ok_or("model_providers 不是表")?;
    if !providers.contains_key(id) {
        providers.insert(id, Item::Table(Table::new()));
    }
    let provider = providers.get_mut(id).and_then(Item::as_table_like_mut)
        .ok_or("端点配置不是表")?;
    if !target.settings.base_url.trim().is_empty() {
        provider.insert("base_url", value(target.settings.base_url.trim()));
    } else if !provider.contains_key("base_url") && !target.settings.imported_base_url.is_empty() {
        provider.insert("base_url", value(&target.settings.imported_base_url));
    }
    let base_url = provider.get("base_url").and_then(Item::as_str).ok_or("请填写端点地址")?;
    validate_endpoint_url(base_url)?;
    if !target.settings.name.trim().is_empty() {
        provider.insert("name", value(target.settings.name.trim()));
    } else if !provider.contains_key("name") {
        provider.insert("name", value(&target.endpoint.label));
    }
    if let Some(wire) = provider.get("wire_api") {
        if wire.as_str() != Some("responses") {
            return Err("端点必须支持 Responses API".into());
        }
    } else {
        provider.insert("wire_api", value("responses"));
    }
    if id == ACC_PROVIDER {
        for field in ["auth", TOKEN_KEY, "env_key", "env_key_instructions", "gateway_oauth"] {
            provider.remove(field);
        }
        provider.insert("requires_openai_auth", value(true));
    } else {
        for auth_key in ["auth", "requires_openai_auth", "env_key", "env_key_instructions", "gateway_oauth"] {
            provider.remove(auth_key);
        }
        if key.is_empty() {
            return Err(format!("端点 {id} 缺少 API Key"));
        }
        provider.insert(TOKEN_KEY, value(key));
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub struct ManagedAuth<'a> {
    pub key: &'a str,
    pub auth_path: &'a Path,
}

/// 读取当前配置中某个端点直接写入的 API Key（用于界面「当前实际使用」标记）。
pub fn read_active_provider_token(path: &Path, provider: &str) -> Option<Zeroizing<String>> {
    let doc = read_doc(path)?;
    let token = doc.get("model_providers")?.get(provider)?.get(TOKEN_KEY)?.as_str()?;
    Some(Zeroizing::new(token.to_owned()))
}

fn prepare_target_with_auth(
    path: &Path,
    current: &str,
    target: &SwitchTarget,
    token: &str,
) -> Result<(String, SnapshotMeta), String> {
    let mut doc = current
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| format!("当前 config.toml 无法解析：{error}"))?;
    let provider = &target.endpoint.provider;
    let read = |key| {
        doc.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let current_model = read("model");
    let current_effort = read("model_reasoning_effort");
    let model = target.settings.model.trim();
    let effort = target.settings.effort.trim();
    if model.is_empty() {
        return Err("请输入目标模型名".into());
    }
    let meta = SnapshotMeta {
        created: crate::local_timestamp(),
        from_model: current_model.clone(),
        from_provider: read("model_provider"),
        from_catalog: read("model_catalog_json"),
        from_effort: current_effort.clone(),
        from_desktop_efforts: doc
            .get("desktop")
            .and_then(|item| item.get(DESKTOP_EFFORTS_KEY))
            .map(|value| value.to_string().trim().to_string())
            .unwrap_or_default(),
        to_model: model.into(),
        to_provider: provider.clone(),
        to_effort: effort.into(),
        files: Vec::new(),
        app_version: env!("CARGO_PKG_VERSION").into(),
    };
    configure_provider(&mut doc, target, token)?;

    let catalog_path = materialize_catalog(path, target)?;
    let allowed = target_allowed(target);
    let models = catalog_path.as_deref().map(read_catalog).transpose()?;
    let catalog_model = match &models {
        Some(models) => Some(
            models
                .iter()
                .find(|entry| entry.name == model)
                .ok_or_else(|| format!("模型目录不包含 {model}"))?,
        ),
        None => None,
    };
    let valid_efforts = if provider == ACC_PROVIDER {
        if let Some(levels) = target
            .available_efforts
            .as_deref()
            .filter(|levels| !levels.is_empty())
        {
            levels.to_vec()
        } else if let Some(levels) = acc_catalog_cache(path)
            .and_then(|models| models.into_iter().find(|entry| entry.name == model))
            .map(|entry| entry.efforts)
            .filter(|levels| !levels.is_empty())
        {
            levels
        } else {
            target_efforts(target, catalog_model, allowed.as_deref())
        }
    } else {
        target_efforts(target, catalog_model, allowed.as_deref())
    };
    if !valid_efforts.iter().any(|known| known == effort) {
        return Err(format!("模型 {model} 不支持当前推理等级 {effort}"));
    }

    let section = doc
        .get("model_providers")
        .and_then(|providers| providers.get(provider))
        .and_then(|entry| entry.as_table_like())
        .ok_or_else(|| format!("配置缺少 [model_providers.{provider}]"))?;
    if section
        .get("base_url")
        .and_then(|v| v.as_str())
        .is_none_or(|url| url.trim().is_empty())
    {
        return Err(format!("端点 {provider} 缺少 base_url"));
    }
    if section
        .get("wire_api")
        .and_then(|v| v.as_str())
        .is_some_and(|wire| wire != "responses")
    {
        return Err(format!("端点 {provider} 的 wire_api 必须为 responses"));
    }

    if provider != ACC_PROVIDER {
        if let Some(models) = &models {
            enable_catalog_efforts(&mut doc, models)?;
        }
    } else {
        reset_catalog_efforts(&mut doc);
    }
    if let Some(catalog) = catalog_path {
        let absolute =
            std::path::absolute(&catalog).map_err(|error| format!("定位模型目录失败：{error}"))?;
        set_str(&mut doc, "model_catalog_json", &absolute.to_string_lossy());
    } else {
        doc.as_table_mut().remove("model_catalog_json");
    }
    for (key, value) in [
        ("model", model),
        ("model_provider", provider.as_str()),
        ("model_reasoning_effort", effort),
    ] {
        set_str(&mut doc, key, value);
    }
    Ok((doc.to_string(), meta))
}

fn snapshot_config_and_sessions(
    path: &Path,
    root: &Path,
    meta: &SnapshotMeta,
    key: &VaultKey,
    changes: &[SessionChange],
    auth_path: Option<&Path>,
    logger: &mut Logger,
) -> Result<PathBuf, String> {
    let snapshot = if path
        .try_exists()
        .map_err(|error| format!("检查配置失败：{error}"))?
    {
        backup_before_switch_with_key(path, root, meta, Some(key), auth_path, logger)?
    } else {
        let snapshot = new_snapshot_dir(root)?;
        write_meta(&snapshot, meta)?;
        snapshot
    };
    mark_snapshot_source(path, &snapshot, key)?;
    if !changes.is_empty() {
        backup_sessions(path, &snapshot, key)?;
        let mut meta = read_meta(&snapshot).ok_or("无法读取刚生成的备份目录信息")?;
        meta.files.push("state_5.sqlite".into());
        write_meta(&snapshot, &meta)?;
    }
    Ok(snapshot)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SwitchAction {
    AlreadyRunning,
    Launch,
    Apply,
}

fn switch_action(current: &str, proposed: &str, has_changes: bool, running: bool) -> SwitchAction {
    match (current == proposed && !has_changes, running) {
        (true, true) => SwitchAction::AlreadyRunning,
        (true, false) => SwitchAction::Launch,
        (false, _) => SwitchAction::Apply,
    }
}

pub fn run_endpoint_switch(
    target: &SwitchTarget,
    config_path: &str,
    managed: ManagedAuth<'_>,
    vault_key: &VaultKey,
    process_name: &str,
    app_id: &str,
    backup_dir: &Path,
    migrate_ids: &[String],
    progress: &mut dyn FnMut(String),
) -> Outcome {
    let mut logger = Logger::new(progress);
    let path = resolve_config_path(config_path);
    let image = if process_name.trim().is_empty() {
        codex::DEFAULT_PROCESS_NAME
    } else {
        process_name.trim()
    };
    let app = if app_id.trim().is_empty() {
        codex::DEFAULT_APP_ID
    } else {
        app_id.trim()
    };
    let root = snapshot_root(backup_dir);
    let mut saved = None;
    let mut migrated = 0;
    let mut launch_ok = false;
    let mut result_model = target.settings.model.clone();
    let mut already_running = false;
    let was_pending = has_pending_switch(&path);
    let mut stopped = false;
    let result = (|| {
        if !cfg!(any(windows, target_os = "macos")) {
            return Err("当前系统不支持 Codex 进程控制".to_string());
        }
        stopped = was_pending;
        recover_switch(&path, vault_key, image, &mut logger)?;
        let current = read_optional_config(&path)?;
        let before = current
            .as_deref()
            .ok_or("找不到 config.toml，请先启动一次 Codex")?;
        let before = std::str::from_utf8(before)
            .map_err(|error| format!("config.toml 编码无效：{error}"))?;
        validate_api_key(managed.key)?;
        let prepare = |before| prepare_target_with_auth(&path, before, target, managed.key);
        let acc_change = || {
            if target.endpoint.provider == ACC_PROVIDER {
                CredentialChange::acc(managed.auth_path, managed.key)
            } else {
                Ok(None)
            }
        };
        let (after, meta) = prepare(before)?;
        result_model.clone_from(&meta.to_model);
        let credential = acc_change()?;
        logger.step(format!(
            "目标端点 {} · {} · {}",
            meta.to_provider, meta.to_model, meta.to_effort
        ));
        let fields = ModelFields {
            provider: Some(meta.to_provider.clone()),
            model: Some(meta.to_model.clone()),
            effort: Some(meta.to_effort.clone()),
        };
        let changes = codex_threads::plan_migration(&path, migrate_ids, &fields)?;
        match switch_action(
            before,
            &after,
            !changes.is_empty() || credential.is_some(),
            codex::process_running(image),
        ) {
            SwitchAction::AlreadyRunning => {
                logger.step("目标配置已生效，ChatGPT 已在运行");
                already_running = true;
                launch_ok = true;
                return Ok(());
            }
            SwitchAction::Launch => {}
            SwitchAction::Apply => {
                codex::stop_process(image, &mut logger)?;
                stopped = true;
                let current = read_optional_config(&path)?;
                let before = current
                    .as_deref()
                    .ok_or("关闭 ChatGPT 后找不到 config.toml")?;
                let before = std::str::from_utf8(before)
                    .map_err(|error| format!("config.toml 编码无效：{error}"))?;
                let (after, latest_meta) = prepare(before)?;
                let credential = acc_change()?;
                let latest_fields = ModelFields {
                    provider: Some(latest_meta.to_provider.clone()),
                    model: Some(latest_meta.to_model.clone()),
                    effort: Some(latest_meta.to_effort.clone()),
                };
                result_model.clone_from(&latest_meta.to_model);
                let changes = codex_threads::plan_migration(&path, migrate_ids, &latest_fields)?;
                let snapshot = snapshot_config_and_sessions(
                    &path,
                    &root,
                    &latest_meta,
                    vault_key,
                    &changes,
                    Some(managed.auth_path),
                    &mut logger,
                )?;
                saved = Some(snapshot.clone());
                if codex::process_running(image) {
                    return Err("备份期间检测到 ChatGPT 已重新启动，请稍后重试".into());
                }
                let pending = PendingSwitch {
                    before: current,
                    after,
                    changes,
                    snapshot,
                    credential,
                };
                migrated = apply_switch_checked(&path, &pending, vault_key, write_verified_config, || {
                    sync_composer_selection(&path, &latest_meta.to_model, &latest_meta.to_effort, &mut logger);
                    if pending.credential.is_some() {
                        logger.step("已写入并校验 ACC 所选 Key");
                    }
                    launch_ok = relaunch(app, image, &mut logger);
                    if !launch_ok {
                        codex::stop_process(image, &mut logger)?;
                        sync_composer_selection(&path, &latest_meta.from_model, &latest_meta.from_effort, &mut logger);
                        return Err("Codex 启动未确认".into());
                    }
                    Ok(())
                })?;
                logger.step(format!("✅ 配置已写入并校验，迁移 {migrated} 条会话"));
                prune_snapshots(&root, &mut logger);
                return Ok(());
            }
        }
        sync_composer_selection(&path, &meta.to_model, &meta.to_effort, &mut logger);
        let written_at = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok();
        launch_ok = relaunch(app, image, &mut logger);
        if launch_ok
            && written_at
                .zip(codex::latest_process_start(image))
                .is_some_and(|(written, started)| started + Duration::from_secs(2) < written)
        {
            logger.step("⚠ ChatGPT 在配置保存前已启动，无法确认目标配置已生效");
            launch_ok = false;
        }
        Ok(())
    })();
    let success = result.is_ok();
    if let Err(error) = result {
        logger.step(format!("❌ {error}"));
        if stopped && !has_pending_switch(&path) {
            launch_ok = codex::process_running(image) || relaunch(app, image, &mut logger);
        }
    }
    Outcome {
        success,
        launch_ok,
        already_running,
        model: result_model,
        restored: false,
        migrated,
        backup_dir: saved,
        log: logger.lines,
    }
}

pub fn run_pending_recovery(
    config_path: &str,
    process_name: &str,
    app_id: &str,
    key: &VaultKey,
    progress: &mut dyn FnMut(String),
) -> Outcome {
    let path = resolve_config_path(config_path);
    let mut logger = Logger::new(progress);
    let image = if process_name.trim().is_empty() {
        codex::DEFAULT_PROCESS_NAME
    } else {
        process_name.trim()
    };
    let app = if app_id.trim().is_empty() {
        codex::DEFAULT_APP_ID
    } else {
        app_id.trim()
    };
    let result = if cfg!(any(windows, target_os = "macos")) {
        recover_switch(&path, key, image, &mut logger)
    } else {
        Err("当前系统不支持 Codex 进程控制".into())
    };
    let launch_ok = match &result {
        Ok(()) => codex::process_running(image) || relaunch(app, image, &mut logger),
        Err(error) => {
            logger.step(format!("❌ {error}"));
            false
        }
    };
    Outcome {
        success: result.is_ok(),
        launch_ok,
        already_running: false,
        model: current_model(config_path).unwrap_or_default(),
        restored: true,
        migrated: 0,
        backup_dir: None,
        log: logger.lines,
    }
}

#[cfg(test)]
fn snapshot_credential_for_restore(
    snapshot: &Path,
    auth_path: &Path,
    vault_key: &VaultKey,
    _logger: &mut Logger,
) -> Result<Option<CredentialChange>, String> {
    let saved_auth = snapshot.join("auth.json");
    if !saved_auth.is_file() {
        return Ok(None);
    }
    let stored = Zeroizing::new(std::fs::read(&saved_auth)
        .map_err(|error| format!("读取快照中的 auth.json 失败：{error}"))?);
    let plain = if secure_store::is_encrypted(&stored) {
        vault_key.decrypt(&stored)?
    } else {
        Zeroizing::new(stored.to_vec())
    };
    verify_snapshot_file_sha(snapshot, "auth.json", &plain)?;
    let restored_text = std::str::from_utf8(&plain)
        .map_err(|_| "快照中的 auth.json 编码无效")?.to_owned();
    let restored_key = codex::auth_key_from_text(&restored_text)?;
    if restored_key.as_str().trim().is_empty() {
        return Err("快照中的 auth.json 缺少有效 OPENAI_API_KEY".into());
    }
    let mut change = CredentialChange {
        auth_path: Some(auth_path.to_owned()),
        before: None,
        after: Some(restored_text),
    };
    change.before = change.current()?.map(|text| text.to_string());
    Ok(if change.before == change.after { None } else { Some(change) })
}

#[cfg(test)]
pub fn run_restore_snapshot(
    snapshot: &Path,
    config_path: &str,
    process_name: &str,
    app_id: &str,
    backup_dir: &Path,
    vault_key: &VaultKey,
    auth_path: &Path,
    progress: &mut dyn FnMut(String),
) -> Outcome {
    let mut logger = Logger::new(progress);
    let path = resolve_config_path(config_path);
    let image = if process_name.trim().is_empty() {
        codex::DEFAULT_PROCESS_NAME
    } else {
        process_name.trim()
    };
    let app = if app_id.trim().is_empty() {
        codex::DEFAULT_APP_ID
    } else {
        app_id.trim()
    };
    let mut stopped = false;
    let mut launch_ok = false;
    let mut migrated = 0;
    let mut model = String::new();
    let result: Result<(), String> = (|| {
        check_snapshot_source(&path, snapshot, vault_key)?;
        let bytes = read_valid_snapshot_config(snapshot, Some(vault_key))?;
        let after = std::str::from_utf8(&bytes)
            .map_err(|error| error.to_string())?
            .to_string();
        let change_file = snapshot.join(SESSION_UNDO_FILE);
        let previous_changes: Vec<SessionChange> = if change_file.is_file() {
            read_protected(&change_file, vault_key)?
        } else {
            Vec::new()
        };
        if !cfg!(any(windows, target_os = "macos")) {
            return Err("当前系统不支持 Codex 进程控制".into());
        }
        recover_switch(&path, vault_key, image, &mut logger)?;
        codex::stop_process(image, &mut logger)?;
        stopped = true;
        let credential = snapshot_credential_for_restore(snapshot, auth_path, vault_key, &mut logger)?;
        let root = snapshot_root(backup_dir);
        (model, migrated) = restore_switch_data(
            &path,
            after,
            &previous_changes,
            credential,
            &root,
            vault_key,
            &mut logger,
            || {
                if codex::process_running(image) {
                    return Err("备份期间检测到 ChatGPT 已重新启动，请稍后重试".into());
                }
                Ok(())
            },
        )?;
        launch_ok = relaunch(app, image, &mut logger);
        Ok(())
    })();
    let success = result.is_ok();
    if let Err(error) = result {
        logger.step(format!("❌ {error}"));
        if stopped && !has_pending_switch(&path) {
            launch_ok = codex::process_running(image) || relaunch(app, image, &mut logger);
        }
    }
    Outcome {
        success,
        launch_ok,
        already_running: false,
        model,
        restored: true,
        migrated,
        backup_dir: Some(snapshot.to_path_buf()),
        log: logger.lines,
    }
}

#[cfg(test)]
fn restore_switch_data(
    path: &Path,
    after: String,
    previous_changes: &[SessionChange],
    credential: Option<CredentialChange>,
    root: &Path,
    vault_key: &VaultKey,
    logger: &mut Logger,
    client_stopped: impl FnOnce() -> Result<(), String>,
) -> Result<(String, usize), String> {
    let before = read_optional_config(path)?;
    let current = before
        .as_deref()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
        .unwrap_or_default();
    let restored = after
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| error.to_string())?;
    let read = |doc: &toml_edit::DocumentMut, key| {
        doc.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let changes = codex_threads::plan_undo(path, previous_changes)?;
    let skipped = previous_changes.len().saturating_sub(changes.len());
    let meta = SnapshotMeta {
        created: crate::local_timestamp(),
        from_model: read(&current, "model"),
        from_provider: read(&current, "model_provider"),
        from_catalog: read(&current, "model_catalog_json"),
        from_effort: read(&current, "model_reasoning_effort"),
        from_desktop_efforts: current
            .get("desktop")
            .and_then(|item| item.get(DESKTOP_EFFORTS_KEY))
            .map(|value| value.to_string().trim().to_string())
            .unwrap_or_default(),
        to_model: read(&restored, "model"),
        to_provider: read(&restored, "model_provider"),
        to_effort: read(&restored, "model_reasoning_effort"),
        files: Vec::new(),
        app_version: env!("CARGO_PKG_VERSION").into(),
    };
    let auth_path = credential.as_ref().and_then(|change| change.auth_path.as_deref());
    let new_snapshot =
        snapshot_config_and_sessions(path, root, &meta, vault_key, &changes, auth_path, logger)?;
    client_stopped()?;
    let pending = PendingSwitch {
        before,
        after,
        changes,
        snapshot: new_snapshot,
        credential,
    };
    let migrated = apply_switch(path, &pending, vault_key, write_verified_config)?;
    logger.step(format!(
        "✅ 已还原配置，撤销 {migrated} 条会话的迁移，跳过 {skipped} 条当前值已变化或不存在的会话"
    ));
    sync_composer_selection(path, &meta.to_model, &meta.to_effort, logger);
    prune_snapshots(root, logger);
    Ok((meta.to_model, migrated))
}

// ── 单元测试（不触碰真实 config.toml）──────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openai_models_and_model_specific_effort_metadata() {
        let models = parse_openai_model_catalog(serde_json::json!({
            "object": "list",
            "data": [
                {
                    "id": "gpt-example",
                    "supported_reasoning_levels": ["low", "high"],
                    "default_reasoning_level": "low"
                },
                { "id": "plain-model" }
            ]
        })).unwrap();

        assert_eq!(models[0].name, "gpt-example");
        assert_eq!(models[0].efforts, ["low", "high"]);
        assert_eq!(models[0].default_effort, "low");
        assert_eq!(models[1].name, "plain-model");
        assert!(models[1].efforts.is_empty());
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


    const MODEL_CATALOG: &str = r#"{"models":[
        {"slug":"deepseek-flash","default_reasoning_level":"low","supported_reasoning_levels":[{"effort":"none"},{"effort":"low"}]},
        {"slug":"deepseek-v4-pro","default_reasoning_level":"high","supported_reasoning_levels":[{"effort":"high"},{"effort":"max"}]}
    ]}"#;

    fn select(provider: &str, model: &str, effort: &str) -> SwitchTarget {
        SwitchTarget {
            endpoint: Endpoint {
                provider: provider.into(),
                label: provider.into(),
            },
            settings: CodexEndpointSettings {
                model: model.into(),
                effort: effort.into(),
                base_url: if provider == "acc" { "https://aicode.cat".into() } else { "https://gateway.example/v1".into() },
                ..Default::default()
            },
            available_efforts: None,
        }
    }

    fn switched_config() -> &'static str {
        "model = \"deepseek-flash\"\nmodel_provider = \"deepseek\"\nmodel_reasoning_effort = \"low\"\n"
    }

    #[test]
    fn endpoint_auth_is_written_directly_to_codex_config() {
        let mut doc = RICH_CONFIG.parse::<toml_edit::DocumentMut>().unwrap();
        let mut target = select("kimi", "kimi-model", "high");
        target.settings.base_url = "https://gateway.example/v1".into();
        configure_provider(&mut doc, &target, "sk-kimi-test").unwrap();
        assert_eq!(doc["model_provider"].as_str(), Some("acc"));
        assert_eq!(doc["model_providers"]["kimi"][TOKEN_KEY].as_str(), Some("sk-kimi-test"));
        assert!(!doc["model_providers"]["kimi"].as_table_like().unwrap().contains_key("auth"));
    }

    #[test]
    fn valid_saved_effort_is_specific_to_the_model() {
        let mut target = select("deepseek", "deepseek-flash", "low");
        target.settings.model_efforts.insert("deepseek-flash".into(), "low".into());
        let model = CatalogModel {
            name: "deepseek-v4-pro".into(),
            efforts: vec!["low".into(), "high".into(), "max".into()],
            default_effort: "high".into(),
        };
        target.settings.model.clone_from(&model.name);
        assert_eq!(preferred_effort(&target.settings, Some(&model), &model.efforts), "high");
        target.settings.model_efforts.insert(model.name.clone(), "max".into());
        assert_eq!(preferred_effort(&target.settings, Some(&model), &model.efforts), "max");
        assert_eq!(preferred_effort(&target.settings, Some(&model), &["low".into(), "high".into()]), "high");
    }

    #[test]
    fn rollback_skips_sessions_modified_after_switch_and_restores_files() {
        let (dir, config, key, mut pending) = switch_fixture();
        let auth_path = dir.join("auth.json");
        std::fs::write(&auth_path, r#"{"OPENAI_API_KEY":"fixture-key-old"}"#).unwrap();
        pending.after = "model = \"changed\"\n".into();
        let change = CredentialChange {
            auth_path: Some(auth_path.clone()),
            before: Some(std::fs::read_to_string(&auth_path).unwrap()),
            after: Some(r#"{"OPENAI_API_KEY":"fixture-key-new"}"#.into()),
        };
        std::fs::write(&auth_path, change.after.as_ref().unwrap()).unwrap();
        pending.credential = Some(change);
        std::fs::write(&config, &pending.after).unwrap();
        let plan = codex_threads::plan_migration(
            &config,
            &["selected".into()],
            &ModelFields { provider: Some("deepseek".into()), model: Some("m".into()), effort: Some("low".into()) },
        ).unwrap();
        // selected 已经被改成计划里的值，other 保持原值；模拟用户随后把 selected 再改成别的模型
        codex_threads::apply_changes(&config, &plan, false).unwrap();
        pending.changes = plan;
        let db = rusqlite::Connection::open(codex_threads::db_path(&config)).unwrap();
        db.execute("UPDATE threads SET model = 'user-edited' WHERE id = 'selected'", []).unwrap();
        drop(db);
        write_protected(&pending_path(&config), &key, &pending).unwrap();

        let skipped = rollback_pending(&config, &pending).unwrap();
        assert_eq!(skipped, 1);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), RICH_CONFIG);
        assert_eq!(codex::read_current_key(auth_path.to_str().unwrap()).unwrap().as_str(), "fixture-key-old");
        assert_eq!(session_values(&config)[1].1, "user-edited");
        assert!(!has_pending_switch(&config));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn snapshot_restore_uses_snapshot_auth_and_acc_switch_cleans_desktop_efforts() {
        let dir = temp_dir();
        let key = VaultKey::create("a sufficiently long passphrase", &dir.join(".vault")).unwrap();
        let snapshot = dir.join("snap");
        std::fs::create_dir(&snapshot).unwrap();
        let auth_path = dir.join("auth.json");
        let snapshot_auth = r#"{"OPENAI_API_KEY":"sk-k1"}"#;
        std::fs::write(snapshot.join("auth.json"), key.encrypt(snapshot_auth.as_bytes()).unwrap()).unwrap();
        std::fs::write(&auth_path, r#"{"OPENAI_API_KEY":"sk-k2"}"#).unwrap();

        let mut sink = |_: String| {};
        let mut logger = Logger::new(&mut sink);
        let credential = snapshot_credential_for_restore(&snapshot, &auth_path, &key, &mut logger).unwrap().unwrap();
        credential.apply(false).unwrap();
        assert_eq!(codex::read_current_key(auth_path.to_str().unwrap()).unwrap().as_str(), "sk-k1");
        credential.apply(true).unwrap();
        assert_eq!(codex::read_current_key(auth_path.to_str().unwrap()).unwrap().as_str(), "sk-k2");

        let config = dir.join("config.toml");
        let mut ds = select("deepseek", "deepseek-flash", "low");
        ds.settings.catalog_json = MODEL_CATALOG.into();
        let (ds_text, _) = prepare_target_with_auth(&config, RICH_CONFIG, &ds, "sk-ds").unwrap();
        let ds_doc = ds_text.parse::<toml_edit::DocumentMut>().unwrap();
        assert!(template_desktop_efforts(&ds_doc).unwrap().contains(&"none".to_owned()));
        let mut acc = select("acc", "gpt-6.2-sol", "high");
        acc.settings.catalog_json.clear();
        let (acc_text, _) = prepare_target_with_auth(&config, &ds_text, &acc, "").unwrap();
        let acc_doc = acc_text.parse::<toml_edit::DocumentMut>().unwrap();
        assert!(template_desktop_efforts(&acc_doc).is_none());
        assert!(!acc_text.contains("model_catalog_json"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saved_model_efforts_survive_refresh_and_are_enabled_in_codex() {
        let dir = temp_dir();
        let config = dir.join("config.toml");
        let mut target = select("kimi", "kimi-test", "high");
        target.settings.base_url = "https://gateway.example/v1".into();
        let options = ["none", "low", "high", "max"].map(str::to_owned).to_vec();
        target.settings.model_effort_options.insert("kimi-test".into(), options.clone());
        let settings_json = serde_json::to_string(&target.settings).unwrap();
        target.settings = serde_json::from_str(&settings_json).unwrap();
        let mut refreshed = vec![CatalogModel {
            name: "kimi-test".into(),
            efforts: vec!["low".into(), "high".into()],
            default_effort: "high".into(),
        }];
        apply_model_effort_options(&mut refreshed, &target.settings);
        target.settings.catalog_json = encode_catalog(&refreshed).unwrap();
        let (after, _) = prepare_target_with_auth(&config, RICH_CONFIG, &target, "fixture-key").unwrap();
        let doc = after.parse::<toml_edit::DocumentMut>().unwrap();
        let allowed = template_desktop_efforts(&doc).unwrap();
        let path = Path::new(doc["model_catalog_json"].as_str().unwrap());
        let models = read_catalog(path).unwrap();
        assert_eq!(models[0].efforts, options);
        assert!(options.iter().all(|level| allowed.contains(level)));
        assert!(allowed.iter().any(|level| level == "medium"));
        assert_eq!(models[0].default_effort, "high");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_endpoint_catalog_exports_codex_metadata() {
        let dir = temp_dir();
        let mut target = select("kimi", "kimi-test", "high");
        target.settings.catalog_json = serde_json::json!({"models": [
            {"slug": "kimi-test", "default_reasoning_level": "high",
             "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}]},
            {"id": "kimi-other", "default_reasoning_level": "", "description": "Existing metadata"}
        ]}).to_string();
        let path = materialize_catalog(&dir.join("config.toml"), &target).unwrap().unwrap();
        let entries: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let models = entries["models"].as_array().unwrap();
        assert_eq!(models[0]["display_name"], "kimi-test");
        assert_eq!(models[0]["default_reasoning_level"], "high");
        assert_eq!(models[0]["supported_reasoning_levels"][1]["description"], "高");
        assert_eq!(models[1]["description"], "Existing metadata");
        assert_eq!(models[1]["default_reasoning_level"], STANDARD_EFFORTS[0]);
        assert_eq!(read_catalog(&path).unwrap()[0].efforts, ["low", "high"]);
        if std::env::var_os("ZYSAITOOLS_TEST_CODEX_CATALOG").is_some() {
            std::fs::write(dir.join("config.toml"), concat!(
                "model_provider = \"fixture\"\n[model_providers.fixture]\n",
                "name = \"Fixture\"\nbase_url = \"http://127.0.0.1:1/v1\"\nwire_api = \"responses\"\n",
            )).unwrap();
            let override_value = format!("model_catalog_json={}", serde_json::to_string(&path).unwrap());
            let output = std::process::Command::new("codex")
                .env("CODEX_HOME", &dir)
                .current_dir(&dir)
                .args(["debug", "models", "-c", &override_value])
                .output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            let catalog: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert!(catalog["models"].as_array().unwrap().iter().any(|model| model["slug"] == "kimi-test"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn deepseek_keeps_its_codex_catalog_when_online_catalog_is_enabled() {
        let dir = temp_dir();
        let config_path = dir.join("config.toml");
        let mut target = select("deepseek", "deepseek-flash", "low");
        target.settings.online_catalog = true;

        std::fs::write(dir.join("models.json"), MODEL_CATALOG).unwrap();
        std::fs::write(dir.join("deepseek-models.json"), MODEL_CATALOG).unwrap();
        assert_eq!(target_catalog(&config_path, &target), Some(dir.join("models.json")));

        target.settings.catalog = "deepseek-models.json".into();
        assert_eq!(target_catalog(&config_path, &target), Some(dir.join("deepseek-models.json")));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn failed_launch_restores_credential_config_and_sessions() {
        let (dir, config, vault, mut pending) = switch_fixture();
        let old_sessions = session_values(&config);
        let auth_path = dir.join("auth.json");
        let original = r#"{"OPENAI_API_KEY":"fixture-key-before"}"#;
        std::fs::write(&auth_path, original).unwrap();
        pending.credential = Some(CredentialChange {
            auth_path: Some(auth_path.clone()),
            before: Some(original.into()),
            after: Some(r#"{"OPENAI_API_KEY":"fixture-key-after"}"#.into()),
        });
        let result = apply_switch_checked(&config, &pending, &vault, write_verified_config, || {
            assert_eq!(codex::read_current_key(auth_path.to_str().unwrap())?.as_str(), "fixture-key-after");
            Err("simulated launch failure".into())
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(&auth_path).unwrap(), original);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), RICH_CONFIG);
        assert_eq!(session_values(&config), old_sessions);
        assert!(!has_pending_switch(&config));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn switch_fixture() -> (PathBuf, PathBuf, VaultKey, PendingSwitch) {
        let dir = temp_dir();
        let config = dir.join("config.toml");
        std::fs::write(&config, RICH_CONFIG).unwrap();
        let db = rusqlite::Connection::open(codex_threads::db_path(&config)).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT, model TEXT, reasoning_effort TEXT, archived INTEGER DEFAULT 0);
             INSERT INTO threads (id, model_provider, model, reasoning_effort)
             VALUES ('selected','acc','gpt-old','high'), ('other','acc','gpt-other','medium');",
        ).unwrap();
        let key = VaultKey::create("a sufficiently long passphrase", &dir.join(".vault")).unwrap();
        let snapshot = dir.join("backup");
        std::fs::create_dir(&snapshot).unwrap();
        let target = ModelFields {
            provider: Some("deepseek".into()),
            model: Some("deepseek-flash".into()),
            effort: Some("low".into()),
        };
        let changes =
            codex_threads::plan_migration(&config, &["selected".into()], &target).unwrap();
        let pending = PendingSwitch {
            before: Some(RICH_CONFIG.as_bytes().to_vec()),
            after: switched_config().into(),
            changes,
            snapshot,
            credential: None,
        };
        (dir, config, key, pending)
    }

    fn session_values(config: &Path) -> Vec<(String, String, String)> {
        let db = rusqlite::Connection::open(codex_threads::db_path(config)).unwrap();
        let mut stmt = db
            .prepare("SELECT model_provider, model, reasoning_effort FROM threads ORDER BY id")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn catalog_reads_slug_and_validates_each_models_effort_before_switching() {
        let dir = temp_dir();
        let config = dir.join("config.toml");
        let catalog_path = dir.join("models.json");
        std::fs::write(&catalog_path, MODEL_CATALOG).unwrap();
        let catalog = read_catalog(&catalog_path).unwrap();
        assert_eq!(
            catalog
                .iter()
                .map(|model| model.name.as_str())
                .collect::<Vec<_>>(),
            ["deepseek-flash", "deepseek-v4-pro"]
        );
        let pro = select("deepseek", "deepseek-v4-pro", "high");
        let (after, meta) =
            prepare_target(&config, RICH_CONFIG, &pro, "test-key").unwrap();
        assert_eq!(
            (
                meta.to_model.as_str(),
                meta.to_provider.as_str(),
                meta.to_effort.as_str()
            ),
            ("deepseek-v4-pro", "deepseek", "high")
        );
        assert!(after.contains("experimental_bearer_token = \"test-key\""));
        let (same, _) = prepare_target(&config, &after, &pro, "test-key").unwrap();
        assert_eq!(same, after);
        let (changed, _) =
            prepare_target(&config, &after, &pro, "updated-key").unwrap();
        assert_ne!(changed, after);
        assert!(prepare_target(&config, RICH_CONFIG, &select("deepseek", "typo", "low"), "test-key")
        .unwrap_err()
        .contains("模型目录不包含"));
        assert!(prepare_target(&config, RICH_CONFIG, &select("deepseek", "deepseek-v4-pro", "max"), "test-key").is_ok());
        assert!(prepare_target(&config, RICH_CONFIG, &select("deepseek", "deepseek-v4-pro", "ultra"), "test-key").unwrap_err().contains("不支持当前推理等级"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_acc_and_additional_endpoints_use_the_selected_provider_after_deepseek() {
        let dir = temp_dir();
        let config = dir.join("config.toml");
        let current = RICH_CONFIG.replace("model_provider = \"acc\"", "model_provider = \"deepseek\"")
            + "\n[model_providers.custom]\nname = \"Custom compatible endpoint\"\nbase_url = \"https://example.invalid/v1\"\nwire_api = \"responses\"\nenv_key = \"CUSTOM_KEY\"\n";
        std::fs::write(&config, &current).unwrap();
        assert!(
            endpoints(&config)
                .iter()
                .any(|entry| entry.provider == "custom"
                    && entry.label == "Custom compatible endpoint")
        );
        let (acc, meta) = prepare_target(&config, &current, &select("acc", "gpt-6.3-astra", "high"), "")
        .unwrap();
        assert_eq!(meta.to_provider, "acc");
        assert_eq!(meta.to_effort, "high");
        assert!(acc.contains("model_provider = \"acc\""));
        assert!(acc.contains("env_key = \"CUSTOM_KEY\""));
        assert!(acc.contains("[projects."));
        let mut custom = select("custom", "catalog-model", "minimal");
        custom.settings.efforts = vec!["minimal".into(), "low".into()];
        let (custom_text, meta) = prepare_target(&config, &acc, &custom, "sk-custom").unwrap();
        assert_eq!(meta.to_provider, "custom");
        assert_eq!(meta.to_effort, "minimal");
        assert!(custom_text.contains("model_provider = \"custom\""));
        assert!(prepare_target(&config, &current, &select("missing", "model", "low"), "")
        .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_preferences_are_preserved_and_new_defaults_are_endpoint_specific() {
        let path = Path::new("not-a-test-config.toml");
        let mut global: Global = serde_json::from_str(r#"{
            "last_directory":"","default_config":"","codex_acc_model":"saved-acc","codex_deepseek_effort":"high"
        }"#).unwrap();
        let acc = endpoint_settings(&global, path, "acc");
        assert_eq!(
            (acc.model.as_str(), acc.effort.as_str()),
            ("saved-acc", "high")
        );
        let deepseek = endpoint_settings(&global, path, "deepseek");
        assert_eq!(
            (deepseek.model.as_str(), deepseek.effort.as_str()),
            ("deepseek-flash", "high")
        );
        let blank: Global =
            serde_json::from_str(r#"{"last_directory":"","default_config":""}"#).unwrap();
        let acc = endpoint_settings(&blank, path, "acc");
        let deepseek = endpoint_settings(&blank, path, "deepseek");
        assert_eq!(
            (acc.model.as_str(), acc.effort.as_str()),
            ("gpt-6.3-astra", "high")
        );
        assert_eq!(
            (deepseek.model.as_str(), deepseek.effort.as_str()),
            ("deepseek-flash", "low")
        );
        global.codex_endpoints.insert(
            "other".into(),
            CodexEndpointSettings {
                model: "configured".into(),
                effort: "minimal".into(),
                catalog: "other.json".into(),
                efforts: vec!["minimal".into()],
                ..Default::default()
            },
        );
        let reloaded: Global =
            serde_json::from_slice(&serde_json::to_vec(&global).unwrap()).unwrap();
        assert_eq!(
            endpoint_settings(&reloaded, path, "other"),
            global.codex_endpoints["other"]
        );
    }

    #[test]
    fn switch_actions_cover_start_noop_and_changes() {
        assert_eq!(
            switch_action("same", "same", false, false),
            SwitchAction::Launch
        );
        assert_eq!(
            switch_action("same", "same", false, true),
            SwitchAction::AlreadyRunning
        );
        assert_eq!(
            switch_action("same", "same", true, true),
            SwitchAction::Apply
        );
        assert_eq!(
            switch_action("old key", "new key", false, true),
            SwitchAction::Apply
        );
    }

    #[test]
    fn config_failures_do_not_commit_sessions_and_recovery_restores_plain_toml() {
        let (dir, config, key, pending) = switch_fixture();
        let before = session_values(&config);
        for after_write in [false, true] {
            let error = apply_switch(&config, &pending, &key, |path, text| {
                assert!(secure_store::file_is_encrypted(&pending_path(path)).unwrap());
                if after_write {
                    write_verified_config(path, text)?;
                }
                Err("模拟配置替换或回读失败".into())
            })
            .unwrap_err();
            assert!(error.contains("已恢复"), "{error}");
            assert_eq!(std::fs::read_to_string(&config).unwrap(), RICH_CONFIG);
            assert_eq!(session_values(&config), before);
            assert!(!has_pending_switch(&config));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sqlite_commit_failure_restores_config_and_preserves_sessions() {
        let (dir, config, key, pending) = switch_fixture();
        let db = rusqlite::Connection::open(codex_threads::db_path(&config)).unwrap();
        db.execute_batch(
            "CREATE TABLE parent (id TEXT PRIMARY KEY);
             CREATE TABLE dependent (id TEXT REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER commit_failure AFTER UPDATE ON threads
             BEGIN INSERT INTO dependent VALUES ('missing'); END;",
        )
        .unwrap();
        let before = session_values(&config);
        let error = apply_switch(&config, &pending, &key, write_verified_config).unwrap_err();
        assert!(
            error.contains("提交会话迁移") && error.contains("已恢复"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(&config).unwrap(), RICH_CONFIG);
        assert_eq!(session_values(&config), before);
        assert!(!has_pending_switch(&config));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encrypted_journal_recovers_after_interruption_at_each_write_boundary() {
        let (dir, config, key, pending) = switch_fixture();
        let before = session_values(&config);
        for phase in 0..=2 {
            write_protected(&pending_path(&config), &key, &pending).unwrap();
            if phase > 0 {
                write_verified_config(&config, pending.after.as_bytes()).unwrap();
            }
            if phase == 2 {
                codex_threads::apply_changes(&config, &pending.changes, false).unwrap();
                write_protected(
                    &pending.snapshot.join(SESSION_UNDO_FILE),
                    &key,
                    &pending.changes,
                )
                .unwrap();
            }
            let reloaded: PendingSwitch = read_protected(&pending_path(&config), &key).unwrap();
            rollback_pending(&config, &reloaded).unwrap();
            assert_eq!(session_values(&config), before);
            assert_eq!(std::fs::read_to_string(&config).unwrap(), RICH_CONFIG);
            assert!(!has_pending_switch(&config));
            assert!(!pending.snapshot.join(SESSION_UNDO_FILE).exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restoring_recovers_missing_or_unreadable_config() {
        let (dir, config, key, _) = switch_fixture();
        let root = snapshot_root(&dir.join("backup"));
        let mut discard = |_| {};
        let mut logger = Logger::new(&mut discard);
        let corrupt = [0xff, 0x00, 0x80];
        for missing in [false, true] {
            if missing {
                std::fs::remove_file(&config).unwrap();
            } else {
                std::fs::write(&config, corrupt).unwrap();
                let pending = PendingSwitch {
                    before: Some(corrupt.to_vec()),
                    after: RICH_CONFIG.into(),
                    changes: Vec::new(),
                    snapshot: dir.join("backup"),
                    credential: None,
                };
                let result = apply_switch(&config, &pending, &key, |path, text| {
                    write_verified_config(path, text)?;
                    Err("模拟写后失败".into())
                });
                assert!(result.unwrap_err().contains("已恢复"));
                assert_eq!(std::fs::read(&config).unwrap(), corrupt);
            }
            restore_switch_data(
                &config,
                RICH_CONFIG.into(),
                &[],
                None,
                &root,
                &key,
                &mut logger,
                || Ok(()),
            )
            .unwrap();
            assert_eq!(std::fs::read_to_string(&config).unwrap(), RICH_CONFIG);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_undo_preserves_sessions_changed_after_the_switch() {
        let (dir, config, key, pending) = switch_fixture();
        assert_eq!(
            apply_switch(&config, &pending, &key, write_verified_config).unwrap(),
            1
        );
        let record = pending.snapshot.join(SESSION_UNDO_FILE);
        assert!(secure_store::file_is_encrypted(&record).unwrap());
        let changes: Vec<SessionChange> = read_protected(&record, &key).unwrap();
        assert_eq!(
            codex_threads::plan_undo(&config, &changes).unwrap().len(),
            1
        );
        let db = rusqlite::Connection::open(codex_threads::db_path(&config)).unwrap();
        db.execute_batch(
            "UPDATE threads SET reasoning_effort = 'high' WHERE id = 'selected';
                          INSERT INTO threads VALUES ('new','acc','gpt-new','medium',0);",
        )
        .unwrap();
        let before_undo = session_values(&config);
        let undo = codex_threads::plan_undo(&config, &changes).unwrap();
        assert!(undo.is_empty());
        assert_eq!(
            codex_threads::apply_changes(&config, &undo, false).unwrap(),
            0
        );
        assert_eq!(session_values(&config), before_undo);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }







    #[test]
    fn round_trip_keeps_unrelated_config() {
        let dir = temp_dir();
        let path = dir.join("config.toml");
        std::fs::write(dir.join("models.json"), MODEL_CATALOG).unwrap();
        let to_ds = prepare_target(&path, RICH_CONFIG, &select("deepseek", "deepseek-flash", "low"), "test-key")
        .unwrap()
        .0;
        let original_model = "gpt-6.2-sol";
        let back = prepare_target(&path, &to_ds, &select("acc", &original_model, "high"), "")
        .unwrap()
        .0;
        let mut parsed = back.parse::<toml_edit::DocumentMut>().unwrap();
        parsed["model_providers"]
            .as_table_mut()
            .unwrap()
            .remove("deepseek");
        assert_eq!(parsed.to_string().trim_end(), RICH_CONFIG.trim_end());
        let _ = std::fs::remove_dir_all(&dir);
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
            assert!(
                snap.join(format!("{name}.sha256")).is_file(),
                "缺少校验文件 {name}"
            );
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
        let merged = switched_config();
        std::fs::write(&cfg, merged).unwrap();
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
        std::fs::write(
            &cfg,
            "model = \"deepseek-flash\"\nmodel_provider = \"deepseek\"\n",
        )
        .unwrap();

        // 还原 + 同步界面选择
        {
            let mut logger = Logger::new(&mut sink);
            restore_from_snapshot(&snap, &cfg, &root, &mut logger).unwrap();
        }
        let model = current_model(cfg.to_str().unwrap()).unwrap();
        let effort = std::fs::read_to_string(&cfg).unwrap().parse::<toml_edit::DocumentMut>().unwrap()
            .get("model_reasoning_effort").and_then(|v| v.as_str()).unwrap_or("").to_owned();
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
        assert_eq!(
            arr[0]["model"], "gpt-6.2-sol",
            "还原后界面选择应同步为还原后的模型"
        );
        assert_ne!(
            arr[0]["reasoningEffort"], "none",
            "不应保留 DeepSeek 的 none"
        );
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
        let vault_key =
            VaultKey::create("a sufficiently long passphrase", &dir.join(".vault")).unwrap();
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
            None,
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
        restore_from_snapshot_with_key(&snapshot, &config, &backup_root, &vault_key, &mut logger)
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
        assert_eq!(
            expand_tilde("~/.codex/config.toml"),
            home.join(".codex/config.toml")
        );
        assert_eq!(expand_tilde("~\\x.toml"), home.join("x.toml"));
        assert_eq!(
            expand_tilde("C:\\x\\y.toml"),
            PathBuf::from("C:\\x\\y.toml")
        );
    }

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// 隔离的 Windows 进程集成测试，仅使用临时工作目录和唯一的进程名。
    #[cfg(windows)]
    #[test]
    #[ignore = "Windows integration test: compiles and launches a dummy process"]
    fn live_switch_model_with_dummy_process() {
        use std::process::Command;

        struct TempClient {
            image: String,
            dir: PathBuf,
        }

        impl Drop for TempClient {
            fn drop(&mut self) {
                let _ = Command::new("taskkill")
                    .args(["/F", "/IM", &self.image])
                    .output();
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        let (dir, config, key, _) = switch_fixture();
        let client = TempClient {
            image: format!("FakeCodexModel-{}.exe", uuid::Uuid::new_v4().simple()),
            dir,
        };
        let exe = client.dir.join(&client.image);
        let source = client.dir.join("dummy.rs");
        std::fs::write(
            &source,
            "fn main() { std::thread::sleep(std::time::Duration::from_secs(120)); }",
        )
        .unwrap();
        assert!(Command::new("rustc")
            .args(["--edition", "2021", "-o"])
            .arg(&exe)
            .arg(&source)
            .status()
            .unwrap()
            .success());

        let cfg = config.to_str().unwrap();
        let exe_path = exe.to_str().unwrap();
        let backup = client.dir.join("backup");
        let before = session_values(&config);
        let mut discard = |_: String| {};
        let auth_path = client.dir.join("auth.json");
        std::fs::write(&auth_path, r#"{"OPENAI_API_KEY":"fixture-original"}"#).unwrap();
        let original_model = "gpt-6.2-sol";
        let unchanged = select("acc", original_model, "high");
        let unchanged_run = run_endpoint_switch(&unchanged, cfg, ManagedAuth { key: "fixture-original", auth_path: &auth_path },
            &key, &client.image, exe_path, &backup, &[], &mut discard);
        assert!(unchanged_run.success, "{:?}", unchanged_run.log);

        let changed = select("acc", "test-next-model", "medium");
        let outcome = run_endpoint_switch(&changed, cfg, ManagedAuth { key: "fixture-original", auth_path: &auth_path },
            &key, &client.image, exe_path, &backup, &["selected".into()], &mut discard);
        assert!(outcome.success && outcome.launch_ok, "{:?}", outcome.log);
        assert_eq!(outcome.migrated, 1);
        assert_eq!(session_values(&config)[0], before[0]);
        assert_eq!(
            session_values(&config)[1],
            ("acc".into(), "test-next-model".into(), "medium".into())
        );
        let snapshot = outcome.backup_dir.unwrap();
        assert!(secure_store::file_is_encrypted(&snapshot.join("state_5.sqlite")).unwrap());
        assert!(secure_store::file_is_encrypted(&snapshot.join(SESSION_UNDO_FILE)).unwrap());

        let restored = run_restore_snapshot(
            &snapshot, cfg, &client.image, exe_path, &backup, &key, &auth_path, &mut discard,
        );
        assert!(restored.success && restored.launch_ok, "{:?}", restored.log);
        assert_eq!(restored.migrated, 1);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), RICH_CONFIG);
        assert_eq!(session_values(&config), before);

        let apply_key = |key_value, log: &mut dyn FnMut(String)| {
            run_endpoint_switch(&unchanged, cfg, ManagedAuth { key: key_value, auth_path: &auth_path },
                &key, &client.image, exe_path, &backup, &[], log)
        };
        let managed = apply_key("fixture-acc-one", &mut discard);
        assert!(managed.success && managed.launch_ok, "{:?}", managed.log);
        let managed_toml = std::fs::read_to_string(&config).unwrap();
        let active = || codex::read_current_key(auth_path.to_str().unwrap()).unwrap();
        assert_eq!(active().as_str(), "fixture-acc-one");
        assert!(!managed_toml.contains("fixture-acc"));
        let changed = apply_key("fixture-acc-three", &mut discard);
        assert!(changed.success && changed.launch_ok && !changed.already_running, "{:?}", changed.log);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), managed_toml);
        assert_eq!(active().as_str(), "fixture-acc-three");
        assert_eq!(session_values(&config), before);

        // 还原最近这次切 Key 前的快照，应恢复上一把 Key fixture-acc-one
        let restore = run_restore_snapshot(&changed.backup_dir.unwrap(), cfg, &client.image, exe_path,
            &backup, &key, &auth_path, &mut discard);
        assert!(restore.success && restore.launch_ok, "{:?}", restore.log);
        assert_eq!(std::fs::read_to_string(&config).unwrap(), managed_toml);
        assert_eq!(active().as_str(), "fixture-acc-one");
    }

    #[test]
    fn endpoint_settings_imports_existing_provider_details_from_config() {
        let dir = temp_dir();
        let config = dir.join("config.toml");
        std::fs::write(
            &config,
            r#"model_provider = "acc"
model = "gpt-existing"
model_reasoning_effort = "low"

[model_providers.acc]
name = "acc"
base_url = "https://aicode.cat"
wire_api = "responses"
"#,
        )
        .unwrap();
        let blank: Global = serde_json::from_str(r#"{"last_directory":"","default_config":""}"#).unwrap();
        let settings = endpoint_settings(&blank, &config, "acc");
        assert_eq!(settings.model, "gpt-existing");
        assert_eq!(settings.effort, "low");
        assert_eq!(settings.imported_base_url, "https://aicode.cat");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn acc_catalog_cache_requires_active_acc_provider() {
        let dir = temp_dir();
        let config = dir.join("config.toml");
        std::fs::write(dir.join("models_cache.json"), MODEL_CATALOG).unwrap();
        std::fs::write(&config, "model_provider = \"deepseek\"\nmodel = \"deepseek-flash\"\n").unwrap();
        assert!(acc_catalog_cache(&config).is_none());
        std::fs::write(&config, "model_provider = \"ACC\"\nmodel = \"gpt-existing\"\n").unwrap();
        assert!(acc_catalog_cache(&config).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn acc_effort_validation_uses_available_model_levels() {
        let dir = temp_dir();
        let config = dir.join("config.toml");
        std::fs::write(&config, RICH_CONFIG).unwrap();
        let mut target = select("acc", "gpt-custom", "ultra");
        target.available_efforts = Some(vec!["none".into(), "ultra".into()]);
        assert!(prepare_target(&config, RICH_CONFIG, &target, "").is_ok());
        target.settings.effort = "high".into();
        assert!(prepare_target(&config, RICH_CONFIG, &target, "").unwrap_err().contains("不支持当前推理等级"));
        let mut without_hint = select("acc", "gpt-custom", "ultra");
        without_hint.available_efforts = None;
        assert!(prepare_target(&config, RICH_CONFIG, &without_hint, "").unwrap_err().contains("不支持当前推理等级"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn declared_model_efforts_are_not_blocked_by_legacy_allow_list() {
        let target = select("kimi", "kimi-test", "max");
        let model = CatalogModel {
            name: "kimi-test".into(),
            efforts: vec!["none".into(), "low".into(), "high".into(), "max".into()],
            default_effort: "high".into(),
        };
        let efforts = target_efforts(&target, Some(&model), Some(&["low".into(), "high".into()]));
        assert!(efforts.contains(&"none".into()));
        assert!(efforts.contains(&"max".into()));
        let fallback = target_efforts(&target, None, Some(&["low".into()]));
        assert_eq!(fallback, vec!["low".to_string()]);
    }

    #[test]
    fn invalidating_catalog_clears_endpoint_bound_metadata() {
        let mut settings = CodexEndpointSettings {
            catalog: "models.json".into(),
            catalog_json: MODEL_CATALOG.into(),
            online_catalog: true,
            model_efforts: [("kimi-test".into(), "high".into())].into_iter().collect(),
            model_effort_options: [("kimi-test".into(), vec!["low".into(), "high".into()])]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        invalidate_catalog(&mut settings);
        assert!(settings.catalog.is_empty());
        assert!(settings.catalog_json.is_empty());
        assert!(!settings.online_catalog);
        assert!(settings.model_efforts.is_empty());
        assert!(settings.model_effort_options.is_empty());
    }

    #[test]
    fn snapshot_restore_rejects_invalid_auth_backup() {
        let dir = temp_dir();
        let key = VaultKey::create("a sufficiently long passphrase", &dir.join(".vault")).unwrap();
        let snapshot = dir.join("snap");
        std::fs::create_dir(&snapshot).unwrap();
        let auth_path = dir.join("auth.json");
        let mut sink = |_: String| {};
        let mut logger = Logger::new(&mut sink);

        let empty_auth = r#"{"OPENAI_API_KEY":""}"#;
        std::fs::write(snapshot.join("auth.json"), key.encrypt(empty_auth.as_bytes()).unwrap()).unwrap();
        let error = match snapshot_credential_for_restore(&snapshot, &auth_path, &key, &mut logger) {
            Err(error) => error,
            Ok(_) => panic!("空 OPENAI_API_KEY 不应被接受"),
        };
        assert!(error.contains("有效 OPENAI_API_KEY"), "{error}");

        let good_auth = r#"{"OPENAI_API_KEY":"sk-valid"}"#;
        std::fs::write(snapshot.join("auth.json"), key.encrypt(good_auth.as_bytes()).unwrap()).unwrap();
        std::fs::write(snapshot.join("auth.json.sha256"), "deadbeef").unwrap();
        let error = match snapshot_credential_for_restore(&snapshot, &auth_path, &key, &mut logger) {
            Err(error) => error,
            Ok(_) => panic!("损坏的 auth 备份不应被接受"),
        };
        assert!(error.contains("sha256"), "{error}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn snapshot_sort_uses_numeric_sequence_suffix() {
        let dir = temp_dir();
        let root = snapshot_root(&dir.join("backup"));
        std::fs::create_dir_all(&root).unwrap();
        for stamp in ["20260101_000000", "20260101_000000_2", "20260101_000000_9", "20260101_000000_10"] {
            let d = root.join(stamp);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("config.toml"), "model = \"gpt\"\n").unwrap();
        }
        let stamps: Vec<_> = list_snapshots(&root).into_iter().map(|s| s.stamp).collect();
        assert_eq!(
            stamps,
            vec!["20260101_000000_10", "20260101_000000_9", "20260101_000000_2", "20260101_000000"]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn token_parse_extracts_token() {
        let text = "[model_providers.deepseek]\nname = \"deepseek\"\nexperimental_bearer_token = \"sk-old\"\n";
        assert_eq!(parse_token(text).as_deref(), Some("sk-old"));
        assert!(parse_token("[other]\nkey = 1\n").is_none());
    }

}
