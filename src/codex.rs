// Codex（ChatGPT 桌面版）换 Key：关闭进程 → 修改 ~/.codex/auth.json → 重新拉起
use serde_json::Value;
use crate::secure_store::{self, VaultKey};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use zeroize::{Zeroize, Zeroizing};
use std::ops::{Deref, DerefMut};

pub const DEFAULT_PROCESS_NAME: &str = "ChatGPT.exe";
pub const DEFAULT_APP_ID: &str = "OpenAI.Codex_2p2nqsd0c76g0!App";

/// 后台线程 → UI 的事件
pub enum Event {
    Log(String),
    Done(Outcome),
}

pub struct Outcome {
    /// 操作是否成功（换 Key：auth.json 已写成「替换为」的 key；仅重启：ChatGPT 已重新拉起）
    pub success: bool,
    /// ChatGPT 是否确认重新启动
    pub launch_ok: bool,
    /// 本次是否修改了 auth.json（仅重启为 false，此时也不会对调两个 key）
    pub key_changed: bool,
    /// 本次是否为「恢复备份」操作（不会对调 key）
    pub restored: bool,
    pub log: Vec<String>,
    pub old_used: String,
    pub new_used: String,
}

pub struct Request {
    pub auth_path: String,
    pub process_name: String,
    pub app_id: String,
    pub backup_dir: PathBuf,
    pub old_key: String,
    pub new_key: String,
    pub vault_key: VaultKey,
}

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

fn backup_auth(path: &Path, backup_dir: &Path, vault_key: &VaultKey) -> Result<PathBuf, String> {
    std::fs::create_dir_all(backup_dir)
        .map_err(|e| format!("创建备份目录 {} 失败：{}", backup_dir.display(), e))?;
    let dest = backup_dir.join(format!("{}_auth.json", crate::local_timestamp()));
    let bytes = Zeroizing::new(
        std::fs::read(path)
            .map_err(|e| format!("读取 {} 失败：{}", path.display(), e))?,
    );
    secure_store::write_encrypted(&dest, vault_key, &bytes)
        .map_err(|e| format!("加密备份 {} 失败：{}", path.display(), e))?;
    let warnings = prune_auth_backups(backup_dir);
    if !warnings.is_empty() {
        return Err(format!("已创建备份 {}，但旧备份清理失败：{}", dest.display(), warnings.join("；")));
    }
    Ok(dest)
}

pub(crate) fn prune_auth_backups(backup_dir: &Path) -> Vec<String> {
    crate::backup_retention::prune_timestamped_files(backup_dir, &["_auth.json".into()])
}

fn read_auth_backup(path: &Path, vault_key: &VaultKey) -> Result<Zeroizing<Vec<u8>>, String> {
    let bytes = Zeroizing::new(
        std::fs::read(path)
            .map_err(|e| format!("读取备份 {} 失败：{}", path.display(), e))?,
    );
    if secure_store::is_encrypted(&bytes) {
        vault_key.decrypt(&bytes)
    } else {
        Ok(bytes)
    }
}

fn read_auth_backup_key(path: &Path, vault_key: &VaultKey) -> Result<Zeroizing<String>, String> {
    let bytes = read_auth_backup(path, vault_key)?;
    let root = SensitiveJson(
        serde_json::from_slice(&bytes)
            .map_err(|error| format!("备份 {} 不是有效 JSON：{}", path.display(), error))?,
    );
    let key = find_key_in_json(&root.0)
        .ok_or_else(|| format!("备份 {} 里没有 OPENAI_API_KEY", path.display()))?;
    Ok(Zeroizing::new(key))
}

fn write_auth_bytes(path: &Path, content: &[u8]) -> Result<(), String> {
    // 先写临时文件再覆盖，尽量避免写一半的文件损坏 auth.json
    let tmp = path.with_extension("json.tmp-aicode");
    std::fs::write(&tmp, content)
        .map_err(|e| format!("写入 {} 失败：{}", tmp.display(), e))?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(_) => {
            // 个别文件系统不允许覆盖式重命名，退回直接写入
            let result = std::fs::write(path, content)
                .map_err(|e| format!("写入 {} 失败：{}", path.display(), e));
            let _ = std::fs::remove_file(&tmp);
            result
        }
    }
}

fn write_auth_json(path: &Path, value: &Value) -> Result<(), String> {
    let content = Zeroizing::new(
        serde_json::to_vec_pretty(value)
            .map_err(|e| format!("序列化 auth.json 失败：{}", e))?,
    );
    write_auth_bytes(path, &content)
}

/// 停机前预检：文件可解析、有 key 字段、与「当前 key」一致、可写，备份目录可用。
/// 任何一项不满足都必须在关闭 ChatGPT 之前退出。
fn ensure_dir_writable(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("备份目录不可用 {}：{}", dir.display(), e))?;
    let probe = dir.join(".write-test.tmp");
    std::fs::write(&probe, b"ok")
        .map_err(|e| format!("备份目录不可写 {}：{}", dir.display(), e))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

fn preflight(
    path: &Path,
    backup_dir: &Path,
    expected_key: &str,
    logger: &mut Logger,
) -> Result<(), String> {
    let root = read_auth_json(path)?;
    let current = Zeroizing::new(
        find_key_in_json(&root)
            .ok_or_else(|| format!("{} 中没有找到 OPENAI_API_KEY", path.display()))?,
    );
    if current.as_str() != expected_key {
        return Err(format!(
            "auth.json 当前 key（{}）与「当前 key」不一致，请先点「读取」再换",
            mask_key(&current)
        ));
    }

    match std::fs::OpenOptions::new().write(true).open(path) {
        Ok(_) => {}
        // ERROR_SHARING_VIOLATION(32)：ChatGPT 还占着文件，关掉后就会释放
        Err(e) if e.raw_os_error() == Some(32) => {
            logger.step("⚠ auth.json 正被占用，关闭 ChatGPT 后会释放，继续");
        }
        Err(e) => return Err(format!("auth.json 不可写：{}", e)),
    }

    ensure_dir_writable(backup_dir)?;

    logger.step("预检通过：auth.json 可解析、可写，备份目录可用");
    Ok(())
}

/// 把「替换为」的 key 写进 auth.json：先备份，替换后回读校验。
/// 写入或校验失败时会自动从备份回滚，避免留下半损坏的 auth.json。
fn apply_key_change(
    path: &Path,
    backup_dir: &Path,
    old_key: &str,
    new_key: &str,
    vault_key: &VaultKey,
    logger: &mut Logger,
) -> Result<(), String> {
    let mut root = read_auth_json(path)?;
    let current = Zeroizing::new(
        find_key_in_json(&root)
            .ok_or_else(|| "auth.json 中没有找到 OPENAI_API_KEY".to_string())?,
    );

    if current.as_str() == new_key {
        logger.step("auth.json 已经是「替换为」的 key，跳过写入");
        return Ok(());
    }
    if current.as_str() != old_key {
        // 预检后文件又被改动：宁可不写，也不覆盖一个未知的 key
        return Err(format!(
            "auth.json 当前 key（{}）与「当前 key」不一致，已中止（未写入）",
            mask_key(&current)
        ));
    }

    let backup = backup_auth(path, backup_dir, vault_key)?;
    logger.step(format!("已备份原文件 → {}", backup.display()));
    let original = std::fs::read(path).ok().map(Zeroizing::new);

    let result = (|| -> Result<(), String> {
        let replaced = replace_all_matches(&mut root, old_key, new_key);
        if replaced == 0 {
            if set_key_field(&mut root, new_key) {
                logger.step("没有与「当前 key」完全相同的值，已直接替换 OPENAI_API_KEY 字段");
            } else {
                return Err("auth.json 中没有可替换的 key 字段".to_string());
            }
        } else {
            logger.step(format!("已替换 {} 处 key", replaced));
        }

        write_auth_json(path, &root)?;
        let path_str = path.to_string_lossy().to_string();
        let written = read_current_key(&path_str)?;
        if written.as_str() != new_key {
            return Err("写入后回读校验失败：文件中的 key 与「替换为」的 key 不一致".to_string());
        }
        Ok(())
    })();

    if let Err(e) = result {
        let current = std::fs::read(path).ok().map(Zeroizing::new);
        let changed_on_disk = match (&original, &current) {
            (Some(orig), Some(current)) => current.as_slice() != orig.as_slice(),
            (Some(_), None) => true,
            _ => false,
        };
        if changed_on_disk {
            match original.as_deref().map(|bytes| write_auth_bytes(path, bytes)) {
                Some(Ok(())) => logger.step(format!("↩ 写入失败，已从内存原文回滚（加密备份：{}）", backup.display())),
                Some(Err(e2)) => logger.step(format!("⚠ 回滚失败（{}），原文件的加密备份位于 {}", e2, backup.display())),
                None => logger.step(format!("⚠ 无法读取回滚原文，原文件的加密备份位于 {}", backup.display())),
            }
        }
        return Err(e);
    }

    logger.step("✅ auth.json 已写入并校验通过");
    Ok(())
}

/// 列出备份目录里的 auth.json 备份，按文件名（时间戳）从旧到新排序。
pub fn list_backups(backup_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(backup_dir) else {
        return Vec::new();
    };
    let mut items: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map_or(false, |name| name.ends_with("_auth.json"))
        })
        .collect();
    items.sort();
    items
}

pub fn latest_backup(backup_dir: &Path) -> Option<PathBuf> {
    list_backups(backup_dir).pop()
}

/// 用备份文件覆盖 auth.json：先备份当前文件，再写入并回读校验。
fn restore_from_backup(
    backup: &Path,
    target: &Path,
    backup_dir: &Path,
    vault_key: &VaultKey,
    logger: &mut Logger,
) -> Result<(), String> {
    let bytes = read_auth_backup(backup, vault_key)?;
    let root = SensitiveJson(
        serde_json::from_slice(&bytes)
            .map_err(|e| format!("备份 {} 不是有效 JSON：{}", backup.display(), e))?,
    );
    let key = Zeroizing::new(
        find_key_in_json(&root.0)
            .ok_or_else(|| format!("备份 {} 里没有 OPENAI_API_KEY", backup.display()))?,
    );

    if target.exists() {
        let saved = backup_auth(target, backup_dir, vault_key)?;
        logger.step(format!("已备份当前 auth.json → {}", saved.display()));
    }

    write_auth_bytes(target, &bytes)?;
    let written = Zeroizing::new(read_current_key(&target.to_string_lossy())?);
    if written.as_str() != key.as_str() {
        return Err("恢复后回读校验失败：文件中的 key 与备份不一致".to_string());
    }
    logger.step(format!("✅ 已恢复备份，当前 key：{}", mask_key(&key)));
    Ok(())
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

// ── app-server（codex.exe app-server 子进程）─────────────────────────────────

/// 列出 `codex.exe … app-server …` 的 pid。
/// 只按镜像名会误伤用户自己开的 CLI，所以用命令行过滤。
///
/// 目前只在手动测试里使用，保留作为排障工具。
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn app_server_pids() -> Vec<u32> {
    let script = "Get-CimInstance Win32_Process -Filter \"Name='codex.exe'\" \
                  | Where-Object { $_.CommandLine -match 'app-server' } \
                  | ForEach-Object { $_.ProcessId }";
    let Some(out) = run_powershell(script) else {
        return Vec::new();
    };
    out.lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect()
}

/// 杀掉（全部）app-server 子进程，并等待 Electron 把它重新拉起。
///
/// 返回 `(旧 pid 列表, 新 pid, 耗时)`；超时未重拉则返回错误（此时 UI 很可能已经不可用，
/// 调用方应提示用户手动重启 ChatGPT）。
///
/// 目前只在手动测试里使用，保留作为排障工具。
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn restart_app_server(
    logger: &mut Logger,
) -> Result<(Vec<u32>, u32, Duration), String> {
    let old = app_server_pids();
    if old.is_empty() {
        return Err("未找到正在运行的 app-server 进程".to_string());
    }
    logger.step(format!("正在重启 app-server（pid {}）…", join_pids(&old)));

    for pid in &old {
        let _ = Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .hide_console()
            .output();
    }

    // 等待出现一个「不属于旧集合」的新 app-server
    let started = Instant::now();
    let deadline = started + Duration::from_secs(30);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(300));
        let now = app_server_pids();
        if let Some(fresh) = now.iter().find(|p| !old.contains(p)) {
            let elapsed = started.elapsed();
            logger.step(format!(
                "✅ app-server 已自动重启（新 pid {}，耗时 {:.1}s）",
                fresh,
                elapsed.as_secs_f32()
            ));
            return Ok((old, *fresh, elapsed));
        }
    }

    Err("30 秒内 app-server 没有被自动重启（UI 可能需要手动重开）".to_string())
}

#[cfg(windows)]
#[allow(dead_code)]
fn join_pids(pids: &[u32]) -> String {
    pids.iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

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

#[cfg(not(windows))]
pub(crate) fn stop_process(_image: &str, _logger: &mut Logger) -> Result<(), String> {
    Err("进程控制目前仅支持 Windows".to_string())
}

#[cfg(not(windows))]
pub(crate) fn start_app(_app: &str, _image: &str, _logger: &mut Logger) -> Result<(), String> {
    Err("进程控制目前仅支持 Windows".to_string())
}

// 非 Windows 没有进程快照能力。换 Key / 换模型的主流程会在「仅支持 Windows」处提前
// 返回，这里只提供同签名的空实现，保证 macOS/Linux 能编译通过。

#[cfg(not(windows))]
pub(crate) fn process_running(_image: &str) -> bool {
    false
}

#[cfg(not(windows))]
pub(crate) fn latest_process_start(_image: &str) -> Option<std::time::SystemTime> {
    None
}

// ── 主流程 ──────────────────────────────────────────────────────────────────

pub fn run_switch(req: &Request, progress: &mut dyn FnMut(String)) -> Outcome {
    let mut logger = Logger {
        progress,
        lines: Vec::new(),
    };
    let old_key = req.old_key.trim().to_string();
    let new_key = req.new_key.trim().to_string();
    let path = resolve_auth_path(&req.auth_path);
    let image = {
        let s = req.process_name.trim();
        if s.is_empty() { DEFAULT_PROCESS_NAME } else { s }
    }
    .to_string();
    let app = {
        let s = req.app_id.trim();
        if s.is_empty() { DEFAULT_APP_ID } else { s }
    }
    .to_string();

    macro_rules! done {
        ($success:expr, $launch:expr) => {
            return Outcome {
                success: $success,
                launch_ok: $launch,
                key_changed: true,
                restored: false,
                log: logger.lines,
                old_used: old_key.clone(),
                new_used: new_key.clone(),
            }
        };
    }

    if old_key.is_empty() {
        logger.step("❌ 「当前 key」为空，请先填写或点「读取」");
        done!(false, false);
    }
    if new_key.is_empty() {
        logger.step("❌ 「替换为 key」为空");
        done!(false, false);
    }
    if old_key == new_key {
        logger.step("❌ 「当前 key」与「替换为 key」相同，无需替换");
        done!(false, false);
    }
    if !path.exists() {
        logger.step(format!("❌ 未找到 {}", path.display()));
        done!(false, false);
    }

    logger.step(format!("目标文件：{}", path.display()));
    logger.step(format!("进程：{}，启动入口：{}", image, app));

    #[cfg(not(windows))]
    {
        logger.step("❌ 关闭/拉起进程目前仅支持 Windows");
        done!(false, false);
    }

    // 0) 预检：必须在关闭 ChatGPT 之前完成，避免白关一次
    if let Err(e) = preflight(&path, &req.backup_dir, &old_key, &mut logger) {
        logger.step(format!("❌ {}", e));
        logger.step("已中止：ChatGPT 未关闭，auth.json 未改动");
        done!(false, false);
    }

    // 1) 关闭 ChatGPT（含 codex.exe 等子进程）
    if let Err(e) = stop_process(&image, &mut logger) {
        logger.step(format!("❌ {}", e));
        done!(false, false);
    }

    // 2) 备份 + 替换 key
    if let Err(e) = apply_key_change(
        &path,
        &req.backup_dir,
        &old_key,
        &new_key,
        &req.vault_key,
        &mut logger,
    ) {
        logger.step(format!("❌ {}", e));
        logger.step("正在重新拉起 ChatGPT（本次未改动 key）…");
        let launch_ok = match start_app(&app, &image, &mut logger) {
            Ok(()) => true,
            Err(e2) => {
                logger.step(format!("⚠ 重新拉起失败：{}", e2));
                false
            }
        };
        done!(false, launch_ok);
    }

    // 3) 重新拉起 ChatGPT
    let launch_ok = match start_app(&app, &image, &mut logger) {
        Ok(()) => true,
        Err(e) => {
            logger.step(format!("⚠ {}", e));
            false
        }
    };

    done!(true, launch_ok);
}

/// 只重启：关闭 ChatGPT 后重新拉起，不读取、不修改 auth.json，也不动两个 key 档位
pub fn run_restart(
    process_name: &str,
    app_id: &str,
    progress: &mut dyn FnMut(String),
) -> Outcome {
    let mut logger = Logger {
        progress,
        lines: Vec::new(),
    };
    let image = {
        let s = process_name.trim();
        if s.is_empty() { DEFAULT_PROCESS_NAME } else { s }
    }
    .to_string();
    let app = {
        let s = app_id.trim();
        if s.is_empty() { DEFAULT_APP_ID } else { s }
    }
    .to_string();

    macro_rules! done {
        ($success:expr, $launch:expr) => {
            return Outcome {
                success: $success,
                launch_ok: $launch,
                key_changed: false,
                restored: false,
                log: logger.lines,
                old_used: String::new(),
                new_used: String::new(),
            }
        };
    }

    logger.step(format!("进程：{}，启动入口：{}", image, app));
    logger.step("本次只重启，不修改 auth.json，也不对调「当前 key / 替换为」");

    #[cfg(not(windows))]
    {
        logger.step("❌ 关闭/拉起进程目前仅支持 Windows");
        done!(false, false);
    }

    if let Err(e) = stop_process(&image, &mut logger) {
        logger.step(format!("❌ {}", e));
        done!(false, false);
    }

    match start_app(&app, &image, &mut logger) {
        Ok(()) => {
            logger.step("✅ 重启完成（auth.json 未改动）");
            done!(true, true);
        }
        Err(e) => {
            logger.step(format!("❌ {}", e));
            done!(false, false);
        }
    }
}

pub struct RestoreRequest {
    pub auth_path: String,
    pub process_name: String,
    pub app_id: String,
    pub backup_dir: PathBuf,
    pub backup_file: PathBuf,
    pub vault_key: VaultKey,
}

/// 恢复备份：校验备份 → 关闭 ChatGPT → 备份当前文件 → 覆盖 → 回读校验 → 重新拉起
pub fn run_restore(req: &RestoreRequest, progress: &mut dyn FnMut(String)) -> Outcome {
    let mut logger = Logger {
        progress,
        lines: Vec::new(),
    };
    let path = resolve_auth_path(&req.auth_path);
    let image = {
        let s = req.process_name.trim();
        if s.is_empty() { DEFAULT_PROCESS_NAME } else { s }
    }
    .to_string();
    let app = {
        let s = req.app_id.trim();
        if s.is_empty() { DEFAULT_APP_ID } else { s }
    }
    .to_string();

    macro_rules! done {
        ($success:expr, $launch:expr) => {
            return Outcome {
                success: $success,
                launch_ok: $launch,
                key_changed: false,
                restored: true,
                log: logger.lines,
                old_used: String::new(),
                new_used: String::new(),
            }
        };
    }

    logger.step(format!("准备恢复备份：{}", req.backup_file.display()));

    if !req.backup_file.is_file() {
        logger.step("❌ 备份文件不存在");
        done!(false, false);
    }
    if !path.exists() {
        logger.step(format!("❌ 未找到 {}", path.display()));
        done!(false, false);
    }

    // 先确认备份本身可用、备份目录可写，再动进程
    match read_auth_backup_key(&req.backup_file, &req.vault_key) {
        Ok(key) => logger.step(format!("备份中的 key：{}", mask_key(&key))),
        Err(_) => {
            logger.step("❌ 备份无法解析，或其中没有 OPENAI_API_KEY");
            done!(false, false);
        }
    }
    if let Err(e) = ensure_dir_writable(&req.backup_dir) {
        logger.step(format!("❌ {}", e));
        logger.step("已中止：ChatGPT 未关闭，auth.json 未改动");
        done!(false, false);
    }

    #[cfg(not(windows))]
    {
        logger.step("❌ 关闭/拉起进程目前仅支持 Windows");
        done!(false, false);
    }

    if let Err(e) = stop_process(&image, &mut logger) {
        logger.step(format!("❌ {}", e));
        done!(false, false);
    }

    if let Err(e) = restore_from_backup(
        &req.backup_file,
        &path,
        &req.backup_dir,
        &req.vault_key,
        &mut logger,
    ) {
        logger.step(format!("❌ {}", e));
        logger.step("正在重新拉起 ChatGPT…");
        let launch_ok = match start_app(&app, &image, &mut logger) {
            Ok(()) => true,
            Err(e2) => {
                logger.step(format!("⚠ 重新拉起失败：{}", e2));
                false
            }
        };
        done!(false, launch_ok);
    }

    let launch_ok = match start_app(&app, &image, &mut logger) {
        Ok(()) => true,
        Err(e) => {
            logger.step(format!("⚠ {}", e));
            false
        }
    };

    done!(true, launch_ok);
}

// ── 单元测试（不触碰真实 auth.json）────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("codex-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(windows)]
    #[test]
    fn parses_tasklist_csv_rows() {
        let text = "\"ChatGPT.exe\",\"1234\",\"Console\",\"1\",\"10,000 K\"\r\n\
                    \"ChatGPT.exe\",\"5678\",\"Console\",\"1\",\"9 K\"\r\n";
        assert_eq!(parse_tasklist_pids(text), vec![1234, 5678]);
    }

    #[cfg(windows)]
    #[test]
    fn ignores_tasklist_info_lines() {
        let text = "INFO: No tasks are running which match the specified criteria.\r\n";
        assert!(parse_tasklist_pids(text).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn parses_iso_time_to_epoch() {
        let t = parse_iso_time("1970-01-02T00:00:00.0000000Z").expect("应能解析");
        assert_eq!(
            t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
            86_400
        );
        assert!(parse_iso_time("garbage").is_none());
        assert!(parse_iso_time("").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn rejects_unsafe_image_names() {
        assert!(sanitize_image_name("ChatGPT.exe").is_ok());
        assert!(sanitize_image_name("Codex_v2.exe").is_ok());
        // 单引号会破坏 PowerShell 语句，必须拒绝
        assert!(sanitize_image_name("ChatGPT's.exe").is_err());
        assert!(sanitize_image_name("a; rm -rf").is_err());
        assert!(sanitize_image_name("   ").is_err());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "manual live test: kills the running app-server and waits for Electron to respawn it"]
    fn live_restart_app_server_probe() {
        let before = app_server_pids();
        println!("重启前 app-server pids: {before:?}");

        let mut sink = |m: String| println!("  | {m}");
        let result = {
            let mut logger = Logger::new(&mut sink);
            restart_app_server(&mut logger)
        };

        match result {
            Ok((old, new, elapsed)) => {
                println!("结果: 成功");
                println!("  旧 pids: {old:?}");
                println!("  新 pid : {new}");
                println!("  耗时   : {:?}", elapsed);
            }
            Err(e) => {
                println!("结果: 失败 -> {e}");
                println!("  重启后 pids: {:?}", app_server_pids());
            }
        }
    }

    #[test]
    fn finds_key_at_top_level() {
        let value: Value = serde_json::from_str(r#"{"OPENAI_API_KEY":"sk-old"}"#).unwrap();
        assert_eq!(find_key_in_json(&value).as_deref(), Some("sk-old"));
    }

    #[test]
    fn finds_nested_key() {
        let value: Value =
            serde_json::from_str(r#"{"tokens":{"OPENAI_API_KEY":"sk-nested"}}"#).unwrap();
        assert_eq!(find_key_in_json(&value).as_deref(), Some("sk-nested"));
    }

    #[test]
    fn replaces_exact_matches_only() {
        let mut value: Value = serde_json::from_str(
            r#"{"OPENAI_API_KEY":"sk-old","other":"sk-old","keep":"sk-older"}"#,
        )
        .unwrap();
        assert_eq!(replace_all_matches(&mut value, "sk-old", "sk-new"), 2);
        assert_eq!(value["other"], "sk-new");
        assert_eq!(value["keep"], "sk-older");
    }

    #[test]
    fn falls_back_to_key_field() {
        let mut value: Value =
            serde_json::from_str(r#"{"OPENAI_API_KEY":"sk-something-else"}"#).unwrap();
        assert_eq!(replace_all_matches(&mut value, "sk-old", "sk-new"), 0);
        assert!(set_key_field(&mut value, "sk-new"));
        assert_eq!(value["OPENAI_API_KEY"], "sk-new");
    }

    #[test]
    fn read_and_write_round_trip() {
        let dir = temp_dir();
        let path = dir.join("auth.json");
        std::fs::write(&path, "{\n  \"OPENAI_API_KEY\": \"sk-old\"\n}").unwrap();

        assert_eq!(read_current_key(path.to_str().unwrap()).unwrap().as_str(), "sk-old");

        let mut root = read_auth_json(&path).unwrap();
        replace_all_matches(&mut root, "sk-old", "sk-new");
        write_auth_json(&path, &root).unwrap();

        assert_eq!(read_current_key(path.to_str().unwrap()).unwrap().as_str(), "sk-new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn masks_keys() {
        assert_eq!(mask_key("sk-1234567890abcdef"), "sk-1234…cdef");
        assert_eq!(mask_key("short"), "*****");
    }

    #[test]
    fn preflight_rejects_broken_json() {
        let dir = temp_dir();
        let path = dir.join("auth.json");
        std::fs::write(&path, "{ not json").unwrap();
        let backup_dir = dir.join("backup");

        let mut lines = Vec::new();
        {
            let mut sink = |m: String| lines.push(m);
            let mut logger = Logger::new(&mut sink);
            let err = preflight(&path, &backup_dir, "sk-old", &mut logger).unwrap_err();
            assert!(err.contains("解析"), "unexpected: {err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preflight_rejects_missing_key() {
        let dir = temp_dir();
        let path = dir.join("auth.json");
        std::fs::write(&path, r#"{"tokens":{}}"#).unwrap();
        let backup_dir = dir.join("backup");

        let mut lines = Vec::new();
        {
            let mut sink = |m: String| lines.push(m);
            let mut logger = Logger::new(&mut sink);
            let err = preflight(&path, &backup_dir, "sk-old", &mut logger).unwrap_err();
            assert!(err.contains("OPENAI_API_KEY"), "unexpected: {err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preflight_rejects_key_mismatch() {
        let dir = temp_dir();
        let path = dir.join("auth.json");
        std::fs::write(&path, r#"{"OPENAI_API_KEY":"sk-other"}"#).unwrap();
        let backup_dir = dir.join("backup");

        let mut lines = Vec::new();
        {
            let mut sink = |m: String| lines.push(m);
            let mut logger = Logger::new(&mut sink);
            let err = preflight(&path, &backup_dir, "sk-old", &mut logger).unwrap_err();
            assert!(err.contains("不一致"), "unexpected: {err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preflight_accepts_valid_file() {
        let dir = temp_dir();
        let path = dir.join("auth.json");
        std::fs::write(&path, r#"{"OPENAI_API_KEY":"sk-old"}"#).unwrap();
        let backup_dir = dir.join("backup");

        let mut lines = Vec::new();
        {
            let mut sink = |m: String| lines.push(m);
            let mut logger = Logger::new(&mut sink);
            preflight(&path, &backup_dir, "sk-old", &mut logger).unwrap();
        }
        assert!(!backup_dir.join(".write-test.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restores_from_backup_and_saves_current() {
        let dir = temp_dir();
        let target = dir.join("auth.json");
        let backup_dir = dir.join("backup");
        std::fs::create_dir_all(&backup_dir).unwrap();
        let backup = backup_dir.join("20260101_000000_auth.json");
        std::fs::write(&target, r#"{"OPENAI_API_KEY":"sk-new"}"#).unwrap();
        std::fs::write(&backup, r#"{"OPENAI_API_KEY":"sk-old"}"#).unwrap();

        let mut lines = Vec::new();
        {
            let mut sink = |m: String| lines.push(m);
            let mut logger = Logger::new(&mut sink);
            let vault_key = VaultKey::create(
                "a sufficiently long passphrase",
                &dir.join(".vault"),
            )
            .unwrap();
            restore_from_backup(&backup, &target, &backup_dir, &vault_key, &mut logger).unwrap();
        }

        assert_eq!(read_current_key(target.to_str().unwrap()).unwrap().as_str(), "sk-old");
        // 覆盖前应先把当前文件另存一份
        let items = list_backups(&backup_dir);
        assert_eq!(items.len(), 2);
        assert!(items.contains(&backup));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_backups_are_encrypted_and_legacy_backups_still_restore() {
        let dir = temp_dir();
        let target = dir.join("auth.json");
        let backup_dir = dir.join("backup");
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(&target, r#"{"OPENAI_API_KEY":"sk-private"}"#).unwrap();
        let key = VaultKey::create("a sufficiently long passphrase", &dir.join(".vault"))
            .unwrap();

        let encrypted_backup = backup_auth(&target, &backup_dir, &key).unwrap();
        let ciphertext = std::fs::read(&encrypted_backup).unwrap();
        assert!(secure_store::is_encrypted(&ciphertext));
        assert!(!String::from_utf8_lossy(&ciphertext).contains("sk-private"));
        assert_eq!(
            read_auth_backup(&encrypted_backup, &key).unwrap().as_slice(),
            std::fs::read(&target).unwrap().as_slice()
        );

        let legacy = backup_dir.join("20260101_000000_auth.json");
        std::fs::write(&legacy, r#"{"OPENAI_API_KEY":"sk-legacy"}"#).unwrap();
        let mut log = Vec::new();
        restore_from_backup(&legacy, &target, &backup_dir, &key, &mut Logger::new(&mut |line| log.push(line))).unwrap();
        assert_eq!(read_current_key(target.to_str().unwrap()).unwrap().as_str(), "sk-legacy");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_backup_retention_keeps_latest_twenty() {
        let dir = temp_dir();
        let backup_dir = dir.join("backup");
        std::fs::create_dir_all(&backup_dir).unwrap();
        for day in 1..=crate::backup_retention::RETAIN_BACKUP_SETS + 2 {
            let stamp = format!("202601{day:02}_120000");
            std::fs::write(backup_dir.join(format!("{stamp}_auth.json")), b"backup").unwrap();
        }
        std::fs::write(backup_dir.join("notes.txt"), b"keep").unwrap();

        let warnings = prune_auth_backups(&backup_dir);

        assert!(warnings.is_empty());
        assert_eq!(list_backups(&backup_dir).len(), crate::backup_retention::RETAIN_BACKUP_SETS);
        assert!(backup_dir.join("notes.txt").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 手动验证：编译一个空转的假 ChatGPT.exe，验证关闭/重启链路。
    /// 运行：cargo test -- --ignored --nocapture
    #[cfg(windows)]
    #[test]
    #[ignore = "manual live test: spawns and kills a dummy process"]
    fn live_switch_with_dummy_process() {
        let dir = temp_dir();
        let exe = dir.join("FakeChatGPT.exe");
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
        assert!(process_running("FakeChatGPT.exe"), "假进程没有起来");

        let auth = dir.join("auth.json");
        std::fs::write(&auth, "{\n  \"OPENAI_API_KEY\": \"sk-old\"\n}").unwrap();

        let req = Request {
            auth_path: auth.to_string_lossy().to_string(),
            process_name: "FakeChatGPT.exe".to_string(),
            app_id: exe.to_string_lossy().to_string(),
            backup_dir: dir.join("backup"),
            old_key: "sk-old".to_string(),
            new_key: "sk-new".to_string(),
            vault_key: VaultKey::create(
                "a sufficiently long passphrase",
                &dir.join(".vault"),
            )
            .unwrap(),
        };

        let mut lines = Vec::new();
        let outcome = run_switch(&req, &mut |m| lines.push(m));
        assert!(outcome.success, "执行失败：{:?}", outcome.log);
        assert!(outcome.launch_ok, "未能拉起假进程：{:?}", outcome.log);
        assert_eq!(read_current_key(&req.auth_path).unwrap().as_str(), "sk-new");
        assert!(process_running("FakeChatGPT.exe"));

        // 仅重启：不换 key，auth.json 保持 sk-new
        let mut restart_log = Vec::new();
        let restarted =
            run_restart("FakeChatGPT.exe", &req.app_id, &mut |m| restart_log.push(m));
        assert!(restarted.success, "仅重启失败：{:?}", restarted.log);
        assert!(!restarted.key_changed);
        assert_eq!(read_current_key(&req.auth_path).unwrap().as_str(), "sk-new");

        let _ = dummy.wait();
        let _ = Command::new("taskkill")
            .args(["/F", "/IM", "FakeChatGPT.exe"])
            .output();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
