#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod codex;
mod codex_model;
mod codex_threads;
mod ui_theme;
mod config;
mod keychain;
mod launcher;
mod secure_store;
mod backup_retention;

use eframe::egui;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use zeroize::Zeroize;
#[cfg(any(windows, target_os = "macos"))]
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
#[cfg(target_os = "macos")]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(target_os = "macos")]
use std::thread;

// ── Win32 FFI：用于隐藏/显示窗口 ────────────────────────────────────────────
#[cfg(windows)]
extern "system" {
    fn FindWindowW(class: *const u16, title: *const u16) -> isize;
    fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
    fn SetForegroundWindow(hwnd: isize) -> i32;
    fn CreateMutexW(attrs: *const u8, owner: i32, name: *const u16) -> isize;
    fn GetLastError() -> u32;
}
#[cfg(windows)]
#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteW(
        hwnd: isize,
        op: *const u16,
        file: *const u16,
        params: *const u16,
        dir: *const u16,
        show: i32,
    ) -> isize;
}
#[cfg(windows)]
const SW_HIDE: i32 = 0;
#[cfg(windows)]
const SW_SHOW: i32 = 5;
#[cfg(windows)]
const ERROR_ALREADY_EXISTS: u32 = 183;

/// 应用对外显示名称：窗口标题、任务栏、托盘提示、顶栏品牌。
///
/// 单实例唤醒靠 `FindWindowW(null, 标题)` 找本进程窗口，所以窗口标题与这里
/// 必须保持一致 —— 全部引用这一个常量，避免改名时漏改导致重复启动无法唤醒。
const APP_NAME: &str = "zysAITools";

/// 数据目录名：`%AppData%/`（Windows）或 `~/Library/Application Support/`（macOS）下。
const DATA_DIR_NAME: &str = "zysAITools";

/// 曾用目录名（按顺序尝试）。启动时若新目录不存在，则把第一个存在的旧目录整目录迁移过来。
const LEGACY_DATA_DIR_NAMES: [&str; 2] = ["zysAI1Tools", "aicode-bat-gui"];

// ── 入口 ─────────────────────────────────────────────────────────────────────

fn main() -> eframe::Result {
    #[cfg(target_os = "macos")]
    let _single_instance = match ensure_macos_single_instance() {
        Ok(Some(guard)) => Some(guard),
        Ok(None) => return Ok(()),
        Err(e) => {
            eprintln!("single-instance init failed: {}", e);
            None
        }
    };

    // 单实例检测：用命名 Mutex 确保只有一个实例运行
    #[cfg(windows)]
    {
        let name: Vec<u16> = "Global\\zysAITools-single-instance\0".encode_utf16().collect();
        unsafe {
            let _handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if GetLastError() == ERROR_ALREADY_EXISTS {
                // 已有实例运行：将右键目录写入临时文件，激活窗口后退出
                signal_existing_instance();
                let title: Vec<u16> = format!("{}\0", APP_NAME).encode_utf16().collect();
                let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
                if hwnd != 0 {
                    ShowWindow(hwnd, SW_SHOW);
                    SetForegroundWindow(hwnd);
                }
                std::process::exit(0);
            }
            // _handle 故意不关闭，进程结束时自动释放
        }
    }

    // 加载窗口图标
    let icon_data = image::load_from_memory(include_bytes!("../assets/app.ico"))
        .map(|img| {
            let rgba = img.to_rgba8();
            let (w, h) = (rgba.width(), rgba.height());
            egui::IconData { rgba: rgba.into_raw(), width: w, height: h }
        })
        .ok();

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(APP_NAME)
        .with_inner_size([1180.0, 820.0])
        .with_min_inner_size([960.0, 600.0]);
    if let Some(icon) = icon_data {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(|cc| {
            ui_theme::install_fonts(&cc.egui_ctx);
            Ok(Box::new(LauncherApp::new()))
        }),
    )
}

// ── 应用状态 ──────────────────────────────────────────────────────────────────

#[derive(Clone, PartialEq)]
enum CodexConfirm {
    Switch,
    Restart,
    Restore,
    Model(codex_model::ModelKind),
    /// 还原到某一次「换模型」之前的配置
    ModelRestore(String),
}

#[derive(Clone, Copy, PartialEq)]
enum AppTab {
    ConfigManager,
    Keychain,
    Codex,
    CodexModel,
}

/// 「Codex 换模型」页签开关。
///
/// 现在的实现已改为**合并写入**：只改 model / model_provider / model_catalog_json /
/// [model_providers.deepseek]，其余配置原样保留；每次切换前会把 config.toml、models.json、
/// auth.json 一起备份到 <程序目录>/backup/codex_model/<时间戳>/，并在页面里提供还原入口。
const ENABLE_CODEX_MODEL: bool = true;

struct LauncherApp {
    active_tab:     AppTab,
    config_mgr:     config::ConfigManager,
    selected_id:    String,
    form:           Option<EditForm>,
    status:         String,
    dark_mode:      bool,
    pending_delete: bool,
    config_search:  String,  // 配置列表搜索框
    /// 首帧是否已按屏幕可用空间调整过窗口大小与位置
    window_fitted:  bool,
    // 系统托盘
    #[cfg(any(windows, target_os = "macos"))]
    tray_icon:      Option<tray_icon::TrayIcon>,
    #[cfg(windows)]
    hwnd:           isize,
    #[cfg(target_os = "macos")]
    tray_initialized: bool,
    #[cfg(any(windows, target_os = "macos"))]
    tray_quit:      Arc<AtomicBool>,
    #[cfg(any(windows, target_os = "macos"))]
    tray_switch_tab: Arc<AtomicU8>,  // 0=无, 1=密码助手, 2=换 Key, 3=换模型
    // 密码助手
    keychain_mgr:       keychain::KeychainManager,
    kc_selected_id:     String,
    kc_search:          String,
    kc_edit_form:       Option<KcEditForm>,
    kc_filter_tag:      String,
    kc_visible_fields:  HashSet<usize>,
    kc_pending_delete:  bool,
    vault_meta_path:    std::path::PathBuf,
    vault_key:          Option<secure_store::VaultKey>,
    vault_last_activity: std::time::Instant,
    vault_window_hidden: bool,
    vault_password:     String,
    vault_password_confirm: String,
    vault_password_visible: bool,
    vault_error:        String,
    vault_setup_required: bool,
    vault_metadata_missing: bool,
    vault_can_recreate_metadata: bool,
    export_path:        Option<std::path::PathBuf>,
    export_password:    String,
    export_password_confirm: String,
    export_error:       String,
    import_path:        Option<std::path::PathBuf>,
    import_password:    String,
    import_error:       String,
    pending_import:     Option<VaultTransferPackage>,
    // Codex 换 Key
    codex_running:          bool,
    codex_rx:               Option<std::sync::mpsc::Receiver<codex::Event>>,
    codex_log:              Vec<String>,
    codex_keys_visible:     bool,
    codex_auto_loaded:      bool,
    codex_current_key:      String,
    codex_current_key_err:  String,
    codex_confirm:          Option<CodexConfirm>,
    codex_history_input:    String,
    codex_history_source_input: String,
    codex_history_revealed: HashSet<String>,
    codex_history_edit:     Option<CodexHistoryEdit>,
    // Codex 换模型
    codex_model_running:     bool,
    codex_model_rx:          Option<std::sync::mpsc::Receiver<codex_model::Event>>,
    codex_model_log:         Vec<String>,
    codex_model_auto_loaded: bool,
    codex_deepseek_key:        String,
    codex_deepseek_key_visible: bool,
    codex_deepseek_key_loaded: bool,
    codex_model_current:     String,
    codex_model_current_err: String,
    codex_model_templates:   Vec<codex_model::TemplateInfo>,
    /// 已缓存的切换前快照列表（避免每帧读目录与 meta.json）
    codex_model_snapshots:   Vec<codex_model::Snapshot>,
    /// 当前配置已处于哪个端点（用于禁用重复切换；None = 都不是）
    codex_model_active:      Option<codex_model::ModelKind>,
    /// 与当前端点不一致、可随下次切换一并迁移的旧会话
    codex_thread_candidates: Vec<codex_threads::ThreadEntry>,
    /// 用户勾选要迁移的会话 id
    codex_thread_selected:   std::collections::HashSet<String>,
    /// provider 过滤器（空 = 全部）
    codex_thread_filter:     String,
    /// 按工程/标题搜索
    codex_thread_query:      String,
    /// 迁移目标端点（None = 自动取当前端点的另一端）
    codex_thread_target:     Option<codex_model::ModelKind>,
    /// 工程过滤（空 = 全部）
    codex_thread_project:    String,
    /// 列表分页（每页 10 行）
    codex_thread_page:       usize,
}

impl Drop for LauncherApp {
    fn drop(&mut self) {
        self.vault_password.zeroize();
        self.vault_password_confirm.zeroize();
        self.export_password.zeroize();
        self.export_password_confirm.zeroize();
        self.import_password.zeroize();
        self.codex_deepseek_key.zeroize();
        self.codex_current_key.zeroize();
        self.codex_history_input.zeroize();
        self.codex_history_source_input.zeroize();
        self.config_mgr.data.global.codex_old_key.zeroize();
        self.config_mgr.data.global.codex_new_key.zeroize();
        self.config_mgr.data.global.codex_deepseek_key.zeroize();
        for entry in &mut self.config_mgr.data.global.codex_key_history {
            entry.key.zeroize();
        }
        for config in &mut self.config_mgr.data.configs {
            config.key.zeroize();
            for value in config.extra_env.values_mut() {
                value.zeroize();
            }
        }
        for entry in &mut self.keychain_mgr.data.entries {
            for (name, value) in &mut entry.fields {
                name.zeroize();
                value.zeroize();
            }
        }
        if let Some(form) = &mut self.form {
            form.key.zeroize();
            form.extra_env_text.zeroize();
        }
        if let Some(form) = &mut self.kc_edit_form {
            for (name, value) in &mut form.fields {
                name.zeroize();
                value.zeroize();
            }
        }
        if let Some(edit) = &mut self.codex_history_edit {
            edit.key.zeroize();
        }
        if let Some(bundle) = &mut self.pending_import {
            bundle.config_json.zeroize();
            bundle.keychain_json.zeroize();
        }
    }
}

#[derive(Clone, Default)]
struct EditForm {
    id:             String,
    name:           String,
    description:    String,
    tool:           String,
    base_url:       String,
    key:            String,
    key_visible:    bool,
    key_type:       String,   // "auth_token" | "api_key"
    proxy:          String,
    command_args:   String,
    extra_env_text: String,   // 每行一个 KEY=VALUE
    directory:      String,
}

#[derive(Clone, Default)]
struct KcEditForm {
    id:        String,
    name:      String,
    tags_text: String,                  // 逗号分隔的标签文本
    fields:    Vec<(String, String)>,   // 有序键值对
}

const KEYCHAIN_SEPARATOR_MARKER: &str = "\u{0}keychain_separator";

/// Key 记录列表的「来源/备注」行内编辑状态
#[derive(Clone, Default)]
struct CodexHistoryEdit {
    key:    String,
    source: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct VaultTransferPackage {
    format_version: u32,
    config_json: Vec<u8>,
    keychain_json: Vec<u8>,
}

impl Drop for VaultTransferPackage {
    fn drop(&mut self) {
        self.config_json.zeroize();
        self.keychain_json.zeroize();
    }
}

// ── 初始化 ────────────────────────────────────────────────────────────────────

impl LauncherApp {
    fn new() -> Self {
        let config_mgr = config::ConfigManager::new(resolve_config_path());
        let keychain_mgr = keychain::KeychainManager::new(resolve_keychain_path());
        let vault_meta_path = std::path::Path::new(&config_mgr.config_path)
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(".zysaitools-vault");
        let data_paths = [
            std::path::PathBuf::from(&config_mgr.config_path),
            std::path::PathBuf::from(&keychain_mgr.config_path),
        ];
        let encrypted_data_exists = data_paths.iter().any(|path| {
            secure_store::file_is_encrypted(path).unwrap_or(false)
        });
        let plain_data_exists = data_paths.iter().any(|path| {
            path.is_file() && !secure_store::file_is_encrypted(path).unwrap_or(false)
        });
        let template = codex_model::app_template_path(codex_model::ModelKind::Deepseek);
        let legacy_template_secret = std::fs::read_to_string(&template)
            .ok()
            .and_then(|text| codex_model::parse_token(&text))
            .is_some();
        let template_backup = template.with_extension("toml.bak");
        let legacy_template_backup_secret = std::fs::read_to_string(&template_backup)
            .ok()
            .and_then(|text| codex_model::parse_token(&text))
            .is_some();
        let backup_root = std::path::Path::new(&config_mgr.config_path)
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("backup");
        let sensitive_backup_paths = collect_sensitive_backup_paths(&backup_root).unwrap_or_default();
        let encrypted_backup_exists = sensitive_backup_paths
            .iter()
            .any(|path| secure_store::file_is_encrypted(path).unwrap_or(false));
        let template_backup = template.with_extension("toml.bak");
        let encrypted_template_backup_exists = secure_store::file_is_encrypted(&template_backup)
            .unwrap_or(false);
        let legacy_backup_present = backup_root.is_dir()
            && sensitive_backup_paths.iter().any(|path| {
                secure_store::file_is_encrypted(path)
                    .map(|encrypted| !encrypted)
                    .unwrap_or(true)
            });
        let encrypted_data_exists = encrypted_data_exists
            || encrypted_backup_exists
            || encrypted_template_backup_exists;
        let vault_metadata_missing = !vault_meta_path.is_file() && encrypted_data_exists;
        let vault_can_recreate_metadata = vault_meta_path.is_file() && !encrypted_data_exists;
        let vault_setup_required = !vault_meta_path.is_file()
            || plain_data_exists
            || legacy_template_secret
            || legacy_template_backup_secret
            || legacy_backup_present;

        // Windows 优先级：命令行参数(%V，右键菜单) > cwd(任何合法目录) > 配置记录的上次目录
        // macOS/Linux 优先级：命令行参数(Quick Action) > 配置记录的上次目录 > 合法 cwd
        // 注：Windows 下右键 exe 直接打开时 Explorer 会把 CWD 设为 exe 所在目录，这是合法的工作目录；
        //     但 macOS 的 .app 启动 cwd 不稳定，不能覆盖已保存的 last_directory。
        let arg_dir = std::env::args().nth(1)
            .filter(|p| std::path::Path::new(p).is_dir());
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let saved_dir = config_mgr.data.global.last_directory.clone();
        let last_dir = initial_working_directory(arg_dir, &cwd, &saved_dir);

        let (selected_id, form) = config_mgr
            .find_default_config()
            .map(|c| (c.id.clone(), Some(cfg_to_form(c, &last_dir))))
            .unwrap_or_default();

        Self {
            active_tab:     AppTab::Keychain,
            config_mgr,
            selected_id,
            form,
            status:         "就绪".into(),
            dark_mode:      false,
            pending_delete: false,
            config_search:  String::new(),
            window_fitted:  false,
            #[cfg(any(windows, target_os = "macos"))]
            tray_icon:      None,
            #[cfg(windows)]
            hwnd:           0,
            #[cfg(target_os = "macos")]
            tray_initialized: false,
            #[cfg(any(windows, target_os = "macos"))]
            tray_quit:      Arc::new(AtomicBool::new(false)),
            #[cfg(any(windows, target_os = "macos"))]
            tray_switch_tab: Arc::new(AtomicU8::new(0)),
            keychain_mgr,
            kc_selected_id:     String::new(),
            kc_search:          String::new(),
            kc_edit_form:       None,
            kc_filter_tag:      String::new(),
            kc_visible_fields:  HashSet::new(),
            kc_pending_delete:  false,
            vault_meta_path,
            vault_key:          None,
            vault_last_activity: std::time::Instant::now(),
            vault_window_hidden: false,
            vault_password:     String::new(),
            vault_password_confirm: String::new(),
            vault_password_visible: false,
            vault_error:        String::new(),
            vault_setup_required,
            vault_metadata_missing,
            vault_can_recreate_metadata,
            export_path:        None,
            export_password:    String::new(),
            export_password_confirm: String::new(),
            export_error:       String::new(),
            import_path:        None,
            import_password:    String::new(),
            import_error:       String::new(),
            pending_import:     None,
            codex_running:         false,
            codex_rx:              None,
            codex_log:             Vec::new(),
            codex_keys_visible:    false,
            codex_auto_loaded:     false,
            codex_current_key:     String::new(),
            codex_current_key_err: String::new(),
            codex_confirm:         None,
            codex_history_input:   String::new(),
            codex_history_source_input: String::new(),
            codex_history_revealed: HashSet::new(),
            codex_history_edit:    None,
            codex_model_running:     false,
            codex_model_rx:          None,
            codex_model_log:         Vec::new(),
            codex_model_auto_loaded: false,
            codex_deepseek_key:        String::new(),
            codex_deepseek_key_visible: false,
            codex_deepseek_key_loaded: false,
            codex_model_current:     String::new(),
            codex_model_current_err: String::new(),
            codex_model_templates:   Vec::new(),
            codex_model_snapshots:   Vec::new(),
            codex_model_active:      None,
            codex_thread_candidates: Vec::new(),
            codex_thread_selected:   std::collections::HashSet::new(),
            codex_thread_filter:     String::new(),
            codex_thread_query:      String::new(),
            codex_thread_target:     None,
            codex_thread_project:    String::new(),
            codex_thread_page:       0,
        }
    }
}

fn initial_working_directory(arg_dir: Option<String>, cwd: &str, saved_dir: &str) -> String {
    if let Some(dir) = arg_dir {
        return dir;
    }

    #[cfg(windows)]
    {
        let lower = cwd.to_lowercase().replace('/', "\\");
        let cwd_is_sys = lower.contains("\\windows\\system32")
            || lower.contains("\\windows\\syswow64");
        if !cwd.is_empty() && !cwd_is_sys {
            return cwd.to_string();
        }
        return saved_dir.to_string();
    }

    #[cfg(not(windows))]
    {
        if !saved_dir.is_empty() {
            return saved_dir.to_string();
        }

        let normalized = cwd.replace('\\', "/");
        let cwd_looks_like_app_bundle = normalized.contains(".app/Contents/MacOS");
        if !cwd.is_empty() && cwd != "/" && !cwd_looks_like_app_bundle {
            return cwd.to_string();
        }

        String::new()
    }
}

fn open_dir_signal_path() -> std::path::PathBuf {
    std::env::temp_dir().join("zysAITools-open-dir.txt")
}

fn activate_signal_path() -> std::path::PathBuf {
    std::env::temp_dir().join("zysAITools-activate.flag")
}

fn signal_existing_instance() {
    if let Some(dir) = std::env::args().nth(1).filter(|p| std::path::Path::new(p).is_dir()) {
        let _ = std::fs::write(open_dir_signal_path(), dir);
    }
    let _ = std::fs::write(activate_signal_path(), b"1");
}

#[cfg(target_os = "macos")]
struct SingleInstanceGuard {
    socket_path: std::path::PathBuf,
    _listener: UnixListener,
}

#[cfg(target_os = "macos")]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[cfg(target_os = "macos")]
fn ensure_macos_single_instance() -> Result<Option<SingleInstanceGuard>, String> {
    let socket_dir = app_data_dir().unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&socket_dir)
        .map_err(|e| format!("创建单实例目录失败：{}", e))?;
    let socket_path = socket_dir.join("instance.sock");

    match UnixListener::bind(&socket_path) {
        Ok(listener) => {
            start_single_instance_accept_loop(&listener)?;
            Ok(Some(SingleInstanceGuard {
                socket_path,
                _listener: listener,
            }))
        }
        Err(_) => {
            if UnixStream::connect(&socket_path).is_ok() {
                signal_existing_instance();
                return Ok(None);
            }

            let _ = std::fs::remove_file(&socket_path);
            let listener = UnixListener::bind(&socket_path)
                .map_err(|e| format!("创建单实例锁失败：{}", e))?;
            start_single_instance_accept_loop(&listener)?;
            Ok(Some(SingleInstanceGuard {
                socket_path,
                _listener: listener,
            }))
        }
    }
}

#[cfg(target_os = "macos")]
fn start_single_instance_accept_loop(listener: &UnixListener) -> Result<(), String> {
    let accept_listener = listener
        .try_clone()
        .map_err(|e| format!("复制单实例监听器失败：{}", e))?;
    thread::spawn(move || {
        while let Ok((_stream, _addr)) = accept_listener.accept() {}
    });
    Ok(())
}

// ── 业务逻辑 ──────────────────────────────────────────────────────────────────

impl LauncherApp {
    fn ui_vault_gate(&mut self, ctx: &egui::Context) {
        let has_vault = self.vault_meta_path.is_file();
        let first_setup = !has_vault;
        let migration = has_vault && self.vault_setup_required;
        let heading = if first_setup {
            "为本机数据设置主密码"
        } else if migration {
            "完成本机数据加密"
        } else {
            "欢迎回来"
        };
        let password_label = if first_setup {
            "设置主密码"
        } else {
            "主密码"
        };
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() * 0.14).max(32.0));
                ui.allocate_ui_with_layout(
                    egui::vec2(520.0_f32.min(ui.available_width()), ui.available_height() * 0.82),
                    egui::Layout::top_down(egui::Align::Center),
                    |ui| {
                        ui_theme::card(ui, |ui| {
                            ui.set_min_width(480.0_f32.min(ui.available_width()));
                            let palette = ui_theme::palette(ui.visuals().dark_mode);
                            ui.with_layout(
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("◆  Z+AI TOOLS")
                                        .size(13.0)
                                        .strong()
                                        .color(palette.accent),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new(if self.vault_metadata_missing {
                                                "需要恢复"
                                            } else if first_setup {
                                                "首次设置"
                                            } else if migration {
                                                "安全迁移"
                                            } else {
                                                "本机保险箱"
                                            })
                                            .size(13.0)
                                            .color(palette.text_secondary),
                                        );
                                    },
                                );
                            });
                            ui.add_space(ui_theme::SPACE_2);
                            ui.heading(egui::RichText::new(heading).size(20.0).strong());
                            ui.add_space(ui_theme::SPACE_1);
                            let description = if self.vault_metadata_missing {
                                "检测到加密数据，但校验文件缺失。为保护数据，程序已暂停写入。请从备份恢复校验文件后再解锁。"
                            } else if first_setup {
                                "主密码用于保护本机配置、密码记录和应用备份。设置后，每次启动都需要输入。"
                            } else if migration {
                                "输入你之前设置的主密码，程序会为旧数据创建加密备份并完成迁移。"
                            } else {
                                "输入主密码，解锁本机配置和密码记录。默认闲置 15 分钟自动锁定，可在“更多”中调整。"
                            };
                            ui.label(
                                egui::RichText::new(description)
                                    .size(14.0)
                                    .color(palette.text_secondary),
                            );

                            if first_setup || migration {
                                ui.add_space(ui_theme::SPACE_2);
                                egui::Frame::none()
                                    .fill(palette.surface_hover)
                                    .rounding(egui::Rounding::same(ui_theme::RADIUS_CONTROL))
                                    .inner_margin(egui::Margin::same(ui_theme::SPACE_3))
                                    .show(ui, |ui| {
                                        ui.label(egui::RichText::new("首次启用会自动完成").size(14.0).strong());
                                        ui.add_space(ui_theme::SPACE_1);
                                        ui.label(egui::RichText::new("• 备份当前数据，再加密配置与密码记录").size(13.0));
                                        ui.label(egui::RichText::new("• 加密本软件生成的 Codex 备份").size(13.0));
                                        ui.label(egui::RichText::new("• 保持 Codex 自己的原始配置格式").size(13.0));
                                    });
                            }

                            ui.add_space(ui_theme::SPACE_3);
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(password_label).size(14.0).strong());
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let reveal_label = if self.vault_password_visible {
                                            "隐藏"
                                        } else {
                                            "显示"
                                        };
                                        if ui
                                            .add_sized(
                                                [56.0, 28.0],
                                                egui::Button::new(egui::RichText::new(reveal_label).size(14.0)),
                                            )
                                            .clicked()
                                        {
                                            self.vault_password_visible = !self.vault_password_visible;
                                        }
                                    },
                                );
                            });
                            ui.add_sized(
                                [ui.available_width(), 36.0],
                                egui::TextEdit::singleline(&mut self.vault_password)
                                    .password(!self.vault_password_visible)
                                    .font(egui::FontId::proportional(14.0))
                                    .vertical_align(egui::Align::Center)
                                    .hint_text(if first_setup { "至少 12 个字符" } else { "输入主密码" })
                                    .desired_width(f32::INFINITY),
                            );
                            if first_setup {
                                ui.add_space(ui_theme::SPACE_2);
                                ui.label(egui::RichText::new("确认主密码").size(14.0).strong());
                                ui.add_sized(
                                    [ui.available_width(), 36.0],
                                    egui::TextEdit::singleline(&mut self.vault_password_confirm)
                                        .password(!self.vault_password_visible)
                                        .font(egui::FontId::proportional(14.0))
                                        .vertical_align(egui::Align::Center)
                                        .hint_text("再次输入主密码")
                                        .desired_width(f32::INFINITY),
                                );
                                let matching = !self.vault_password_confirm.is_empty()
                                    && self.vault_password == self.vault_password_confirm;
                                if !self.vault_password_confirm.is_empty() {
                                    ui.label(
                                        egui::RichText::new(if matching {
                                            "两次输入一致"
                                        } else {
                                            "两次输入尚不一致"
                                        })
                                        .size(13.0)
                                        .color(if matching { palette.success } else { palette.text_secondary }),
                                    );
                                }
                            }
                            if first_setup {
                                ui.add_space(ui_theme::SPACE_1);
                                ui.label(
                                    egui::RichText::new("建议使用独特的长密码短语。忘记主密码后无法恢复加密数据。")
                                        .size(14.0)
                                        .color(ui.visuals().weak_text_color()),
                                );
                            }

                            if !self.vault_error.is_empty() {
                                ui.add_space(ui_theme::SPACE_2);
                                egui::Frame::none()
                                    .fill(palette.danger.gamma_multiply(0.12))
                                    .rounding(egui::Rounding::same(ui_theme::RADIUS_CONTROL))
                                    .inner_margin(egui::Margin::same(ui_theme::SPACE_2))
                                    .show(ui, |ui| {
                                        ui.label(
                                            egui::RichText::new(&self.vault_error)
                                                .color(palette.danger),
                                        );
                                    });
                            }

                            ui.add_space(ui_theme::SPACE_3);
                            let button_label = if self.vault_metadata_missing {
                                "等待恢复加密库信息"
                            } else if first_setup {
                                "创建加密库并继续"
                            } else if migration {
                                "备份并迁移数据"
                            } else {
                                "解锁并继续"
                            };
                            let button = egui::Button::new(
                                egui::RichText::new(button_label)
                                    .size(14.0)
                                    .strong()
                                    .color(egui::Color32::WHITE),
                            )
                            .fill(palette.accent)
                            .min_size(egui::vec2(ui.available_width(), 44.0));
                            let clicked = ui.with_layout(
                                egui::Layout::top_down(egui::Align::Center),
                                |ui| {
                                    ui.add_enabled(!self.vault_metadata_missing, button)
                                        .clicked()
                                },
                            ).inner;
                            if clicked {
                                self.activate_vault(self.vault_setup_required);
                            }
                                },
                            );
                        });
                        ui.add_space(ui_theme::SPACE_2);
                        ui.set_max_width(520.0_f32.min(ui.available_width()));
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
                            ui.label(
                                    egui::RichText::new("数据仅在本机解锁使用 · 跨设备请通过“更多”导出加密迁移包")
                                    .size(13.0)
                                    .color(ui_theme::palette(ui.visuals().dark_mode).text_tertiary),
                            );
                        });
                    },
                );
            });
        });
    }

    fn lock_vault(&mut self) {
        if let Some(form) = &mut self.form {
            form.key.zeroize();
            form.extra_env_text.zeroize();
        }
        if let Some(form) = &mut self.kc_edit_form {
            for (name, value) in &mut form.fields {
                name.zeroize();
                value.zeroize();
            }
        }
        if let Some(edit) = &mut self.codex_history_edit {
            edit.key.zeroize();
        }
        self.form = None;
        self.kc_edit_form = None;
        self.codex_history_edit = None;
        self.codex_deepseek_key.zeroize();
        self.codex_current_key.zeroize();
        self.codex_history_input.zeroize();
        self.codex_history_source_input.zeroize();
        self.export_password.zeroize();
        self.export_password_confirm.zeroize();
        self.import_password.zeroize();
        self.pending_import = None;
        self.export_path = None;
        self.import_path = None;
        self.codex_log.clear();
        self.codex_model_log.clear();
        self.codex_deepseek_key_loaded = false;
        self.codex_auto_loaded = false;
        self.codex_model_auto_loaded = false;
        self.codex_keys_visible = false;
        self.codex_history_revealed.clear();
        self.codex_current_key_err.clear();
        self.codex_model_current.clear();
        self.codex_model_current_err.clear();
        self.codex_model_templates.clear();
        self.kc_visible_fields.clear();
        self.selected_id.clear();
        self.kc_selected_id.clear();
        self.vault_password.zeroize();
        self.vault_password_confirm.zeroize();

        let config_path = self.config_mgr.config_path.clone();
        let keychain_path = self.keychain_mgr.config_path.clone();
        self.vault_key = None;
        self.config_mgr = config::ConfigManager::new(config_path);
        self.keychain_mgr = keychain::KeychainManager::new(keychain_path);
        self.vault_error = "闲置超时，已自动锁定。输入主密码继续。".into();
        self.status = "本机数据已锁定".into();
    }

    fn activate_vault(&mut self, setup: bool) {
        self.vault_error.clear();
        if self.vault_password.trim().chars().count() < 12 {
            self.vault_error = "主密码至少需要 12 个字符".into();
            return;
        }
        if setup && self.vault_password != self.vault_password_confirm {
            self.vault_error = "两次输入的主密码不一致".into();
            return;
        }

        let key = if setup
            && (!self.vault_meta_path.is_file() || self.vault_can_recreate_metadata)
        {
            secure_store::VaultKey::create(&self.vault_password, &self.vault_meta_path)
        } else {
            secure_store::VaultKey::unlock(&self.vault_password, &self.vault_meta_path)
        };
        let key = match key {
            Ok(key) => key,
            Err(error) => {
                self.vault_error = error;
                return;
            }
        };

        let migration_marker = self
            .vault_meta_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(".zysaitools-encrypted-v1");
        if setup || !migration_marker.is_file() {
            if let Err(error) = self.backup_legacy_data(&key) {
                self.vault_error = format!("迁移前加密备份失败：{error}");
                return;
            }
        }

        let app_template_path = codex_model::app_template_path(codex_model::ModelKind::Deepseek);
        let app_template_backup = app_template_path.with_extension("toml.bak");
        let legacy_deepseek_token = [
            app_template_path.clone(),
            app_template_backup.clone(),
        ]
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .find_map(|text| codex_model::parse_token(&text));
        let mut config_mgr = config::ConfigManager::new(self.config_mgr.config_path.clone());
        if let Err(error) = config_mgr.unlock(key.clone()) {
            self.vault_error = error;
            return;
        }
        if let Some(token) = legacy_deepseek_token {
            if config_mgr.data.global.codex_deepseek_key.is_empty() {
                config_mgr.data.global.codex_deepseek_key = token;
                if let Err(error) = config_mgr.save() {
                    self.vault_error = format!("保存 DeepSeek Token 到加密库失败：{error}");
                    return;
                }
            }
            if let Err(error) = codex_model::remove_template_token(
                codex_model::ModelKind::Deepseek,
            ) {
                self.vault_error = format!("清理模型模板里的旧明文 Token 失败：{error}");
                return;
            }
            if app_template_backup.is_file() {
                if let Err(error) = secure_store::encrypt_legacy_file(&app_template_backup, &key) {
                    self.vault_error = format!("加密旧模板备份失败：{error}");
                    return;
                }
            }
        }
        let mut keychain_mgr = keychain::KeychainManager::new(self.keychain_mgr.config_path.clone());
        if let Err(error) = keychain_mgr.unlock(key.clone()) {
            self.vault_error = error;
            return;
        }

        let arg_dir = std::env::args()
            .nth(1)
            .filter(|path| std::path::Path::new(path).is_dir());
        let cwd = std::env::current_dir()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default();
        let saved_dir = config_mgr.data.global.last_directory.clone();
        let last_dir = initial_working_directory(arg_dir, &cwd, &saved_dir);
        let (selected_id, form) = config_mgr
            .find_default_config()
            .map(|config| (config.id.clone(), Some(cfg_to_form(config, &last_dir))))
            .unwrap_or_default();

        let retention_warnings = enforce_backup_retention(
            &config_mgr.config_path,
            &keychain_mgr.config_path,
            &config_mgr.data.global.backup_directory,
        );

        self.config_mgr = config_mgr;
        self.keychain_mgr = keychain_mgr;
        self.selected_id = selected_id;
        self.form = form;
        self.vault_key = Some(key);
        self.vault_last_activity = std::time::Instant::now();
        self.vault_window_hidden = false;
        self.vault_setup_required = false;
        self.vault_metadata_missing = false;
        self.vault_can_recreate_metadata = false;
        self.vault_password.zeroize();
        self.vault_password_confirm.zeroize();
        self.vault_error.clear();
        self.status = if retention_warnings.is_empty() {
            "加密数据已解锁".into()
        } else {
            format!("加密数据已解锁，但有 {} 项旧备份未能清理", retention_warnings.len())
        };
    }

    fn backup_legacy_data(&mut self, key: &secure_store::VaultKey) -> Result<(), String> {
        let config_path = std::path::Path::new(&self.config_mgr.config_path);
        let data_dir = config_path.parent().unwrap_or_else(|| std::path::Path::new("."));
        let backup_dir = data_dir
            .join("backup")
            .join(format!("pre-encryption_{}", local_timestamp()));
        let mut found_legacy = false;

        let mut sources = vec![
            config_path.to_path_buf(),
            std::path::PathBuf::from(&self.keychain_mgr.config_path),
        ];
        let template = codex_model::app_template_path(codex_model::ModelKind::Deepseek);
        if template.is_file() {
            sources.push(template.with_extension("toml.bak"));
            sources.push(template);
        }
        let mut unique_sources = HashSet::new();
        sources.retain(|path| unique_sources.insert(path.clone()));

        for (index, source) in sources.into_iter().enumerate() {
            if !source.is_file() {
                continue;
            }
            let bytes = zeroize::Zeroizing::new(
                std::fs::read(&source)
                    .map_err(|e| format!("读取 {} 失败：{e}", source.display()))?,
            );
            let encrypted = if secure_store::is_encrypted(&bytes) {
                let _verified_plaintext = key.decrypt(&bytes)?;
                bytes.to_vec()
            } else {
                found_legacy = true;
                key.encrypt(&bytes)?
            };
            let file_name = source
                .file_name()
                .ok_or_else(|| format!("无效文件路径：{}", source.display()))?;
            let destination = backup_dir.join(format!("{index}_{}.enc", file_name.to_string_lossy()));
            secure_store::write_atomic(&destination, &encrypted)?;
            let saved = std::fs::read(&destination)
                .map_err(|e| format!("读取备份 {} 失败：{e}", destination.display()))?;
            let saved_plaintext = key.decrypt(&saved)?;
            let copied_plaintext = key.decrypt(&encrypted)?;
            if saved_plaintext.as_slice() != copied_plaintext.as_slice() {
                return Err(format!("备份校验失败：{}", destination.display()));
            }
        }

        #[derive(serde::Deserialize)]
        struct BackupDirectoryConfig {
            #[serde(default)]
            global: BackupDirectoryGlobal,
        }
        #[derive(Default, serde::Deserialize)]
        struct BackupDirectoryGlobal {
            #[serde(default)]
            backup_directory: String,
        }

        let config_plain = secure_store::read_or_migrate(config_path, key)?;
        let imported_config = match config_plain {
            Some(bytes) => Some(serde_json::from_slice::<BackupDirectoryConfig>(&bytes)
                .map_err(|error| format!("解析配置以定位额外备份目录失败：{error}"))?),
            None => None,
        };
        let mut backup_roots = vec![(data_dir.join("backup"), true)];
        if let Some(extra) = imported_config
            .as_ref()
            .map(|config| config.global.backup_directory.trim())
            .filter(|path| !path.is_empty())
        {
            let extra_root = std::path::PathBuf::from(extra);
            if !backup_roots.iter().any(|(root, _)| root == &extra_root) {
                backup_roots.push((extra_root, false));
            }
        }

        let mut history_sources = Vec::new();
        for (root_index, (root, recursive)) in backup_roots.iter().enumerate() {
            if root.is_dir() {
                let paths = if *recursive {
                    collect_sensitive_backup_paths(root)?
                } else {
                    collect_sensitive_extra_backup_files(root)?
                };
                for source in paths {
                    history_sources.push((root_index, root.clone(), source));
                }
            }
        }

        let mut pending_encryption: Vec<(
            std::path::PathBuf,
            zeroize::Zeroizing<Vec<u8>>,
        )> = Vec::new();
        for (index, (root_index, root, source)) in history_sources.into_iter().enumerate() {
                let bytes = zeroize::Zeroizing::new(
                    std::fs::read(&source)
                        .map_err(|e| format!("读取旧备份 {} 失败：{e}", source.display()))?,
                );
                let was_encrypted = secure_store::is_encrypted(&bytes);
                let encrypted = if was_encrypted {
                    let _verified_plaintext = key.decrypt(&bytes)?;
                    bytes.to_vec()
                } else {
                    found_legacy = true;
                    key.encrypt(&bytes)?
                };
                let relative = source
                    .strip_prefix(&root)
                    .map_err(|e| format!("解析旧备份路径失败：{e}"))?;
                let destination = backup_dir
                    .join("history")
                    .join(format!("{root_index}_{index}_{}.enc", relative.file_name().unwrap_or_default().to_string_lossy()));
                secure_store::write_atomic(&destination, &encrypted)?;
                let saved = std::fs::read(&destination)
                    .map_err(|e| format!("读取加密备份 {} 失败：{e}", destination.display()))?;
                let saved_plaintext = key.decrypt(&saved)?;
                let copied_plaintext = key.decrypt(&encrypted)?;
                if saved_plaintext.as_slice() != copied_plaintext.as_slice() {
                    return Err(format!("历史备份校验失败：{}", destination.display()));
                }
                if !was_encrypted {
                    pending_encryption.push((source, bytes));
                }
        }
        for (source, bytes) in pending_encryption {
            secure_store::write_encrypted(&source, key, &bytes)?;
            }

        if found_legacy {
            self.status = format!("已创建加密迁移备份：{}", backup_dir.display());
        }
        let marker = data_dir.join(".zysaitools-encrypted-v1");
        secure_store::write_atomic(&marker, b"1")?;
        Ok(())
    }

    fn ui_transfer_dialogs(&mut self, ctx: &egui::Context) {
        if self.export_path.is_some() {
            egui::Window::new("导出加密迁移包")
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label("为迁移包设置密码。另一台机器导入时需要输入此密码。建议与本机主密码不同。 ");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.export_password)
                            .password(true)
                            .hint_text("至少 12 个字符")
                            .desired_width(300.0),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.export_password_confirm)
                            .password(true)
                            .hint_text("再次输入")
                            .desired_width(300.0),
                    );
                    if !self.export_error.is_empty() {
                        ui.label(
                            egui::RichText::new(&self.export_error)
                                .color(ui_theme::palette(ui.visuals().dark_mode).danger),
                        );
                    }
                    ui.horizontal(|ui| {
                        if ui.button("导出").clicked() {
                            self.write_transfer_package();
                        }
                        if ui.button("取消").clicked() {
                            self.export_path = None;
                            self.export_password.zeroize();
                            self.export_password_confirm.zeroize();
                            self.export_error.clear();
                        }
                    });
                });
        }

        if self.import_path.is_some() && self.pending_import.is_none() {
            egui::Window::new("解密迁移包")
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label("输入导出迁移包时设置的密码。导入前会自动加密备份本机数据。 ");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.import_password)
                            .password(true)
                            .hint_text("迁移包密码")
                            .desired_width(300.0),
                    );
                    if !self.import_error.is_empty() {
                        ui.label(
                            egui::RichText::new(&self.import_error)
                                .color(ui_theme::palette(ui.visuals().dark_mode).danger),
                        );
                    }
                    ui.horizontal(|ui| {
                        if ui.button("解密并预览").clicked() {
                            self.preview_transfer_package();
                        }
                        if ui.button("取消").clicked() {
                            self.clear_import_dialog();
                        }
                    });
                });
        }

        if self.pending_import.is_some() {
            egui::Window::new("确认导入迁移包")
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    if let Some(bundle) = &self.pending_import {
                        let config = serde_json::from_slice::<config::LauncherConfigData>(
                            &bundle.config_json,
                        );
                        let keychain = serde_json::from_slice::<keychain::KeychainData>(
                            &bundle.keychain_json,
                        );
                        if let (Ok(config), Ok(keychain)) = (config, keychain) {
                            ui.label(format!(
                                "将替换为 {} 个配置、{} 条密码记录和 {} 条 Codex Key 记录。",
                                config.configs.len(),
                                keychain.entries.len(),
                                config.global.codex_key_history.len()
                            ));
                            ui.label("本机 Codex 文件路径、进程设置和最近工作目录会保留当前机器的值。导入后需要重新选择默认配置（若原默认项不存在）。");
                        }
                    }
                    if !self.import_error.is_empty() {
                        ui.label(
                            egui::RichText::new(&self.import_error)
                                .color(ui_theme::palette(ui.visuals().dark_mode).danger),
                        );
                    }
                    ui.horizontal(|ui| {
                        if ui.button("备份本机并导入").clicked() {
                            self.apply_transfer_package();
                        }
                        if ui.button("取消").clicked() {
                            self.clear_import_dialog();
                        }
                    });
                });
        }
    }

    fn write_transfer_package(&mut self) {
        self.export_error.clear();
        if self.export_password.trim().chars().count() < 12 {
            self.export_error = "迁移包密码至少需要 12 个字符".into();
            return;
        }
        if self.export_password != self.export_password_confirm {
            self.export_error = "两次输入的迁移包密码不一致".into();
            return;
        }
        let Some(path) = self.export_path.clone() else {
            return;
        };
        #[derive(serde::Serialize)]
        struct TransferPackageRef<'a> {
            format_version: u32,
            config_json: &'a [u8],
            keychain_json: &'a [u8],
        }

        let config_json = zeroize::Zeroizing::new(match serde_json::to_vec(&self.config_mgr.data) {
            Ok(data) => data,
            Err(error) => {
                self.export_error = format!("序列化配置失败：{error}");
                return;
            }
        });
        let keychain_json = zeroize::Zeroizing::new(match serde_json::to_vec(&self.keychain_mgr.data) {
            Ok(data) => data,
            Err(error) => {
                self.export_error = format!("序列化密码库失败：{error}");
                return;
            }
        });
        let bundle = TransferPackageRef {
            format_version: 1,
            config_json: &config_json,
            keychain_json: &keychain_json,
        };
        let plaintext = zeroize::Zeroizing::new(match serde_json::to_vec(&bundle) {
            Ok(data) => data,
            Err(error) => {
                self.export_error = format!("生成迁移包失败：{error}");
                return;
            }
        });
        let encrypted = match secure_store::encrypt_export(&self.export_password, &plaintext) {
            Ok(data) => data,
            Err(error) => {
                self.export_error = error;
                return;
            }
        };
        if let Err(error) = secure_store::write_atomic(&path, &encrypted) {
            self.export_error = format!("写入迁移包失败：{error}");
            return;
        }
        self.status = format!("✅ 已导出加密迁移包：{}", path.display());
        self.export_path = None;
        self.export_password.zeroize();
        self.export_password_confirm.zeroize();
        self.export_error.clear();
    }

    fn preview_transfer_package(&mut self) {
        self.import_error.clear();
        let Some(path) = self.import_path.as_ref() else {
            return;
        };
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.import_error = format!("读取迁移包失败：{error}");
                return;
            }
        };
        let plaintext = match secure_store::decrypt_export(&self.import_password, &bytes) {
            Ok(data) => data,
            Err(error) => {
                self.import_error = error;
                return;
            }
        };
        let bundle: VaultTransferPackage = match serde_json::from_slice::<VaultTransferPackage>(&plaintext) {
            Ok(bundle) if bundle.format_version == 1 => bundle,
            Ok(_) => {
                self.import_error = "迁移包版本不支持".into();
                return;
            }
            Err(error) => {
                self.import_error = format!("迁移包内容损坏：{error}");
                return;
            }
        };
        if let Err(error) = serde_json::from_slice::<config::LauncherConfigData>(&bundle.config_json) {
            self.import_error = format!("迁移包配置校验失败：{error}");
            return;
        }
        if let Err(error) = serde_json::from_slice::<keychain::KeychainData>(&bundle.keychain_json) {
            self.import_error = format!("迁移包密码库校验失败：{error}");
            return;
        }
        self.pending_import = Some(bundle);
        self.import_error.clear();
    }

    fn apply_transfer_package(&mut self) {
        let Some(bundle) = self.pending_import.take() else {
            return;
        };
        let mut imported_config: config::LauncherConfigData =
            match serde_json::from_slice(&bundle.config_json) {
                Ok(data) => data,
                Err(error) => {
                    self.import_error = format!("配置解析失败：{error}");
                    self.pending_import = Some(bundle);
                    return;
                }
            };
        let imported_keychain: keychain::KeychainData =
            match serde_json::from_slice(&bundle.keychain_json) {
                Ok(data) => data,
                Err(error) => {
                    self.import_error = format!("密码库解析失败：{error}");
                    self.pending_import = Some(bundle);
                    return;
                }
            };
        imported_config.global.last_directory = self.config_mgr.data.global.last_directory.clone();
        imported_config.global.backup_directory = self.config_mgr.data.global.backup_directory.clone();
        imported_config.global.vault_lock_timeout_minutes = self
            .config_mgr
            .data
            .global
            .vault_lock_timeout_minutes;
        imported_config.global.codex_auth_path = self.config_mgr.data.global.codex_auth_path.clone();
        imported_config.global.codex_config_path = self.config_mgr.data.global.codex_config_path.clone();
        imported_config.global.codex_process_name = self.config_mgr.data.global.codex_process_name.clone();
        imported_config.global.codex_app_id = self.config_mgr.data.global.codex_app_id.clone();
        if !imported_config.configs.iter().any(|item| item.id == imported_config.global.default_config) {
            imported_config.global.default_config.clear();
        }

        let backup_message = match backup_data_files(
            &self.config_mgr.config_path,
            &self.keychain_mgr.config_path,
            None,
        ) {
            Ok(message) => message,
            Err(error) => {
                self.import_error = format!("导入前备份本机数据失败：{error}");
                self.pending_import = Some(bundle);
                return;
            }
        };
        let key = match self.config_mgr.vault_key() {
            Ok(key) => key,
            Err(error) => {
                self.import_error = error;
                self.pending_import = Some(bundle);
                return;
            }
        };
        let config_bytes = zeroize::Zeroizing::new(match serde_json::to_vec_pretty(&imported_config) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.import_error = format!("导入配置序列化失败：{error}");
                self.pending_import = Some(bundle);
                return;
            }
        });
        let keychain_bytes = zeroize::Zeroizing::new(match serde_json::to_vec_pretty(&imported_keychain) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.import_error = format!("导入密码库序列化失败：{error}");
                self.pending_import = Some(bundle);
                return;
            }
        });
        let config_path = std::path::Path::new(&self.config_mgr.config_path);
        let keychain_path = std::path::Path::new(&self.keychain_mgr.config_path);
        let old_config = std::fs::read(config_path).ok();
        let old_keychain = std::fs::read(keychain_path).ok();
        if let Err(error) = secure_store::write_encrypted(config_path, &key, &config_bytes) {
            self.import_error = format!("写入导入配置失败：{error}");
            self.pending_import = Some(bundle);
            return;
        }
        if let Err(error) = secure_store::write_encrypted(keychain_path, &key, &keychain_bytes) {
            if let Some(old_config) = old_config.as_deref() {
                let _ = secure_store::write_atomic(config_path, old_config);
            }
            if let Some(old_keychain) = old_keychain.as_deref() {
                let _ = secure_store::write_atomic(keychain_path, old_keychain);
            }
            self.import_error = format!("写入导入密码库失败，已尝试恢复本机数据：{error}");
            self.pending_import = Some(bundle);
            return;
        }

        self.config_mgr.data = imported_config;
        self.keychain_mgr.data = imported_keychain;
        self.selected_id = self.config_mgr.data.global.default_config.clone();
        self.form = self.config_mgr.find_config(&self.selected_id)
            .cloned()
            .map(|config| cfg_to_form(&config, &self.config_mgr.data.global.last_directory));
        self.kc_selected_id.clear();
        self.kc_edit_form = None;
        self.codex_deepseek_key = self.config_mgr.data.global.codex_deepseek_key.clone();
        self.codex_deepseek_key_loaded = true;
        self.codex_model_auto_loaded = false;
        self.codex_auto_loaded = false;
        self.codex_refresh_current();
        self.refresh_codex_model_templates();
        self.refresh_codex_model_snapshots();
        self.status = format!("✅ 导入完成，本机数据已备份。{}", backup_message);
        self.clear_import_dialog();
    }

    fn clear_import_dialog(&mut self) {
        self.import_path = None;
        self.export_password.zeroize();
        self.export_password_confirm.zeroize();
        self.import_password.zeroize();
        self.import_error.clear();
        self.pending_import = None;
    }

    fn save(&mut self) {
        let form = match &self.form { Some(f) => f.clone(), None => return };
        if form.name.trim().is_empty() {
            self.status = "错误：名称不能为空".into();
            return;
        }
        let cfg = form_to_cfg(&form);
        let name = cfg.name.clone();
        if self.config_mgr.find_config(&cfg.id).is_some() {
            if let Err(error) = self.config_mgr.update_config(&cfg.id.clone(), cfg.clone()) {
                self.status = format!("❌ 保存失败：{error}");
                return;
            }
            self.status = format!("已更新：{}", name);
        } else {
            if let Err(error) = self.config_mgr.add_config(cfg.clone()) {
                self.status = format!("❌ 保存失败：{error}");
                return;
            }
            // add_config 会为空 id 生成新值，但传入的 cfg 不会被修改，需要从已保存的数据中获取
            self.selected_id = self.config_mgr.data.configs.last()
                .map(|c| c.id.clone())
                .unwrap_or_default();
            self.status = format!("已新增：{}", name);
        }
        // 用保存后的数据刷新表单（含新生成的 id）
        if let Some(saved) = self.config_mgr.find_config(&self.selected_id).cloned() {
            let dir = form.directory.clone();
            self.config_mgr.data.global.last_directory = dir.clone();
            let _ = self.config_mgr.save();  // 更新 last_directory（config 已由 add/update 保存）
            self.form = Some(cfg_to_form(&saved, &dir));
        }
    }

    fn delete(&mut self) {
        let id   = self.selected_id.clone();
        let name = self.config_mgr.find_config(&id)
            .map(|c| c.name.clone()).unwrap_or_default();
        if let Err(error) = self.config_mgr.delete_config(&id) {
            self.status = format!("❌ 删除失败：{error}");
            return;
        }
        self.selected_id.clear();
        self.form           = None;
        self.pending_delete = false;
        self.status         = format!("已删除：{}", name);
    }

    fn launch(&mut self) {
        let form = match &self.form { Some(f) => f.clone(), None => return };
        let cfg     = form_to_cfg(&form);
        let api_env = self.config_mgr.build_api_env(&cfg);
        let cmd     = self.config_mgr.build_command(&cfg);

        self.config_mgr.data.global.last_directory  = form.directory.clone();
        self.config_mgr.data.global.default_config  = cfg.id.clone();
        let _ = self.config_mgr.save();

        self.status = match launcher::launch_cli(&cfg, &form.directory, api_env, cmd) {
            Ok(msg) => msg,
            Err(e)  => format!("启动失败：{}", e),
        };
    }

    // ── 密码助手 UI ──────────────────────────────────────────────────────────

    fn ui_keychain(&mut self, ctx: &egui::Context) {
        // 首次进入或无选中时，自动选中第一条记录
        if self.kc_edit_form.is_none() && !self.keychain_mgr.data.entries.is_empty() {
            let first = &self.keychain_mgr.data.entries[0];
            self.kc_selected_id = first.id.clone();
            self.kc_edit_form = Some(KcEditForm {
                id: first.id.clone(),
                name: first.name.clone(),
                tags_text: first.tags.join(", "),
                fields: first.fields.clone(),
            });
        }

        let mut do_new = false;
        let mut do_save = false;
        let mut do_delete_click = false;
        let mut do_delete_confirm = false;
        let mut do_delete_cancel = false;
        let mut select_id: Option<String> = None;
        let mut do_add_field = false;
        let mut do_add_separator = false;
        let mut do_remove_field: Option<usize> = None;
        let mut do_reorder_field: Option<(usize, usize)> = None;

        // ── 左侧搜索 + 列表 ─────────────────────────────────────────────
        // 先算好过滤结果：列表、计数和回车选中都在同一帧内使用
        let filtered: Vec<(String, String, Vec<String>)> = self
            .keychain_mgr
            .search(&self.kc_search, &self.kc_filter_tag)
            .into_iter()
            .map(|e| (e.id.clone(), e.name.clone(), e.tags.clone()))
            .collect();
        let all_tags = self.keychain_mgr.all_tags();
        let total_count = self.keychain_mgr.data.entries.len();

        egui::SidePanel::left("kc_sidebar")
            .width_range(170.0..=320.0)
            .default_width(320.0)
            .show(ctx, |ui| {
                ui.add_space(4.0);

                if ui
                    .add_sized([ui.available_width(), 26.0], egui::Button::new("➕ 新增记录"))
                    .clicked()
                {
                    do_new = true;
                }

                ui.add_space(4.0);

                // 搜索框
                let search = ui.add(
                    egui::TextEdit::singleline(&mut self.kc_search)
                        .hint_text("🔍 搜索名称 / 标签 / 字段")
                        .desired_width(f32::INFINITY),
                );
                // 回车直接选中第一条匹配结果，省去再点一次
                if search.lost_focus()
                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    && !filtered.is_empty()
                {
                    select_id = Some(filtered[0].0.clone());
                }

                // 标签筛选默认收起：平时只占一行，标签再多也不会把列表挤下去
                if !all_tags.is_empty() {
                    let header = if self.kc_filter_tag.is_empty() {
                        format!("🏷 标签筛选（{}）", all_tags.len())
                    } else {
                        format!("🏷 标签筛选 · 当前：{}", self.kc_filter_tag)
                    };
                    egui::CollapsingHeader::new(egui::RichText::new(header).small())
                        // 固定 id：标题文字会随筛选变化，不加 id_salt 会因 id 改变而自动收起
                        .id_salt("kc_tag_filter")
                        .default_open(false)
                        .show(ui, |ui| {
                            // 标签做成紧凑小胶囊：行距与内边距都收紧
                            ui.scope(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                                ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
                                ui.spacing_mut().interact_size.y = 22.0;
                                ui.horizontal_wrapped(|ui| {
                                    if ui
                                        .selectable_label(self.kc_filter_tag.is_empty(), "全部")
                                        .clicked()
                                    {
                                        self.kc_filter_tag.clear();
                                    }
                                    for tag in &all_tags {
                                        let selected = self.kc_filter_tag == *tag;
                                        if ui.selectable_label(selected, tag).clicked() {
                                            if selected {
                                                self.kc_filter_tag.clear();
                                            } else {
                                                self.kc_filter_tag = tag.clone();
                                            }
                                        }
                                    }
                                });
                            });
                        });
                }

                ui.add_space(2.0);
                let count_text = if filtered.len() == total_count {
                    format!("{} 条记录", total_count)
                } else {
                    format!("{} / {} 条", filtered.len(), total_count)
                };
                ui.label(egui::RichText::new(count_text).small().weak());
                ui.separator();

                // 过滤后的列表（整行可点，选中高亮）
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if filtered.is_empty() {
                            ui.add_space(8.0);
                            ui.label(egui::RichText::new("没有匹配的记录").small().weak());
                            return;
                        }
                        ui.scope(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            for (id, name, tags) in &filtered {
                                if kc_list_row(ui, self.kc_selected_id == *id, name, tags).clicked() {
                                    select_id = Some(id.clone());
                                }
                            }
                        });
                    });
            });

        // ── 右侧详情（始终可编辑）──────────────────────────────────────
        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some(form) = &mut self.kc_edit_form {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    // 名称 + 标签
                    egui::Grid::new("kc_edit_form")
                        .num_columns(2)
                        .spacing([8.0, 6.0])
                        .min_col_width(60.0)
                        .show(ui, |ui| {
                            ui.label("名称:");
                            ui.add(egui::TextEdit::singleline(&mut form.name)
                                .desired_width(ui.available_width()));
                            ui.end_row();

                            ui.label("标签:");
                            ui.add(egui::TextEdit::singleline(&mut form.tags_text)
                                .hint_text("逗号分隔，如: 云服务, 工作")
                                .desired_width(ui.available_width()));
                            ui.end_row();
                        });

                    ui.separator();
                    ui.add_space(2.0);

                    // 字段：key 和 value 均为可编辑输入框
                    let field_count = form.fields.len();
                    for i in 0..field_count {
                        let normal_opacity = ui.painter().opacity();
                        let is_dragged_row = egui::DragAndDrop::payload::<usize>(ui.ctx())
                            .is_some_and(|dragged_index| *dragged_index == i);
                        if is_dragged_row {
                            ui.multiply_opacity(0.35);
                        }
                        let row_top = ui.cursor().min.y;
                        if form.fields[i].0 == KEYCHAIN_SEPARATOR_MARKER {
                            ui.horizontal(|ui| {
                                let handle = drag_handle(ui);
                                handle.dnd_set_drag_payload(i);
                                        let line_width = (ui.available_width() - 120.0).max(24.0);
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(line_width, 20.0),
                                            egui::Layout::top_down(egui::Align::Min),
                                            |ui| ui.separator(),
                                        );
                                        if ui.small_button("删除").clicked() {
                                            do_remove_field = Some(i);
                                        }
                            });
                        } else {
                            ui.horizontal(|ui| {
                            let handle = drag_handle(ui);
                            handle.dnd_set_drag_payload(i);
                            // 字段名（固定宽度）
                            ui.add(egui::TextEdit::singleline(&mut form.fields[i].0)
                                .hint_text("字段名")
                                .desired_width(160.0));

                            let secret = is_secret_field(&form.fields[i].0);
                            let visible = self.kc_visible_fields.contains(&i);

                            // 按钮靠右，值输入框填满剩余空间
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.small_button("删除").clicked() {
                                    do_remove_field = Some(i);
                                }
                                if ui.small_button("复制").clicked() {
                                    ui.output_mut(|o| o.copied_text = form.fields[i].1.clone());
                                    self.status = format!("已复制「{}」", form.fields[i].0);
                                }
                                if !secret && looks_like_url(&form.fields[i].1) {
                                    if ui
                                        .small_button("打开")
                                        .on_hover_text("用默认浏览器打开该网址")
                                        .clicked()
                                    {
                                        open_url_in_browser(&form.fields[i].1);
                                        self.status =
                                            format!("已在浏览器打开「{}」", form.fields[i].0);
                                    }
                                }
                                if secret {
                                    let eye = if visible { "🙈" } else { "👁" };
                                    if ui.small_button(eye).clicked() {
                                        if visible {
                                            self.kc_visible_fields.remove(&i);
                                        } else {
                                            self.kc_visible_fields.insert(i);
                                        }
                                    }
                                }
                                if secret && !visible {
                                    ui.add(egui::TextEdit::singleline(&mut form.fields[i].1)
                                        .id_source(("kc_field_value", form.id.as_str(), i))
                                        .hint_text("值")
                                        .password(true)
                                        .desired_width(ui.available_width()));
                                } else {
                                    ui.add(egui::TextEdit::multiline(&mut form.fields[i].1)
                                        .id_source(("kc_field_value", form.id.as_str(), i))
                                        .hint_text("值")
                                        .desired_rows(1)
                                        .desired_width(ui.available_width()));
                                }
                            });
                        });
                        }
                        let row_rect = egui::Rect::from_min_max(
                            egui::pos2(ui.min_rect().left(), row_top),
                            egui::pos2(ui.min_rect().right(), ui.cursor().min.y),
                        );
                        let row_response = ui.interact(
                            row_rect,
                            ui.id().with(("kc_field_drop", i)),
                            egui::Sense::hover(),
                        );
                        let dropped = row_response.dnd_release_payload::<usize>();
                        let hovering = if dropped.is_none() {
                            row_response.dnd_hover_payload::<usize>()
                        } else {
                            None
                        };
                        if let Some(from) = dropped.or(hovering) {
                            let pointer_y = ui.ctx().pointer_interact_pos()
                                .map(|position| position.y)
                                .unwrap_or(row_rect.center().y);
                            let moving_down = *from < i;
                            let crossed_target_midpoint = if moving_down {
                                pointer_y > row_rect.center().y
                            } else {
                                pointer_y < row_rect.center().y
                            };
                            if *from != i && crossed_target_midpoint {
                                let to = if moving_down { i + 1 } else { i };
                                do_reorder_field = Some((*from, to));
                            }
                        }
                        ui.set_opacity(normal_opacity);
                    }

                    let primary_button_down = ui.ctx().input(|input| {
                        input.pointer.button_down(egui::PointerButton::Primary)
                    });
                    if !primary_button_down {
                        egui::DragAndDrop::clear_payload(ui.ctx());
                    }

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui.button("➕ 新增字段").clicked() {
                            do_add_field = true;
                        }
                        if ui.button("━ 添加横线").on_hover_text("在字段之间添加分隔线").clicked() {
                            do_add_separator = true;
                        }
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button("💾 保存").clicked() { do_save = true; }

                        if !form.id.is_empty() {
                            if self.kc_pending_delete {
                                if ui.button("⚠ 确认删除").clicked() { do_delete_confirm = true; }
                                if ui.button("取消").clicked() { do_delete_cancel = true; }
                            } else {
                                if ui.button("🗑 删除").clicked() { do_delete_click = true; }
                            }
                        }
                    });
                });
            } else {
                // 无选中
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() / 3.0);
                    ui.label("从左侧选择记录，或点击 [➕ 新增记录]");
                });
            }
        });

        // ── 处理动作 ────────────────────────────────────────────────────
        if let Some(id) = select_id {
            // 选中已有记录 → 自动填充表单
            if let Some(entry) = self.keychain_mgr.find_entry(&id).cloned() {
                self.kc_selected_id = id;
                self.kc_pending_delete = false;
                self.kc_visible_fields.clear();
                self.kc_edit_form = Some(KcEditForm {
                    id: entry.id,
                    name: entry.name,
                    tags_text: entry.tags.join(", "),
                    fields: entry.fields,
                });
            }
        }

        if do_new {
            self.kc_selected_id.clear();
            self.kc_pending_delete = false;
            self.kc_visible_fields.clear();
            self.kc_edit_form = Some(KcEditForm {
                fields: vec![
                    ("网址".into(), String::new()),
                    ("用户名".into(), String::new()),
                    ("密码".into(), String::new()),
                ],
                ..Default::default()
            });
            self.status = "新建密码记录".into();
        }

        if do_add_field {
            if let Some(form) = &mut self.kc_edit_form {
                form.fields.push((String::new(), String::new()));
            }
        }

        if do_add_separator {
            if let Some(form) = &mut self.kc_edit_form {
                form.fields.push((KEYCHAIN_SEPARATOR_MARKER.into(), String::new()));
            }
        }

        if let Some(idx) = do_remove_field {
            if let Some(form) = &mut self.kc_edit_form {
                if idx < form.fields.len() {
                    form.fields.remove(idx);
                }
            }
        }

        if let Some((from, to)) = do_reorder_field {
            if let Some(form) = &mut self.kc_edit_form {
                if from < form.fields.len() && to <= form.fields.len() {
                    let field = form.fields.remove(from);
                    let target = if from < to { to - 1 } else { to };
                    let target = target.min(form.fields.len());
                    form.fields.insert(target, field);
                    if egui::DragAndDrop::has_payload_of_type::<usize>(ctx) {
                        egui::DragAndDrop::set_payload(ctx, target);
                    }
                }
            }
        }

        if do_save {
            if let Some(form) = self.kc_edit_form.take() {
                if form.name.trim().is_empty() {
                    self.status = "错误：名称不能为空".into();
                    self.kc_edit_form = Some(form);
                } else {
                    let tags: Vec<String> = form.tags_text
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    let entry = keychain::KeychainEntry {
                        id: form.id.clone(),
                        name: form.name.trim().to_string(),
                        tags,
                        fields: form.fields.clone().into_iter()
                            .filter(|(k, _)| k == KEYCHAIN_SEPARATOR_MARKER || !k.trim().is_empty())
                            .collect(),
                    };
                    let name = entry.name.clone();
                    if entry.id.is_empty() {
                        // 新增
                        match self.keychain_mgr.add_entry(entry) {
                            Err(error) => {
                                self.status = format!("❌ 保存失败：{error}");
                                self.kc_edit_form = Some(form);
                            }
                            Ok(()) => {
                                if let Some(last) = self.keychain_mgr.data.entries.last() {
                                    self.kc_selected_id = last.id.clone();
                                    // 保存后重新填充表单以获得 id
                                    self.kc_edit_form = Some(KcEditForm {
                                        id: last.id.clone(),
                                        name: last.name.clone(),
                                        tags_text: last.tags.join(", "),
                                        fields: last.fields.clone(),
                                    });
                                }
                                self.status = format!("已新增：{}", name);
                                self.kc_visible_fields.clear();
                            }
                        }
                    } else {
                        let id = entry.id.clone();
                        match self.keychain_mgr.update_entry(&id, entry) {
                            Err(error) => {
                                self.status = format!("❌ 保存失败：{error}");
                                self.kc_edit_form = Some(form);
                            }
                            Ok(()) => {
                                // 保存后刷新表单
                                if let Some(saved) = self.keychain_mgr.find_entry(&id).cloned() {
                                    self.kc_edit_form = Some(KcEditForm {
                                        id: saved.id,
                                        name: saved.name,
                                        tags_text: saved.tags.join(", "),
                                        fields: saved.fields,
                                    });
                                }
                                self.status = format!("已更新：{}", name);
                                self.kc_visible_fields.clear();
                            }
                        }
                    }
                }
            }
        }

        if do_delete_click { self.kc_pending_delete = true; }
        if do_delete_cancel { self.kc_pending_delete = false; }
        if do_delete_confirm {
            let name = self.keychain_mgr.find_entry(&self.kc_selected_id)
                .map(|e| e.name.clone()).unwrap_or_default();
            if let Err(error) = self.keychain_mgr.delete_entry(&self.kc_selected_id) {
                self.status = format!("❌ 删除失败：{error}");
                self.kc_pending_delete = false;
                return;
            }
            self.kc_selected_id.clear();
            self.kc_pending_delete = false;
            self.kc_edit_form = None;
            self.kc_visible_fields.clear();
            self.status = format!("已删除：{}", name);
        }
    }

    // ── Codex 换 Key UI ──────────────────────────────────────────────────────

    fn ui_codex(&mut self, ctx: &egui::Context) {
        if !self.codex_auto_loaded {
            self.codex_auto_loaded = true;
            // 读 auth.json，并把「当前 key」对齐到真实值（含上次对调未落盘的修复）
            self.codex_refresh_current();
        }

        let mut do_read = false;
        let mut do_save = false;
        let mut do_restart = false;
        let mut do_switch = false;
        let mut do_restore = false;
        let mut do_add_history = false;
        let mut fill_new: Option<usize> = None;
        let mut delete_history: Option<usize> = None;
        let mut start_source_edit: Option<usize> = None;
        let mut save_source: Option<usize> = None;
        let mut cancel_source_edit = false;

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(ui_theme::SPACE_2);
                ui_theme::hint(
                    ui,
                    "关闭 ChatGPT → 替换 auth.json 中的 OPENAI_API_KEY → 重新拉起；成功后「当前 key / 替换为」自动对调，再点一次即可换回。",
                );
                ui.add_space(ui_theme::SPACE_4);

                // ── 当前状态：只读，始终来自 auth.json ──
                ui_theme::card(ui, |ui| {
                ui_theme::section_title(ui, "当前 Key");
                ui.horizontal(|ui| {
                    ui.label("当前值：");
                    if !self.codex_current_key.is_empty() {
                        let key = self.codex_current_key.clone();
                        let shown = if self.codex_keys_visible {
                            key.clone()
                        } else {
                            codex::mask_key(&key)
                        };
                        ui.label(egui::RichText::new(shown).monospace());
                        if ui.small_button("📋").on_hover_text("复制当前 key").clicked() {
                            ui.output_mut(|o| o.copied_text = key);
                        }
                        let eye = if self.codex_keys_visible { "🙈" } else { "👁" };
                        if ui
                            .small_button(eye)
                            .on_hover_text("显示/隐藏")
                            .clicked()
                        {
                            self.codex_keys_visible = !self.codex_keys_visible;
                        }
                        let auth_path = codex::resolve_auth_path(
                            &self.config_mgr.data.global.codex_auth_path,
                        );
                        ui.label(
                            egui::RichText::new(format!(
                                "（只读，来自 {}）",
                                auth_path.display()
                            ))
                            .small()
                            .weak(),
                        );
                    } else if !self.codex_current_key_err.is_empty() {
                        ui.label(
                            egui::RichText::new(self.codex_current_key_err.as_str())
                                .small()
                                .weak(),
                        );
                    } else {
                        ui.label(egui::RichText::new("（未读取）").weak());
                    }
                    if ui
                        .button("🔄 读取")
                        .on_hover_text("重新从 auth.json 读取当前 key")
                        .clicked()
                    {
                        do_read = true;
                    }
                });
                });
                ui.add_space(ui_theme::SPACE_4);

                // ── key 配置 ──
                ui_theme::card(ui, |ui| {
                ui_theme::section_title(ui, "替换为");
                ui.add_enabled_ui(!self.codex_running, |ui| {
                    egui::Grid::new("codex_keys")
                        .num_columns(2)
                        .spacing([8.0, 6.0])
                        .min_col_width(60.0)
                        .show(ui, |ui| {
                            ui.label("替换为 key:");
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let new = self.config_mgr.data.global.codex_new_key.clone();
                                    if ui.small_button("📋").on_hover_text("复制「替换为」的 key").clicked() {
                                        ui.output_mut(|o| o.copied_text = new);
                                    }
                                    let eye = if self.codex_keys_visible { "🙈" } else { "👁" };
                                    if ui
                                        .small_button(eye)
                                        .on_hover_text("显示/隐藏")
                                        .clicked()
                                    {
                                        self.codex_keys_visible = !self.codex_keys_visible;
                                    }
                                    let resp = ui.add(
                                        egui::TextEdit::singleline(
                                            &mut self.config_mgr.data.global.codex_new_key,
                                        )
                                        .password(!self.codex_keys_visible)
                                        .hint_text("要写入 auth.json 的新 key")
                                        .desired_width(ui.available_width()),
                                    );
                                    if resp.changed() {
                                        let _ = self.config_mgr.save();
                                    }
                                },
                            );
                            ui.end_row();
                        });

                    ui.add_space(6.0);
                    egui::CollapsingHeader::new(
                        "Key 记录列表（只存本机 launcher_config.json，仅用于查看/复制/填入「替换为 key」，不改 auth.json）",
                    )
                        .default_open(true)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.codex_history_input)
                                        .hint_text("粘贴要记录的 key")
                                        .desired_width(220.0),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(
                                        &mut self.codex_history_source_input,
                                    )
                                    .hint_text("来源/备注（可选）")
                                    .desired_width(140.0),
                                );
                                if ui
                                    .button("➕ 添加")
                                    .on_hover_text("只加进下面的记录列表，不会写入 auth.json")
                                    .clicked()
                                {
                                    do_add_history = true;
                                }
                            });

                            ui.add_space(4.0);
                            let history =
                                self.config_mgr.data.global.codex_key_history.clone();
                            if history.is_empty() {
                                ui.label(
                                    egui::RichText::new(
                                        "（暂无记录，可粘贴 key 后点「➕ 添加」）",
                                    )
                                    .size(12.0)
                                    .weak(),
                                );
                            } else {
                                egui::ScrollArea::vertical()
                                    .max_height(150.0)
                                    .show(ui, |ui| {
                                        for (i, entry) in history.iter().enumerate() {
                                            let revealed = self
                                                .codex_history_revealed
                                                .contains(&entry.key);
                                            let editing = self
                                                .codex_history_edit
                                                .as_ref()
                                                .map_or(false, |e| e.key == entry.key);
                                            ui.horizontal(|ui| {
                                                let shown = if revealed {
                                                    entry.key.clone()
                                                } else {
                                                    codex::mask_key(&entry.key)
                                                };
                                                ui.label(
                                                    egui::RichText::new(shown).monospace(),
                                                );

                                                if editing {
                                                    if let Some(edit) =
                                                        self.codex_history_edit.as_mut()
                                                    {
                                                        let resp = ui.add(
                                                            egui::TextEdit::singleline(
                                                                &mut edit.source,
                                                            )
                                                            .hint_text("来源/备注")
                                                            .desired_width(150.0),
                                                        );
                                                        if ui.small_button("保存").clicked()
                                                            || (resp.lost_focus()
                                                                && ui.input(|i| {
                                                                    i.key_pressed(
                                                                        egui::Key::Enter,
                                                                    )
                                                                }))
                                                        {
                                                            save_source = Some(i);
                                                        }
                                                        if ui.small_button("取消").clicked() {
                                                            cancel_source_edit = true;
                                                        }
                                                    }
                                                } else {
                                                    let source_text = if entry.source.is_empty()
                                                    {
                                                        "来源：未填写".to_string()
                                                    } else {
                                                        format!("来源：{}", entry.source)
                                                    };
                                                    ui.label(
                                                        egui::RichText::new(source_text)
                                                            .size(12.0)
                                                            .weak(),
                                                    );
                                                    if ui
                                                        .small_button("编辑")
                                                        .on_hover_text("编辑来源/备注")
                                                        .clicked()
                                                    {
                                                        start_source_edit = Some(i);
                                                    }
                                                }

                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if ui
                                                            .small_button("🗑")
                                                            .on_hover_text("从记录列表中删除")
                                                            .clicked()
                                                        {
                                                            delete_history = Some(i);
                                                        }
                                                        if ui
                                                            .small_button("📋")
                                                            .on_hover_text("复制完整 key")
                                                            .clicked()
                                                        {
                                                            ui.output_mut(|o| {
                                                                o.copied_text = entry.key.clone()
                                                            });
                                                        }
                                                        let eye =
                                                            if revealed { "🙈" } else { "👁" };
                                                        if ui
                                                            .small_button(eye)
                                                            .on_hover_text("显示/隐藏")
                                                            .clicked()
                                                        {
                                                            if revealed {
                                                                self.codex_history_revealed
                                                                    .remove(&entry.key);
                                                            } else {
                                                                self.codex_history_revealed
                                                                    .insert(entry.key.clone());
                                                            }
                                                        }
                                                        if ui
                                                            .small_button("→替换")
                                                            .on_hover_text("填入「替换为 key」输入框，不写 auth.json")
                                                            .clicked()
                                                        {
                                                            fill_new = Some(i);
                                                        }
                                                    },
                                                );
                                            });
                                        }
                                    });
                            }
                        });
                });
                });

                ui.add_space(ui_theme::SPACE_4);

                let can_start = !self.codex_running
                    && !self.codex_model_running
                    && self.codex_confirm.is_none();
                // 读不到当前 key（文件损坏/缺字段/无权限）时不允许执行，避免白关一次 ChatGPT
                let can_switch =
                    can_start && self.codex_current_key_err.is_empty() && !self.codex_current_key.is_empty();
                ui_theme::card(ui, |ui| {
                ui_theme::section_title(ui, "操作");
                ui.horizontal(|ui| {
                    if ui
                        .button("💾 保存配置")
                        .on_hover_text("立即写入 launcher_config.json（修改时已自动保存）")
                        .clicked()
                    {
                        do_save = true;
                    }
                    let restart_btn = egui::Button::new("🔄 仅重启 ChatGPT");
                    if ui
                        .add_enabled(can_start, restart_btn)
                        .on_hover_text("只关闭并重新拉起 ChatGPT，不修改 auth.json、不换 key")
                        .clicked()
                    {
                        do_restart = true;
                    }
                    let run_btn = egui::Button::new(
                        egui::RichText::new("🚀 关闭 ChatGPT → 替换 auth.json → 重启").strong(),
                    );
                    let run_resp = ui.add_enabled(can_switch, run_btn);
                    let tip = if !self.codex_current_key_err.is_empty() {
                        format!(
                            "auth.json 读取失败，先修复后再换：{}",
                            self.codex_current_key_err
                        )
                    } else {
                        "真正把 ~/.codex/auth.json 里的 OPENAI_API_KEY 改成「替换为」的 key"
                            .to_string()
                    };
                    if run_resp.on_hover_text(tip).clicked() {
                        do_switch = true;
                    }
                    if self.codex_running {
                        ui.add(egui::Spinner::new());
                        ui.label("执行中…");
                    }
                });
                ui_theme::hint(
                    ui,
                    "「仅重启」只关闭并拉起 ChatGPT，不改任何文件；「替换 auth.json」会先备份、写入并回读校验。",
                );
                });
                ui.add_space(ui_theme::SPACE_4);

                // 备份恢复
                let backup_dir = self.codex_backup_dir();
                let backups = codex::list_backups(&backup_dir);
                egui::CollapsingHeader::new(format!("备份与还原（{} 个备份）", backups.len()))
                    .default_open(false)
                    .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let restore_btn = egui::Button::new("↩ 恢复最近的备份");
                    let restore_tip = if backups.is_empty() {
                        format!("{} 里还没有 auth.json 备份", backup_dir.display())
                    } else {
                        format!(
                            "用最近一次备份覆盖 auth.json：\n{}",
                            backups.last().unwrap().display()
                        )
                    };
                    if ui
                        .add_enabled(can_start && !backups.is_empty(), restore_btn)
                        .on_hover_text(restore_tip)
                        .clicked()
                    {
                        do_restore = true;
                    }
                    ui.label(
                        egui::RichText::new(format!("{} 个备份", backups.len()))
                            .size(12.0)
                            .weak(),
                    );
                });
                    });

                egui::CollapsingHeader::new("执行日志")
                    .default_open(false)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(220.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                if self.codex_log.is_empty() {
                                    ui.label(egui::RichText::new("（尚未执行）").weak());
                                }
                                for line in &self.codex_log {
                                    ui.label(egui::RichText::new(line).monospace().small());
                                }
                            });
                    });

                egui::CollapsingHeader::new("高级设置")
                    .default_open(false)
                    .show(ui, |ui| {
                    egui::Grid::new("codex_advanced")
                        .num_columns(2)
                        .spacing([8.0, 6.0])
                        .min_col_width(60.0)
                        .show(ui, |ui| {
                            ui.label("auth.json:");
                            let resp = ui.add(
                                egui::TextEdit::singleline(
                                    &mut self.config_mgr.data.global.codex_auth_path,
                                )
                                .hint_text("留空 = 用户目录\\.codex\\auth.json")
                                .desired_width(f32::INFINITY),
                            );
                            if resp.changed() {
                                let _ = self.config_mgr.save();
                            }
                            ui.end_row();

                            ui.label("进程名:");
                            let resp = ui.add(
                                egui::TextEdit::singleline(
                                    &mut self.config_mgr.data.global.codex_process_name,
                                )
                                .hint_text("留空 = ChatGPT.exe")
                                .desired_width(f32::INFINITY),
                            );
                            if resp.changed() {
                                let _ = self.config_mgr.save();
                            }
                            ui.end_row();

                            ui.label("启动入口:");
                            let resp = ui.add(
                                egui::TextEdit::singleline(
                                    &mut self.config_mgr.data.global.codex_app_id,
                                )
                                .hint_text("留空 = OpenAI.Codex_2p2nqsd0c76g0!App")
                                .desired_width(f32::INFINITY),
                            );
                            if resp.changed() {
                                let _ = self.config_mgr.save();
                            }
                            ui.end_row();
                        });
                    ui.label(
                        egui::RichText::new("启动入口可填 MSIX 的 AppID，或 ChatGPT.exe 的完整路径")
                            .size(12.0)
                            .weak(),
                    );
                    });
            });
        });

        if do_add_history {
            let input = self.codex_history_input.trim().to_string();
            let source = self.codex_history_source_input.trim().to_string();
            if input.is_empty() {
                self.status = "❌ 请先粘贴要记录的 key".into();
            } else if self.add_key_history(&input, &source) {
                self.codex_history_input.clear();
                self.codex_history_source_input.clear();
            }
        }
        if let Some(i) = fill_new {
            if let Some(key) = self
                .config_mgr
                .data
                .global
                .codex_key_history
                .get(i)
                .map(|e| e.key.clone())
            {
                self.config_mgr.data.global.codex_new_key = key;
                let _ = self.config_mgr.save();
                self.status = "已把记录填入「替换为 key」".into();
            }
        }
        if let Some(i) = delete_history {
            if i < self.config_mgr.data.global.codex_key_history.len() {
                let removed = self.config_mgr.data.global.codex_key_history.remove(i);
                self.codex_history_revealed.remove(&removed.key);
                if self
                    .codex_history_edit
                    .as_ref()
                    .map_or(false, |e| e.key == removed.key)
                {
                    self.codex_history_edit = None;
                }
                let _ = self.config_mgr.save();
                self.status = format!("🗑 已删除记录：{}", codex::mask_key(&removed.key));
            }
        }
        if let Some(i) = start_source_edit {
            let new_edit = self
                .config_mgr
                .data
                .global
                .codex_key_history
                .get(i)
                .map(|e| CodexHistoryEdit {
                    key: e.key.clone(),
                    source: e.source.clone(),
                });
            if let Some(edit) = new_edit {
                self.codex_history_edit = Some(edit);
            }
        }
        if save_source.is_some() {
            if let Some(edit) = self.codex_history_edit.take() {
                if let Some(entry) = self
                    .config_mgr
                    .data
                    .global
                    .codex_key_history
                    .iter_mut()
                    .find(|e| e.key == edit.key)
                {
                    entry.source = edit.source.trim().to_string();
                }
                let _ = self.config_mgr.save();
                self.status = "✅ 来源/备注已保存".into();
            }
        }
        if cancel_source_edit {
            self.codex_history_edit = None;
        }

        if do_save {
            match self.config_mgr.save() {
                Ok(()) => {
                    self.status = format!("✅ 配置已保存：{}", self.config_mgr.config_path)
                }
                Err(e) => self.status = format!("❌ 保存失败：{}", e),
            }
        }

        if do_read {
            self.codex_refresh_current();
            self.status = if !self.codex_current_key_err.is_empty() {
                format!("读取失败：{}", self.codex_current_key_err)
            } else {
                "已重新读取 auth.json，「当前 key」已同步到实际值".to_string()
            };
        }

        if do_switch {
            // 执行前再读一次，确保「当前 key」就是 auth.json 里的真实值
            self.codex_refresh_current();
            let old_key = self.config_mgr.data.global.codex_old_key.trim().to_string();
            let new_key = self.config_mgr.data.global.codex_new_key.trim().to_string();
            if old_key.is_empty() {
                self.status = "❌ 未能从 auth.json 读到当前 key，请检查文件后点「读取」".into();
            } else if new_key.is_empty() {
                self.status = "❌ 请填写「替换为 key」".into();
            } else if old_key == new_key {
                self.status = "❌ 「替换为 key」就是当前正在使用的 key，请换成另一个".into();
            } else {
                self.codex_confirm = Some(CodexConfirm::Switch);
                self.status = "等待确认：请检查 ChatGPT 是否正在思考中".into();
            }
        }

        if do_restart {
            self.codex_confirm = Some(CodexConfirm::Restart);
            self.status = "等待确认：请检查 ChatGPT 是否正在思考中".into();
        }

        if do_restore {
            self.codex_confirm = Some(CodexConfirm::Restore);
            self.status = "等待确认：恢复最近一次 auth.json 备份".into();
        }
    }

    /// 添加一条 key 记录（去重、最新在前、最多保留 50 条），返回是否新增
    fn add_key_history(&mut self, key: &str, source: &str) -> bool {
        let key = key.trim().to_string();
        let source = source.trim().to_string();
        if key.is_empty() {
            self.status = "❌ 要记录的 key 为空".into();
            return false;
        }
        if self
            .config_mgr
            .data
            .global
            .codex_key_history
            .iter()
            .any(|e| e.key == key)
        {
            self.status = "该 key 已在记录列表中".into();
            return false;
        }
        self.config_mgr
            .data
            .global
            .codex_key_history
            .insert(0, config::CodexKeyEntry { key, source });
        self.config_mgr.data.global.codex_key_history.truncate(50);
        match self.config_mgr.save() {
            Ok(()) => {
                self.status = "✅ 已加入 Key 记录列表".into();
                true
            }
            Err(e) => {
                self.status = format!("❌ 保存失败：{}", e);
                true
            }
        }
    }

    /// 执行前的确认弹窗：避免在 ChatGPT 生成回复时被直接关掉
    fn ui_codex_confirm(&mut self, ctx: &egui::Context) {
        let Some(kind) = self.codex_confirm.clone() else {
            return;
        };
        let mut confirm = false;
        let mut cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape));

        let restore_name = codex::latest_backup(&self.codex_backup_dir())
            .and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_default();

        let kind_for_ui = kind.clone();
        let migrate_count = match &kind_for_ui {
            CodexConfirm::Model(m) => {
                let target = self.codex_thread_target.unwrap_or(*m);
                if target == *m {
                    self.codex_thread_selected.len()
                } else {
                    0
                }
            }
            _ => 0,
        };
        egui::Window::new("请确认")
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(false)
            .movable(false)
            .show(ctx, |ui| {
                let kind = &kind_for_ui;
                ui.set_width(420.0);
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new("请检查 ChatGPT 程序是否在思考中。").size(15.0),
                );
                ui.label(
                    egui::RichText::new(
                        "如果正在生成回复，重启会中断当前输出。建议等它结束后再继续。",
                    )
                    .size(12.0)
                    .weak(),
                );
                ui.add_space(6.0);
                let detail = match kind {
                    CodexConfirm::Switch => {
                        "确认后将：关闭 ChatGPT → 备份并替换 auth.json → 重新拉起 ChatGPT → 对调「当前 key / 替换为」。"
                            .to_string()
                    }
                    CodexConfirm::Restart => {
                        "确认后将：关闭 ChatGPT → 重新拉起 ChatGPT（不修改 auth.json）。"
                            .to_string()
                    }
                    CodexConfirm::Restore => format!(
                        "确认后将：关闭 ChatGPT → 备份当前 auth.json → 用 {} 覆盖 → 重新拉起 ChatGPT。",
                        if restore_name.is_empty() {
                            "（没有可用备份）"
                        } else {
                            restore_name.as_str()
                        }
                    ),
                    CodexConfirm::Model(model) => {
                        let tail = if model.needs_template() {
                            format!("使用模板 {}。", model.template_file())
                        } else {
                            "ACC 不需要模板：恢复切换前的模型名与档位。".to_string()
                        };
                        let migrate = if migrate_count > 0 {
                            format!(
                                "\n将同时迁移 {migrate_count} 条旧会话到该端点（会先备份 state_5.sqlite，只改模型与端点，不动档位）。"
                            )
                        } else {
                            String::new()
                        };
                        format!(
                            "确认后将：备份 config.toml / models.json / auth.json / .codex-global-state.json → 关闭 ChatGPT（会中断正在生成的回复，历史会话不受影响）→ 合并写入模型配置（其余配置原样保留）→ 重新拉起 ChatGPT。\n{}{}",
                            tail, migrate
                        )
                    }
                    CodexConfirm::ModelRestore(stamp) => format!(
                        "确认后将：备份当前 config.toml → 关闭 ChatGPT → 用 {} 的配置覆盖 config.toml → 重新拉起 ChatGPT。",
                        stamp
                    ),
                };
                ui.label(egui::RichText::new(detail).size(12.0).weak());
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("确认启动").clicked() {
                        confirm = true;
                    }
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                });
            });

        if confirm {
            self.codex_confirm = None;
            match kind.clone() {
                CodexConfirm::Switch => self.start_codex_switch(ctx),
                CodexConfirm::Restart => self.start_codex_restart(ctx),
                CodexConfirm::Restore => self.start_codex_restore(ctx),
                CodexConfirm::Model(model) => self.start_codex_model(model, ctx),
                CodexConfirm::ModelRestore(stamp) => self.start_codex_model_restore(&stamp, ctx),
            }
        } else if cancel {
            self.codex_confirm = None;
            self.status = "已取消".into();
        }
    }

    fn start_codex_restart(&mut self, ctx: &egui::Context) {
        if self.codex_running || self.codex_model_running {
            return;
        }
        let process_name = self.config_mgr.data.global.codex_process_name.clone();
        let app_id = self.config_mgr.data.global.codex_app_id.clone();

        let (tx, rx) = std::sync::mpsc::channel::<codex::Event>();
        self.codex_rx = Some(rx);
        self.codex_running = true;
        self.codex_log.clear();
        self.codex_log
            .push("开始重启 ChatGPT（不换 Key）…".to_string());

        std::thread::spawn(move || {
            let mut send = |msg: String| {
                let _ = tx.send(codex::Event::Log(msg));
            };
            let outcome = codex::run_restart(&process_name, &app_id, &mut send);
            let _ = tx.send(codex::Event::Done(outcome));
        });

        self.status = "正在重启 ChatGPT…".into();
        ctx.request_repaint();
    }

    /// 读取 auth.json 的当前 key，并让「当前 key」始终跟随它。
    ///
    /// 「当前 key」在新的交互里是只读的，唯一来源就是 auth.json，所以每次刷新都会：
    /// 1. 修正上次「执行成功但对调没落盘」的情况；
    /// 2. 把「当前 key」对齐到真实值，避免界面里存着一个过期的 key。
    fn codex_refresh_current(&mut self) {
        match codex::read_current_key(&self.config_mgr.data.global.codex_auth_path) {
            Ok(key) => {
                self.codex_current_key = key.to_string();
                self.codex_current_key_err.clear();
            }
            Err(e) => {
                self.codex_current_key.clear();
                self.codex_current_key_err = e;
                return;
            }
        }

        let current = self.codex_current_key.clone();
        let changed = config::adopt_codex_current_key(
            &mut self.config_mgr.data.global.codex_old_key,
            &mut self.config_mgr.data.global.codex_new_key,
            &current,
        );
        if changed {
            match self.config_mgr.save() {
                Ok(()) => self
                    .codex_log
                    .push("ℹ 已按 auth.json 同步「当前 key」".to_string()),
                Err(e) => self
                    .codex_log
                    .push(format!("⚠ 同步「当前 key」后保存失败：{}", e)),
            }
        }
    }

    /// 备份目录：与 launcher_config.json 同级下的 backup/
    fn codex_backup_dir(&self) -> std::path::PathBuf {
        std::path::Path::new(&self.config_mgr.config_path)
            .parent()
            .map(|p| p.join("backup"))
            .unwrap_or_else(|| std::path::PathBuf::from("backup"))
    }

    fn start_codex_switch(&mut self, ctx: &egui::Context) {
        if self.codex_running || self.codex_model_running {
            return;
        }
        let old_key = self.config_mgr.data.global.codex_old_key.trim().to_string();
        let new_key = self.config_mgr.data.global.codex_new_key.trim().to_string();
        if old_key.is_empty() {
            self.status = "❌ 未能从 auth.json 读到当前 key，请检查文件后点「读取」".into();
            return;
        }
        if new_key.is_empty() {
            self.status = "❌ 请填写「替换为 key」".into();
            return;
        }
        if old_key == new_key {
            self.status = "❌ 「替换为 key」就是当前正在使用的 key，请换成另一个".into();
            return;
        }

        let backup_dir = self.codex_backup_dir();
        let vault_key = match self.config_mgr.vault_key() {
            Ok(key) => key,
            Err(error) => {
                self.status = format!("❌ 无法读取加密密钥：{error}");
                return;
            }
        };

        let req = codex::Request {
            auth_path: self.config_mgr.data.global.codex_auth_path.clone(),
            process_name: self.config_mgr.data.global.codex_process_name.clone(),
            app_id: self.config_mgr.data.global.codex_app_id.clone(),
            backup_dir,
            old_key,
            new_key,
            vault_key: vault_key.clone(),
        };

        let (tx, rx) = std::sync::mpsc::channel::<codex::Event>();
        self.codex_rx = Some(rx);
        self.codex_running = true;
        self.codex_log.clear();
        self.codex_log.push("开始执行…".to_string());

        let config_path = self.config_mgr.config_path.clone();
        std::thread::spawn(move || {
            let mut send = |msg: String| {
                let _ = tx.send(codex::Event::Log(msg));
            };
            let outcome = codex::run_switch(&req, &mut send);
            // 对调结果直接落盘，不依赖窗口是否可见 / 是否还在轮询
            if outcome.success && outcome.key_changed {
                if let Err(e) =
                    config::set_codex_key_slots(
                        &config_path,
                        &outcome.new_used,
                        &outcome.old_used,
                        &vault_key,
                    )
                {
                    let _ = tx.send(codex::Event::Log(format!(
                        "⚠ 后台保存「当前 key / 替换为」失败：{}",
                        e
                    )));
                }
            }
            let _ = tx.send(codex::Event::Done(outcome));
        });

        self.status = "正在执行：关闭 ChatGPT → 替换 auth.json → 重启…".into();
        ctx.request_repaint();
    }

    fn start_codex_restore(&mut self, ctx: &egui::Context) {
        if self.codex_running || self.codex_model_running {
            return;
        }
        let backup_dir = self.codex_backup_dir();
        let Some(backup_file) = codex::latest_backup(&backup_dir) else {
            self.status = "❌ 备份目录里没有可恢复的 auth.json 备份".into();
            return;
        };
        let vault_key = match self.config_mgr.vault_key() {
            Ok(key) => key,
            Err(error) => {
                self.status = format!("❌ 无法读取加密密钥：{error}");
                return;
            }
        };

        let req = codex::RestoreRequest {
            auth_path: self.config_mgr.data.global.codex_auth_path.clone(),
            process_name: self.config_mgr.data.global.codex_process_name.clone(),
            app_id: self.config_mgr.data.global.codex_app_id.clone(),
            backup_dir,
            backup_file,
            vault_key,
        };

        let (tx, rx) = std::sync::mpsc::channel::<codex::Event>();
        self.codex_rx = Some(rx);
        self.codex_running = true;
        self.codex_log.clear();
        self.codex_log.push("开始恢复最近的 auth.json 备份…".to_string());

        std::thread::spawn(move || {
            let mut send = |msg: String| {
                let _ = tx.send(codex::Event::Log(msg));
            };
            let outcome = codex::run_restore(&req, &mut send);
            let _ = tx.send(codex::Event::Done(outcome));
        });

        self.status = "正在执行：关闭 ChatGPT → 恢复备份 → 重启…".into();
        ctx.request_repaint();
    }

    fn poll_codex_events(&mut self, ctx: &egui::Context) {
        if self.codex_rx.is_none() {
            return;
        }

        let mut events = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = self.codex_rx.as_ref() {
            loop {
                match rx.try_recv() {
                    Ok(ev) => events.push(ev),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        let mut finished: Option<codex::Outcome> = None;
        for ev in events {
            match ev {
                codex::Event::Log(msg) => self.codex_log.push(msg),
                codex::Event::Done(outcome) => finished = Some(outcome),
            }
        }

        if let Some(outcome) = finished {
            self.codex_rx = None;
            self.codex_running = false;
            self.codex_log = outcome.log;
            if outcome.success {
                if outcome.key_changed {
                    // 按实际使用过的 key 对调：「当前 key」= 刚写入的，「替换为」= 原来的
                    self.config_mgr.data.global.codex_old_key = outcome.new_used;
                    self.config_mgr.data.global.codex_new_key = outcome.old_used;
                    if let Err(e) = self.config_mgr.save() {
                        self.codex_log
                            .push(format!("⚠ 保存「当前 key / 替换为」失败：{}", e));
                    }
                    self.codex_refresh_current();
                } else if outcome.restored {
                    // 恢复备份后「当前 key」跟随文件即可，不做对调
                    self.codex_refresh_current();
                }
                self.status = if outcome.restored {
                    if outcome.launch_ok {
                        "✅ 已恢复备份并重启 ChatGPT".into()
                    } else {
                        "⚠ 已恢复备份，但 ChatGPT 启动未确认".into()
                    }
                } else if outcome.key_changed {
                    if outcome.launch_ok {
                        "✅ 已换 Key 并重启 ChatGPT".into()
                    } else {
                        "⚠ Key 已切换，但 ChatGPT 启动未确认".into()
                    }
                } else {
                    "✅ ChatGPT 已重启（未修改 auth.json）".into()
                };
            } else {
                self.codex_refresh_current();
                self.status = if outcome.restored {
                    "❌ 恢复备份失败，详见执行日志".into()
                } else if outcome.key_changed {
                    "❌ 换 Key 失败，详见执行日志".into()
                } else {
                    "❌ 重启失败，详见执行日志".into()
                };
            }
        } else if disconnected {
            self.codex_rx = None;
            self.codex_running = false;
            self.codex_log.push("❌ 后台任务异常结束".into());
            self.status = "❌ 后台任务异常结束".into();
        }

        if self.codex_running {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }
    }

    // ── Codex 换模型 UI ──────────────────────────────────────────────────────

    fn ui_codex_model(&mut self, ctx: &egui::Context) {
        if !self.codex_model_auto_loaded {
            self.codex_model_auto_loaded = true;
            self.codex_model_refresh_current();
            self.refresh_codex_model_templates();
        }
        if !self.codex_deepseek_key_loaded {
            self.codex_deepseek_key_loaded = true;
            self.codex_deepseek_key = self.config_mgr.data.global.codex_deepseek_key.clone();
        }

        let mut do_refresh = false;
        let mut do_save_ds_key = false;
        let mut do_reload_ds_key = false;
        let mut ask: Option<codex_model::ModelKind> = None;
        let mut ask_restore: Option<String> = None;

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(ui_theme::SPACE_2);
                ui_theme::hint(
                    ui,
                    "备份 → 关闭 ChatGPT → 合并写入 config.toml → 重新拉起；只改模型相关几项，其余配置与历史会话不动。",
                );
                ui.add_space(ui_theme::SPACE_4);

                ui_theme::card(ui, |ui| {
                ui_theme::section_title(ui, "当前状态");
                ui.horizontal(|ui| {
                    ui.label("生效模型：");
                    if !self.codex_model_current.is_empty() {
                        ui.label(
                            egui::RichText::new(self.codex_model_current.as_str())
                                .monospace()
                                .strong(),
                        );
                    } else if !self.codex_model_current_err.is_empty() {
                        ui.label(
                            egui::RichText::new(self.codex_model_current_err.as_str())
                                .small()
                                .weak(),
                        );
                    } else {
                        ui.label(egui::RichText::new("（未读取）").weak());
                    }
                    if ui
                        .button("🔄 刷新")
                        .on_hover_text("重新读取 config.toml 与模板状态")
                        .clicked()
                    {
                        do_refresh = true;
                    }
                    ui.label(
                        egui::RichText::new(format!(
                            "（来自 {}）",
                            codex_model::resolve_config_path(
                                &self.config_mgr.data.global.codex_config_path
                            )
                            .display()
                        ))
                        .small()
                        .weak(),
                    );
                });
                });
                ui.add_space(ui_theme::SPACE_4);

                let can_start = !self.codex_running
                    && !self.codex_model_running
                    && self.codex_confirm.is_none();
                let templates = self.codex_model_templates.clone();
                ui.columns(2, |columns| {
                    for (index, info) in templates.iter().enumerate() {
                        let Some(column) = columns.get_mut(index) else {
                            continue;
                        };
                        ui_theme::card(column, |ui| {
                            ui.heading(info.kind.label());
                            if info.kind.needs_template() {
                                let file_name = info
                                    .path
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default();
                                let line = if info.model.is_empty() {
                                    "模板未读取".to_string()
                                } else if file_name.is_empty() {
                                    format!("model：{}", info.model)
                                } else {
                                    format!("model：{}（模板：{}）", info.model, file_name)
                                };
                                let resp =
                                    ui.label(egui::RichText::new(line).small());
                                if !info.path.as_os_str().is_empty() {
                                    resp.on_hover_text(info.path.display().to_string());
                                }
                            } else {
                                ui.label(
                                    egui::RichText::new("无需模板：自动恢复切换前的模型")
                                        .small()
                                        .weak(),
                                );
                            }
                            if !info.warning.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!("⚠ {}", info.warning))
                                        .small()
                                        .color(egui::Color32::from_rgb(200, 80, 40)),
                                );
                            }

                            if info.kind == codex_model::ModelKind::Deepseek {
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new("Key").small().weak());
                                    let eye = if self.codex_deepseek_key_visible {
                                        "🙈"
                                    } else {
                                        "👁"
                                    };
                                    if ui
                                        .small_button("💾")
                                        .on_hover_text("保存 Key 到 config.deepseek.toml")
                                        .clicked()
                                    {
                                        do_save_ds_key = true;
                                    }
                                    if ui
                                        .small_button("🔄")
                                        .on_hover_text("从模板重新读取")
                                        .clicked()
                                    {
                                        do_reload_ds_key = true;
                                    }
                                    if ui
                                        .small_button(eye)
                                        .on_hover_text("显示/隐藏")
                                        .clicked()
                                    {
                                        self.codex_deepseek_key_visible =
                                            !self.codex_deepseek_key_visible;
                                    }
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.codex_deepseek_key)
                                            .password(!self.codex_deepseek_key_visible)
                                            .hint_text("DeepSeek key")
                                            .desired_width(ui.available_width()),
                                    );
                                });
                            } else {
                                // 与 DeepSeek 的 Key 行等高，保证两卡按钮位置对齐
                                ui.add_space(44.0);
                            }

                            // 已在目标端点且关键项齐全：禁用按钮，避免重复关闭/重启
                            let is_current = self.codex_model_active == Some(info.kind);
                            let button_text = if is_current {
                                format!("✅ 当前已是 {}", info.kind.label())
                            } else {
                                format!("🚀 使用 {} 模型启动", info.kind.label())
                            };
                            let button = egui::Button::new(
                                egui::RichText::new(button_text).strong(),
                            )
                            .min_size(egui::vec2(ui.available_width(), 42.0));
                            let enabled = can_start && !is_current;
                            let resp = ui.add_enabled(enabled, button);
                            if is_current {
                                resp.clone().on_hover_text(
                                    "当前配置已经是该端点，重复点击不会有任何改动",
                                );
                            } else if resp.clicked() {
                                ask = Some(info.kind);
                            }
                            let hint = if is_current {
                                "已生效，无需切换"
                            } else if info.kind.needs_template() {
                                "备份 → 关闭 ChatGPT → 合并写入 → 重启"
                            } else {
                                "备份 → 关闭 ChatGPT → 恢复切换前模型 → 重启"
                            };
                            ui.label(egui::RichText::new(hint).small().weak());
                        });
                    }
                });

                ui_theme::hint(
                    ui,
                    "只写入 model / model_provider / model_catalog_json / [model_providers.deepseek] / [desktop].enabled-reasoning-efforts，其余配置原样保留；切换前自动备份 4 个文件。",
                );

                // ── 会话迁移 / 还原（左右两栏）──────────────────────────────
                ui.add_space(ui_theme::SPACE_4);
                let avail_w = ui.available_width();
                let candidates = self.codex_thread_candidates.clone();
                let providers: Vec<String> = candidates
                    .iter()
                    .map(|t| t.provider.clone())
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .filter(|p| !p.is_empty())
                    .collect();
                let projects: Vec<String> = candidates
                    .iter()
                    .map(|t| t.project.clone())
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .filter(|p| !p.is_empty())
                    .collect();

                let mut filter = self.codex_thread_filter.clone();
                if !filter.is_empty()
                    && !providers.iter().any(|p| p.eq_ignore_ascii_case(&filter))
                {
                    filter.clear();
                }
                let mut project = self.codex_thread_project.clone();
                if !project.is_empty() && !projects.iter().any(|p| p == &project) {
                    project.clear();
                }
                let mut query = self.codex_thread_query.clone();
                let mut selected = self.codex_thread_selected.clone();
                let mut page = self.codex_thread_page;
                let mut refresh_now = false;
                let mut filters_changed = false;
                let mut target = self.codex_thread_target.unwrap_or_else(|| {
                    match self.codex_model_active {
                        Some(codex_model::ModelKind::Gpt) => codex_model::ModelKind::Deepseek,
                        _ => codex_model::ModelKind::Gpt,
                    }
                });
                let mut target_changed = false;

                let total = candidates.len();
                let matched: Vec<codex_threads::ThreadEntry> = candidates
                    .iter()
                    .filter(|t| filter.is_empty() || t.provider.eq_ignore_ascii_case(&filter))
                    .filter(|t| project.is_empty() || t.project == project)
                    .filter(|t| {
                        query.trim().is_empty()
                            || t.title.contains(query.trim())
                            || t.id.contains(query.trim())
                    })
                    .cloned()
                    .collect();
                const PAGE_SIZE: usize = 10;
                let pages = (matched.len() + PAGE_SIZE - 1) / PAGE_SIZE;
                if page >= pages {
                    page = pages.saturating_sub(1);
                }
                let start_idx = page * PAGE_SIZE;
                let visible: Vec<codex_threads::ThreadEntry> = matched
                    .iter()
                    .skip(start_idx)
                    .take(PAGE_SIZE)
                    .cloned()
                    .collect();

                ui.horizontal_top(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2((avail_w * 0.64).max(420.0), 460.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui_theme::card(ui, |ui| {
                                ui.set_min_height(430.0);
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new("历史会话模型端点跟随切换").strong());
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "已选 {} / 共 {} 条",
                                            selected.len(),
                                            total
                                        ))
                                        .small()
                                        .weak(),
                                    );
                                });
                                ui_theme::hint(
                                    ui,
                                    "勾选的会话会在下次切换时对齐目标 provider 与 model；只改 model / model_provider，不动推理档位；写库前会备份 state_5.sqlite。",
                                );
                                ui.add_space(ui_theme::SPACE_2);

                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new("目标端点").small().weak());
                                    egui::ComboBox::from_id_salt("codex_thread_target")
                                        .selected_text(target.label())
                                        .width(88.0)
                                        .show_ui(ui, |ui| {
                                            for k in codex_model::ModelKind::ALL {
                                                if ui
                                                    .selectable_label(target == k, k.label())
                                                    .clicked()
                                                {
                                                    target = k;
                                                    target_changed = true;
                                                }
                                            }
                                        });
                                    ui.label(egui::RichText::new("工程").small().weak());
                                    egui::ComboBox::from_id_salt("codex_thread_project")
                                        .selected_text(if project.is_empty() {
                                            "全部".to_string()
                                        } else {
                                            project.clone()
                                        })
                                        .width(110.0)
                                        .show_ui(ui, |ui| {
                                            if ui
                                                .selectable_label(project.is_empty(), "全部")
                                                .clicked()
                                            {
                                                project.clear();
                                                filters_changed = true;
                                            }
                                            for p in &projects {
                                                if ui
                                                    .selectable_label(&project == p, p.as_str())
                                                    .clicked()
                                                {
                                                    project = p.clone();
                                                    filters_changed = true;
                                                }
                                            }
                                        });
                                    ui.label(egui::RichText::new("provider").small().weak());
                                    egui::ComboBox::from_id_salt("codex_thread_filter")
                                        .selected_text(if filter.is_empty() {
                                            "全部".to_string()
                                        } else {
                                            filter.clone()
                                        })
                                        .width(88.0)
                                        .show_ui(ui, |ui| {
                                            if ui
                                                .selectable_label(filter.is_empty(), "全部")
                                                .clicked()
                                            {
                                                filter.clear();
                                                filters_changed = true;
                                            }
                                            for p in &providers {
                                                if ui
                                                    .selectable_label(
                                                        filter.eq_ignore_ascii_case(p),
                                                        p.as_str(),
                                                    )
                                                    .clicked()
                                                {
                                                    filter = p.clone();
                                                    filters_changed = true;
                                                }
                                            }
                                        });
                                    let resp = ui.add(
                                        egui::TextEdit::singleline(&mut query)
                                            .hint_text("按标题筛选")
                                            .desired_width(130.0),
                                    );
                                    if resp.changed() {
                                        filters_changed = true;
                                    }
                                    if ui.small_button("刷新").clicked() {
                                        refresh_now = true;
                                    }
                                });
                                ui.horizontal(|ui| {
                                    if ui.small_button("全选本页").clicked() {
                                        for t in &visible {
                                            selected.insert(t.id.clone());
                                        }
                                    }
                                    if ui.small_button("清空").clicked() {
                                        selected.clear();
                                    }
                                    if ui
                                        .add_enabled(page > 0, egui::Button::new("上一页"))
                                        .clicked()
                                    {
                                        page = page.saturating_sub(1);
                                    }
                                    if ui
                                        .add_enabled(page + 1 < pages, egui::Button::new("下一页"))
                                        .clicked()
                                    {
                                        page += 1;
                                    }
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "匹配 {} 条，第 {}/{} 页",
                                            matched.len(),
                                            if pages == 0 { 0 } else { page + 1 },
                                            pages
                                        ))
                                        .small()
                                        .weak(),
                                    );
                                });
                                ui.add_space(ui_theme::SPACE_1);
                                {
                                        for t in &visible {
                                            ui.horizontal(|ui| {
                                                let mut checked = selected.contains(&t.id);
                                                if ui.checkbox(&mut checked, "").changed() {
                                                    if checked {
                                                        selected.insert(t.id.clone());
                                                    } else {
                                                        selected.remove(&t.id);
                                                    }
                                                }
                                                let project_name: String = if t.project.is_empty()
                                                {
                                                    "（无工程）".to_string()
                                                } else {
                                                    t.project.chars().take(10).collect()
                                                };
                                                let title: String = if t.title.is_empty() {
                                                    t.id.chars().take(8).collect()
                                                } else {
                                                    t.title.chars().take(28).collect()
                                                };
                                                let text = format!(
                                                    "{}  \u{00b7}  {}  \u{00b7}  {} / {}",
                                                    project_name, title, t.provider, t.model
                                                );
                                                let resp = ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(text).small(),
                                                    )
                                                    .sense(egui::Sense::click()),
                                                );
                                                if resp.hovered() {
                                                    ui.ctx().set_cursor_icon(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                }
                                                if resp.clicked() {
                                                    if selected.contains(&t.id) {
                                                        selected.remove(&t.id);
                                                    } else {
                                                        selected.insert(t.id.clone());
                                                    }
                                                }
                                            });
                                        }
                                }
                            });
                        },
                    );

                    ui.add_space(ui_theme::SPACE_4);

                    ui.allocate_ui_with_layout(
                        egui::vec2((avail_w * 0.32).max(300.0), 460.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui_theme::card(ui, |ui| {
                                ui.set_min_height(430.0);
                                ui_theme::section_title(
                                    ui,
                                    &format!(
                                        "还原到切换前的配置（{} 份）",
                                        self.codex_model_snapshots.len()
                                    ),
                                );
                                ui_theme::hint(ui, "用备份覆盖 config.toml 并重启 ChatGPT");
                                ui.add_space(ui_theme::SPACE_2);
                                let snapshots = self.codex_model_snapshots.clone();
                                if snapshots.is_empty() {
                                    ui.label(egui::RichText::new("（还没有备份）").small().weak());
                                } else {
                                    egui::ScrollArea::vertical()
                                        .id_salt("codex_model_snapshots")
                                        .max_height(390.0)
                                        .show(ui, |ui| {
                                            for snap in snapshots.iter().take(20) {
                                                if snap.from_model.is_empty() {
                                                    ui.label(
                                                        egui::RichText::new(&snap.stamp)
                                                            .monospace()
                                                            .small(),
                                                    );
                                                } else {
                                                    let desc = format!(
                                                        "{} → {}",
                                                        codex_model::snapshot_compact_label(
                                                            &snap.from_provider,
                                                            &snap.from_model
                                                        ),
                                                        codex_model::snapshot_compact_label(
                                                            &snap.to_provider,
                                                            &snap.to_model
                                                        )
                                                    );
                                                    ui.label(
                                                        egui::RichText::new(desc)
                                                            .monospace()
                                                            .small(),
                                                    )
                                                    .on_hover_text(format!(
                                                        "{} → {}\n{}",
                                                        codex_model::snapshot_side_label(
                                                            &snap.from_provider,
                                                            &snap.from_model,
                                                            &snap.from_effort
                                                        ),
                                                        codex_model::snapshot_side_label(
                                                            &snap.to_provider,
                                                            &snap.to_model,
                                                            &snap.to_effort
                                                        ),
                                                        snap.stamp
                                                    ));
                                                }
                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        egui::RichText::new(&snap.stamp)
                                                            .small()
                                                            .weak(),
                                                    );
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            if ui
                                                                .add_enabled(
                                                                    can_start,
                                                                    egui::Button::new("还原"),
                                                                )
                                                                .on_hover_text(format!(
                                                                    "{}\n包含：{}",
                                                                    snap.dir.display(),
                                                                    snap.files.join("、")
                                                                ))
                                                                .clicked()
                                                            {
                                                                ask_restore =
                                                                    Some(snap.stamp.clone());
                                                            }
                                                        },
                                                    );
                                                });
                                                ui.add_space(ui_theme::SPACE_1);
                                            }
                                        });
                                }
                            });
        egui::CollapsingHeader::new("执行日志")
                            .default_open(false)
                            .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if self.codex_model_running {
                                ui.add(egui::Spinner::new());
                                ui.label("执行中…");
                            }
                        });
                        egui::ScrollArea::vertical()
                            .max_height(220.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                if self.codex_model_log.is_empty() {
                                    ui.label(egui::RichText::new("（尚未执行）").weak());
                                }
                                for line in &self.codex_model_log {
                                    ui.label(egui::RichText::new(line).monospace().small());
                                }
                            });
                            });

                        egui::CollapsingHeader::new("高级设置")
                            .default_open(false)
                            .show(ui, |ui| {
                            egui::Grid::new("codex_model_advanced")
                                .num_columns(2)
                                .spacing([8.0, 6.0])
                                .min_col_width(80.0)
                                .show(ui, |ui| {
                                    ui.label("config.toml:");
                                    let resp = ui.add(
                                        egui::TextEdit::singleline(
                                            &mut self.config_mgr.data.global.codex_config_path,
                                        )
                                        .hint_text("留空 = 用户目录\\.codex\\config.toml")
                                        .desired_width(f32::INFINITY),
                                    );
                                    if resp.changed() {
                                        let _ = self.config_mgr.save();
                                    }
                                    ui.end_row();
                                });
                            ui.label(
                                egui::RichText::new(
                                    "进程名和启动入口沿用「Codex 换 Key」tab 里的高级设置。",
                                )
                                .size(12.0)
                                .weak(),
                            );
                        },
                    );
                });

                self.codex_thread_filter = filter;
                self.codex_thread_query = query;
                self.codex_thread_project = project;
                self.codex_thread_page = if filters_changed { 0 } else { page };
                self.codex_thread_selected = selected;
                self.codex_thread_target = Some(target);
                if refresh_now || target_changed {
                    self.refresh_codex_thread_candidates();
                }

                
                });
            });
        });

        if do_refresh {
            self.codex_model_refresh_current();
            self.refresh_codex_model_templates();
            self.status = "已刷新 config.toml / 模板状态".into();
        }
        if do_reload_ds_key {
            self.codex_deepseek_key = self.config_mgr.data.global.codex_deepseek_key.clone();
            self.status = "已重新读取加密保存的 DeepSeek key".into();
        }
        if do_save_ds_key {
            let key = self.codex_deepseek_key.trim().to_string();
            if key.is_empty() {
                self.status = "❌ DeepSeek key 不能为空".into();
            } else {
                self.config_mgr.data.global.codex_deepseek_key = key;
                match self.config_mgr.save() {
                    Ok(()) => self.status = "✅ DeepSeek key 已加密保存".into(),
                    Err(error) => self.status = format!("❌ 保存失败：{error}"),
                }
            }
        }
        if let Some(kind) = ask {
            self.codex_confirm = Some(CodexConfirm::Model(kind));
            self.status = format!("等待确认：将切换到 {} 模型", kind.label());
        }
        if let Some(stamp) = ask_restore {
            self.codex_confirm = Some(CodexConfirm::ModelRestore(stamp.clone()));
            self.status = format!("等待确认：将还原到 {} 的配置", stamp);
        }
    }

    fn codex_model_refresh_current(&mut self) {
        match codex_model::current_model(&self.config_mgr.data.global.codex_config_path) {
            Ok(model) => {
                self.codex_model_current = model;
                self.codex_model_current_err.clear();
            }
            Err(e) => {
                self.codex_model_current.clear();
                self.codex_model_current_err = e;
            }
        }
    }

    fn refresh_codex_model_templates(&mut self) {
        self.codex_model_templates = codex_model::ModelKind::ALL
            .iter()
            .copied()
            .map(codex_model::inspect_template)
            .collect();
        self.refresh_codex_model_snapshots();
    }

    /// 重新扫描「与当前端点不一致」的旧会话，供用户勾选随下次切换一起迁移
    fn refresh_codex_thread_candidates(&mut self) {
        let configured = self.config_mgr.data.global.codex_config_path.clone();
        let path = codex_model::resolve_config_path(&configured);
        let target = self.codex_thread_target.unwrap_or_else(|| {
            match self.codex_model_active {
                Some(codex_model::ModelKind::Gpt) => codex_model::ModelKind::Deepseek,
                _ => codex_model::ModelKind::Gpt,
            }
        });
        self.codex_thread_candidates =
            codex_threads::list_not_on_target(&path, target.provider_key());

        // 勾选项里已经不存在的 id 清掉，避免计数虚高
        let alive: std::collections::HashSet<String> = self
            .codex_thread_candidates
            .iter()
            .map(|t| t.id.clone())
            .collect();
        self.codex_thread_selected.retain(|id| alive.contains(id));
        if self.codex_thread_selected.is_empty() {
            for t in self.codex_thread_candidates.iter().take(10) {
                self.codex_thread_selected.insert(t.id.clone());
            }
        }
    }

    /// 重新读取切换前快照列表（只在进入页签、点刷新、操作完成后调用）
    fn refresh_codex_model_snapshots(&mut self) {
        let root = codex_model::snapshot_root(&self.codex_backup_dir());
        self.codex_model_snapshots = codex_model::list_snapshots(&root);
        self.refresh_codex_model_active();
        self.refresh_codex_thread_candidates();
    }

    /// 判断当前配置已处于哪个端点，供卡片禁用「重复切换」
    fn refresh_codex_model_active(&mut self) {
        let path = self.config_mgr.data.global.codex_config_path.clone();
        self.codex_model_active = codex_model::ModelKind::ALL
            .iter()
            .copied()
            .find(|k| codex_model::is_already_active(&path, *k));
    }

    fn start_codex_model(&mut self, kind: codex_model::ModelKind, ctx: &egui::Context) {
        if self.codex_model_running || self.codex_running {
            return;
        }

        // 双保险：界面按钮已禁用，这里再拦一次，避免状态过期时重复关闭/重启
        if codex_model::is_already_active(
            &self.config_mgr.data.global.codex_config_path,
            kind,
        ) {
            self.status = format!("当前已是 {}，无需切换", kind.label());
            self.refresh_codex_model_active();
            return;
        }

        let backup_dir = std::path::Path::new(&self.config_mgr.config_path)
            .parent()
            .map(|p| p.join("backup"))
            .unwrap_or_else(|| std::path::PathBuf::from("backup"));
        let config_path = self.config_mgr.data.global.codex_config_path.clone();
        let deepseek_key = self.config_mgr.data.global.codex_deepseek_key.clone();
        let process_name = self.config_mgr.data.global.codex_process_name.clone();
        let app_id = self.config_mgr.data.global.codex_app_id.clone();
        let vault_key = match self.config_mgr.vault_key() {
            Ok(key) => key,
            Err(error) => {
                self.status = format!("❌ 无法读取加密密钥：{error}");
                return;
            }
        };

        let (tx, rx) = std::sync::mpsc::channel::<codex_model::Event>();
        self.codex_model_rx = Some(rx);
        self.codex_model_running = true;
        self.codex_model_log.clear();
        self.codex_model_log
            .push(format!("开始切换到 {} 模型…", kind.label()));
        let migrate_ids: Vec<String> = {
            let target = self.codex_thread_target.unwrap_or(kind);
            if target == kind {
                self.codex_thread_selected.iter().cloned().collect()
            } else {
                self.codex_model_log.push(format!(
                    "⚠ 迁移目标选的是 {}，本次切换是 {}，已跳过会话迁移",
                    target.label(),
                    kind.label()
                ));
                Vec::new()
            }
        };

        std::thread::spawn(move || {
            let mut send = |msg: String| {
                let _ = tx.send(codex_model::Event::Log(msg));
            };
            let outcome = codex_model::run_switch(
                kind,
                &config_path,
                &deepseek_key,
                &vault_key,
                &process_name,
                &app_id,
                &backup_dir,
                &migrate_ids,
                &mut send,
            );
            let _ = tx.send(codex_model::Event::Done(outcome));
        });

        self.status = format!("正在切换到 {} 模型…", kind.label());
        ctx.request_repaint();
    }

    /// 还原到某一次「换模型」之前的配置
    fn start_codex_model_restore(&mut self, stamp: &str, ctx: &egui::Context) {
        if self.codex_model_running || self.codex_running {
            return;
        }

        let backup_dir = self.codex_backup_dir();
        let Some(snapshot) = self
            .codex_model_snapshots
            .iter()
            .find(|s| s.stamp == stamp)
            .cloned()
        else {
            self.status = format!("❌ 找不到 {} 的备份，请刷新后重试", stamp);
            return;
        };

        let config_path = self.config_mgr.data.global.codex_config_path.clone();
        let process_name = self.config_mgr.data.global.codex_process_name.clone();
        let app_id = self.config_mgr.data.global.codex_app_id.clone();
        let vault_key = match self.config_mgr.vault_key() {
            Ok(key) => key,
            Err(error) => {
                self.status = format!("❌ 无法读取加密密钥：{error}");
                return;
            }
        };

        let (tx, rx) = std::sync::mpsc::channel::<codex_model::Event>();
        self.codex_model_rx = Some(rx);
        self.codex_model_running = true;
        self.codex_model_log.clear();
        self.codex_model_log
            .push(format!("开始还原 {} 的配置…", stamp));

        std::thread::spawn(move || {
            let mut send = |msg: String| {
                let _ = tx.send(codex_model::Event::Log(msg));
            };
            let outcome = codex_model::run_restore_snapshot(
                &snapshot.dir,
                &config_path,
                &process_name,
                &app_id,
                &backup_dir,
                &vault_key,
                &mut send,
            );
            let _ = tx.send(codex_model::Event::Done(outcome));
        });

        self.status = format!("正在还原 {} 的配置…", stamp);
        ctx.request_repaint();
    }

    fn poll_codex_model_events(&mut self, ctx: &egui::Context) {
        if self.codex_model_rx.is_none() {
            return;
        }

        let mut events = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = self.codex_model_rx.as_ref() {
            loop {
                match rx.try_recv() {
                    Ok(ev) => events.push(ev),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        let mut finished: Option<codex_model::Outcome> = None;
        for ev in events {
            match ev {
                codex_model::Event::Log(msg) => self.codex_model_log.push(msg),
                codex_model::Event::Done(outcome) => finished = Some(outcome),
            }
        }

        if let Some(outcome) = finished {
            self.codex_model_rx = None;
            self.codex_model_running = false;
            self.codex_model_log = outcome.log;
            if outcome.success {
                self.status = if outcome.restored {
                    if outcome.launch_ok {
                        format!("✅ 已还原到 {} 并重启 ChatGPT", outcome.model)
                    } else {
                        format!("⚠ 已还原到 {}，但 ChatGPT 启动未确认", outcome.model)
                    }
                } else if outcome.launch_ok {
                    format!("✅ 已切换到 {} 模型并重启 ChatGPT", outcome.model)
                } else {
                    format!("⚠ 已切换到 {} 模型，但 ChatGPT 启动未确认", outcome.model)
                };
            } else {
                let backup_hint = outcome
                    .backup_dir
                    .as_ref()
                    .map(|d| format!("（切换前备份：{}）", d.display()))
                    .unwrap_or_default();
                self.status = if outcome.restored {
                    format!("❌ 还原失败，详见执行日志{}", backup_hint)
                } else {
                    format!("❌ 换模型失败，详见执行日志{}", backup_hint)
                };
            }
            self.codex_model_refresh_current();
            self.refresh_codex_model_templates();
        } else if disconnected {
            self.codex_model_rx = None;
            self.codex_model_running = false;
            self.codex_model_log.push("❌ 后台任务异常结束".into());
            self.status = "❌ 后台任务异常结束".into();
        }

        if self.codex_model_running {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }
    }
}

// ── UI ────────────────────────────────────────────────────────────────────────

impl eframe::App for LauncherApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // ── 首帧：按显示器尺寸收缩窗口并居中 ─────────────────────────────
        // 固定 1024x768 在高缩放比（如 150%）下会超出屏幕，底部被任务栏挡住。
        // 这里预留标题栏与任务栏的空间，超出就收缩，并让窗口居中。
        if !self.window_fitted {
            self.window_fitted = true;
            if let Some(mon) = ctx.input(|i| i.viewport().monitor_size) {
                let max_w = (mon.x - 40.0).max(640.0);
                let max_h = (mon.y - 100.0).max(420.0);
                let cur = ctx
                    .input(|i| i.viewport().inner_rect)
                    .map(|r| r.size())
                    .unwrap_or(egui::vec2(1024.0, 768.0));
                let w = cur.x.min(max_w);
                let h = cur.y.min(max_h);
                if (w, h) != (cur.x, cur.y) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(w, h)));
                }
                let x = ((mon.x - w) * 0.5).max(0.0);
                let y = ((mon.y - h) * 0.5 - 30.0).max(0.0);
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(x, y)));
            }
        }

        if self.vault_key.is_none() {
            self.ui_vault_gate(ctx);
            return;
        }

        let timeout = idle_lock_timeout(
            self.config_mgr
                .data
                .global
                .vault_lock_timeout_minutes,
        );
        if self.vault_window_hidden {
            self.vault_window_hidden = false;
            if timeout.is_some_and(|limit| self.vault_last_activity.elapsed() >= limit) {
                self.lock_vault();
                self.ui_vault_gate(ctx);
                return;
            }
        }

        let user_activity = ctx.input(|input| {
            input
                .events
                .iter()
                .any(|event| {
                    !matches!(
                        event,
                        egui::Event::PointerGone
                            | egui::Event::PointerMoved(_)
                            | egui::Event::MouseMoved(_)
                    )
                })
        });
        if user_activity {
            self.vault_last_activity = std::time::Instant::now();
        }
        if let Some(timeout) = timeout {
            let elapsed = self.vault_last_activity.elapsed();
            if elapsed >= timeout {
                if self.codex_running || self.codex_model_running {
                    ctx.request_repaint_after(std::time::Duration::from_secs(1));
                } else {
                    self.lock_vault();
                    self.ui_vault_gate(ctx);
                    return;
                }
            } else {
                ctx.request_repaint_after(timeout - elapsed);
            }
        }

        // ── 检查其他实例传来的右键打开目录 ───────────────────────────────
        {
            let path = open_dir_signal_path();
            #[cfg(target_os = "macos")]
            let mut activate_window = false;
            if let Ok(dir) = std::fs::read_to_string(&path) {
                let _ = std::fs::remove_file(&path);
                let dir = dir.trim().to_string();
                if !dir.is_empty() {
                    if let Some(form) = &mut self.form {
                        form.directory = dir.clone();
                    }
                    self.config_mgr.data.global.last_directory = dir;
                    let _ = self.config_mgr.save();
                    #[cfg(target_os = "macos")]
                    {
                        activate_window = true;
                    }
                }
            }
            if activate_signal_path().exists() {
                let _ = std::fs::remove_file(activate_signal_path());
                #[cfg(target_os = "macos")]
                {
                    activate_window = true;
                }
            }
            #[cfg(target_os = "macos")]
            if activate_window {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }

        // ── Codex 后台任务事件 ─────────────────────────────────────────────
        self.poll_codex_events(ctx);
        self.poll_codex_model_events(ctx);

        // 「Codex 换模型」已下线：即使有残留状态也强制回到配置页
        if !ENABLE_CODEX_MODEL && self.active_tab == AppTab::CodexModel {
            self.active_tab = AppTab::ConfigManager;
        }

        // ── 首帧初始化托盘图标 ─────────────────────────────────────────────
        #[cfg(windows)]
        if self.hwnd == 0 {
            // 获取窗口句柄
            let title: Vec<u16> = format!("{}\0", APP_NAME).encode_utf16().collect();
            let h = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
            if h != 0 {
                self.hwnd = h;

                // 解码 ico → RGBA（托盘用 16–32px 的小图标，避免把 256px 缩到 16px 变糊）
                if let Ok(img) = image::load_from_memory(include_bytes!("../assets/app-tray.ico")) {
                    let rgba = img.to_rgba8();
                    let (w, h_img) = (rgba.width(), rgba.height());
                    if let Ok(icon) = tray_icon::Icon::from_rgba(rgba.into_raw(), w, h_img) {
                        use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};

                        let menu = Menu::new();
                        let item_show = MenuItem::new("显示界面", true, None);
                        let item_keychain = MenuItem::new("密码助手", true, None);
                        let item_codex = MenuItem::new("Codex 换 Key", true, None);
                        let item_codex_model = MenuItem::new("Codex 换模型", true, None);
                        let item_quit = MenuItem::new("退出", true, None);
                        let _ = menu.append(&item_show);
                        let _ = menu.append(&PredefinedMenuItem::separator());
                        let _ = menu.append(&item_keychain);
                        let _ = menu.append(&item_codex);
                        if ENABLE_CODEX_MODEL {
                            let _ = menu.append(&item_codex_model);
                        }
                        let _ = menu.append(&PredefinedMenuItem::separator());
                        let _ = menu.append(&item_quit);

                        let show_id = item_show.id().clone();
                        let keychain_id = item_keychain.id().clone();
                        let codex_id = item_codex.id().clone();
                        let codex_model_id = item_codex_model.id().clone();
                        let quit_id = item_quit.id().clone();

                        // 用 set_event_handler 注册回调：窗口隐藏后 update() 不再被调用，
                        // 但 Windows 消息分发仍会触发这些回调，因此可直接调用 Win32 API。
                        let hwnd_val = h;
                        tray_icon::TrayIconEvent::set_event_handler(Some(move |event: tray_icon::TrayIconEvent| {
                            let should_show = matches!(
                                event,
                                tray_icon::TrayIconEvent::Click {
                                    button: tray_icon::MouseButton::Left,
                                    button_state: tray_icon::MouseButtonState::Up,
                                    ..
                                } | tray_icon::TrayIconEvent::DoubleClick {
                                    button: tray_icon::MouseButton::Left,
                                    ..
                                }
                            );
                            if should_show {
                                unsafe {
                                    ShowWindow(hwnd_val, SW_SHOW);
                                    SetForegroundWindow(hwnd_val);
                                }
                            }
                        }));

                        let hwnd_val2 = h;
                        let quit_flag = self.tray_quit.clone();
                        let tab_flag = self.tray_switch_tab.clone();
                        tray_icon::menu::MenuEvent::set_event_handler(Some(move |event: tray_icon::menu::MenuEvent| {
                            if event.id == show_id {
                                unsafe {
                                    ShowWindow(hwnd_val2, SW_SHOW);
                                    SetForegroundWindow(hwnd_val2);
                                }
                            } else if event.id == keychain_id {
                                tab_flag.store(1, Ordering::Relaxed);
                                unsafe {
                                    ShowWindow(hwnd_val2, SW_SHOW);
                                    SetForegroundWindow(hwnd_val2);
                                }
                            } else if event.id == codex_id {
                                tab_flag.store(2, Ordering::Relaxed);
                                unsafe {
                                    ShowWindow(hwnd_val2, SW_SHOW);
                                    SetForegroundWindow(hwnd_val2);
                                }
                            } else if event.id == codex_model_id {
                                tab_flag.store(3, Ordering::Relaxed);
                                unsafe {
                                    ShowWindow(hwnd_val2, SW_SHOW);
                                    SetForegroundWindow(hwnd_val2);
                                }
                            } else if event.id == quit_id {
                                // 设标志 + 显示窗口唤醒事件循环，由 update() 正常 drop 托盘图标
                                quit_flag.store(true, Ordering::Relaxed);
                                unsafe { ShowWindow(hwnd_val2, SW_SHOW); }
                            }
                        }));

                        if let Ok(tray) = tray_icon::TrayIconBuilder::new()
                            .with_tooltip(APP_NAME)
                            .with_icon(icon)
                            .with_menu(Box::new(menu))
                            .build()
                        {
                            self.tray_icon = Some(tray);
                        }
                    }
                }
            }
        }

        #[cfg(target_os = "macos")]
        if !self.tray_initialized {
            self.tray_initialized = true;
            let icon_result = image::load_from_memory(include_bytes!("../assets/app-tray.ico"))
                .map_err(|error| error.to_string())
                .and_then(|img| {
                    let rgba = img.to_rgba8();
                    let (w, h) = (rgba.width(), rgba.height());
                    tray_icon::Icon::from_rgba(rgba.into_raw(), w, h)
                        .map_err(|error| error.to_string())
                });
            match icon_result {
                Ok(icon) => {
                    use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};

                    let menu = Menu::new();
                    let item_show = MenuItem::new("显示主窗口", true, None);
                    let item_keychain = MenuItem::new("密码助手", true, None);
                    let item_codex = MenuItem::new("Codex 换 Key", true, None);
                    let item_codex_model = MenuItem::new("Codex 换模型", true, None);
                    let item_quit = MenuItem::new("退出 zysAITools", true, None);
                    let _ = menu.append(&item_show);
                    let _ = menu.append(&PredefinedMenuItem::separator());
                    let _ = menu.append(&item_keychain);
                    let _ = menu.append(&item_codex);
                    if ENABLE_CODEX_MODEL {
                        let _ = menu.append(&item_codex_model);
                    }
                    let _ = menu.append(&PredefinedMenuItem::separator());
                    let _ = menu.append(&item_quit);

                    let show_id = item_show.id().clone();
                    let keychain_id = item_keychain.id().clone();
                    let codex_id = item_codex.id().clone();
                    let codex_model_id = item_codex_model.id().clone();
                    let quit_id = item_quit.id().clone();
                    let ctx = ctx.clone();
                    let tab_flag = self.tray_switch_tab.clone();
                    let quit_flag = self.tray_quit.clone();

                    tray_icon::menu::MenuEvent::set_event_handler(Some(
                        move |event: tray_icon::menu::MenuEvent| {
                            if event.id == show_id {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                            } else if event.id == keychain_id {
                                tab_flag.store(1, Ordering::Relaxed);
                                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                            } else if event.id == codex_id {
                                tab_flag.store(2, Ordering::Relaxed);
                                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                            } else if event.id == codex_model_id {
                                tab_flag.store(3, Ordering::Relaxed);
                                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                            } else if event.id == quit_id {
                                quit_flag.store(true, Ordering::Relaxed);
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                        },
                    ));

                    match tray_icon::TrayIconBuilder::new()
                        .with_tooltip(APP_NAME)
                        .with_icon(icon)
                        .with_menu(Box::new(menu))
                        .build()
                    {
                        Ok(tray) => self.tray_icon = Some(tray),
                        Err(error) => {
                            self.status = format!("❌ 无法创建菜单栏图标：{error}");
                            eprintln!("failed to create macOS menu bar icon: {error}");
                        }
                    }
                }
                Err(error) => {
                    self.status = format!("❌ 无法加载菜单栏图标：{error}");
                    eprintln!("failed to load macOS menu bar icon: {error}");
                }
            }
        }

        // ── 托盘菜单切换标签页 ────────────────────────────────────────────
        #[cfg(any(windows, target_os = "macos"))]
        match self.tray_switch_tab.swap(0, Ordering::Relaxed) {
            1 => self.active_tab = AppTab::Keychain,
            2 => self.active_tab = AppTab::Codex,
            3 => self.active_tab = AppTab::CodexModel,
            _ => {}
        }

        // ── 托盘"退出"：drop 托盘图标后正常关闭窗口 ──────────────────
        #[cfg(windows)]
        if self.tray_quit.load(Ordering::Relaxed) {
            self.tray_icon.take(); // Drop → 移除托盘图标
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        // ── 拦截关闭按钮 → 隐藏到托盘 ─────────────────────────────────────
        #[cfg(windows)]
        if ctx.input(|i| i.viewport().close_requested()) && self.tray_icon.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.vault_last_activity = std::time::Instant::now();
            unsafe { ShowWindow(self.hwnd, SW_HIDE); }
            self.vault_window_hidden = true;
        }

        #[cfg(target_os = "macos")]
        if ctx.input(|i| i.viewport().close_requested()) && self.tray_icon.is_some() {
            if self.tray_quit.swap(false, Ordering::Relaxed) {
                self.tray_icon.take();
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.vault_last_activity = std::time::Instant::now();
                self.vault_window_hidden = true;
            }
        }

        // 主题
        ui_theme::apply_style(ctx, self.dark_mode);
        // ── 顶栏（品牌 + 分段导航 + 更多菜单）──────────────────────────────
        egui::TopBottomPanel::top("top")
            .exact_height(ui_theme::TOP_BAR_HEIGHT)
            .show(ctx, |ui| {
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(APP_NAME)
                            .text_style(egui::TextStyle::Heading)
                            .strong(),
                    );
                    ui.add_space(24.0);
                    ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.selectable_value(
                            &mut self.active_tab,
                            AppTab::Keychain,
                            egui::RichText::new("密码助手").text_style(egui::TextStyle::Body),
                        );
                        ui.selectable_value(
                            &mut self.active_tab,
                            AppTab::Codex,
                            egui::RichText::new("Codex 换 Key").text_style(egui::TextStyle::Body),
                        );
                        if ENABLE_CODEX_MODEL {
                            ui.selectable_value(
                                &mut self.active_tab,
                                AppTab::CodexModel,
                                egui::RichText::new("Codex 换模型").text_style(egui::TextStyle::Body),
                            );
                        }
                        ui.selectable_value(
                            &mut self.active_tab,
                            AppTab::ConfigManager,
                            egui::RichText::new("Claude Code 启动").text_style(egui::TextStyle::Body),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(8.0);
                        if ui
                            .button(if self.dark_mode { "☀" } else { "🌙" })
                            .on_hover_text("切换浅色 / 深色")
                            .clicked()
                        {
                            self.dark_mode = !self.dark_mode;
                        }
                        ui.menu_button("更多", |ui| {
                            ui.set_min_width(180.0);
                            #[cfg(windows)]
                            {
                                if ui
                                    .button("注册右键菜单")
                                    .on_hover_text("在文件夹右键菜单中添加「AICode 启动器」入口")
                                    .clicked()
                                {
                                    match register_context_menu() {
                                        Ok(_) => self.status = "✅ 右键菜单注册成功".into(),
                                        Err(e) => self.status = format!("❌ 注册失败：{}", e),
                                    }
                                    ui.close_menu();
                                }
                                if ui.button("卸载右键菜单").clicked() {
                                    match unregister_context_menu() {
                                        Ok(_) => self.status = "✅ 右键菜单已卸载".into(),
                                        Err(e) => self.status = format!("❌ 卸载失败：{}", e),
                                    }
                                    ui.close_menu();
                                }
                            }
                            ui.separator();
                            ui.menu_button("闲置自动锁定", |ui| {
                                let mut timeout = self
                                    .config_mgr
                                    .data
                                    .global
                                    .vault_lock_timeout_minutes;
                                let original_timeout = timeout;
                                let presets = [1_u32, 5, 10, 15, 30, 60];
                                let selected_text = match timeout {
                                    None => "不锁定".to_string(),
                                    Some(minutes) if presets.contains(&minutes) => {
                                        format!("{minutes} 分钟")
                                    }
                                    Some(_) => "自定义".to_string(),
                                };
                                let mut changed = false;
                                egui::ComboBox::from_id_salt("vault_lock_timeout")
                                    .selected_text(selected_text)
                                    .show_ui(ui, |ui| {
                                        changed |= ui
                                            .selectable_value(&mut timeout, None, "不锁定")
                                            .changed();
                                        for minutes in presets {
                                            changed |= ui
                                                .selectable_value(
                                                    &mut timeout,
                                                    Some(minutes),
                                                    format!("{minutes} 分钟"),
                                                )
                                                .changed();
                                        }
                                        changed |= ui
                                            .selectable_value(&mut timeout, Some(20), "自定义")
                                            .changed();
                                    });
                                if let Some(minutes) = timeout {
                                    if !presets.contains(&minutes) {
                                        let mut custom_minutes = minutes.clamp(1, 1440);
                                        ui.horizontal(|ui| {
                                            ui.label("自定义分钟数");
                                            if ui
                                                .add(
                                                    egui::DragValue::new(&mut custom_minutes)
                                                        .range(1..=1440),
                                                )
                                                .changed()
                                            {
                                                timeout = Some(custom_minutes);
                                                changed = true;
                                            }
                                        });
                                    }
                                }
                                if changed {
                                    self.config_mgr.data.global.vault_lock_timeout_minutes = timeout;
                                    match self.config_mgr.save() {
                                        Ok(()) => {
                                            self.status = "✅ 闲置自动锁定设置已保存".into();
                                        }
                                        Err(error) => {
                                            self.config_mgr.data.global.vault_lock_timeout_minutes = original_timeout;
                                            self.status = format!("❌ 保存锁定设置失败：{error}");
                                        }
                                    }
                                }
                            });
                            if ui
                                .button("备份数据")
                                .on_hover_text("备份配置和密码数据到 backup 子目录和额外备份目录")
                                .clicked()
                            {
                                let extra_backup = self.config_mgr.data.global.backup_directory.as_str();
                                let extra_backup_opt = if extra_backup.is_empty() {
                                    None
                                } else {
                                    Some(extra_backup)
                                };
                                match backup_data_files(
                                    &self.config_mgr.config_path,
                                    &self.keychain_mgr.config_path,
                                    extra_backup_opt,
                                ) {
                                    Ok(msg) => self.status = format!("✅ {}", msg),
                                    Err(e) => self.status = format!("❌ 备份失败：{}", e),
                                }
                                ui.close_menu();
                            }
                            if ui.button("打开备份目录").clicked() {
                                let extra_backup = self.config_mgr.data.global.backup_directory.as_str();
                                let extra_backup_opt = if extra_backup.is_empty() {
                                    None
                                } else {
                                    Some(extra_backup)
                                };
                                match open_backup_directory(&self.config_mgr.config_path, extra_backup_opt) {
                                    Ok(msg) => self.status = format!("✅ {}", msg),
                                    Err(e) => self.status = format!("❌ 打开失败：{}", e),
                                }
                                ui.close_menu();
                            }
                            if ui.button("导出加密迁移包…").clicked() {
                                self.export_path = rfd::FileDialog::new()
                                    .add_filter("zysAITools 加密迁移包", &["zysa"])
                                    .set_file_name("zysAITools-transfer.zysa")
                                    .save_file();
                                self.export_error.clear();
                                ui.close_menu();
                            }
                            if ui.button("导入加密迁移包…").clicked() {
                                self.import_path = rfd::FileDialog::new()
                                    .add_filter("zysAITools 加密迁移包", &["zysa"])
                                    .pick_file();
                                self.import_error.clear();
                                ui.close_menu();
                            }
                        });
                    });
                });
            });

        // ── 状态栏 ────────────────────────────────────────────────────────────
        egui::TopBottomPanel::bottom("status")
            .exact_height(ui_theme::STATUS_BAR_HEIGHT)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    let p = ui_theme::palette(self.dark_mode);
                    let color = if self.status.starts_with('❌') {
                        p.danger
                    } else if self.status.starts_with('⚠') {
                        p.warning
                    } else if self.status.starts_with('✅') {
                        p.success
                    } else {
                        ui.visuals().weak_text_color()
                    };
                    ui.label(
                        egui::RichText::new(&self.status)
                            .text_style(egui::TextStyle::Small)
                            .color(color),
                    );
                });
            });

        // ── 按标签页渲染主内容 ─────────────────────────────────────────────
        match self.active_tab {
        AppTab::ConfigManager => {

        // 收集本帧 UI 动作（避免在持有可变借用时调用 &mut self 方法）
        let mut do_save           = false;
        let mut do_delete_click   = false;
        let mut do_delete_confirm = false;
        let mut do_delete_cancel  = false;
        let mut do_launch         = false;
        let mut select_id: Option<String> = None;
        let mut launch_id: Option<String> = None;
        let mut do_new            = false;
        let mut do_move_up        = false;
        let mut do_move_down      = false;

        // ── 左侧配置列表 ──────────────────────────────────────────────────────
        egui::SidePanel::left("sidebar")
            .width_range(200.0..=350.0)
            .default_width(320.0)
            .show(ctx, |ui| {
            ui.add_space(4.0);
            if ui.button("➕ 新增配置").clicked() {
                do_new = true;
            }

            // 搜索框
            ui.add_space(4.0);
            let search_resp = ui.add(
                egui::TextEdit::singleline(&mut self.config_search)
                    .hint_text("🔍 搜索配置...")
                    .desired_width(f32::INFINITY)
            );
            if search_resp.changed() {
                // 搜索内容变化时，如果当前选中的配置不在可见列表中，清空选择
                if !self.config_search.is_empty() {
                    if let Some(form) = &self.form {
                        let matched = self.config_mgr.data.configs.iter()
                            .any(|c| c.id == form.id &&
                                (c.name.to_lowercase().contains(&self.config_search.to_lowercase()) ||
                                 c.description.to_lowercase().contains(&self.config_search.to_lowercase())));
                        if !matched && !form.id.is_empty() {
                            self.selected_id = String::new();
                        }
                    }
                }
            }

            ui.separator();

            let configs = self.config_mgr.data.configs.clone();
            let sel     = &self.selected_id;
            let search_lower = self.config_search.to_lowercase();

            egui::ScrollArea::vertical().show(ui, |ui| {
                // 列表行做紧凑：行距 2、行高 24、内边距 8x2
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.spacing_mut().interact_size.y = 24.0;
                    ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
                    for cfg in &configs {
                        // 过滤：搜索框为空或匹配名称/描述
                        if !search_lower.is_empty() {
                            let name_match = cfg.name.to_lowercase().contains(&search_lower);
                            let desc_match = cfg.description.to_lowercase().contains(&search_lower);
                            if !name_match && !desc_match {
                                continue;
                            }
                        }

                        let resp = ui.selectable_label(*sel == cfg.id, &cfg.name);
                        if resp.clicked()        { select_id = Some(cfg.id.clone()); }
                        if resp.double_clicked() { launch_id = Some(cfg.id.clone()); }
                    }
                });
            });
        });

        // ── 右侧表单 ──────────────────────────────────────────────────────────
        egui::CentralPanel::default().show(ctx, |ui| {
            match &mut self.form {
                None => {
                    ui.vertical_centered(|ui| {
                        ui.add_space(ui.available_height() / 3.0);
                        ui.label("从左侧选择配置，或点击 [➕ 新增配置]");
                    });
                }
                Some(form) => {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        egui::Grid::new("form")
                            .num_columns(2)
                            .spacing([8.0, 6.0])
                            .min_col_width(80.0)
                            .show(ui, |ui| {
                                form_row(ui, "名称:", |ui| {
                                    ui.add(egui::TextEdit::singleline(&mut form.name)
                                        .desired_width(f32::INFINITY));
                                });

                                form_row(ui, "描述:", |ui| {
                                    ui.add(egui::TextEdit::singleline(&mut form.description)
                                        .hint_text("备注说明（可选）")
                                        .desired_width(f32::INFINITY));
                                });

                                form_row(ui, "CLI:", |ui| {
                                    ui.label(config::CLAUDE_COMMAND);
                                });

                                form_row(ui, "API 地址:", |ui| {
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if ui.small_button("📋").on_hover_text("复制").clicked() {
                                            ui.output_mut(|o| o.copied_text = form.base_url.clone());
                                        }
                                        ui.add(egui::TextEdit::singleline(&mut form.base_url)
                                            .hint_text("https://...")
                                            .desired_width(ui.available_width()));
                                    });
                                });

                                form_row(ui, "密钥类型:", |ui| {
                                    ui.radio_value(&mut form.key_type, "auth_token".into(), "auth_token");
                                    ui.radio_value(&mut form.key_type, "api_key".into(),    "api_key");
                                });

                                form_row(ui, "密钥:", |ui| {
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        let eye = if form.key_visible { "🙈" } else { "👁" };
                                        if ui.small_button(eye).clicked() {
                                            form.key_visible = !form.key_visible;
                                        }
                                        if ui.small_button("📋").on_hover_text("复制").clicked() {
                                            ui.output_mut(|o| o.copied_text = form.key.clone());
                                        }
                                        ui.add(
                                            egui::TextEdit::singleline(&mut form.key)
                                                .password(!form.key_visible)
                                                .hint_text("API 密钥")
                                                .desired_width(ui.available_width()),
                                        );
                                    });
                                });

                                form_row(ui, "代理:", |ui| {
                                    ui.add(egui::TextEdit::singleline(&mut form.proxy)
                                        .hint_text("http://127.0.0.1:7890")
                                        .desired_width(f32::INFINITY));
                                });

                                form_row(ui, "命令参数:", |ui| {
                                    ui.add(egui::TextEdit::singleline(&mut form.command_args)
                                        .hint_text("附加到启动命令后，如 --model claude-haiku-4-5 或 --model gemini-3.1-pro-preview")
                                        .desired_width(f32::INFINITY));
                                });

                                form_row(ui, "额外环境变量:", |ui| {
                                    ui.add(
                                        egui::TextEdit::multiline(&mut form.extra_env_text)
                                            .hint_text("KEY=VALUE（每行一个）")
                                            .desired_width(f32::INFINITY)
                                            .desired_rows(6),
                                    );
                                });
                            });

                        // 常用环境变量参考
                        ui.add_space(4.0);
                        egui::CollapsingHeader::new("📋 常用环境变量参考")
                            .default_open(false)
                            .show(ui, |ui| {
                                ui.label(egui::RichText::new("格式：KEY=描述（每行一条）").small().weak());
                                let resp = ui.add(
                                    egui::TextEdit::multiline(&mut self.config_mgr.data.env_hints)
                                        .desired_width(f32::INFINITY)
                                        .desired_rows(8)
                                        .font(egui::TextStyle::Monospace),
                                );
                                if resp.changed() {
                                    let _ = self.config_mgr.save();
                                }
                            });
                        ui.add_space(4.0);

                        // 工作目录单独放在 Grid 外，避免与多行文本框重叠
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.label("工作目录（全局）:");
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.small_button("选择").clicked() {
                                    if let Some(p) = rfd::FileDialog::new().pick_folder() {
                                        form.directory = p.to_string_lossy().into_owned();
                                        self.config_mgr.data.global.last_directory = form.directory.clone();
                                        let _ = self.config_mgr.save();
                                    }
                                }
                                let resp = ui.add(
                                    egui::TextEdit::singleline(&mut form.directory)
                                        .hint_text("启动时的工作目录")
                                        .desired_width(ui.available_width()),
                                );
                                if resp.lost_focus() {
                                    self.config_mgr.data.global.last_directory = form.directory.clone();
                                    let _ = self.config_mgr.save();
                                }
                            });
                        });

                        ui.separator();

                        // 启动命令预览
                        let preview_cmd = self.config_mgr.build_command(&form_to_cfg(form));
                        ui.horizontal(|ui| {
                            ui.label("启动命令:");
                            ui.add(egui::Label::new(
                                egui::RichText::new(&preview_cmd).monospace().weak()
                            ).truncate());
                        });

                        // 按钮栏
                        ui.horizontal(|ui| {
                            if ui.button("💾 保存").clicked() { do_save = true; }

                            // 删除：二次确认
                            if self.pending_delete {
                                if ui.button("⚠ 确认删除").clicked() { do_delete_confirm = true; }
                                if ui.button("取消").clicked()       { do_delete_cancel  = true; }
                            } else {
                                if ui.button("🗑 删除").clicked() { do_delete_click = true; }
                            }

                            if ui.button("⬆").on_hover_text("上移").clicked() { do_move_up = true; }
                            if ui.button("⬇").on_hover_text("下移").clicked() { do_move_down = true; }

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("  ▶ 启 动  ").clicked() { do_launch = true; }
                            });
                        });

                        // 备份目录配置
                        ui.label(egui::RichText::new("备份设置").strong());
                        ui.add_space(4.0);

                        ui.horizontal(|ui| {
                            ui.label("额外备份目录:");
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.config_mgr.data.global.backup_directory)
                                    .hint_text("可选，留空则只备份到程序目录下的 backup/")
                                    .desired_width(250.0),
                            ).on_hover_text("额外备份目录，配置后会同时备份到两个位置");
                            if resp.changed() {
                                let _ = self.config_mgr.save();
                            }
                            if ui.button("📁 浏览").clicked() {
                                let current_dir = {
                                    let backup_dir = &self.config_mgr.data.global.backup_directory;
                                    if backup_dir.is_empty() {
                                        std::env::current_dir().unwrap_or_default()
                                    } else {
                                        std::path::PathBuf::from(backup_dir.clone())
                                    }
                                };
                                if let Some(path) = rfd::FileDialog::new()
                                    .set_directory(&current_dir)
                                    .pick_folder()
                                {
                                    self.config_mgr.data.global.backup_directory = path.to_string_lossy().to_string();
                                    let _ = self.config_mgr.save();
                                }
                            }
                        });
                    });
                }
            }
        });

        // ── 处理动作（所有 panel 借用已释放）────────────────────────────────
        if do_new {
            // 优先使用当前表单中的目录，回退到配置文件记录的目录
            let dir = self.form.as_ref()
                .map(|f| f.directory.clone())
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| self.config_mgr.data.global.last_directory.clone());
            self.selected_id    = String::new();
            self.pending_delete = false;
            self.form = Some(EditForm {
                key_type: "auth_token".into(),
                tool: config::CLAUDE_COMMAND.into(),
                directory: dir,
                ..Default::default()
            });
            self.status = "新建配置 - 填写后点保存".into();
        }

        if let Some(id) = select_id {
            if let Some(cfg) = self.config_mgr.find_config(&id).cloned() {
                // 优先使用当前表单中的目录（右键打开时已正确设置），回退到配置文件记录的目录
                let dir = self.form.as_ref()
                    .map(|f| f.directory.clone())
                    .filter(|d| !d.is_empty())
                    .unwrap_or_else(|| self.config_mgr.data.global.last_directory.clone());
                self.selected_id    = id;
                self.pending_delete = false;
                self.status         = format!("当前：{}", cfg.name);
                self.form           = Some(cfg_to_form(&cfg, &dir));
            }
        }

        if let Some(id) = launch_id {
            if let Some(cfg) = self.config_mgr.find_config(&id).cloned() {
                let dir = self.form.as_ref()
                    .map(|f| f.directory.clone())
                    .filter(|d| !d.is_empty())
                    .unwrap_or_else(|| self.config_mgr.data.global.last_directory.clone());
                self.selected_id = id;
                self.form        = Some(cfg_to_form(&cfg, &dir));
                self.launch();
            }
        }

        if do_save           { self.save(); }
        if do_delete_click   { self.pending_delete = true; }
        if do_delete_confirm { self.delete(); }
        if do_delete_cancel  { self.pending_delete = false; }
        if do_launch         { self.launch(); }
        if do_move_up   { self.config_mgr.move_config_up(&self.selected_id.clone()); }
        if do_move_down { self.config_mgr.move_config_down(&self.selected_id.clone()); }

        } // ConfigManager
        AppTab::Keychain => {
            self.ui_keychain(ctx);
        }
        AppTab::Codex => {
            self.ui_codex(ctx);
        }
        AppTab::CodexModel => {
            self.ui_codex_model(ctx);
        }
        } // match active_tab

        // 确认弹窗：无论当前在哪个 tab 都保持显示，直到确认或取消
        self.ui_codex_confirm(ctx);
        self.ui_transfer_dialogs(ctx);
    }
}

// ── 辅助函数 ──────────────────────────────────────────────────────────────────

/// Grid 表单行：左列标签 + 右列内容
fn form_row(ui: &mut egui::Ui, label: &str, add_content: impl FnOnce(&mut egui::Ui)) {
    ui.label(label);
    ui.horizontal(add_content);
    ui.end_row();
}

fn cfg_to_form(cfg: &config::Config, last_dir: &str) -> EditForm {
    EditForm {
        id:             cfg.id.clone(),
        name:           cfg.name.clone(),
        description:    cfg.description.clone(),
        tool:           cfg.tool.clone(),
        base_url:       cfg.base_url.clone(),
        key:            cfg.key.clone(),
        key_visible:    false,
        key_type:       cfg.key_type.clone(),
        proxy:          cfg.proxy.clone(),
        command_args:   cfg.command_args.clone(),
        extra_env_text: cfg.extra_env.iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("\n"),
        directory:      last_dir.to_string(),
    }
}

fn form_to_cfg(form: &EditForm) -> config::Config {
    let extra_env: BTreeMap<String, String> = form.extra_env_text
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') { return None; }
            let mut it = line.splitn(2, '=');
            let k = it.next()?.trim().to_string();
            let v = it.next().unwrap_or("").trim().to_string();
            (!k.is_empty()).then_some((k, v))
        })
        .collect();

    config::Config {
        id:           form.id.clone(),
        name:         form.name.clone(),
        description:  form.description.clone(),
        tool:         form.tool.clone(),
        base_url:     form.base_url.clone(),
        key:          form.key.clone(),
        key_type:     form.key_type.clone(),
        proxy:        form.proxy.clone(),
        command_args: form.command_args.clone(),
        extra_env,
    }
}

/// 应用数据目录；首次运行时把旧版本目录整体迁移过来，避免升级后配置丢失。
fn app_data_dir() -> Option<std::path::PathBuf> {
    let base = dirs::config_dir()?;
    Some(migrate_app_data_dir(&base))
}

fn migrate_app_data_dir(base: &std::path::Path) -> std::path::PathBuf {
    let target = base.join(DATA_DIR_NAME);
    if !target.exists() {
        for name in LEGACY_DATA_DIR_NAMES {
            let legacy = base.join(name);
            if !legacy.is_dir() {
                continue;
            }
            if std::fs::rename(&legacy, &target).is_ok() {
                break;
            }
            // 跨卷等场景退化为「复制到临时目录 → 整体改名」，避免中途失败留下半个目标目录
            let staging = base.join(format!("{}.migrating", DATA_DIR_NAME));
            let _ = std::fs::remove_dir_all(&staging);
            if copy_dir_all(&legacy, &staging).is_ok() && std::fs::rename(&staging, &target).is_ok() {
                let _ = std::fs::remove_dir_all(&legacy);
                break;
            }
            let _ = std::fs::remove_dir_all(&staging);
            return legacy;
        }
    }
    target
}

/// 递归复制目录；跳过 socket 之类既不是文件也不是目录的条目
fn copy_dir_all(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let out = dst.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_dir() {
            copy_dir_all(&path, &out)?;
        } else if ft.is_file() {
            std::fs::copy(&path, &out)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn resolve_config_path() -> String {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| ".".into());
    let local = exe_dir.join("launcher_config.json");
    let app_dir = app_data_dir()
        .unwrap_or_else(|| exe_dir.clone());
    let app_cfg = app_dir.join("launcher_config.json");
    if app_cfg.exists() {
        return app_cfg.to_string_lossy().into_owned();
    }
        let selected = if local.exists() { local } else { app_cfg };
        selected.to_string_lossy().into_owned()
}

#[cfg(not(target_os = "macos"))]
fn resolve_config_path() -> String {
    // 优先级：exe 同目录（便携模式）→ %AppData%/zysAITools（安装模式）
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| ".".into());

    let local = exe_dir.join("launcher_config.json");
    if local.exists() {
        return local.to_string_lossy().into_owned();
    }

    // 检查 AppData 中是否有现有配置（避免在 exe 目录创建新文件时丢失已有数据）
    let app_dir = app_data_dir()
        .unwrap_or_else(|| exe_dir.clone());
    let app_cfg = app_dir.join("launcher_config.json");
    if app_cfg.exists() {
        return app_cfg.to_string_lossy().into_owned();
    }

        local.to_string_lossy().into_owned()
}

#[cfg(target_os = "macos")]
fn resolve_keychain_path() -> String {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| ".".into());
    let local_kc = exe_dir.join("keychain.json");
    let app_dir = app_data_dir()
        .unwrap_or_else(|| exe_dir.clone());
    let app_kc = app_dir.join("keychain.json");
    if app_kc.exists() {
        return app_kc.to_string_lossy().into_owned();
    }
        let selected = if local_kc.exists() { local_kc } else { app_kc };
        selected.to_string_lossy().into_owned()
}

#[cfg(not(target_os = "macos"))]
fn resolve_keychain_path() -> String {
    // 与 resolve_config_path 相同逻辑，优先 exe 目录
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| ".".into());

    // 优先尝试 exe 目录
    let local_kc = exe_dir.join("keychain.json");
    if local_kc.exists() {
        return local_kc.to_string_lossy().into_owned();
    }

    // 检查 AppData 中是否有现有 keychain
    let app_dir = app_data_dir()
        .unwrap_or_else(|| exe_dir.clone());
    let app_kc = app_dir.join("keychain.json");
    if app_kc.exists() {
        return app_kc.to_string_lossy().into_owned();
    }

        local_kc.to_string_lossy().into_owned()
}

fn collect_sensitive_backup_paths(
    backup_root: &std::path::Path,
) -> Result<Vec<std::path::PathBuf>, String> {
    let mut paths = Vec::new();
    collect_legacy_sensitive_backups(backup_root, backup_root, &mut paths)?;
    Ok(paths)
}

fn collect_sensitive_extra_backup_files(
    backup_root: &std::path::Path,
) -> Result<Vec<std::path::PathBuf>, String> {
    let entries = std::fs::read_dir(backup_root)
        .map_err(|error| format!("读取额外备份目录 {} 失败：{error}", backup_root.display()))?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("读取额外备份目录项失败：{error}"))?;
        if !entry.file_type().map_err(|error| format!("读取备份属性失败：{error}"))?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with("_launcher_config.json") || name.ends_with("_keychain.json") {
            paths.push(entry.path());
        }
    }
    Ok(paths)
}

fn collect_legacy_sensitive_backups(
    backup_root: &std::path::Path,
    current: &std::path::Path,
    output: &mut Vec<std::path::PathBuf>,
) -> Result<(), String> {
    let entries = std::fs::read_dir(current)
        .map_err(|e| format!("读取备份目录 {} 失败：{e}", current.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("读取备份目录项失败：{e}"))?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|e| format!("读取备份属性失败：{e}"))?;
        if file_type.is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("pre-encryption_") {
                continue;
            }
            collect_legacy_sensitive_backups(backup_root, &path, output)?;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let relative = path
            .strip_prefix(backup_root)
            .map_err(|e| format!("解析备份路径失败：{e}"))?;
        if relative.components().any(|component| {
            component.as_os_str().to_string_lossy().starts_with("pre-encryption_")
        }) {
            continue;
        }
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if file_name == "meta.json" || file_name.ends_with(".sha256") {
            continue;
        }
        let in_model_snapshots = relative
            .components()
            .next()
            .map(|component| component.as_os_str() == "codex_model")
            .unwrap_or(false);
        let legacy_app_backup = file_name.ends_with("_auth.json")
            || file_name.ends_with("_launcher_config.json")
            || file_name.ends_with("_keychain.json");
        if in_model_snapshots || legacy_app_backup {
            output.push(path);
        }
    }
    Ok(())
}

/// 判断字段是否为敏感字段（密码、密钥等），用于默认遮盖显示
/// 粗略判断字符串是否像网址：http(s)://、www. 开头，或 domain.tld[/path] 形式
fn looks_like_url(value: &str) -> bool {
    let t = value.trim();
    if t.is_empty() || t.len() > 2048 || t.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("www.") {
        return true;
    }
    // 邮箱、非 http 协议（ftp://、ssh://）、Windows 路径都不当作可打开网址
    if t.contains('@') || t.contains("://") || t.contains('\\') {
        return false;
    }
    let host = t.split('/').next().unwrap_or("");
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() < 2 {
        return false;
    }
    let tld = parts[parts.len() - 1];
    (2..=24).contains(&tld.len()) && tld.chars().all(|c| c.is_ascii_alphabetic())
}

/// 无协议时按 https 补全，Open 命令都吃补全后的绝对 URL
fn normalized_url(url: &str) -> String {
    let t = url.trim();
    if t.to_ascii_lowercase().starts_with("http://")
        || t.to_ascii_lowercase().starts_with("https://")
    {
        t.to_string()
    } else {
        format!("https://{t}")
    }
}

/// 用系统默认浏览器打开网址（Windows：ShellExecuteW）
#[cfg(windows)]
fn open_url_in_browser(url: &str) {
    let target = normalized_url(url);
    let op: Vec<u16> = "open\0".encode_utf16().collect();
    let file: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        ShellExecuteW(0, op.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), 1);
    }
}

/// 用系统默认浏览器打开网址（macOS：open）
#[cfg(target_os = "macos")]
fn open_url_in_browser(url: &str) {
    let _ = std::process::Command::new("open").arg(normalized_url(url)).spawn();
}

/// 用系统默认浏览器打开网址（其它类 Unix：xdg-open）
#[cfg(all(not(windows), not(target_os = "macos")))]
fn open_url_in_browser(url: &str) {
    let _ = std::process::Command::new("xdg-open")
        .arg(normalized_url(url))
        .spawn();
}

fn is_secret_field(key: &str) -> bool {
    let k = key.to_lowercase();
    k.contains("密码") || k.contains("password") || k.contains("secret")
        || k.contains("token") || k.contains("key")
}

fn drag_handle(ui: &mut egui::Ui) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(18.0, 20.0), egui::Sense::drag());
    let palette = ui_theme::palette(ui.visuals().dark_mode);
    if response.hovered() {
        ui.painter()
            .rect_filled(rect, ui_theme::RADIUS_CONTROL, palette.surface_hover);
    }

    let color = if response.hovered() {
        palette.accent.gamma_multiply(0.85)
    } else {
        palette.text_tertiary.gamma_multiply(0.7)
    };
    let center = rect.center();
    for x in [-3.0, 3.0] {
        for y in [-4.5, 0.0, 4.5] {
            ui.painter().circle_filled(
                egui::pos2(center.x + x, center.y + y),
                1.25,
                color,
            );
        }
    }

    response.on_hover_cursor(egui::CursorIcon::Grab)
}

/// 密码助手左侧列表的一行：整行可点、选中整行高亮、标签作为悬停提示。
///
/// 不用 `selectable_label` 是因为它只按文字宽度绘制背景，点击区域和
/// 选中高亮都会缩成一小块；这里统一按行高绘制，观感更整齐。
fn kc_list_row(ui: &mut egui::Ui, selected: bool, name: &str, tags: &[String]) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 22.0), egui::Sense::click());

    if ui.is_rect_visible(rect) {
        let visuals = ui.visuals();
        let fill = if selected {
            Some(visuals.selection.bg_fill)
        } else if response.hovered() {
            Some(visuals.widgets.hovered.weak_bg_fill)
        } else {
            None
        };
        if let Some(fill) = fill {
            ui.painter().rect_filled(rect, 4.0, fill);
        }

        let color = if selected {
            visuals.selection.stroke.color
        } else {
            visuals.text_color()
        };
        ui.painter().with_clip_rect(rect).text(
            rect.left_center() + egui::vec2(8.0, 0.0),
            egui::Align2::LEFT_CENTER,
            name,
            egui::FontId::proportional(13.5),
            color,
        );
    }

    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    if tags.is_empty() {
        response
    } else {
        response.on_hover_text(tags.join(" · "))
    }
}

// ── 右键菜单注册 ──────────────────────────────────────────────────────────────
#[cfg(windows)]
fn register_context_menu() -> Result<(), String> {
    use winreg::enums::*;
    use winreg::RegKey;

    let exe = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .to_string_lossy()
        .to_string();

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);

    // 清除旧的 COM DLL 注册（ExplorerCommandHandler + CLSID），改回经典 command 方式
    let _ = hkcu.delete_subkey_all(
        r"Software\Classes\Directory\Background\shell\AICode启动器",
    );
    let _ = hkcu.delete_subkey_all(
        r"Software\Classes\CLSID\{A5C7B3F1-2E4D-4A8B-9C1F-3D7E6F8A9B2C}",
    );

    // 注册经典 shell verb + command（%V = 当前目录）
    let (key, _) = hkcu
        .create_subkey(r"Software\Classes\Directory\Background\shell\AICode启动器")
        .map_err(|e| e.to_string())?;
    key.set_value("", &"AICode 启动器").map_err(|e| e.to_string())?;
    key.set_value("Icon", &exe).map_err(|e| e.to_string())?;

    let (cmd, _) = hkcu
        .create_subkey(r"Software\Classes\Directory\Background\shell\AICode启动器\command")
        .map_err(|e| e.to_string())?;
    let cmd_val = format!("\"{}\" \"%V\"", exe);
    cmd.set_value("", &cmd_val).map_err(|e| e.to_string())?;

    Ok(())
}

#[cfg(windows)]
fn unregister_context_menu() -> Result<(), String> {
    use winreg::enums::*;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let _ = hkcu.delete_subkey_all(
        r"Software\Classes\Directory\Background\shell\AICode启动器",
    );
    let _ = hkcu.delete_subkey_all(
        r"Software\Classes\CLSID\{A5C7B3F1-2E4D-4A8B-9C1F-3D7E6F8A9B2C}",
    );
    Ok(())
}

// ── 数据备份 ────────────────────────────────────────────────────────────────
/// 备份到指定目录
fn backup_to_directory(backup_dir: &std::path::Path, config_path: &str, keychain_path: &str) -> Result<(usize, Vec<String>), String> {
    use std::path::Path;
    std::fs::create_dir_all(backup_dir).map_err(|e| e.to_string())?;

    let stamp = local_timestamp();
    let mut count = 0;

    for src_path in [config_path, keychain_path] {
        let src = Path::new(src_path);
        if !src.exists() {
            continue;
        }
        let name = src.file_name().ok_or("无效文件名")?;
        let dest = backup_dir.join(format!("{}_{}", stamp, name.to_string_lossy()));
        std::fs::copy(src, &dest).map_err(|e| e.to_string())?;
        count += 1;
    }

    let suffixes: Vec<String> = [config_path, keychain_path]
        .iter()
        .filter_map(|path| Path::new(path).file_name())
        .map(|name| format!("_{}", name.to_string_lossy()))
        .collect();
    let warnings = if count > 0 {
        backup_retention::prune_timestamped_files(backup_dir, &suffixes)
    } else {
        Vec::new()
    };

    Ok((count, warnings))
}

fn backup_data_files(config_path: &str, keychain_path: &str, extra_backup_dir: Option<&str>) -> Result<String, String> {
    use std::path::Path;

    let config_src = Path::new(config_path);
    let data_dir = config_src.parent().ok_or("无法获取数据目录")?;
    let backup_dir = data_dir.join("backup");

    // 备份到默认位置
    let (count1, mut warnings) = backup_to_directory(&backup_dir, config_path, keychain_path)?;

    // 备份到额外位置（如果配置了）
    let count2 = if let Some(extra_dir) = extra_backup_dir.filter(|s| !s.is_empty()) {
        match backup_to_directory(Path::new(extra_dir), config_path, keychain_path) {
            Ok((count, extra_warnings)) => {
                warnings.extend(extra_warnings);
                count
            },
            Err(e) => return Err(format!("额外备份目录失败：{}", e))
        }
    } else {
        0
    };

    let mut msg = format!("已备份 {} 个文件到 backup/", count1);
    if count2 > 0 {
        msg.push_str(&format!(" 和 {} 个文件到额外目录", count2));
    }
    if !warnings.is_empty() {
        msg.push_str(&format!("；有 {} 项旧备份未能清理", warnings.len()));
    }
    Ok(msg)
}

fn enforce_backup_retention(config_path: &str, keychain_path: &str, extra_backup_dir: &str) -> Vec<String> {
    use std::path::Path;

    let config_source = Path::new(config_path);
    let Some(data_dir) = config_source.parent() else {
        return Vec::new();
    };
    let backup_dir = data_dir.join("backup");
    let app_suffixes: Vec<String> = [config_path, keychain_path]
        .iter()
        .filter_map(|path| Path::new(path).file_name())
        .map(|name| format!("_{}", name.to_string_lossy()))
        .collect();
    let mut warnings = backup_retention::prune_timestamped_files(&backup_dir, &app_suffixes);
    warnings.extend(backup_retention::prune_timestamped_files(
        &backup_dir,
        &["_auth.json".into()],
    ));
    warnings.extend(backup_retention::prune_prefixed_directories(
        &backup_dir,
        "pre-encryption_",
    ));
    warnings.extend(codex_model::enforce_snapshot_retention(
        &codex_model::snapshot_root(&backup_dir),
    ));

    if !extra_backup_dir.trim().is_empty() {
        let extra_dir = Path::new(extra_backup_dir.trim());
        if extra_dir != backup_dir {
            warnings.extend(backup_retention::prune_timestamped_files(extra_dir, &app_suffixes));
        }
    }
    warnings
}

/// 打开备份目录（支持打开两个位置）
fn open_backup_directory(config_path: &str, extra_backup_dir: Option<&str>) -> Result<String, String> {
    use std::path::Path;
    use std::process::Command;

    let mut opened = Vec::new();

    // 打开默认备份目录
    let config_src = Path::new(config_path);
    let data_dir = config_src.parent().ok_or("无法获取数据目录")?;
    let backup_dir = data_dir.join("backup");

    if backup_dir.exists() {
        let backup_path = backup_dir.to_string_lossy().to_string();
        #[cfg(windows)]
        {
            Command::new("explorer")
                .arg(&backup_path)
                .spawn()
                .map_err(|e| format!("打开默认备份目录失败：{}", e))?;
        }
        #[cfg(target_os = "macos")]
        {
            Command::new("open")
                .arg(&backup_path)
                .spawn()
                .map_err(|e| format!("打开默认备份目录失败：{}", e))?;
        }
        #[cfg(all(not(windows), not(target_os = "macos")))]
        {
            Command::new("xdg-open")
                .arg(&backup_path)
                .spawn()
                .map_err(|e| format!("打开默认备份目录失败：{}", e))?;
        }
        opened.push("默认备份目录");
    }

    // 打开额外备份目录（如果配置了）
    if let Some(extra_dir) = extra_backup_dir.filter(|s| !s.is_empty()) {
        let extra_path = Path::new(extra_dir);
        if extra_path.exists() {
            let extra_path_str = extra_path.to_string_lossy().to_string();
            #[cfg(windows)]
            {
                Command::new("explorer")
                    .arg(&extra_path_str)
                    .spawn()
                    .map_err(|e| format!("打开额外备份目录失败：{}", e))?;
            }
            #[cfg(target_os = "macos")]
            {
                Command::new("open")
                    .arg(&extra_path_str)
                    .spawn()
                    .map_err(|e| format!("打开额外备份目录失败：{}", e))?;
            }
            #[cfg(all(not(windows), not(target_os = "macos")))]
            {
                Command::new("xdg-open")
                    .arg(&extra_path_str)
                    .spawn()
                    .map_err(|e| format!("打开额外备份目录失败：{}", e))?;
            }
            opened.push("额外备份目录");
        }
    }

    if opened.is_empty() {
        return Err("备份目录不存在".to_string());
    }

    Ok(format!("已打开：{}", opened.join(" 和 ")))
}

/// 本地时间戳 YYYYMMDD_HHMMSS（东八区），用于备份文件名
pub(crate) fn local_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        + 8 * 3600;
    let days = secs / 86400;
    let day_secs = secs % 86400;
    let (y, mo, d) = days_to_ymd(days);
    format!(
        "{:04}{:02}{:02}_{:02}{:02}{:02}",
        y,
        mo,
        d,
        day_secs / 3600,
        (day_secs % 3600) / 60,
        day_secs % 60
    )
}

fn idle_lock_timeout(minutes: Option<u32>) -> Option<std::time::Duration> {
    minutes.map(|value| {
        std::time::Duration::from_secs(u64::from(value.clamp(1, 1440)) * 60)
    })
}

/// 从 Unix epoch 天数计算 (年, 月, 日)
fn days_to_ymd(mut days: u64) -> (u64, u64, u64) {
    let mut y = 1970;
    loop {
        let ydays = if is_leap(y) { 366 } else { 365 };
        if days < ydays { break; }
        days -= ydays;
        y += 1;
    }
    let mdays: [u64; 12] = if is_leap(y) {
        [31,29,31,30,31,30,31,31,30,31,30,31]
    } else {
        [31,28,31,30,31,30,31,31,30,31,30,31]
    };
    let mut mo = 0;
    for &md in &mdays {
        if days < md { break; }
        days -= md;
        mo += 1;
    }
    (y, mo + 1, days + 1)
}

fn is_leap(y: u64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

#[cfg(test)]
mod ui_smoke_tests {
    use super::*;

    #[test]
    fn migrates_zys_ai_legacy_data_directory() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "zysAITools-migration-test-{}-{nonce}",
            std::process::id()
        ));
        let legacy = base.join("zysAI1Tools");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("launcher_config.json"), b"{\"configs\":[]}").unwrap();

        let target = migrate_app_data_dir(&base);

        assert_eq!(target, base.join(DATA_DIR_NAME));
        assert_eq!(
            std::fs::read(target.join("launcher_config.json")).unwrap(),
            b"{\"configs\":[]}"
        );
        assert!(!legacy.exists());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn finds_sensitive_app_backups_without_collecting_metadata_or_migration_copies() {
        let root = std::env::temp_dir().join(format!("zys-vault-backups-{}", uuid::Uuid::new_v4()));
        let model = root.join("codex_model/20261213_120000");
        let migration = root.join("pre-encryption_20261213_120000");
        std::fs::create_dir_all(&model).unwrap();
        std::fs::create_dir_all(&migration).unwrap();
        std::fs::write(model.join("config.toml"), "secret config").unwrap();
        std::fs::write(model.join("config.toml.sha256"), "digest").unwrap();
        std::fs::write(model.join("meta.json"), "metadata").unwrap();
        std::fs::write(root.join("20261213_120000_auth.json"), "secret auth").unwrap();
        std::fs::write(root.join("20261213_120000_launcher_config.json"), "secret app config").unwrap();
        std::fs::write(migration.join("launcher_config.enc"), "encrypted recovery").unwrap();

        let paths = collect_sensitive_backup_paths(&root).unwrap();
        assert_eq!(paths.len(), 3);
        assert!(paths.iter().any(|path| path.ends_with("config.toml")));
        assert!(paths.iter().any(|path| path.file_name().unwrap().to_string_lossy().ends_with("_auth.json")));
        assert!(!paths.iter().any(|path| path.ends_with("meta.json")));
        assert!(!paths.iter().any(|path| path.starts_with(&migration)));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn app_backup_creation_keeps_latest_twenty_complete_sets() {
        let root = std::env::temp_dir().join(format!("zys-app-backup-{}", uuid::Uuid::new_v4()));
        let backup = root.join("backup");
        std::fs::create_dir_all(&backup).unwrap();
        let config = root.join("launcher_config.json");
        let keychain = root.join("keychain.json");
        std::fs::write(&config, b"current config").unwrap();
        std::fs::write(&keychain, b"current keychain").unwrap();

        for day in 1..=backup_retention::RETAIN_BACKUP_SETS + 2 {
            let stamp = format!("202601{day:02}_120000");
            std::fs::write(backup.join(format!("{stamp}_launcher_config.json")), b"old config")
                .unwrap();
            std::fs::write(backup.join(format!("{stamp}_keychain.json")), b"old keychain")
                .unwrap();
        }
        std::fs::write(backup.join("notes.txt"), b"keep").unwrap();

        let (count, warnings) = backup_to_directory(
            &backup,
            config.to_str().unwrap(),
            keychain.to_str().unwrap(),
        )
        .unwrap();

        assert_eq!(count, 2);
        assert!(warnings.is_empty());
        let config_backups: Vec<_> = std::fs::read_dir(&backup)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .ends_with("_launcher_config.json")
            })
            .collect();
        let keychain_backups: Vec<_> = std::fs::read_dir(&backup)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .ends_with("_keychain.json")
            })
            .collect();
        assert_eq!(config_backups.len(), backup_retention::RETAIN_BACKUP_SETS);
        assert_eq!(keychain_backups.len(), backup_retention::RETAIN_BACKUP_SETS);
        let newest_config = config_backups
            .iter()
            .max_by_key(|path| path.file_name().unwrap().to_os_string())
            .unwrap();
        assert_eq!(std::fs::read(newest_config).unwrap(), b"current config");
        assert!(backup.join("notes.txt").is_file());
        let _ = std::fs::remove_dir_all(root);
    }

    /// 在不需要真实窗口的情况下渲染一遍「Codex 换模型」tab，
    /// 用来提前发现布局代码在运行时的 panic。
    #[test]
    fn url_detection_matches_common_shapes() {
        for ok in [
            "https://example.com",
            "http://a.b/c?d=1",
            "www.example.com",
            "example.com",
            "sub.example.co.uk/path",
        ] {
            assert!(looks_like_url(ok), "应识别为网址: {ok}");
        }
        for bad in [
            "",
            "not a url",
            "sk-abc123def",
            "user@example.com",
            "ftp://example.com",
            "localhost",
            "C:\\path\\file.txt",
        ] {
            assert!(!looks_like_url(bad), "不应识别为网址: {bad}");
        }
    }

    #[test]
    fn idle_lock_timeout_respects_disabled_and_minute_boundaries() {
        assert_eq!(idle_lock_timeout(None), None);
        let one_minute = idle_lock_timeout(Some(1)).unwrap();
        assert_eq!(one_minute, std::time::Duration::from_secs(60));
        assert_eq!(idle_lock_timeout(Some(0)), Some(one_minute));
        assert_eq!(
            idle_lock_timeout(Some(u32::MAX)),
            Some(std::time::Duration::from_secs(1440 * 60))
        );
    }

    #[test]
    fn codex_model_tab_renders_without_panic() {
        let mut app = LauncherApp::new();
        app.active_tab = AppTab::CodexModel;
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.ui_codex_model(ctx);
        });
    }
}
