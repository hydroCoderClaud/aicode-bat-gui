// Codex（ChatGPT 桌面版）换模型：关闭进程 → 用模板覆盖 ~/.codex/config.toml → 重新拉起
//
// 模板默认放在程序目录（exe 同级）：
//   config.gpt.toml      —— [model_providers.acc]，model = gpt-6.1-sol
//   config.deepseek.toml —— [model_providers.deepseek]，model = deepseek-flash
// 找不到时回退到 %USERPROFILE%\.codex\ 下的同名文件。
use crate::codex::{self, Logger};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ModelKind {
    Gpt,
    Deepseek,
}

impl ModelKind {
    pub const ALL: [ModelKind; 2] = [ModelKind::Gpt, ModelKind::Deepseek];

    pub fn label(self) -> &'static str {
        match self {
            ModelKind::Gpt => "GPT",
            ModelKind::Deepseek => "DeepSeek",
        }
    }

    pub fn template_file(self) -> &'static str {
        match self {
            ModelKind::Gpt => "config.gpt.toml",
            ModelKind::Deepseek => "config.deepseek.toml",
        }
    }
}

/// 后台线程 → UI 的事件
pub enum Event {
    Log(String),
    Done(Outcome),
}

pub struct Outcome {
    /// config.toml 是否已成功写成模板内容（或本来就是模板内容）
    pub success: bool,
    /// ChatGPT 是否确认重新启动
    pub launch_ok: bool,
    /// 本次使用的模型名（取自模板）
    pub model: String,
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

// ── 路径 ────────────────────────────────────────────────────────────────────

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
        PathBuf::from(configured)
    }
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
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
        "未找到 {} 模板，已查找：{}",
        kind.template_file(),
        tried
    ))
}

// ── TOML 片段读取（只处理我们关心的单行键值，不引入 toml 依赖）──────────────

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

/// 取某个顶层/段内键的值（同一文件内第一次出现为准）
fn find_value<'a>(text: &'a str, wanted: &str) -> Option<&'a str> {
    for raw in text.lines() {
        let line = raw.trim();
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

/// 从 config.toml 文本里取 `model = "..."`，不会误取 model_provider
pub fn parse_model(text: &str) -> Option<String> {
    let value = find_value(text, "model")?;
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

fn is_placeholder(value: &str) -> bool {
    let value = value.trim();
    value.starts_with('<') && value.ends_with('>') || value.contains("你的")
}

/// 校验模板，返回模板声明的模型名
fn validate_template(kind: ModelKind, text: &str) -> Result<String, String> {
    let model = parse_model(text)
        .ok_or_else(|| format!("{} 中没有找到 model 字段", kind.template_file()))?;

    if kind == ModelKind::Deepseek {
        let token = find_value(text, "experimental_bearer_token");
        let env_key = find_value(text, "env_key");
        match token {
            Some(value) if value.trim().is_empty() => {
                return Err("DeepSeek 模板的 experimental_bearer_token 为空，请先填入 API Key".into());
            }
            Some(value) if is_placeholder(value) => {
                return Err(
                    "DeepSeek 模板的 experimental_bearer_token 仍是占位符，请先填入真实 API Key"
                        .into(),
                );
            }
            Some(_) => {}
            None => {
                let has_env_key = env_key.map(|v| !v.trim().is_empty()).unwrap_or(false);
                if !has_env_key {
                    return Err(
                        "DeepSeek 模板中没有可用的 API Key（experimental_bearer_token / env_key）"
                            .into(),
                    );
                }
            }
        }
    }

    Ok(model)
}

pub fn inspect_template(kind: ModelKind) -> TemplateInfo {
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
                model: parse_model(&text).unwrap_or_default(),
                warning: validate_template(kind, &text).err().unwrap_or_default(),
            },
        },
    }
}

pub fn current_model(configured: &str) -> Result<String, String> {
    let path = resolve_config_path(configured);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("读取 {} 失败：{}", path.display(), e))?;
    parse_model(&text).ok_or_else(|| format!("{} 中没有找到 model 字段", path.display()))
}

// ── 备份 / 写入 ─────────────────────────────────────────────────────────────

fn backup_config(path: &Path, backup_dir: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(backup_dir)
        .map_err(|e| format!("创建备份目录 {} 失败：{}", backup_dir.display(), e))?;

    let stamp = crate::local_timestamp();
    let mut dest = backup_dir.join(format!("config_{}.toml", stamp));
    let mut seq = 2;
    while dest.exists() {
        dest = backup_dir.join(format!("config_{}_{}.toml", stamp, seq));
        seq += 1;
    }

    std::fs::copy(path, &dest)
        .map_err(|e| format!("备份 {} 失败：{}", path.display(), e))?;
    Ok(dest)
}

/// 先写临时文件再改名，尽量避免写一半导致 config.toml 损坏
fn write_config(path: &Path, content: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建目录 {} 失败：{}", parent.display(), e))?;
    }

    let tmp = path.with_extension("toml.tmp-aicode");
    std::fs::write(&tmp, content)
        .map_err(|e| format!("写入 {} 失败：{}", tmp.display(), e))?;

    // ChatGPT 刚退出时个别系统还会短暂占用文件，重试几次再退回直接写入
    let mut last_err = String::new();
    for _ in 0..10 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = e.to_string();
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }

    std::fs::write(path, content).map_err(|e| {
        format!(
            "写入 {} 失败：{}（重命名失败：{}）",
            path.display(),
            e,
            last_err
        )
    })?;
    let _ = std::fs::remove_file(&tmp);
    Ok(())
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
    process_name: &str,
    app_id: &str,
    backup_dir: &Path,
    progress: &mut dyn FnMut(String),
) -> Outcome {
    let mut logger = Logger::new(progress);

    macro_rules! done {
        ($success:expr, $launch:expr, $model:expr) => {
            return Outcome {
                success: $success,
                launch_ok: $launch,
                model: $model,
                log: std::mem::take(&mut logger.lines),
            }
        };
    }

    logger.step(format!(
        "准备切换到 {} 模型（{}）",
        kind.label(),
        kind.template_file()
    ));

    let template = match resolve_template(kind) {
        Ok(path) => path,
        Err(e) => {
            logger.step(format!("❌ {}", e));
            done!(false, false, String::new());
        }
    };

    let content = match std::fs::read(&template) {
        Ok(content) => content,
        Err(e) => {
            logger.step(format!("❌ 读取模板 {} 失败：{}", template.display(), e));
            done!(false, false, String::new());
        }
    };

    let template_text = String::from_utf8_lossy(&content);
    let model = match validate_template(kind, &template_text) {
        Ok(model) => model,
        Err(e) => {
            logger.step(format!("❌ {}", e));
            done!(false, false, String::new());
        }
    };

    logger.step(format!("模型：{}", model));
    logger.step(format!("模板：{}", template.display()));

    let target = resolve_config_path(config_path);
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
    logger.step(format!("进程：{}，启动入口：{}", image, app));

    match std::fs::read_to_string(&target).ok().and_then(|t| parse_model(&t)) {
        Some(current) => logger.step(format!("当前生效模型：{}", current)),
        None => logger.step("当前 config.toml 不存在或没有 model 字段"),
    }

    #[cfg(not(windows))]
    {
        logger.step("❌ 关闭/拉起进程目前仅支持 Windows");
        done!(false, false, model);
    }

    // 1) 关闭 ChatGPT（含 codex.exe 等子进程）
    if let Err(e) = codex::stop_process(&image, &mut logger) {
        logger.step(format!("❌ {}", e));
        done!(false, false, model);
    }

    // 2) 目标已经就是模板内容时没必要重复写
    let already_same = std::fs::read(&target)
        .map(|current| current == content)
        .unwrap_or(false);
    if already_same {
        logger.step("config.toml 已是该模板内容，跳过备份与覆盖");
    } else {
        if target.exists() {
            match backup_config(&target, backup_dir) {
                Ok(backup) => logger.step(format!("已备份原文件 → {}", backup.display())),
                Err(e) => {
                    logger.step(format!("❌ {}", e));
                    logger.step("为避免无备份覆盖，本次已中止");
                    let launch_ok = relaunch(&app, &image, &mut logger);
                    done!(false, launch_ok, model);
                }
            }
        } else {
            logger.step("目标 config.toml 不存在，跳过备份");
        }

        if let Err(e) = write_config(&target, &content) {
            logger.step(format!("❌ {}", e));
            logger.step("正在重新拉起 ChatGPT（本次未改动 config.toml）…");
            let launch_ok = relaunch(&app, &image, &mut logger);
            done!(false, launch_ok, model);
        }

        match std::fs::read(&target) {
            Ok(written) if written == content => {
                logger.step("✅ config.toml 已覆盖并校验通过")
            }
            Ok(_) => {
                logger.step("❌ 回读校验失败：文件内容与模板不一致");
                let launch_ok = relaunch(&app, &image, &mut logger);
                done!(false, launch_ok, model);
            }
            Err(e) => {
                logger.step(format!("❌ 回读 {} 失败：{}", target.display(), e));
                let launch_ok = relaunch(&app, &image, &mut logger);
                done!(false, launch_ok, model);
            }
        }
    }

    // 3) 重新拉起 ChatGPT
    let launch_ok = match codex::start_app(&app, &image, &mut logger) {
        Ok(()) => {
            logger.step(format!("✅ 已使用 {} 模型启动 ChatGPT", kind.label()));
            true
        }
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

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("codex-model-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_model_only() {
        let text = "# model = \"commented-out\"\n\
                    model_provider = \"acc\"\n\
                    model = 'gpt-6.1-sol'\n\
                    [model_providers.acc]\n\
                    name = \"acc\"\n";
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
    fn rejects_gpt_template_without_model() {
        assert!(validate_template(ModelKind::Gpt, "[model_providers.acc]\nname = \"acc\"\n").is_err());
    }

    #[test]
    fn rejects_deepseek_placeholder_token() {
        let text = "model = \"deepseek-flash\"\n\
                    [model_providers.deepseek]\n\
                    experimental_bearer_token = \"<你的 DeepSeek API Key>\"\n";
        let err = validate_template(ModelKind::Deepseek, text).unwrap_err();
        assert!(err.contains("占位符"), "unexpected: {err}");
    }

    #[test]
    fn rejects_deepseek_without_token() {
        let text = "model = \"deepseek-flash\"\n[model_providers.deepseek]\nname = \"deepseek\"\n";
        assert!(validate_template(ModelKind::Deepseek, text).is_err());
    }

    #[test]
    fn accepts_deepseek_with_token() {
        let text = "model = \"deepseek-flash\"\n\
                    [model_providers.deepseek]\n\
                    experimental_bearer_token = \"sk-abcdef123456\"\n";
        assert_eq!(
            validate_template(ModelKind::Deepseek, text).unwrap(),
            "deepseek-flash"
        );
    }

    #[test]
    fn accepts_deepseek_with_env_key() {
        let text = "model = \"deepseek-flash\"\n\
                    [model_providers.deepseek]\n\
                    env_key = \"DEEPSEEK_API_KEY\"\n";
        assert!(validate_template(ModelKind::Deepseek, text).is_ok());
    }

    #[test]
    fn backs_up_and_writes_config() {
        let dir = temp_dir();
        let target = dir.join("config.toml");
        let backup_dir = dir.join("backup");
        std::fs::write(&target, "model = \"old\"\n").unwrap();

        let backup = backup_config(&target, &backup_dir).unwrap();
        assert!(backup.exists());
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "model = \"old\"\n");

        let new_content = b"model = \"new\"\n";
        write_config(&target, new_content).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), new_content);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn current_model_reads_file() {
        let dir = temp_dir();
        let target = dir.join("config.toml");
        std::fs::write(&target, "model = \"deepseek-flash\"\n").unwrap();
        let model = current_model(target.to_str().unwrap()).unwrap();
        assert_eq!(model, "deepseek-flash");
        assert!(current_model(dir.join("missing.toml").to_str().unwrap()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 手动验证：编译一个空转的假 ChatGPT.exe，验证 关闭 → 覆盖 config.toml → 拉起 链路。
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

        let template = resolve_template(ModelKind::Gpt).expect("缺少 GPT 模板");
        let target = dir.join("config.toml");
        std::fs::write(&target, "model = \"old\"\n").unwrap();

        let mut lines = Vec::new();
        let outcome = run_switch(
            ModelKind::Gpt,
            target.to_str().unwrap(),
            "FakeCodexModel.exe",
            exe.to_str().unwrap(),
            &dir.join("backup"),
            &mut |m| lines.push(m),
        );
        assert!(outcome.success, "执行失败：{:?}", outcome.log);
        assert!(outcome.launch_ok, "未能拉起假进程：{:?}", outcome.log);
        assert_eq!(
            std::fs::read(&target).unwrap(),
            std::fs::read(&template).unwrap(),
            "config.toml 与模板不一致"
        );
        assert!(
            std::fs::read_dir(dir.join("backup"))
                .unwrap()
                .next()
                .is_some(),
            "没有生成备份"
        );

        let _ = dummy.wait();
        let _ = Command::new("taskkill")
            .args(["/F", "/IM", "FakeCodexModel.exe"])
            .output();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
