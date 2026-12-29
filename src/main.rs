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
    fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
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
const WM_CLOSE: u32 = 0x0010;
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
    Model {
        target: codex_model::SwitchTarget,
        config_path: String,
        ids: Vec<String>,
        outside_filter: usize,
        key_id: Option<String>,
    },
    ModelRecover(String),
}

#[derive(Clone, Copy, PartialEq)]
enum AppTab {
    ConfigManager,
    Keychain,
    CodexModel,
}

/// 「Codex 换模型」页签开关。
///
    /// 现在的实现已改为**合并写入**：只改 model / model_provider / model_catalog_json /
    /// [model_providers.deepseek]，其余配置原样保留；每次切换前会把 config.toml、models.json、
    /// auth.json 一起备份到 <程序目录>/backup/codex_model/<时间戳>/，用于失败回滚。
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
    tray_switch_tab: Arc<AtomicU8>,  // 0=无, 1=密码助手, 3=Codex 模型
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
    vault_password_focus_requested: bool,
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
    codex_keys_visible:     bool,
    codex_confirm:          Option<CodexConfirm>,
    // Codex 换模型
    codex_model_running:     bool,
    codex_model_rx:          Option<std::sync::mpsc::Receiver<codex_model::Event>>,
    codex_applied_key:       Option<(String, String)>,
    codex_running_target:    Option<codex_model::SwitchTarget>,
    codex_model_log:         Vec<String>,
    codex_model_auto_loaded: bool,
    codex_model_current:     String,
    codex_model_current_err: String,
    codex_endpoints: Vec<codex_model::Endpoint>,
    codex_endpoint_draft: Option<codex_model::SwitchTarget>,
    codex_acc_catalog: Option<Vec<codex_model::CatalogModel>>,
    codex_remote_catalog: Option<(String, String, Vec<codex_model::CatalogModel>)>,
    codex_remote_catalog_attempted: Option<(String, String)>,
    codex_remote_catalog_rx: Option<std::sync::mpsc::Receiver<Result<(String, String, Vec<codex_model::CatalogModel>), String>>>,
    codex_remote_catalog_loading: bool,
    codex_key_choices: std::collections::BTreeMap<String, String>,
    codex_key_provider: String,
    codex_key_label: String,
    codex_key_rename_id: String,
    codex_key_rename: String,
    codex_key_input: String,
    codex_new_provider: String,
    codex_new_provider_url: String,
    codex_add_endpoint_open: bool,
    codex_endpoint_effort_text: String,
    codex_model_effort_edit_model: String,
    codex_model_effort_edit_text: String,
    codex_session_path: std::path::PathBuf,
    codex_session_options: codex_threads::SessionOptions,
    codex_session_results: codex_threads::SessionPage,
    codex_session_error: String,
    /// 已缓存的切换前快照列表（避免每帧读目录与 meta.json）
    codex_model_snapshots:   Vec<codex_model::Snapshot>,
    /// 用户勾选要迁移的会话 id
    codex_thread_selected:   std::collections::HashSet<String>,
    /// provider 过滤器（空 = 全部）
    codex_thread_filter:     String,
    /// 按工程/标题搜索
    codex_thread_query:      String,
    /// 工程过滤（空 = 全部）
    codex_thread_project:    String,
}

impl Drop for LauncherApp {
    fn drop(&mut self) {
        self.vault_password.zeroize();
        self.vault_password_confirm.zeroize();
        self.export_password.zeroize();
        self.export_password_confirm.zeroize();
        self.import_password.zeroize();
        self.codex_key_input.zeroize();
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
        let template = codex_model::app_template_path();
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
            vault_password_focus_requested: false,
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
            codex_keys_visible:    false,
            codex_confirm:         None,
            codex_model_running:     false,
            codex_model_rx:          None,
            codex_applied_key:       None,
            codex_running_target:    None,
            codex_model_log:         Vec::new(),
            codex_model_auto_loaded: false,
            codex_model_current:     String::new(),
            codex_model_current_err: String::new(),
            codex_endpoints: Vec::new(),
            codex_endpoint_draft: None,
            codex_acc_catalog: None,
            codex_remote_catalog: None,
            codex_remote_catalog_attempted: None,
            codex_remote_catalog_rx: None,
            codex_remote_catalog_loading: false,
            codex_key_choices: Default::default(),
            codex_key_provider: String::new(),
            codex_key_label: String::new(),
            codex_key_rename_id: String::new(),
            codex_key_rename: String::new(),
            codex_key_input: String::new(),
            codex_new_provider: String::new(),
            codex_new_provider_url: String::new(),
            codex_add_endpoint_open: false,
            codex_endpoint_effort_text: String::new(),
            codex_model_effort_edit_model: String::new(),
            codex_model_effort_edit_text: String::new(),
            codex_session_path: std::path::PathBuf::new(),
            codex_session_options: Default::default(),
            codex_session_results: Default::default(),
            codex_session_error: String::new(),
            codex_model_snapshots:   Vec::new(),


            codex_thread_selected:   std::collections::HashSet::new(),
            codex_thread_filter:     String::new(),
            codex_thread_query:      String::new(),
            codex_thread_project:    String::new(),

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
                            let password_response = ui.add_sized(
                                [ui.available_width(), 36.0],
                                egui::TextEdit::singleline(&mut self.vault_password)
                                    .id_source("vault_password")
                                    .password(!self.vault_password_visible)
                                    .font(egui::FontId::proportional(14.0))
                                    .vertical_align(egui::Align::Center)
                                    .hint_text(if first_setup { "至少 12 个字符" } else { "输入主密码" })
                                    .desired_width(f32::INFINITY),
                            );
                            if !first_setup && !self.vault_password_focus_requested {
                                password_response.request_focus();
                                self.vault_password_focus_requested = true;
                            }
                            let submit_with_enter = !first_setup
                                && password_response.lost_focus()
                                && ui.input(|input| input.key_pressed(egui::Key::Enter));
                            if first_setup {
                                ui.add_space(ui_theme::SPACE_2);
                                ui.label(egui::RichText::new("确认主密码").size(14.0).strong());
                                ui.add_sized(
                                    [ui.available_width(), 36.0],
                                    egui::TextEdit::singleline(&mut self.vault_password_confirm)
                                        .return_key(None)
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
                            if clicked || submit_with_enter {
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
        self.form = None;
        self.kc_edit_form = None;
        self.export_password.zeroize();
        self.export_password_confirm.zeroize();
        self.import_password.zeroize();
        self.pending_import = None;
        self.export_path = None;
        self.import_path = None;
        self.codex_model_log.clear();
        self.codex_applied_key = None;
        self.codex_running_target = None;
        self.codex_model_auto_loaded = false;
        self.codex_confirm = None;
        self.codex_remote_catalog = None;
        self.codex_remote_catalog_attempted = None;
        self.codex_remote_catalog_rx = None;
        self.codex_remote_catalog_loading = false;
        self.codex_keys_visible = false;
        self.codex_model_current.clear();
        self.codex_model_current_err.clear();
        self.codex_endpoints.clear();
        self.codex_endpoint_draft = None;
        self.codex_acc_catalog = None;
        self.codex_key_choices.clear();
        self.codex_key_input.zeroize();
        self.codex_session_path.clear();
        self.codex_session_options = Default::default();
        self.codex_session_results = Default::default();
        self.codex_thread_selected.clear();
        self.kc_visible_fields.clear();
        self.selected_id.clear();
        self.kc_selected_id.clear();
        self.vault_password.zeroize();
        self.vault_password_confirm.zeroize();
        self.vault_password_focus_requested = false;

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

        let app_template_path = codex_model::app_template_path();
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
            if let Err(error) = codex_model::remove_template_token() {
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

        let endpoint_warning_count = config_mgr.endpoint_load_warnings.len();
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
        self.status = if endpoint_warning_count > 0 {
            format!("⚠ 已解锁，但有 {endpoint_warning_count} 个端点配置文件损坏，已回退使用主配置中的副本")
        } else if retention_warnings.is_empty() {
            "加密数据已解锁".into()
        } else {
            format!("加密数据已解锁，但有 {} 项旧备份未能清理", retention_warnings.len())
        };
        self.import_codex_provider_keys();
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
        let template = codex_model::app_template_path();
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
                            .return_key(None)
                            .password(true)
                            .hint_text("至少 12 个字符")
                            .desired_width(300.0),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.export_password_confirm)
                            .return_key(None)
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
                            .return_key(None)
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
            Some(self.config_mgr.data.global.backup_directory.as_str()),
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
        let old_config = match read_file_for_rollback(config_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.import_error = format!("导入前读取本机配置失败：{error}；{backup_message}");
                self.pending_import = Some(bundle);
                return;
            }
        };
        let old_keychain = match read_file_for_rollback(keychain_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.import_error = format!("导入前读取本机密码库失败：{error}；{backup_message}");
                self.pending_import = Some(bundle);
                return;
            }
        };
        let encrypted_config = match key.encrypt(&config_bytes) {
            Ok(bytes) => zeroize::Zeroizing::new(bytes),
            Err(error) => {
                self.import_error = format!("加密导入配置失败：{error}；{backup_message}");
                self.pending_import = Some(bundle);
                return;
            }
        };
        let encrypted_keychain = match key.encrypt(&keychain_bytes) {
            Ok(bytes) => zeroize::Zeroizing::new(bytes),
            Err(error) => {
                self.import_error = format!("加密导入密码库失败：{error}；{backup_message}");
                self.pending_import = Some(bundle);
                return;
            }
        };
        if let Err(error) = secure_store::write_atomic(config_path, &encrypted_config) {
            let rollback = restore_file_state(
                config_path,
                old_config.as_ref().map(|bytes| bytes.as_slice()),
            )
            .err()
            .into_iter()
            .collect::<Vec<_>>();
            self.import_error = format_import_failure("配置", &error, rollback, &backup_message);
            self.pending_import = Some(bundle);
            return;
        }
        if let Err(error) = secure_store::write_atomic(keychain_path, &encrypted_keychain) {
            let rollback = restore_import_files(
                config_path,
                keychain_path,
                old_config.as_ref().map(|bytes| bytes.as_slice()),
                old_keychain.as_ref().map(|bytes| bytes.as_slice()),
            );
            self.import_error = format_import_failure("密码库", &error, rollback, &backup_message);
            self.pending_import = Some(bundle);
            return;
        }

        self.config_mgr.data = imported_config;
        self.keychain_mgr.data = imported_keychain;
        let endpoint_sync_warning = self.config_mgr.sync_endpoint_files().err();
        self.selected_id = self.config_mgr.data.global.default_config.clone();
        self.form = self.config_mgr.find_config(&self.selected_id)
            .cloned()
            .map(|config| cfg_to_form(&config, &self.config_mgr.data.global.last_directory));
        self.kc_selected_id.clear();
        self.kc_edit_form = None;
        self.codex_key_choices.clear();
        self.codex_endpoint_draft = None;
        self.codex_remote_catalog = None;
        self.codex_remote_catalog_attempted = None;
        self.codex_remote_catalog_rx = None;
        self.codex_remote_catalog_loading = false;
        self.codex_model_auto_loaded = false;
        self.refresh_codex_model_data();
        self.status = match endpoint_sync_warning {
            Some(error) => format!(
                "✅ 导入完成，本机数据已备份。{}（端点配置文件同步失败：{error}）",
                backup_message
            ),
            None => format!("✅ 导入完成，本机数据已备份。{}", backup_message),
        };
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
                                .return_key(None)
                                .desired_width(ui.available_width()));
                            ui.end_row();

                            ui.label("标签:");
                            ui.add(egui::TextEdit::singleline(&mut form.tags_text)
                                .return_key(None)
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
                                .return_key(None)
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
                                        .return_key(None)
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

    // ── Codex Key 状态与历史入口 ────────────────────────────────────────────

    fn import_codex_provider_keys(&mut self) {
        let global = &self.config_mgr.data.global;
        if global.codex_provider_keys_migrated || self.config_mgr.vault_key().is_err() {
            return;
        }
        let acc = codex::read_current_key(&global.codex_auth_path).ok();
        let path = codex_model::resolve_config_path(&global.codex_config_path);
        let deepseek = codex_model::read_legacy_deepseek_key(&path);
        self.config_mgr.data.global.import_codex_keys(acc.as_ref().map(|key| key.as_str()), deepseek.as_ref().map(|key| key.as_str()));
        codex_model::capture_provider_addresses(&path, &mut self.config_mgr.data.global);
        if let Err(error) = self.config_mgr.save() {
            self.config_mgr.data.global.codex_provider_keys_migrated = false;
            self.status = format!("保存旧 Key 导入结果失败：{error}");
        }
    }

    fn codex_key_selection(&self, provider: &str) -> Option<&str> {
        let stored = self.config_mgr.data.global.codex_provider_keys.get(provider)?;
        let selected = self.codex_key_choices.get(provider).unwrap_or(&stored.selected);
        stored.keys.contains_key(selected).then_some(selected.as_str())
    }

    fn codex_active_key_id(&self, provider: &str) -> Option<String> {
        let config_path = codex_model::resolve_config_path(
            &self.config_mgr.data.global.codex_config_path,
        );
        if !codex_model::current_provider(&config_path).eq_ignore_ascii_case(provider) {
            return None;
        }

        let active_key = if provider == "acc" {
            codex::read_current_key(&self.config_mgr.data.global.codex_auth_path).ok()
        } else {
            codex_model::read_active_provider_token(&config_path, provider).or_else(|| {
                (provider == "deepseek")
                    .then(|| codex_model::read_legacy_deepseek_key(&config_path))
                    .flatten()
            })
        }?;

        self.config_mgr.data.global.codex_provider_keys.get(provider)?
            .keys.iter()
            .find(|(_, entry)| entry.key == active_key.as_str())
            .map(|(id, _)| id.clone())
    }

    fn ui_codex_key_choice(&mut self, ui: &mut egui::Ui, provider: &str) {
        let mut choice = self.codex_key_selection(provider).unwrap_or_default().to_owned();
        let active_key_id = self.codex_active_key_id(provider);
        let config_path = codex_model::resolve_config_path(
            &self.config_mgr.data.global.codex_config_path,
        );
        let provider_is_active = codex_model::current_provider(&config_path).eq_ignore_ascii_case(provider);
        let global = &self.config_mgr.data.global;
        if let Some(stored) = global.codex_provider_keys.get(provider).filter(|stored| !stored.keys.is_empty()) {
            let deletable = active_key_id.as_deref() != Some(choice.as_str());
            let mut delete_clicked = false;
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt(("codex_provider_key", provider))
                    .selected_text(stored.keys.get(&choice).map_or("请选择 Key", |entry| entry.source.as_str()))
                    .show_ui(ui, |ui| {
                        for (id, entry) in &stored.keys {
                            let label = if active_key_id.as_deref() == Some(id.as_str()) {
                                format!("{}（当前使用）", entry.source)
                            } else {
                                entry.source.clone()
                            };
                            ui.selectable_value(&mut choice, id.clone(), label);
                        }
                    });
                delete_clicked = ui.add_enabled(deletable, egui::Button::new("删除所选 Key"))
                    .on_hover_text("当前正在使用的 Key 需先切换到另一把后才能删除")
                    .clicked();
            });
            if let Some(id) = active_key_id.as_ref() {
                if let Some(entry) = stored.keys.get(id) {
                    ui.label(egui::RichText::new(format!("当前实际使用：{}", entry.source)).strong());
                }
            } else if !provider_is_active {
                ui.label(egui::RichText::new("此端点当前未生效").weak());
            } else {
                ui.label(egui::RichText::new("当前实际使用：未匹配到已保存的 Key").weak());
            }
            if self.codex_key_selection(provider) != Some(choice.as_str()) {
                self.codex_key_choices.insert(provider.into(), choice.clone());
            }
            if delete_clicked {
                let before = self.config_mgr.data.global.codex_provider_keys.get(provider).cloned();
                if let Some(keys) = self.config_mgr.data.global.codex_provider_keys.get_mut(provider) {
                    keys.keys.remove(&choice);
                    if keys.selected == choice {
                        keys.selected = keys.keys.keys().next().cloned().unwrap_or_default();
                    }
                }
                match self.config_mgr.save() {
                    Ok(()) => {
                        self.codex_key_choices.remove(provider);
                    }
                    Err(error) => {
                        if let Some(before) = before {
                            self.config_mgr.data.global.codex_provider_keys.insert(provider.to_owned(), before);
                        }
                        self.status = format!("删除 Key 失败：{error}");
                    }
                }
            }
        } else {
            ui.label("尚未配置 Key，请在下方添加");
        }
    }


    fn add_codex_provider_key(&mut self, provider: &str) {
        let key = self.codex_key_input.trim();
        if let Err(error) = codex_model::validate_api_key(key) {
            self.status = error;
            return;
        }
        let store = &mut self.config_mgr.data.global.codex_provider_keys;
        let before = store.get(provider).cloned();
        let keys = store.entry(provider.to_owned()).or_default();
        let name = self.codex_key_label.trim();
        let name = if name.is_empty() {
            let mut index = keys.keys.len() + 1;
            while keys.keys.values().any(|entry| entry.source == format!("Key {index}")) {
                index += 1;
            }
            format!("Key {index}")
        } else { name.into() };
        let chosen = keys.add(name, key.to_owned());
        if let Err(error) = self.config_mgr.save() {
            let store = &mut self.config_mgr.data.global.codex_provider_keys;
            if let Some(before) = before {
                store.insert(provider.into(), before);
            } else {
                store.remove(provider);
            }
            self.status = format!("保存 Key 失败：{error}");
            return;
        }
        self.codex_key_choices.insert(provider.into(), chosen);
        self.codex_key_input.zeroize();
        self.codex_key_label.clear();
    }

    fn ui_codex_model_key_controls(&mut self, ui: &mut egui::Ui, provider: &str) {
        if self.codex_key_provider != provider {
            self.codex_key_input.zeroize();
            self.codex_key_label.clear();
            self.codex_key_provider = provider.to_owned();
        }

        ui_theme::section_title(ui, "端点 Key");
        self.ui_codex_key_choice(ui, provider);
        let selected = self.codex_key_selection(provider).map(str::to_owned);
        if self.codex_key_rename_id != selected.as_deref().unwrap_or_default() {
            self.codex_key_rename_id = selected.clone().unwrap_or_default();
            self.codex_key_rename = selected.as_ref().and_then(|id| {
                self.config_mgr.data.global.codex_provider_keys.get(provider)
                    .and_then(|keys| keys.keys.get(id)).map(|entry| entry.source.clone())
            }).unwrap_or_default();
        }
        if let Some(key) = selected.as_ref().and_then(|id| {
            self.config_mgr.data.global.codex_provider_keys
                .get(provider)
                .and_then(|keys| keys.keys.get(id))
                .map(|entry| zeroize::Zeroizing::new(entry.key.clone()))
        }) {
            ui.horizontal_wrapped(|ui| {
                ui.label("Key 值");
                if self.codex_keys_visible {
                    ui.label(egui::RichText::new(key.as_str()).monospace());
                } else {
                    ui.label(egui::RichText::new(codex::mask_key(key.as_str())).monospace());
                }
                let eye = if self.codex_keys_visible { "🙈" } else { "👁" };
                if ui.small_button(eye).on_hover_text("显示/隐藏 Key").clicked() {
                    self.codex_keys_visible = !self.codex_keys_visible;
                }
                if ui.small_button("复制").on_hover_text("复制所选 Key").clicked() {
                    ui.output_mut(|output| output.copied_text = key.as_str().to_owned());
                }
                ui.label("Key 名称");
                ui.add(egui::TextEdit::singleline(&mut self.codex_key_rename)
                    .return_key(None).desired_width(260.0));
                if ui.button("保存名称").clicked() {
                    if let Some(id) = selected.as_ref() {
                        if self.codex_key_rename.trim().is_empty() {
                            self.status = "Key 名称不能为空".into();
                            return;
                        }
                        let before = self.config_mgr.data.global.codex_provider_keys.get(provider)
                            .and_then(|keys| keys.keys.get(id)).map(|entry| entry.source.clone());
                        if let Some(entry) = self.config_mgr.data.global.codex_provider_keys.get_mut(provider)
                            .and_then(|keys| keys.keys.get_mut(id))
                        {
                            entry.source = self.codex_key_rename.trim().to_owned();
                        }
                        if let Err(error) = self.config_mgr.save() {
                            if let (Some(old_name), Some(entry)) = (before, self.config_mgr.data.global.codex_provider_keys
                                .get_mut(provider).and_then(|keys| keys.keys.get_mut(id)))
                            {
                                entry.source = old_name;
                            }
                            self.status = format!("保存 Key 名称失败：{error}");
                        } else {
                            self.status = "已保存 Key 名称".into();
                        }
                    }
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("新增 Key");
            ui.add(egui::TextEdit::singleline(&mut self.codex_key_label)
                .return_key(None).desired_width(200.0).hint_text("新 Key 名称（可选）"));
            ui.add(egui::TextEdit::singleline(&mut self.codex_key_input)
                .return_key(None).password(true).desired_width(360.0).hint_text("新 API Key"));
            if ui.button("添加 Key").clicked() {
                self.add_codex_provider_key(provider);
            }
        });

    }

    fn add_codex_custom_endpoint(&mut self, target: &mut codex_model::SwitchTarget) -> bool {
        let existing = self.codex_endpoints.iter().map(|endpoint| endpoint.provider.clone()).collect::<Vec<_>>();
        let (id, url) = match normalize_codex_endpoint_inputs(
            &self.codex_new_provider,
            &self.codex_new_provider_url,
            &existing,
        ) {
            Ok(inputs) => inputs,
            Err(error) => {
                self.status = error;
                return false;
            }
        };

        let label = self.codex_new_provider.trim().to_owned();
        let endpoint = codex_model::Endpoint { provider: id.clone(), label: label.clone() };
        let settings = config::CodexEndpointSettings {
            name: label,
            base_url: url,
            ..Default::default()
        };
        self.config_mgr.data.global.codex_endpoints.insert(id.clone(), settings.clone());
        match self.config_mgr.save() {
            Ok(()) => {
                self.codex_endpoints.push(endpoint.clone());
                *target = codex_model::SwitchTarget { endpoint, settings, available_efforts: None };
                self.codex_endpoint_effort_text = target.settings.efforts.join(", ");
                self.codex_new_provider.clear();
                self.codex_new_provider_url.clear();
                self.status = "已添加端点".into();
                true
            }
            Err(error) => {
                self.config_mgr.data.global.codex_endpoints.remove(&id);
                self.status = format!("添加端点失败：{error}");
                false
            }
        }
    }


    /// 添加一条 key 记录（去重、最新在前、最多保留 50 条），返回是否新增

    /// 执行前的确认弹窗：避免在 ChatGPT 生成回复时被直接关掉
    fn ui_codex_confirm(&mut self, ctx: &egui::Context) {
        let Some(kind) = self.codex_confirm.clone() else {
            return;
        };
        let mut confirm = false;
        let mut cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape));

        let kind_for_ui = kind.clone();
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
                    CodexConfirm::Model { target, ids, outside_filter, .. } => {
                        let mut text = format!("使用 {} / {} / {} 启动 ChatGPT。若配置需要更新，将先备份当前文件。",
                            target.endpoint.label, target.settings.model.trim(), target.settings.effort);
                        if !ids.is_empty() {
                            text.push_str(&format!("\n同时检查 {} 条勾选会话，并将需要变更的会话迁移到该目标。", ids.len()));
                        }
                        if *outside_filter > 0 {
                            text.push_str(&format!("其中 {outside_filter} 条在当前筛选结果之外。"));
                        }
                        text
                    }
                    CodexConfirm::ModelRecover(_) => "将关闭 ChatGPT，恢复上次切换前的配置和会话，然后重新启动。".into(),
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
                CodexConfirm::Model { target, config_path, ids, key_id, .. } => self.start_codex_model(target, config_path, ids, key_id, ctx),
                CodexConfirm::ModelRecover(path) => self.start_codex_model_recovery(path, ctx),
            }
        } else if cancel {
            self.codex_confirm = None;
            self.status = "已取消".into();
        }
    }


    /// 读取 auth.json 的当前 key，并让「当前 key」始终跟随它。
    ///
    /// 「当前 key」在新的交互里是只读的，唯一来源就是 auth.json，所以每次刷新都会：
    /// 1. 修正上次「执行成功但对调没落盘」的情况；
    /// 2. 把「当前 key」对齐到真实值，避免界面里存着一个过期的 key。

    /// 备份目录：与 launcher_config.json 同级下的 backup/
    fn codex_backup_dir(&self) -> std::path::PathBuf {
        std::path::Path::new(&self.config_mgr.config_path)
            .parent()
            .map(|p| p.join("backup"))
            .unwrap_or_else(|| std::path::PathBuf::from("backup"))
    }




    // ── Codex 换模型 UI ──────────────────────────────────────────────────────

    fn ui_codex_model(&mut self, ctx: &egui::Context) {
        let catalog_result = self
            .codex_remote_catalog_rx
            .as_ref()
            .map(|receiver| receiver.try_recv());
        match catalog_result {
            Some(Ok(Ok((provider, base_url, models)))) => {
                self.codex_remote_catalog_loading = false;
                self.codex_remote_catalog_rx = None;
                let request_is_current = self.codex_endpoint_draft.as_ref().is_some_and(|target| {
                    target.endpoint.provider == provider
                        && target.settings.base_url.trim() == base_url.trim()
                });
                if !request_is_current {
                    self.status = "已忽略过期的端点模型目录响应".into();
                } else {
                    let previous_models = self
                    .config_mgr
                    .data
                    .global
                    .codex_endpoints
                    .get(&provider)
                    .and_then(|settings| codex_model::read_catalog_json(&settings.catalog_json).ok())
                    .unwrap_or_default();
                let cached = (provider == "acc")
                    .then_some(self.codex_acc_catalog.as_deref())
                    .flatten();
                let mut models = models
                    .into_iter()
                    .map(|mut model| {
                        if model.efforts.is_empty() {
                            let metadata = cached
                                .and_then(|items| items.iter().find(|item| item.name == model.name))
                                .or_else(|| previous_models.iter().find(|item| item.name == model.name));
                            if let Some(metadata) = metadata {
                                model.efforts.clone_from(&metadata.efforts);
                                if model.default_effort.is_empty() {
                                    model.default_effort.clone_from(&metadata.default_effort);
                                }
                            }
                        }
                        model
                    })
                    .collect::<Vec<_>>();
                if provider != "acc" {
                    if let Some(settings) = self.config_mgr.data.global.codex_endpoints.get(&provider) {
                        codex_model::apply_model_effort_options(&mut models, settings);
                    }
                    match codex_model::encode_catalog(&models) {
                        Ok(catalog_json) => {
                            if let Some(settings) = self.config_mgr.data.global.codex_endpoints.get_mut(&provider) {
                                settings.base_url = base_url.clone();
                                settings.catalog_json = catalog_json.clone();
                                settings.catalog.clear();
                                settings.online_catalog = false;
                            }
                            if let Some(target) = self.codex_endpoint_draft.as_mut()
                                .filter(|target| target.endpoint.provider == provider)
                            {
                                target.settings.base_url = base_url.clone();
                                target.settings.catalog_json = catalog_json;
                                target.settings.catalog.clear();
                                target.settings.online_catalog = false;
                            }
                            if let Err(error) = self.config_mgr.save() {
                                self.status = format!("目录已读取，但保存端点配置失败：{error}");
                            } else {
                                self.status = "已读取并保存端点模型目录".into();
                            }
                        }
                        Err(error) => self.status = error,
                    }
                } else {
                    self.status = "已从 ACC 端点读取模型目录".into();
                }
                    self.codex_remote_catalog = Some((provider, base_url, models));
                }
            }
            Some(Ok(Err(error))) => {
                self.codex_remote_catalog_loading = false;
                self.codex_remote_catalog_rx = None;
                self.status = error;
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                self.codex_remote_catalog_loading = false;
                self.codex_remote_catalog_rx = None;
                self.status = "读取端点模型目录的后台任务异常退出".into();
            }
            Some(Err(std::sync::mpsc::TryRecvError::Empty)) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(150));
            }
            None => {}
        }
        if !self.codex_model_auto_loaded {
            self.codex_model_auto_loaded = true;
            self.codex_model_refresh_current();
            self.refresh_codex_model_data();
        }

        let mut do_refresh = false;
        let mut ask = false;
        let mut start_clicked = false;
        let mut ask_recover = false;
        let mut save_endpoint = false;
        let mut save_model_efforts: Option<(String, String)> = None;
        let mut catalog_refresh: Option<(String, String)> = None;

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_space(ui_theme::SPACE_2);
                ui_theme::hint(
                    ui,
                    "选择端点、Key、模型和档位。启动时会备份配置，并迁移勾选的会话。",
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

                let can_start = !self.codex_model_running
                    && self.codex_confirm.is_none();
                let config_path = codex_model::resolve_config_path(
                    &self.config_mgr.data.global.codex_config_path,
                );
                ui_theme::card(ui, |ui| {
                    let Some(mut target) = self.codex_endpoint_draft.take() else { return };
                    if target.settings.name.trim().is_empty() {
                        target.settings.name.clone_from(&target.endpoint.label);
                    }
                    ui.add_enabled_ui(can_start, |ui| {
                        ui.label("目标端点");
                        let current_provider = codex_model::current_provider(&config_path);
                        let endpoint_labels = self.codex_endpoints.iter().map(|endpoint| {
                            let name = self.config_mgr.data.global.codex_endpoints.get(&endpoint.provider)
                                .map(|settings| settings.name.trim()).filter(|name| !name.is_empty())
                                .unwrap_or(endpoint.label.as_str());
                            let label = if endpoint.provider.eq_ignore_ascii_case(&current_provider) {
                                format!("{name}（当前端点）")
                            } else {
                                name.to_owned()
                            };
                            (endpoint.clone(), label)
                        }).collect::<Vec<_>>();
                        ui.horizontal_wrapped(|ui| {
                            egui::ComboBox::from_id_salt("codex_target_provider")
                                .selected_text(if target.settings.name.trim().is_empty() { &target.endpoint.label } else { &target.settings.name })
                                .show_ui(ui, |ui| {
                                    for (endpoint, label) in &endpoint_labels {
                                        if ui.selectable_label(target.endpoint.provider == endpoint.provider, label).clicked()
                                            && target.endpoint.provider != endpoint.provider
                                        {
                                            target = codex_model::SwitchTarget {
                                                settings: codex_model::endpoint_settings(
                                                    &self.config_mgr.data.global, &config_path, &endpoint.provider,
                                                ),
                                                endpoint: endpoint.clone(),
                                                available_efforts: None,
                                            };
                                            self.codex_endpoint_effort_text = target.settings.efforts.join(", ");
                                        }
                                    }
                                });
                            start_clicked = ui.add_enabled(can_start, egui::Button::new("使用所选端点启动")).clicked();
                            if ui.button(if self.codex_add_endpoint_open { "收起添加" } else { "＋ 添加端点" }).clicked() {
                                self.codex_add_endpoint_open = !self.codex_add_endpoint_open;
                            }
                        });

                        if self.codex_add_endpoint_open {
                            ui.group(|ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.add(egui::TextEdit::singleline(&mut self.codex_new_provider)
                                        .return_key(None)
                                        .desired_width(150.0).hint_text("端点 ID，例如 kimi"));
                                    ui.add(egui::TextEdit::singleline(&mut self.codex_new_provider_url)
                                        .return_key(None)
                                        .desired_width(360.0).hint_text("端点地址，例如 https://gateway.example/v1"));
                                    if ui.button("添加端点").clicked() {
                                        self.codex_add_endpoint_open =
                                            !self.add_codex_custom_endpoint(&mut target);
                                    }
                                });
                            });
                        }

                        if target.settings.base_url.is_empty() {
                            target.settings.base_url.clone_from(&target.settings.imported_base_url);
                        }
                        let saved_base_url = self.config_mgr.data.global.codex_endpoints.get(&target.endpoint.provider)
                            .map(|settings| if settings.base_url.trim().is_empty() { settings.imported_base_url.trim() } else { settings.base_url.trim() })
                            .unwrap_or("");
                        let catalog_request = (target.endpoint.provider.clone(), saved_base_url.to_owned());
                        if target.endpoint.provider != "acc"
                            && target.settings.catalog_json.trim().is_empty()
                            && !saved_base_url.is_empty()
                            && target.settings.base_url.trim() == saved_base_url
                            && codex_model::validate_endpoint_url(saved_base_url).is_ok()
                            && self.codex_key_selection(&target.endpoint.provider).is_some()
                            && !self.codex_remote_catalog_loading
                            && self.codex_remote_catalog_attempted.as_ref() != Some(&catalog_request)
                        {
                            catalog_refresh = Some(catalog_request);
                        }
                        ui_theme::section_title(ui, "端点配置");
                        let base_url_before_edit = target.settings.base_url.clone();
                        ui.horizontal_wrapped(|ui| {
                            ui.label("端点名称");
                            ui.add(egui::TextEdit::singleline(&mut target.settings.name)
                                .return_key(None)
                                .desired_width(180.0).hint_text(&target.endpoint.label));
                            ui.label("端点地址");
                            let url_changed = ui.add(egui::TextEdit::singleline(&mut target.settings.base_url)
                                .return_key(None)
                                .desired_width(320.0).hint_text("https://api.example.com/v1"))
                                .changed();
                            if url_changed && target.settings.base_url.trim() != base_url_before_edit.trim() {
                                codex_model::invalidate_catalog(&mut target.settings);
                                target.available_efforts = None;
                            }
                            if ui.button("保存端点").clicked() {
                                save_endpoint = true;
                            }
                        });

                        let is_acc = target.endpoint.provider == "acc";
                        let allowed = codex_model::target_allowed(&target);
                        let catalog = if !is_acc && !target.settings.catalog_json.trim().is_empty() {
                            codex_model::read_catalog_json(&target.settings.catalog_json).map(Some)
                        } else {
                            codex_model::target_catalog(&config_path, &target)
                                .as_deref().map(codex_model::read_catalog).transpose()
                        };
                        let local_models = catalog.as_ref().ok().and_then(|value| value.as_ref());
                        let cached = (local_models.is_none() && target.endpoint.provider == "acc")
                            .then_some(self.codex_acc_catalog.as_ref()).flatten();
                        let remote = self.codex_remote_catalog.as_ref()
                            .filter(|(provider, url, _)| {
                                provider == &target.endpoint.provider
                                    && url.trim() == target.settings.base_url.trim()
                            })
                            .map(|(_, _, models)| models);
                        let models = if is_acc { remote.or(local_models).or(cached) } else { local_models.or(remote) };
                        ui_theme::section_title(ui, "模型目录");
                        ui.horizontal_wrapped(|ui| {
                            if self.codex_remote_catalog_loading {
                                ui.add(egui::Spinner::new());
                                ui.label("正在读取端点模型目录…");
                            }
                            if ui.add_enabled(!self.codex_remote_catalog_loading, egui::Button::new("刷新模型列表")).clicked() {
                                catalog_refresh = Some((target.endpoint.provider.clone(), target.settings.base_url.clone()));
                            }
                            if !is_acc && local_models.is_some() {
                                ui.label("来源：此端点的加密配置目录");
                            } else if remote.is_some() {
                                ui.label("来源：端点 /v1/models");
                            } else if cached.is_some() {
                                ui.label("来源：Codex 本地模型缓存");
                            } else if local_models.is_some() {
                                ui.label("来源：配置的模型目录文件");
                            }
                        });
                        let mut names = models.map(|value| value.iter().map(|model| model.name.clone()).collect::<Vec<_>>())
                            .unwrap_or_default();
                        if models.is_none() {
                            if !target.settings.model.is_empty() {
                                names.push(target.settings.model.clone());
                            }
                            for snapshot in &self.codex_model_snapshots {
                                if snapshot.from_provider == target.endpoint.provider && !snapshot.from_model.is_empty() {
                                    names.push(snapshot.from_model.clone());
                                }
                                if snapshot.to_provider == target.endpoint.provider && !snapshot.to_model.is_empty() {
                                    names.push(snapshot.to_model.clone());
                                }
                            }
                            names.sort();
                            names.dedup();
                        }
                        let previous_model = target.settings.model.clone();
                        let mut manual_model_changed = false;
                        ui.horizontal_wrapped(|ui| {
                            ui.label("模型");
                            if models.is_some() {
                                egui::ComboBox::from_id_salt("codex_target_model")
                                    .width(220.0)
                                    .selected_text(if target.settings.model.is_empty() { "选择模型" } else { &target.settings.model })
                                    .show_ui(ui, |ui| {
                                        for name in &names {
                                            ui.selectable_value(&mut target.settings.model, name.clone(), name);
                                        }
                                    });
                            } else {
                                manual_model_changed = ui.add(egui::TextEdit::singleline(&mut target.settings.model)
                                    .return_key(None)
                                    .desired_width(180.0).hint_text("输入模型名")).changed();
                            }
                            ui.label("推理等级");
                            let model = models.and_then(|items| items.iter().find(|item| item.name == target.settings.model));
                            let efforts = codex_model::target_efforts(&target, model, allowed.as_deref());
                            if previous_model != target.settings.model || manual_model_changed || !efforts.contains(&target.settings.effort) {
                                target.settings.effort = codex_model::preferred_effort(&target.settings, model, &efforts);
                            }
                            let effort_label = |effort: &str| format!("{} · {}", effort, codex_model::effort_label(effort));
                            egui::ComboBox::from_id_salt("codex_target_effort")
                                .width(150.0)
                                .selected_text(effort_label(&target.settings.effort))
                                .show_ui(ui, |ui| {
                                    for effort in &efforts {
                                        ui.selectable_value(&mut target.settings.effort, effort.clone(), effort_label(effort));
                                    }
                                });
                        });
                        let model = models.and_then(|items| items.iter().find(|item| item.name == target.settings.model));
                        let effort_edit_key = format!("{}::{}", target.endpoint.provider, target.settings.model);
                        if !is_acc && self.codex_model_effort_edit_model != effort_edit_key {
                            self.codex_model_effort_edit_model = effort_edit_key;
                            self.codex_model_effort_edit_text = model
                                .map(|model| model.efforts.join(", "))
                                .unwrap_or_default();
                        }
                        let efforts = codex_model::target_efforts(&target, model, allowed.as_deref());
                        target.available_efforts = model
                            .filter(|model| !model.efforts.is_empty())
                            .map(|model| model.efforts.clone());
                        if previous_model != target.settings.model || manual_model_changed || !efforts.contains(&target.settings.effort) {
                            target.settings.effort = codex_model::preferred_effort(&target.settings, model, &efforts);
                        }
                        if !target.settings.model.is_empty() && efforts.contains(&target.settings.effort) {
                            target.settings.model_efforts.insert(target.settings.model.clone(), target.settings.effort.clone());
                        }
                        if !is_acc && model.is_some() {
                            ui.horizontal_wrapped(|ui| {
                                ui.label("此模型可用档位");
                                ui.add(egui::TextEdit::singleline(&mut self.codex_model_effort_edit_text)
                                    .return_key(None)
                                    .desired_width(360.0)
                                    .hint_text("例如 low, medium, high"));
                                if ui.button("保存此模型档位").clicked() {
                                    save_model_efforts = Some((
                                        target.settings.model.clone(),
                                        self.codex_model_effort_edit_text.clone(),
                                    ));
                                }
                            });
                        }
                        let model_is_available = models.is_none() || model.is_some();
                        let catalog_is_valid = catalog.is_ok();
                        let selected_effort_is_valid = efforts.contains(&target.settings.effort);
                        let catalog_error = catalog.as_ref().err().map(ToString::to_string);
                        let model_metadata_missing = model.is_none()
                            && !target.settings.model.is_empty()
                            && catalog.is_ok();

                        if let Some(message) = catalog_error {
                            ui.label(message);
                        }
                        if model_metadata_missing {
                            ui.label("暂无此模型的档位元数据");
                        }
                        self.ui_codex_model_key_controls(ui, &target.endpoint.provider);
                        let has_key = self.codex_key_selection(&target.endpoint.provider).is_some();

                        let pending = codex_model::has_pending_switch(&config_path);
                        if pending {
                            ui.label("检测到上次切换未完成，本次启动前会先恢复。");
                            ask_recover = ui.button("恢复未完成的切换").clicked();
                        }
                        let valid = !target.settings.model.trim().is_empty()
                            && model_is_available
                            && selected_effort_is_valid
                            && catalog_is_valid
                            && has_key;
                        if start_clicked && valid {
                            ask = true;
                        } else if start_clicked {
                            ui.label("请先选择可用模型和有效推理等级，并确认端点 Key 已配置。");
                        }
                    });
                    self.codex_endpoint_draft = Some(target);
                });

                ui.add_space(ui_theme::SPACE_4);
                ui_theme::card(ui, |ui| self.ui_codex_sessions(ui));
                egui::CollapsingHeader::new("执行日志").default_open(self.codex_model_running).show(ui, |ui| {
                    if self.codex_model_running {
                        ui.horizontal(|ui| {
                            ui.add(egui::Spinner::new());
                            ui.label("执行中…");
                        });
                    }
                    egui::ScrollArea::vertical().max_height(220.0).stick_to_bottom(true).show(ui, |ui| {
                        for line in &self.codex_model_log {
                            ui.label(egui::RichText::new(line).monospace().small());
                        }
                    });
                });
                egui::CollapsingHeader::new("高级设置").show(ui, |ui| {
                    ui.label("config.toml");
                    if ui.add_enabled(can_start, egui::TextEdit::singleline(
                        &mut self.config_mgr.data.global.codex_config_path,
                    ).return_key(None).hint_text("留空使用用户目录下的 .codex/config.toml")).changed()
                    {
                        if let Err(error) = self.config_mgr.save() {
                            self.status = format!("❌ 保存配置路径失败：{error}");
                        }
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.label("进程名");
                        if ui.add_enabled(can_start, egui::TextEdit::singleline(
                            &mut self.config_mgr.data.global.codex_process_name,
                        ).return_key(None).desired_width(150.0).hint_text(codex::DEFAULT_PROCESS_NAME)).changed() {
                            let _ = self.config_mgr.save();
                        }
                        ui.label("App ID");
                        if ui.add_enabled(can_start, egui::TextEdit::singleline(
                            &mut self.config_mgr.data.global.codex_app_id,
                        ).return_key(None).desired_width(230.0).hint_text(codex::DEFAULT_APP_ID)).changed() {
                            let _ = self.config_mgr.save();
                        }
                    });
                });
            });
        });

        let configured =
            codex_model::resolve_config_path(&self.config_mgr.data.global.codex_config_path);
        if configured != self.codex_session_path {
            self.codex_model_refresh_current();
            self.refresh_codex_model_data();
        }
        if save_endpoint {
            if let Some(target) = self.codex_endpoint_draft.clone() {
                if self.save_codex_endpoint(&target) {
                    self.status = "✅ 已保存端点设置".into();
                }
            }
        }
        if let Some((model_name, options)) = save_model_efforts {
            if let Some(mut target) = self.codex_endpoint_draft.take() {
                self.save_codex_model_effort_options(&mut target, &model_name, &options);
                self.codex_endpoint_draft = Some(target);
            }
        }
        if let Some((provider, base_url)) = catalog_refresh {
            self.start_codex_catalog_refresh(&provider, &base_url);
        }
        if do_refresh {
            self.codex_model_refresh_current();
            self.refresh_codex_model_data();
            self.status = "已刷新 config.toml 与端点信息".into();
        }
        if ask {
            if let Some(target) = self.codex_endpoint_draft.clone() {
                let selection = &self.codex_thread_selected;
                let matching = codex_threads::matching_selection(
                    &configured,
                    selection,
                    &self.codex_thread_filter,
                    &self.codex_thread_project,
                    &self.codex_thread_query,
                );
                match matching {
                    Ok(matching) => {
                        self.codex_confirm = Some(CodexConfirm::Model {
                            key_id: self.codex_key_selection(&target.endpoint.provider).map(str::to_owned),
                            target,
                            config_path: self.config_mgr.data.global.codex_config_path.clone(),
                            ids: selection.iter().cloned().collect(),
                            outside_filter: selection.len().saturating_sub(matching.len()),
                        })
                    }
                    Err(error) => self.status = format!("❌ {error}"),
                }
            }
        }
        if ask_recover {
            self.codex_confirm = Some(CodexConfirm::ModelRecover(
                self.config_mgr.data.global.codex_config_path.clone(),
            ));
        }
    }

    fn start_codex_catalog_refresh(&mut self, provider: &str, base_url: &str) {
        let mut key = self.codex_key_selection(provider).and_then(|id| {
            self.config_mgr.data.global.codex_provider_keys.get(provider)
                .and_then(|keys| keys.keys.get(id)).map(|entry| entry.key.clone())
        }).unwrap_or_default();
        if key.trim().is_empty() && provider == "acc" {
            key = codex::read_current_key(&self.config_mgr.data.global.codex_auth_path)
                .map(|value| value.to_string()).unwrap_or_default();
        }
        if key.trim().is_empty() {
            self.status = "请先为此端点选择一个 Key".into();
            return;
        }
        let base_url = base_url.trim().to_owned();
        if base_url.is_empty() {
            self.status = "请先填写端点地址并保存".into();
            return;
        }
        if let Err(error) = codex_model::validate_endpoint_url(&base_url) {
            self.status = error.into();
            return;
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        let provider = provider.to_owned();
        let request_url = base_url.clone();
        self.codex_remote_catalog_attempted = Some((provider.clone(), request_url.clone()));
        self.codex_remote_catalog_rx = Some(receiver);
        self.codex_remote_catalog_loading = true;
        std::thread::spawn(move || {
            let key = zeroize::Zeroizing::new(key);
            let result = codex_model::fetch_openai_model_catalog(&base_url, &key)
                .map(|models| (provider, request_url, models));
            let _ = sender.send(result);
        });
    }

    fn ui_codex_sessions(&mut self, ui: &mut egui::Ui) {
        ui_theme::section_title(ui, "迁移勾选的会话");
        let mut filters_changed = false;
        let mut refresh = false;
        ui.horizontal_wrapped(|ui| {
            filters_changed |= codex_session_filter(
                ui,
                "工程",
                &self.codex_session_options.projects,
                &mut self.codex_thread_project,
            );
            filters_changed |= codex_session_filter(
                ui,
                "Provider",
                &self.codex_session_options.providers,
                &mut self.codex_thread_filter,
            );
            filters_changed |= ui
                .add(
                    egui::TextEdit::singleline(&mut self.codex_thread_query)
                        .return_key(None)
                        .hint_text("标题或会话 ID")
                        .desired_width(140.0),
                )
                .changed();
            refresh = ui.small_button("刷新").clicked();
        });
        if refresh {
            self.refresh_codex_model_data();
        } else if filters_changed {
            self.load_codex_session_page(0);
        }
        if !self.codex_session_error.is_empty() {
            ui.label(&self.codex_session_error);
        }
        let page = self.codex_session_results.index;
        let pages = self
            .codex_session_results
            .matched
            .div_ceil(codex_threads::PAGE_SIZE);
        let mut requested_page = page;
        ui.horizontal_wrapped(|ui| {
            if ui.small_button("全选本页").clicked() {
                self.codex_thread_selected.extend(
                    self.codex_session_results
                        .rows
                        .iter()
                        .map(|row| row.id.clone()),
                );
            }
            if ui.small_button("清空").clicked() {
                self.codex_thread_selected.clear();
            }
            if ui
                .add_enabled(page > 0, egui::Button::new("上一页"))
                .clicked()
            {
                requested_page = page - 1;
            }
            if ui
                .add_enabled(page + 1 < pages, egui::Button::new("下一页"))
                .clicked()
            {
                requested_page = page + 1;
            }
        });
        if requested_page != page {
            self.load_codex_session_page(requested_page);
        }
        ui.label(format!(
            "已选 {} 条 · 匹配 {}/{} 条 · 第 {}/{} 页",
            self.codex_thread_selected.len(),
            self.codex_session_results.matched,
            self.codex_session_options.total,
            if pages == 0 {
                0
            } else {
                self.codex_session_results.index + 1
            },
            pages,
        ));
        let row_height = ui.text_style_height(&egui::TextStyle::Body).max(ui.spacing().interact_size.y);
        let checkbox_width = ui.spacing().interact_size.x;
        let row_width = ui.available_width();
        let model_font = egui::TextStyle::Body.resolve(ui.style());
        let text_color = ui.visuals().text_color();
        let model_width = self.codex_session_results.rows.iter().map(|row| {
            let label = format!("{} / {}", row.provider, row.model);
            ui.fonts(|fonts| fonts.layout_no_wrap(label, model_font.clone(), text_color).size().x)
        }).fold(0.0_f32, f32::max).min((row_width * 0.35).max(100.0));
        let grid_gap = 8.0;
        let title_width = (row_width - checkbox_width - model_width - grid_gap * 2.0).max(0.0);
        for row in &self.codex_session_results.rows {
            let mut selected = self.codex_thread_selected.contains(&row.id);
            let name = if row.title.is_empty() { &row.id } else { &row.title };
            let project = if row.project.is_empty() { "无工程" } else { &row.project };
            let full_title = format!("{project} · {name}");
            let model_label = format!("{} / {}", row.provider, row.model);
            let mut changed = false;
            ui.allocate_ui_with_layout(
                egui::vec2(row_width, row_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |row_ui| {
                    let checkbox = row_ui.add_sized(
                        egui::vec2(checkbox_width, row_height),
                        egui::Checkbox::new(&mut selected, ""),
                    );
                    changed = checkbox.changed();
                    checkbox.on_hover_text(&row.updated);

                    row_ui.add_space(grid_gap);
                    row_ui.allocate_ui_with_layout(
                        egui::vec2(title_width, row_height),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |title_ui| {
                            title_ui.set_min_width(title_width);
                            title_ui.add(
                                egui::Label::new(&full_title)
                                    .halign(egui::Align::LEFT)
                                    .truncate(),
                            ).on_hover_text(&full_title);
                        },
                    );

                    row_ui.add_space(grid_gap);
                    let (model_rect, model_response) = row_ui.allocate_exact_size(
                        egui::vec2(model_width, row_height),
                        egui::Sense::hover(),
                    );
                    row_ui.painter().text(
                        model_rect.right_center(),
                        egui::Align2::RIGHT_CENTER,
                        &model_label,
                        model_font.clone(),
                        text_color,
                    );
                    model_response.on_hover_text(&model_label);
                },
            );

            if changed {
                if selected {
                    self.codex_thread_selected.insert(row.id.clone());
                } else {
                    self.codex_thread_selected.remove(&row.id);
                }
            }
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

    fn save_codex_model_effort_options(
        &mut self,
        target: &mut codex_model::SwitchTarget,
        model_name: &str,
        raw_options: &str,
    ) -> bool {
        let options = match parse_codex_model_effort_options(raw_options) {
            Ok(options) => options,
            Err(error) => {
                self.status = error;
                return false;
            }
        };
        let mut models = if target.settings.catalog_json.trim().is_empty() {
            match codex_model::target_catalog(&self.codex_session_path, target)
                .as_deref()
                .map(codex_model::read_catalog)
                .transpose()
            {
                Ok(Some(models)) => models,
                Ok(None) => {
                    self.status = "读取模型目录失败：没有可用的模型目录".into();
                    return false;
                }
                Err(error) => {
                    self.status = format!("读取模型目录失败：{error}");
                    return false;
                }
            }
        } else {
            match codex_model::read_catalog_json(&target.settings.catalog_json) {
                Ok(models) => models,
                Err(error) => {
                    self.status = format!("读取模型目录失败：{error}");
                    return false;
                }
            }
        };
        let Some(model) = models.iter_mut().find(|model| model.name == model_name) else {
            self.status = "模型目录中找不到当前模型".into();
            return false;
        };

        let old_settings = target.settings.clone();
        model.efforts = options.clone();
        if !options.contains(&model.default_effort) {
            model.default_effort = options[0].clone();
        }
        target.settings.catalog_json = match codex_model::encode_catalog(&models) {
            Ok(catalog_json) => catalog_json,
            Err(error) => {
                self.status = error;
                return false;
            }
        };
        target.settings.model_effort_options.insert(model_name.to_owned(), options.clone());
        if !options.contains(&target.settings.effort) && target.settings.model == model_name {
            target.settings.effort = options[0].clone();
        }

        if self.save_codex_endpoint(target) {
            self.status = format!("已保存 {} 的推理档位列表", model_name);
            true
        } else {
            target.settings = old_settings;
            false
        }
    }

    fn save_codex_endpoint(&mut self, target: &codex_model::SwitchTarget) -> bool {
        match self.save_codex_endpoint_for_result(target) {
            Ok(()) => true,
            Err(error) => {
                self.status = format!("❌ 保存端点配置失败：{error}");
                false
            }
        }
    }

    fn save_codex_endpoint_for_result(&mut self, target: &codex_model::SwitchTarget) -> Result<(), String> {
        let effective_url = if target.settings.base_url.trim().is_empty() {
            target.settings.imported_base_url.trim()
        } else {
            target.settings.base_url.trim()
        };
        if effective_url.is_empty() {
            return Err("请填写端点地址".into());
        }
        codex_model::validate_endpoint_url(effective_url)?;
        let provider = target.endpoint.provider.clone();
        let global = &mut self.config_mgr.data.global;
        let path = &self.codex_session_path;
        let current = codex_model::current_provider(path);
        let mut settings = target.settings.clone();
        if settings.base_url.trim().is_empty() {
            settings.base_url = settings.imported_base_url.trim().to_owned();
        }
        let previous_url = global.codex_endpoints.get(&provider).map(|saved| {
            if saved.base_url.trim().is_empty() {
                saved.imported_base_url.trim()
            } else {
                saved.base_url.trim()
            }
        });
        if previous_url.is_some_and(|previous| previous != settings.base_url.trim()) {
            codex_model::invalidate_catalog(&mut settings);
        }
        if !settings.model.is_empty() && !settings.effort.is_empty() {
            settings.model_efforts.insert(settings.model.clone(), settings.effort.clone());
        }
        let old_settings = global.codex_endpoints.insert(provider.clone(), settings);
        let seed_current = !current.is_empty()
            && !current.eq_ignore_ascii_case(&provider)
            && !global.codex_endpoints.contains_key(&current);
        if seed_current {
            let settings = codex_model::endpoint_settings(global, path, &current);
            global.codex_endpoints.insert(current.clone(), settings);
        }
        if let Err(error) = self.config_mgr.save() {
            let stored = &mut self.config_mgr.data.global.codex_endpoints;
            if let Some(old) = old_settings {
                stored.insert(provider, old);
            } else {
                stored.remove(&provider);
            }
            if seed_current {
                stored.remove(&current);
            }
            return Err(format!("{error}"));
        }
        Ok(())
    }

    fn load_codex_session_page(&mut self, index: usize) {
        match codex_threads::session_page(
            &self.codex_session_path,
            &self.codex_thread_filter,
            &self.codex_thread_project,
            &self.codex_thread_query,
            index,
        ) {
            Ok(page) => {
                self.codex_session_results = page;
                self.codex_session_error.clear();
            }
            Err(error) => {
                self.codex_session_results = Default::default();
                self.codex_session_error = error;
            }
        }
    }

    fn refresh_codex_model_data(&mut self) {
        let path = codex_model::resolve_config_path(&self.config_mgr.data.global.codex_config_path);
        let path_changed = path != self.codex_session_path;
        self.codex_session_path.clone_from(&path);
        if path_changed {
            self.codex_thread_selected.clear();
            self.codex_thread_filter.clear();
            self.codex_thread_project.clear();
            self.codex_thread_query.clear();
            self.codex_endpoint_draft = None;
            self.codex_acc_catalog = None;
        }
        codex_model::capture_provider_addresses(&path, &mut self.config_mgr.data.global);
        self.codex_endpoints = self.codex_available_endpoints(&path);
        let current = codex_model::current_provider(&path);
        self.codex_acc_catalog = codex_model::acc_catalog_cache(&path);
        let available = |provider: &str| {
            self.codex_endpoints
                .iter()
                .find(|item| item.provider.eq_ignore_ascii_case(provider))
        };
        if self
            .codex_endpoint_draft
            .as_ref()
            .is_none_or(|draft| available(&draft.endpoint.provider).is_none())
        {
            let endpoint = available(&current)
                .unwrap_or(&self.codex_endpoints[0])
                .clone();
            let settings = codex_model::endpoint_settings(
                &self.config_mgr.data.global,
                &path,
                &endpoint.provider,
            );
            self.codex_endpoint_effort_text = settings.efforts.join(", ");
            self.codex_endpoint_draft = Some(codex_model::SwitchTarget {
                endpoint,
                settings,
                available_efforts: None,
            });
        }
        let root = codex_model::snapshot_root(&self.codex_backup_dir());
        self.codex_model_snapshots = codex_model::list_snapshots(&root);
        match codex_threads::session_options(&path).and_then(|options| {
            codex_threads::matching_selection(&path, &self.codex_thread_selected, "", "", "")
                .map(|selection| (options, selection))
        }) {
            Ok((options, selection)) => {
                self.codex_session_options = options;
                self.codex_thread_selected = selection;
                let index = if path_changed {
                    0
                } else {
                    self.codex_session_results.index
                };
                self.load_codex_session_page(index);
            }
            Err(error) => {
                self.codex_session_options = Default::default();
                self.codex_session_results = Default::default();
                self.codex_session_error = error;
            }
        }
    }

    fn codex_available_endpoints(&self, path: &std::path::Path) -> Vec<codex_model::Endpoint> {
        let mut endpoints = codex_model::endpoints(path);
        for (provider, settings) in &self.config_mgr.data.global.codex_endpoints {
            if let Some(endpoint) = endpoints.iter_mut().find(|item| &item.provider == provider) {
                if !settings.name.is_empty() {
                    endpoint.label.clone_from(&settings.name);
                }
            } else if !settings.base_url.is_empty() || !settings.imported_base_url.is_empty() {
                endpoints.push(codex_model::Endpoint {
                    provider: provider.clone(),
                    label: if settings.name.is_empty() { provider.clone() } else { settings.name.clone() },
                });
            }
        }
        endpoints
    }

    fn start_codex_model(
        &mut self,
        target: codex_model::SwitchTarget,
        config_path: String,
        migrate_ids: Vec<String>,
        key_id: Option<String>,
        ctx: &egui::Context,
    ) {
        if self.codex_model_running {
            return;
        }

        let url = if target.settings.base_url.trim().is_empty() {
            &target.settings.imported_base_url
        } else {
            &target.settings.base_url
        };
        if !url.trim().is_empty() {
            if let Err(error) = codex_model::validate_endpoint_url(url) {
                self.status = format!("❌ {error}");
                return;
            }
        }

        let backup_dir = std::path::Path::new(&self.config_mgr.config_path)
            .parent()
            .map(|p| p.join("backup"))
            .unwrap_or_else(|| std::path::PathBuf::from("backup"));
        let provider = target.endpoint.provider.clone();
        let auth_path = codex::resolve_auth_path(&self.config_mgr.data.global.codex_auth_path);
        let managed_key = key_id.as_ref().and_then(|id| {
            self.config_mgr.data.global.codex_provider_keys.get(&provider)?.keys.get(id)
                .map(|entry| zeroize::Zeroizing::new(entry.key.clone()))
        });
        let Some(managed_key) = managed_key else {
            self.status = if key_id.is_some() { "所选 Key 已移除，请重新选择".into() } else { "请先为此端点选择一个 Key".into() };
            return;
        };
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
        self.codex_running_target = Some(target.clone());
        self.codex_applied_key = None;
        self.codex_model_log.clear();
        self.codex_model_log
            .push(format!("开始切换到 {} 模型…", target.endpoint.label));

        let status_endpoint = target.endpoint.label.clone();
        let status_model = target.settings.model.clone();
        let status_effort = target.settings.effort.clone();
        std::thread::spawn(move || {
            let mut send = |msg: String| {
                let _ = tx.send(codex_model::Event::Log(msg));
            };
            let managed = codex_model::ManagedAuth {
                key: &managed_key,
                auth_path: &auth_path,
            };
            let outcome = codex_model::run_endpoint_switch(
                &target,
                &config_path,
                managed,
                &vault_key,
                &process_name,
                &app_id,
                &backup_dir,
                &migrate_ids,
                &mut send,
            );
            if outcome.success && outcome.launch_ok {
                if let Some(id) = key_id {
                    let _ = tx.send(codex_model::Event::KeyApplied { provider, id });
                }
            }
            let _ = tx.send(codex_model::Event::Done(outcome));
        });

        self.status = format!(
            "正在切换到 {} / {}（{}）…",
            status_endpoint, status_model, status_effort
        );
        ctx.request_repaint();
    }

    fn start_codex_model_recovery(&mut self, config_path: String, ctx: &egui::Context) {
        if self.codex_model_running {
            return;
        }
        let vault_key = match self.config_mgr.vault_key() {
            Ok(key) => key,
            Err(error) => {
                self.status = format!("❌ 无法读取加密密钥：{error}");
                return;
            }
        };
        let process_name = self.config_mgr.data.global.codex_process_name.clone();
        let app_id = self.config_mgr.data.global.codex_app_id.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.codex_model_rx = Some(rx);
        self.codex_model_running = true;
        self.codex_model_log.clear();
        self.status = "正在恢复上次切换…".into();
        std::thread::spawn(move || {
            let outcome = codex_model::run_pending_recovery(
                &config_path,
                &process_name,
                &app_id,
                &vault_key,
                &mut |line| {
                    let _ = tx.send(codex_model::Event::Log(line));
                },
            );
            let _ = tx.send(codex_model::Event::Done(outcome));
        });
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
                codex_model::Event::KeyApplied { provider, id } => {
                    self.codex_applied_key = Some((provider, id));
                }
                codex_model::Event::Done(outcome) => finished = Some(outcome),
            }
        }

        if let Some(outcome) = finished {
            self.codex_model_rx = None;
            self.codex_model_running = false;
            let mut applied_key = self.codex_applied_key.take();
            let running_target = self.codex_running_target.take();
            self.codex_model_log = outcome.log;
            if outcome.success {
                self.status = if outcome.already_running {
                    format!("✅ {} 已在运行", outcome.model)
                } else if outcome.restored {
                    format!(
                        "{}已还原到 {}，撤销 {} 条会话迁移",
                        if outcome.launch_ok {
                            "✅ "
                        } else {
                            "⚠ 启动未确认。 "
                        },
                        outcome.model,
                        outcome.migrated
                    )
                } else if outcome.launch_ok {
                    format!(
                        "✅ 已使用 {} 启动，迁移 {} 条会话",
                        outcome.model, outcome.migrated
                    )
                } else {
                    format!(
                        "⚠ 已应用 {}，迁移 {} 条会话，ChatGPT 启动未确认",
                        outcome.model, outcome.migrated
                    )
                };
            } else {
                let backup_hint = outcome
                    .backup_dir
                    .as_ref()
                    .map(|path| format!("（备份：{}）", path.display()))
                    .unwrap_or_default();
                self.status = format!(
                    "❌ {}失败，详见执行日志{backup_hint}",
                    if outcome.restored {
                        "还原"
                    } else {
                        "换模型"
                    }
                );
            }
            self.codex_model_refresh_current();
            self.refresh_codex_model_data();
            if outcome.success && outcome.restored {
                let path = &self.codex_session_path;
                let provider = codex_model::current_provider(path);
                let restored_key = if provider == "acc" {
                    codex::read_current_key(&self.config_mgr.data.global.codex_auth_path).ok()
                } else {
                    codex_model::read_active_provider_token(path, &provider)
                };
                if let Some(key) = restored_key {
                    if let Some(id) = self.config_mgr.data.global.codex_provider_keys.get(&provider)
                        .and_then(|keys| keys.keys.iter().find(|(_, entry)| entry.key == key.as_str()))
                        .map(|(id, _)| id.clone())
                    {
                        applied_key = Some((provider, id));
                    }
                }
            }
            if outcome.success && !outcome.restored {
                if let Some(target) = running_target.as_ref() {
                    if let Err(error) = self.save_codex_endpoint_for_result(target) {
                        self.status = format!("✅ 已切换并启动，但保存端点偏好失败：{error}");
                        self.codex_model_log.push(format!("保存端点偏好失败：{error}"));
                    }
                }
            }
            if let Some((provider, id)) = applied_key {
                if let Some(keys) = self.config_mgr.data.global.codex_provider_keys.get_mut(&provider) {
                    keys.selected = id;
                }
                self.codex_key_choices.remove(&provider);
                if let Err(error) = self.config_mgr.save() {
                    self.codex_model_log.push(format!("保存 Key 选择失败：{error}"));
                    self.status = "已应用 Key，但保存 Key 选择失败".into();
                }
            }
        } else if disconnected {
            self.codex_model_rx = None;
            self.codex_model_running = false;
            self.codex_applied_key = None;
            self.codex_running_target = None;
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
                if self.codex_model_running {
                    ctx.request_repaint_after(std::time::Duration::from_secs(1));
                } else {
                    self.lock_vault();
                    self.ui_vault_gate(ctx);
                    return;
                }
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
                if self.codex_model_running {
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
        self.poll_codex_model_events(ctx);

        // 功能开关关闭时强制回到配置页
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
                        let item_codex_model = MenuItem::new("Codex 换模型", true, None);
                        let item_quit = MenuItem::new("退出", true, None);
                        let _ = menu.append(&item_show);
                        let _ = menu.append(&PredefinedMenuItem::separator());
                        let _ = menu.append(&item_keychain);
                        if ENABLE_CODEX_MODEL {
                            let _ = menu.append(&item_codex_model);
                        }
                        let _ = menu.append(&PredefinedMenuItem::separator());
                        let _ = menu.append(&item_quit);

                        let show_id = item_show.id().clone();
                        let keychain_id = item_keychain.id().clone();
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
                            } else if event.id == codex_model_id {
                                tab_flag.store(3, Ordering::Relaxed);
                                unsafe {
                                    ShowWindow(hwnd_val2, SW_SHOW);
                                    SetForegroundWindow(hwnd_val2);
                                }
                            } else if event.id == quit_id {
                                // 隐藏窗口时 egui 不再执行更新帧。先唤醒窗口，再投递关闭消息，
                                // 让主线程及时处理 tray_quit 并释放托盘图标。
                                quit_flag.store(true, Ordering::Relaxed);
                                unsafe {
                                    ShowWindow(hwnd_val2, SW_SHOW);
                                    PostMessageW(hwnd_val2, WM_CLOSE, 0, 0);
                                }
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
                    let item_codex_model = MenuItem::new("Codex 换模型", true, None);
                    let item_quit = MenuItem::new("退出 zysAITools", true, None);
                    let _ = menu.append(&item_show);
                    let _ = menu.append(&PredefinedMenuItem::separator());
                    let _ = menu.append(&item_keychain);
                    if ENABLE_CODEX_MODEL {
                        let _ = menu.append(&item_codex_model);
                    }
                    let _ = menu.append(&PredefinedMenuItem::separator());
                    let _ = menu.append(&item_quit);

                    let show_id = item_show.id().clone();
                    let keychain_id = item_keychain.id().clone();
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
            3 => self.active_tab = AppTab::CodexModel,
            _ => {}
        }

        // ── 托盘"退出"：drop 托盘图标后正常关闭窗口 ──────────────────
        #[cfg(windows)]
        if self.tray_quit.load(Ordering::Relaxed) {
            if defer_tray_exit(self.codex_model_running) {
                self.status = "正在完成切换，操作结束后退出".into();
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.request_repaint_after(std::time::Duration::from_millis(150));
            } else {
                self.tray_icon.take();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        // ── 拦截关闭按钮 → 隐藏到托盘 ─────────────────────────────────────
        #[cfg(windows)]
        if ctx.input(|i| i.viewport().close_requested()) && self.tray_icon.is_some() && !self.tray_quit.load(Ordering::Relaxed) {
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
                        if ENABLE_CODEX_MODEL {
                            ui.selectable_value(
                                &mut self.active_tab,
                                AppTab::CodexModel,
                                egui::RichText::new("Codex 模型").text_style(egui::TextStyle::Body),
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
                    .return_key(None)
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
                                        .return_key(None)
                                        .desired_width(f32::INFINITY));
                                });

                                form_row(ui, "描述:", |ui| {
                                    ui.add(egui::TextEdit::singleline(&mut form.description)
                                        .return_key(None)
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
                                            .return_key(None)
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
                                                .return_key(None)
                                                .password(!form.key_visible)
                                                .hint_text("API 密钥")
                                                .desired_width(ui.available_width()),
                                        );
                                    });
                                });

                                form_row(ui, "代理:", |ui| {
                                    ui.add(egui::TextEdit::singleline(&mut form.proxy)
                                        .return_key(None)
                                        .hint_text("http://127.0.0.1:7890")
                                        .desired_width(f32::INFINITY));
                                });

                                form_row(ui, "命令参数:", |ui| {
                                    ui.add(egui::TextEdit::singleline(&mut form.command_args)
                                        .return_key(None)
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
                                        .return_key(None)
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
                                    .return_key(None)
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
fn codex_session_filter(
    ui: &mut egui::Ui,
    label: &str,
    values: &[String],
    selected: &mut String,
) -> bool {
    let previous = selected.clone();
    ui.label(label);
    egui::ComboBox::from_id_salt(("codex_session_filter", label))
        .selected_text(if selected.is_empty() {
            "全部"
        } else {
            selected.as_str()
        })
        .show_ui(ui, |ui| {
            ui.selectable_value(selected, String::new(), "全部");
            for value in values {
                ui.selectable_value(selected, value.clone(), value);
            }
        });
    *selected != previous
}

fn normalize_codex_endpoint_inputs(
    id: &str,
    url: &str,
    existing_ids: &[String],
) -> Result<(String, String), String> {
    let display_name = id.trim();
    if display_name.is_empty() {
        return Err("请输入端点 ID".into());
    }

    let id = display_name.to_ascii_lowercase();
    if !id.bytes().all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
    }) {
        return Err("端点 ID 只能包含英文字母、数字、连字符和下划线".into());
    }
    if ["openai", "ollama", "lmstudio", "amazon-bedrock", "gcp"].contains(&id.as_str()) {
        return Err("这个 ID 是 Codex 内置端点名称，请换一个 ID".into());
    }
    if existing_ids.iter().any(|existing| existing.eq_ignore_ascii_case(&id)) {
        return Err(format!("端点 ID「{display_name}」已存在"));
    }

    let url = url.trim().to_owned();
    codex_model::validate_endpoint_url(&url)?;
    Ok((id, url))
}

fn parse_codex_model_effort_options(raw: &str) -> Result<Vec<String>, String> {
    let mut options = Vec::new();
    for option in raw.split([',', '，', ';', '；']) {
        let option = option.trim();
        if option.is_empty() {
            continue;
        }
        if !option.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
        }) {
            return Err("推理档位只能包含英文字母、数字、连字符和下划线".into());
        }
        if !options.iter().any(|existing| existing == option) {
            options.push(option.to_owned());
        }
    }
    if options.is_empty() {
        return Err("至少保留一个推理档位".into());
    }
    Ok(options)
}

#[cfg(windows)]
fn defer_tray_exit(model_running: bool) -> bool {
    model_running
}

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

fn read_file_for_rollback(
    path: &std::path::Path,
) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(zeroize::Zeroizing::new(bytes))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("读取 {} 失败：{error}", path.display())),
    }
}

fn restore_file_state(path: &std::path::Path, previous: Option<&[u8]>) -> Result<(), String> {
    match previous {
        Some(bytes) => secure_store::write_atomic(path, bytes),
        None => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("删除新写入的 {} 失败：{error}", path.display())),
        },
    }
}

fn restore_import_files(
    config_path: &std::path::Path,
    keychain_path: &std::path::Path,
    old_config: Option<&[u8]>,
    old_keychain: Option<&[u8]>,
) -> Vec<String> {
    [(config_path, old_config), (keychain_path, old_keychain)]
        .into_iter()
        .filter_map(|(path, previous)| restore_file_state(path, previous).err())
        .collect()
}

fn format_import_failure(
    file_label: &str,
    write_error: &str,
    rollback_errors: Vec<String>,
    backup_message: &str,
) -> String {
    if rollback_errors.is_empty() {
        format!(
            "写入导入{file_label}失败：{write_error}；本机原文件已恢复。{backup_message}"
        )
    } else {
        format!(
            "写入导入{file_label}失败：{write_error}；本机文件自动恢复未完全成功：{}。请根据导入前备份恢复。{backup_message}",
            rollback_errors.join("；")
        )
    }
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
    let count2 = if let Some(extra_dir) = extra_backup_dir.filter(|s| !s.trim().is_empty()) {
        let extra_path = Path::new(extra_dir.trim());
        let same_as_default = extra_path
            .canonicalize()
            .ok()
            .zip(backup_dir.canonicalize().ok())
            .is_some_and(|(extra, default)| extra == default);
        if same_as_default {
            0
        } else {
            match backup_to_directory(extra_path, config_path, keychain_path) {
                Ok((count, extra_warnings)) => {
                    warnings.extend(extra_warnings);
                    count
                }
                Err(e) => return Err(format!("额外备份目录失败：{}", e)),
            }
        }
    } else {
        0
    };

    let mut msg = format!("已备份 {} 个文件到 {}", count1, backup_dir.display());
    if count2 > 0 {
        if let Some(extra_dir) = extra_backup_dir.filter(|s| !s.trim().is_empty()) {
            msg.push_str(&format!("；另备份 {} 个文件到 {}", count2, extra_dir.trim()));
        }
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
    fn custom_endpoint_inputs_normalize_names_and_report_validation_errors() {
        let no_endpoints = Vec::new();
        assert_eq!(
            normalize_codex_endpoint_inputs("Kimi", " https://api.moonshot.cn/v1 ", &no_endpoints)
                .unwrap(),
            ("kimi".into(), "https://api.moonshot.cn/v1".into())
        );

        let existing = vec!["kimi".to_owned()];
        assert!(normalize_codex_endpoint_inputs("KIMI", "https://api.moonshot.cn/v1", &existing)
            .unwrap_err().contains("已存在"));
        assert!(normalize_codex_endpoint_inputs("openai", "https://api.example.com/v1", &no_endpoints)
            .unwrap_err().contains("内置端点"));
        assert!(normalize_codex_endpoint_inputs("qwen", "api.example.com/v1", &no_endpoints)
            .unwrap_err().contains("端点地址"));
    }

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

    #[cfg(windows)]
    #[test]
    fn tray_exit_waits_for_model_switch_worker() {
        assert!(defer_tray_exit(true));
        assert!(!defer_tray_exit(false));
    }


    #[test]
    fn refreshing_codex_sessions_never_creates_a_selection() {
        let mut app = LauncherApp::new();
        let dir =
            std::env::temp_dir().join(format!("codex-checkbox-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        app.config_mgr.data.global.codex_config_path = path.to_string_lossy().into_owned();
        let db = rusqlite::Connection::open(codex_threads::db_path(&path)).unwrap();
        db.execute_batch(
            "CREATE TABLE projects(id TEXT, name TEXT);
             CREATE TABLE threads(id TEXT, title TEXT, first_user_message TEXT, cwd TEXT,
                                  model_provider TEXT, model TEXT, updated_at INTEGER, project_id TEXT, archived INTEGER);
             INSERT INTO threads VALUES ('s','test','','','acc','model',1,NULL,0);",
        ).unwrap();
        app.refresh_codex_model_data();
        assert_eq!(app.codex_session_results.matched, 1);
        assert!(app.codex_thread_selected.is_empty());
        app.codex_thread_selected.insert("s".into());
        app.refresh_codex_model_data();
        assert!(app.codex_thread_selected.contains("s"));
        app.codex_thread_selected.clear();
        app.refresh_codex_model_data();
        assert!(app.codex_thread_selected.is_empty());
        app.codex_thread_selected.insert("s".into());
        db.execute("UPDATE threads SET archived = 1", []).unwrap();
        app.refresh_codex_model_data();
        assert!(app.codex_thread_selected.is_empty());
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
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
