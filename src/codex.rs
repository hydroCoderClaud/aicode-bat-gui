// Codex（ChatGPT 桌面版）换 Key：关闭进程 → 修改 ~/.codex/auth.json → 重新拉起
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use zeroize::{Zeroize, Zeroizing};
use std::ops::{Deref, DerefMut};

pub const DEFAULT_PROCESS_NAME: &str = "ChatGPT.exe";
pub const DEFAULT_APP_ID: &str = "OpenAI.Codex_2p2nqsd0c76g0!App";

pub(crate) struct Logger<'a> {
    progress: &'a mut dyn FnMut(String),
    pub(crate) lines: Vec<String>,
}

impl<'a> Logger<'a> {
    pub(crate) fn new(progress: &'a mut dyn FnMut(String)) -> Self {
        Self {
            progress,
            lines: Vec::new(),
        }
    }

    pub(crate) fn step(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        (self.progress)(msg.clone());
        self.lines.push(msg);
    }
}

// ── 路径 / 默认值 ───────────────────────────────────────────────────────────

pub fn default_auth_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".codex")
        .join("auth.json")
}

pub fn resolve_auth_path(configured: &str) -> PathBuf {
    let configured = configured.trim();
    if configured.is_empty() {
        default_auth_path()
    } else {
        PathBuf::from(configured)
    }
}

/// 只显示首尾，避免在界面上完整暴露 key
pub fn mask_key(key: &str) -> String {
    let key = key.trim();
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 12 {
        return "*".repeat(chars.len().max(1));
    }
    let head: String = chars[..7].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{}…{}", head, tail)
}

// ── auth.json 读写 ──────────────────────────────────────────────────────────

fn is_api_key_field(name: &str) -> bool {
    name.eq_ignore_ascii_case("OPENAI_API_KEY") || name.eq_ignore_ascii_case("openai_api_key")
}

fn find_key_in_json(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if is_api_key_field(k) {
                    if let Some(s) = v.as_str() {
                        return Some(s.to_string());
                    }
                }
            }
            map.values().find_map(find_key_in_json)
        }
        Value::Array(items) => items.iter().find_map(find_key_in_json),
        _ => None,
    }
}

/// 递归把所有与 old_key 完全相同的字符串替换成 new_key，返回替换次数
fn replace_all_matches(value: &mut Value, old_key: &str, new_key: &str) -> usize {
    match value {
        Value::String(s) if s == old_key => {
            s.zeroize();
            *s = new_key.to_string();
            1
        }
        Value::Array(items) => items
            .iter_mut()
            .map(|v| replace_all_matches(v, old_key, new_key))
            .sum(),
        Value::Object(map) => map
            .values_mut()
            .map(|v| replace_all_matches(v, old_key, new_key))
            .sum(),
        _ => 0,
    }
}

/// 兜底：直接写入 OPENAI_API_KEY 字段（值为任意字符串时）
fn set_key_field(value: &mut Value, new_key: &str) -> bool {
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_api_key_field(k) {
                    if let Value::String(existing) = v {
                        existing.zeroize();
                        *existing = new_key.to_string();
                        return true;
                    }
                }
            }
            map.values_mut().any(|v| set_key_field(v, new_key))
        }
        Value::Array(items) => items.iter_mut().any(|v| set_key_field(v, new_key)),
        _ => false,
    }
}

struct SensitiveJson(Value);

impl Deref for SensitiveJson {
    type Target = Value;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for SensitiveJson {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for SensitiveJson {
    fn drop(&mut self) {
        zeroize_json_value(&mut self.0);
    }
}

fn zeroize_json_value(value: &mut Value) {
    match value {
        Value::String(text) => text.zeroize(),
        Value::Array(values) => {
            for value in values {
                zeroize_json_value(value);
            }
        }
        Value::Object(values) => {
            for (mut name, mut value) in std::mem::take(values) {
                name.zeroize();
                zeroize_json_value(&mut value);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn read_auth_json(path: &Path) -> Result<SensitiveJson, String> {
    let text = Zeroizing::new(
        std::fs::read_to_string(path)
            .map_err(|e| format!("读取 {} 失败：{}", path.display(), e))?,
    );
    serde_json::from_str(&text)
        .map(SensitiveJson)
        .map_err(|e| format!("解析 {} 失败：{}", path.display(), e))
}

pub(crate) fn updated_acc_auth(original: &str, selected: &str) -> Result<Option<String>, String> {
    let mut root = SensitiveJson(serde_json::from_str(original)
        .map_err(|error| format!("解析 auth.json 失败：{error}"))?);
    let old = find_key_in_json(&root).map(Zeroizing::new)
        .ok_or("auth.json 中没有找到 OPENAI_API_KEY")?;
    if old.as_str() == selected {
        return Ok(None);
    }
    if old.is_empty() {
        set_key_field(&mut root, selected);
    } else {
        replace_all_matches(&mut root, &old, selected);
    }
    serde_json::to_string_pretty(&*root).map(Some)
        .map_err(|error| format!("序列化 auth.json 失败：{error}"))
}

#[cfg(test)]
pub(crate) fn auth_key_from_text(text: &str) -> Result<Zeroizing<String>, String> {
    let root = SensitiveJson(serde_json::from_str(text)
        .map_err(|error| format!("解析 auth.json 失败：{error}"))?);
    find_key_in_json(&root)
        .map(Zeroizing::new)
        .ok_or_else(|| "auth.json 中没有找到 OPENAI_API_KEY".to_string())
}

pub fn read_current_key(configured: &str) -> Result<Zeroizing<String>, String> {
    let path = resolve_auth_path(configured);
    if !path.exists() {
        return Err(format!("未找到 {}", path.display()));
    }
    let root = read_auth_json(&path)?;
    find_key_in_json(&root)
        .map(Zeroizing::new)
        .ok_or_else(|| format!("{} 中没有找到 OPENAI_API_KEY", path.display()))
}

// ── 进程控制（Windows）──────────────────────────────────────────────────────

/// 以「无控制台窗口」方式启动子进程。
/// 本程序是 GUI 子系统（`windows_subsystem = "windows"`），调用 taskkill / tasklist /
/// powershell 等控制台程序时，默认会为每个子进程弹出一个 CMD 黑框——关闭 ChatGPT 时
/// 会连续闪很多个窗口。加 CREATE_NO_WINDOW 后完全隐藏。
#[cfg(windows)]
trait HideConsole {
    fn hide_console(&mut self) -> &mut Self;
}

#[cfg(windows)]
impl HideConsole for Command {
    fn hide_console(&mut self) -> &mut Self {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        self.creation_flags(CREATE_NO_WINDOW)
    }
}

// Win32 进程快照：判断「进程是否存在」只需要毫秒级，不能用 PowerShell。
#[cfg(windows)]
mod win_proc {
    #[repr(C)]
    pub struct ProcessEntry32W {
        pub dw_size: u32,
        pub cnt_usage: u32,
        pub th32_process_id: u32,
        pub th32_default_heap_id: usize,
        pub th32_module_id: u32,
        pub cnt_threads: u32,
        pub th32_parent_process_id: u32,
        pub pc_pri_class_base: i32,
        pub dw_flags: u32,
        pub sz_exe_file: [u16; 260],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(dwflags: u32, th32processid: u32) -> isize;
        fn Process32FirstW(snapshot: isize, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: isize, entry: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(handle: isize) -> i32;
    }

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;

    /// 列出指定镜像名的所有 pid；失败返回 None，由调用方回退到 tasklist。
    pub fn pids(image: &str) -> Option<Vec<u32>> {
        let mut out = Vec::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == 0 || snap == -1 {
                return None;
            }
            let mut entry: ProcessEntry32W = std::mem::zeroed();
            entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
            let mut ok = Process32FirstW(snap, &mut entry) != 0;
            while ok {
                let len = entry
                    .sz_exe_file
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.sz_exe_file.len());
                let exe = String::from_utf16_lossy(&entry.sz_exe_file[..len]);
                if exe.eq_ignore_ascii_case(image) {
                    out.push(entry.th32_process_id);
                }
                ok = Process32NextW(snap, &mut entry) != 0;
            }
            CloseHandle(snap);
        }
        Some(out)
    }
}

#[cfg(windows)]
pub(crate) fn process_running(image: &str) -> bool {
    // 快路径：Win32 快照，微秒级，适合放在轮询里
    if let Some(pids) = win_proc::pids(image) {
        return !pids.is_empty();
    }
    // 兜底：快照不可用时才走 tasklist（仍不启 PowerShell）
    match Command::new("tasklist")
        .args(["/FI", &format!("IMAGENAME eq {}", image), "/FO", "CSV", "/NH"])
        .hide_console()
        .output()
    {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .to_lowercase()
            .contains(&image.to_lowercase()),
        Err(_) => false,
    }
}

/// 镜像名校验：只允许常见字符，避免拼进 PowerShell 时被注入。
#[cfg(windows)]
fn sanitize_image_name(image: &str) -> Result<String, String> {
    let s = image.trim();
    if s.is_empty() {
        return Err("进程名不能为空".to_string());
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(format!("进程名包含不支持的字符：{}", s));
    }
    Ok(s.to_string())
}

/// 返回该镜像名下所有进程的 (pid, 启动时间)。
/// 用启动时间来区分「旧实例」和「系统自动拉起的新实例」。
/// 注意：会启动一次 PowerShell 取启动时间，只应在切换收尾时调用一次，
/// 不能放进轮询（轮询请用 process_running）。
#[cfg(windows)]
pub(crate) fn process_pids(image: &str) -> Result<Vec<(u32, Option<std::time::SystemTime>)>, String> {
    use std::collections::HashMap;

    let image = sanitize_image_name(image)?;

    let filter = format!("IMAGENAME eq {}", image);
    let out = Command::new("tasklist")
        .args(["/FI", &filter, "/FO", "CSV", "/NH"])
        .hide_console()
        .output()
        .map_err(|e| format!("执行 tasklist 失败：{}", e))?;
    let text = String::from_utf8_lossy(&out.stdout);

    let pids = parse_tasklist_pids(&text);
    if pids.is_empty() {
        return Ok(Vec::new());
    }

    // 拿启动时间：用 PowerShell（wmic 在新系统已被移除）
    let mut starts: HashMap<u32, Option<std::time::SystemTime>> = HashMap::new();
    let name = image
        .strip_suffix(".exe")
        .or_else(|| image.strip_suffix(".EXE"))
        .unwrap_or(&image);
    let ps_cmd = format!(
        "Get-Process -Name '{}' -ErrorAction SilentlyContinue | ForEach-Object {{ \
         $_.Id.ToString() + '|' + $_.StartTime.ToUniversalTime().ToString('o') }}",
        name
    );
    // 写成临时脚本再 -File 执行，避免 -Command 的引号转义问题
    if let Some(out) = run_powershell(&ps_cmd) {
        for line in out.lines() {
            let Some((pid_s, iso)) = line.trim().split_once('|') else {
                continue;
            };
            if let Ok(pid) = pid_s.trim().parse::<u32>() {
                starts.insert(pid, parse_iso_time(iso.trim()));
            }
        }
    }

    let result = pids
        .into_iter()
        .map(|pid| (pid, starts.get(&pid).copied().flatten()))
        .collect();
    Ok(result)
}

/// 解析 `tasklist /FO CSV /NH` 的输出，取出 pid。
/// 单独拆出来便于单元测试；无匹配时 tasklist 会输出 INFO 行，这里自然忽略。
#[cfg(windows)]
fn parse_tasklist_pids(text: &str) -> Vec<u32> {
    let mut pids = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('"') {
            continue;
        }
        // CSV： "img","pid","session","sess#","mem"
        let cols: Vec<&str> = line.split("\",\"").collect();
        if cols.len() < 2 {
            continue;
        }
        if let Ok(pid) = cols[1].trim_matches('"').parse::<u32>() {
            pids.push(pid);
        }
    }
    pids
}

/// 解析 PowerShell `ToString('o')` 的时间，形如 2026-12-11T00:06:17.1234567Z
#[cfg(windows)]
fn parse_iso_time(raw: &str) -> Option<std::time::SystemTime> {
    let raw = raw.trim().trim_end_matches('Z');
    let (date, time) = raw.split_once('T')?;
    let mut dp = date.split('-');
    let y: i64 = dp.next()?.parse().ok()?;
    let mo: i64 = dp.next()?.parse().ok()?;
    let d: i64 = dp.next()?.parse().ok()?;
    let mut tp = time.split(':');
    let h: i64 = tp.next()?.parse().ok()?;
    let mi: i64 = tp.next()?.parse().ok()?;
    let sec_part = tp.next()?;
    let s: i64 = sec_part.split('.').next()?.parse().ok()?;

    let secs = days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + s;
    if secs < 0 {
        return None;
    }
    Some(std::time::UNIX_EPOCH + Duration::from_secs(secs as u64))
}

#[cfg(windows)]
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// 关闭进程，并确认它「持续」消失一段时间。
///
/// ChatGPT 是 AppX 应用，被结束后 Windows 可能自动把它拉起来（读到的还是旧配置），
/// 所以必须等进程稳定消失后再返回，否则后续写入与重启会与自动拉起的实例打架。
#[cfg(windows)]
pub(crate) fn stop_process(image: &str, logger: &mut Logger) -> Result<(), String> {
    if !process_running(image) {
        logger.step(format!("{} 未在运行，跳过关闭", image));
        return Ok(());
    }

    logger.step(format!("正在关闭 {} 及其子进程…", image));
    // 先温和关闭（WM_CLOSE），让程序自己收尾
    let _ = Command::new("taskkill")
        .args(["/IM", image, "/T"])
        .hide_console()
        .output();
    if wait_gone_stable(image, Duration::from_secs(6), Duration::from_millis(600)) {
        logger.step("✅ ChatGPT 已退出");
        return Ok(());
    }

    logger.step("温和关闭超时，改为强制结束…");
    let out = Command::new("taskkill")
        .args(["/F", "/T", "/IM", image])
        .hide_console()
        .output()
        .map_err(|e| format!("执行 taskkill 失败：{}", e))?;

    if wait_gone_stable(image, Duration::from_secs(8), Duration::from_millis(800)) {
        logger.step("✅ ChatGPT 已强制退出");
        return Ok(());
    }

    let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if detail.is_empty() {
        Err(format!("{} 仍在运行或被系统自动重新拉起，无法安全修改配置", image))
    } else {
        Err(format!("{} 仍在运行：{}", image, detail))
    }
}

/// 执行一段 PowerShell 并返回 stdout；脚本写入临时文件后用 -File 执行，
/// 避免 -Command 对引号/特殊字符的转义坑。
#[cfg(windows)]
fn run_powershell(script: &str) -> Option<String> {
    use std::io::Write;

    let path = std::env::temp_dir().join(format!("aicode-probe-{}.ps1", uuid::Uuid::new_v4()));
    {
        let mut f = std::fs::File::create(&path).ok()?;
        // PowerShell 需要 UTF-8 BOM 才能正确识别中文/路径
        f.write_all(b"\xEF\xBB\xBF").ok()?;
        f.write_all(script.as_bytes()).ok()?;
    }
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&path)
        .hide_console()
        .output()
        .ok();
    let _ = std::fs::remove_file(&path);
    let out = out?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// 最近一次启动的主进程时间（用于确认新进程读过新配置）
#[cfg(windows)]
pub(crate) fn latest_process_start(image: &str) -> Option<std::time::SystemTime> {
    process_pids(image)
        .ok()?
        .into_iter()
        .filter_map(|(_, t)| t)
        .max()
}

// ── 进程退出确认 ────────────────────────────────────────────────────────────

/// 在 `total` 时间内，要求进程「连续 `stable` 时长都不存在」才算真的退出。
#[cfg(windows)]
fn wait_gone_stable(image: &str, total: Duration, stable: Duration) -> bool {
    let deadline = Instant::now() + total;
    let mut gone_since: Option<Instant> = None;
    while Instant::now() < deadline {
        if process_running(image) {
            gone_since = None;
            // 发现又被拉起来了：再杀一次
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/IM", image])
                .hide_console()
                .output();
            std::thread::sleep(Duration::from_millis(250));
            continue;
        }
        let since = *gone_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= stable {
            return true;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    !process_running(image)
}

#[cfg(windows)]
pub(crate) fn start_app(app: &str, image: &str, logger: &mut Logger) -> Result<(), String> {
    logger.step("正在拉起 ChatGPT…");
    let is_exe = app.to_lowercase().ends_with(".exe") && Path::new(app).is_file();
    if is_exe {
        Command::new(app)
            .spawn()
            .map_err(|e| format!("启动 {} 失败：{}", app, e))?;
    } else {
        let aumid = if app.is_empty() { DEFAULT_APP_ID } else { app };
        let target = format!("shell:AppsFolder\\{}", aumid);
        Command::new("explorer")
            .arg(&target)
            .spawn()
            .map_err(|e| format!("调用 explorer 启动 ChatGPT 失败：{}", e))?;
    }

    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if process_running(image) {
            logger.step("✅ ChatGPT 已启动");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Err("已发出启动命令，但 30 秒内未检测到 ChatGPT 进程".to_string())
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn stop_process(_image: &str, _logger: &mut Logger) -> Result<(), String> {
    Err("进程控制目前仅支持 Windows".to_string())
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn start_app(_app: &str, _image: &str, _logger: &mut Logger) -> Result<(), String> {
    Err("进程控制目前仅支持 Windows".to_string())
}

// 非 Windows 没有进程快照能力。换 Key / 换模型的主流程会在「仅支持 Windows」处提前
// 返回，这里只提供同签名的空实现，保证 macOS/Linux 能编译通过。

#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn process_running(_image: &str) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn mac_processes(image: &str) -> Result<Vec<u32>, String> {
    let image = if image == DEFAULT_PROCESS_NAME { "Codex" } else { image };
    let mut pattern = String::new();
    for ch in image.chars() {
        if matches!(ch, '.' | '[' | ']' | '\\' | '*' | '+' | '?' | '(' | ')' | '{' | '}' | '|' | '^' | '$') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    let output = std::process::Command::new("/usr/bin/pgrep")
        .args(["-x", "-u", &mac_uid()?, "--", &pattern])
        .output().map_err(|error| error.to_string())?;
    match output.status.code() {
        Some(0) => String::from_utf8_lossy(&output.stdout).lines()
            .filter(|pid| *pid != std::process::id().to_string())
            .map(|pid| pid.parse().map_err(|_| "无法读取 Codex 进程 ID".into())).collect(),
        Some(1) => Ok(Vec::new()),
        _ => Err("无法检查 Codex 进程".into()),
    }
}

#[cfg(target_os = "macos")]
fn mac_uid() -> Result<String, String> {
    let output = std::process::Command::new("/usr/bin/id").arg("-u").output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err("无法读取当前 macOS 用户 ID".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().into())
}

#[cfg(target_os = "macos")]
pub(crate) fn process_running(image: &str) -> bool {
    mac_processes(image).is_ok_and(|pids| !pids.is_empty())
}

#[cfg(target_os = "macos")]
pub(crate) fn stop_process(image: &str, logger: &mut Logger) -> Result<(), String> {
    let pids = mac_processes(image)?;
    if pids.is_empty() {
        return Ok(());
    }
    logger.step("正在关闭 Codex");
    for pid in pids {
        let result = std::process::Command::new("/bin/kill").args(["-TERM", &pid.to_string()])
            .status().map_err(|error| error.to_string())?;
        if !result.success() && mac_processes(image)?.contains(&pid) {
            return Err("无法关闭 Codex".into());
        }
    }
    for _ in 0..40 {
        if mac_processes(image)?.is_empty() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Err("等待 Codex 退出超时".into())
}

#[cfg(target_os = "macos")]
pub(crate) fn start_app(app: &str, image: &str, _logger: &mut Logger) -> Result<(), String> {
    let app = if app == DEFAULT_APP_ID { "Codex" } else { app };
    let status = std::process::Command::new("/usr/bin/open").args(["-a", app])
        .status().map_err(|error| error.to_string())?;
    if !status.success() {
        return Err("macOS 无法打开 Codex".into());
    }
    for _ in 0..60 {
        if !mac_processes(image)?.is_empty() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Err("等待 Codex 启动超时".into())
}

#[cfg(not(windows))]
pub(crate) fn latest_process_start(_image: &str) -> Option<std::time::SystemTime> {
    None
}

// ── 主流程 ──────────────────────────────────────────────────────────────────

// ── 单元测试（不触碰真实 auth.json）────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_keys() {
        assert_eq!(mask_key("sk-1234567890abcd").len() > 0, true);
        assert_eq!(mask_key("short"), "*****");
        assert!(!mask_key("sk-1234567890abcd").contains("567890"));
    }

    #[test]
    fn updated_acc_auth_replaces_key_and_preserves_other_fields() {
        let original = r#"{"OPENAI_API_KEY":"sk-old","nested":{"other":"keep"}}"#;
        let updated = updated_acc_auth(original, "sk-new").unwrap().unwrap();
        let value: Value = serde_json::from_str(&updated).unwrap();
        assert_eq!(value["OPENAI_API_KEY"], "sk-new");
        assert_eq!(value["nested"]["other"], "keep");
        assert!(updated_acc_auth(&updated, "sk-new").unwrap().is_none());
        assert_eq!(auth_key_from_text(&updated).unwrap().as_str(), "sk-new");
        assert!(auth_key_from_text("{}").is_err());
    }

    #[test]
    fn read_current_key_reads_real_file_and_reports_missing() {
        let dir = std::env::temp_dir().join(format!("codex-auth-read-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.json");
        assert!(read_current_key(path.to_str().unwrap()).is_err());
        std::fs::write(&path, r#"{"OPENAI_API_KEY":"sk-file-test"}"#).unwrap();
        assert_eq!(read_current_key(path.to_str().unwrap()).unwrap().as_str(), "sk-file-test");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn image_name_validation_blocks_injection() {
        assert!(sanitize_image_name("ChatGPT.exe").is_ok());
        assert!(sanitize_image_name("foo & whoami").is_err());
        assert_eq!(parse_tasklist_pids(r#""ChatGPT.exe","1234","Console","1","50,000 K""#), vec![1234]);
    }
}
