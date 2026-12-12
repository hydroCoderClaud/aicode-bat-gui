# macOS 兼容性评估

本文记录「这个程序能不能在 macOS 上跑」的实测结论：编译层面做到了什么程度、哪些功能缺失、
打包要注意什么，以及在真机上怎么复验。

评估时间：2026-12-12，针对当前 `master`（`b55a8a4` 之后的本地改动）。

---

## 0. 结论

| 层面 | 结论 |
|---|---|
| 编译 | ✅ 可以通过 `cargo check --target aarch64-apple-darwin`（修掉 3 个 E0425 之后） |
| 链接 / 运行 | ❓ 未验证 —— 本次没有 macOS 机器，只做了目标平台类型检查 |
| 配置管理 / 密码助手 / 备份 | ✅ 纯 `std::fs` + serde，路径走 `dirs::config_dir()`，逻辑与 Windows 一致 |
| 启动 Claude Code | ✅ 走 `.command` + `open -a Terminal`，逻辑完整 |
| 系统托盘 | ❌ 整块是 `#[cfg(windows)]`，macOS 上关窗=退出，没有托盘/菜单栏图标 |
| Codex 换 Key / 换模型 / 还原 | ❌ 进程控制是 Win32 + `tasklist`/`taskkill`/PowerShell，非 Windows 直接中止并提示「仅支持 Windows」 |
| Finder 右键 | ❌ 已移除（原 Automator Services 实现整段删除，见 §3.4） |

一句话：**能用一半**——配置、密码、启动 CLI 可用；托盘、Codex 两条功能和 Finder 右键在 macOS 上都没有。

---

## 1. 怎么做的这次检查（可复现）

Windows 主机上无法直接 `cargo build` darwin 目标（没有 macOS SDK），但 `cargo check` 不做链接，
只要装上目标标准库就能拿到类型检查结果：

```powershell
rustup target add aarch64-apple-darwin
```

仓库原样跑会被两个**构建脚本**挡住（不是代码问题）：

```
error: failed to run custom build command for `aicode-bat-gui`     # build.rs → winresource 只认 Windows
error: failed to run custom build command for `libsqlite3-sys`    # bundled 需要 darwin 的 C 工具链
```

因此在临时副本里做了两处**只影响检查、不改仓库**的调整，再跑：

```powershell
# 复制 src/ Cargo.toml Cargo.lock 到临时目录
# 1) 删掉 build.rs（Windows 资源编译，与 darwin 无关）
# 2) rusqlite 去掉 "bundled"（避免为 darwin 编 C；cargo check 不需要链接）
$env:SQLITE3_LIB_DIR = "<repo>\target"
cargo check --target aarch64-apple-darwin
```

局限：只覆盖**类型检查**，不覆盖链接、代码签名、AppKit/OpenGL 实际行为、Finder Services、
`open -a Terminal` 的真实表现。这些必须在真机上看。

---

## 2. 本次修掉的 3 个编译错误

首次检查的三个 E0425，全部是「只给 Windows 定义了，但调用点没有 cfg 保护」：

| 位置 | 缺失符号 | 原因 |
|---|---|---|
| `src/main.rs:698` | `open_url_in_browser` | `29344b5 feat(keychain): 网址字段支持一键打开` 只写了 `#[cfg(windows)]` 版本（ShellExecuteW），调用点在密码助手的「打开」按钮里，无 cfg 保护 |
| `src/codex_model.rs:1725` | `codex::process_running` | 该函数在 `codex.rs` 里只有 Win32 快照 + tasklist 实现 |
| `src/codex_model.rs:1743` | `codex::latest_process_start` | 同上，依赖 `tasklist` 解析启动时间 |

修法（保持与既有 `stop_process` / `start_app` 的 stub 风格一致）：

- `main.rs`：抽出 `normalized_url()`，按平台给三份实现——Windows `ShellExecuteW`、
  macOS `open`、其它 Unix `xdg-open`。
- `codex.rs`：补 `#[cfg(not(windows))]` 的 `process_running → false`、
  `latest_process_start → None`。它们在非 Windows 上是死代码（主流程会先中止），
  存在只是为了让调用点通过类型检查。

修完的验证输出：

```
warning: `aicode-bat-gui` (bin "aicode-bat-gui") generated 13 warnings
    Finished `dev` profile [unoptimized + debuginfo] target(s)
```

13 个 warning 里值得知道的两类：

- `unused import: std::process::Command` / `unused imports: Duration and Instant`（`codex.rs`）
  —— Windows 专用 import 没有 cfg 保护。
- `unreachable statement` ×5 —— `#[cfg(not(windows))] { ... done!() }` 提前返回之后还有代码，
  这是设计使然（真机上不会走到）。

---

## 3. 仍然缺失 / 需要在真机上确认的

### 3.1 系统托盘（缺失）

`main.rs` 里整块托盘逻辑在 `#[cfg(windows)] if self.hwnd == 0 { ... }` 内，macOS 上：

- 没有菜单栏图标，没有「密码助手 / Codex 换 Key / Codex 换模型 / 退出」菜单；
- 关窗拦截同样是 `#[cfg(windows)]`，所以点红叉 = 直接退出（Windows 上是隐藏到托盘）；
- `tray_icon`、`hwnd`、`tray_quit`、`tray_switch_tab` 四个字段本身就是 `#[cfg(windows)]`，
  想加 macOS 托盘要连字段和事件循环一起改（`tray-icon` 0.19 支持 macOS，但必须在主线程 + NSApplication 事件循环里）。

### 3.2 Codex 换 Key / 换模型 / 还原（不可用）

非 Windows 上三条主流程都会在开头打一行日志然后返回：

```
❌ 关闭/拉起进程目前仅支持 Windows
```

但这三个页签在 macOS 上**仍然显示**，按钮也仍可点，点了才会报错。要么按平台隐藏页签，
要么给 macOS 补一套进程控制（`kill`/`pgrep` + `open -a`），后者才是真支持。

### 3.3 打包脚本与品牌

`scripts/build-macos-app.sh` 里仍是旧名字 `AICode BAT GUI`（`APP_NAME`、`CFBundleName`、
`CFBundleDisplayName`、`dist/AICode BAT GUI.app`），与窗口标题现在用的
`Codex 启动管理器`（`main.rs` 的 `APP_NAME`）不一致；而且：

- 没有 `.icns`，`CFBundleIconFile` 未设置 → Dock 里是默认图标（窗口内图标仍用 `assets/app.ico` 解码）；
- 未签名、未公证 → 首次打开要走「右键 → 打开」，或者 `xattr -d com.apple.quarantine`；
- `LSMinimumSystemVersion` 写的是 12.0，与 eframe 0.29 / glow（OpenGL 3.3）的实际下限相符。

### 3.4 Finder 右键（已移除）

原实现是往 `~/Library/Services/` 写一个 Automator workflow，再调
`/System/Library/CoreServices/pbs -flush` / `-update` 刷新服务缓存。这套机制在旧系统上是标准做法，
但新版 macOS 对 `pbs` 的行为有变动、也没法在真机上验证，因此**整段删除**，不再提供：

- 删掉 `#[cfg(target_os = "macos")]` 的 `register_context_menu` / `unregister_context_menu`，
  以及只服务于它的 `refresh_macos_services`、`shell_single_quote`、`macos_quick_action_command`、`xml_escape`；
- 「更多」菜单里只剩 Windows 的「注册/卸载右键菜单」，macOS 上不再出现 Finder 相关项。

如果之前已经在 Mac 上装过那个 workflow，它仍留在
`~/Library/Services/Open in AICode BAT GUI.workflow`，需要手动删掉（删完在 Finder 里
`killall Finder`，或等系统自己刷新服务缓存）。要恢复该功能，从 git 历史里找回这一版代码即可。

### 3.5 其它细节

- **字体**：`ui_theme::install_fonts` 在 macOS 上读 `/System/Library/Fonts/PingFang.ttc`、
  `/System/Library/Fonts/Hiragino Sans GB.ttc`（等宽用 `Menlo.ttc`）。这两条路径缺失时
  会静默退到 egui 内置字体，中文会变方框——建议补一条 `/System/Library/Fonts/Supplemental/`
  或 `STHeiti` 的候选。
- **单实例**：macOS 用 `~/Library/Application Support/aicode-bat-gui/instance.sock` 的
  `UnixListener`，与 Windows 的命名 Mutex 不等价但效果相同（已有陈旧 socket 会被删除重建）。
- **配置目录**：macOS 是 `~/Library/Application Support/aicode-bat-gui/launcher_config.json`，
  首次启动会把 exe 同目录的 `launcher_config.json` 搬过去（`resolve_config_path` 的 macOS 分支）。
- **密码库**：仍是明文 `keychain.json`，macOS 上没有接系统「钥匙串」——与 Windows 现状一致，
  不是回归，但「密码助手」这个名字在 mac 上容易让人误以为用了 Keychain。
- **`~/.codex/state_5.sqlite`**：换模型页的「旧会话迁移」依赖这个库。ChatGPT 桌面版在 macOS
  上是否仍写到 `~/.codex`，本次无法验证。

---

## 4. 在真机上复验的清单

```bash
# 1) 编译（这次没覆盖链接）
cargo build --release

# 2) 打 .app 并打开
chmod +x scripts/build-macos-app.sh && ./scripts/build-macos-app.sh
open "dist/AICode BAT GUI.app"

# 3) 逐项确认
#    - 窗口能起、中文不是方框
#    - 新建配置 → 启动 Claude Code 能开出 Terminal 并注入 ANTHROPIC_*
#    - 密码助手增删改查、网址「打开」按钮
#    - 关窗是否退出（预期：退出）
#    - 「更多」菜单里不应再出现任何 Finder 右键项
#    - Codex 页签点「换 Key」是否只报「仅支持 Windows」
```

---

## 5. 顺带发现的文档漂移

- `README.md` / `AGENTS.md` 的技术栈里写着 **reqwest / tokio / `src/api_test.rs`**，
  但 `Cargo.toml` 里没有这两个依赖，`src/` 下也没有 `api_test.rs`（仓库里从未 git 跟踪过）。
- `README.md` 的「平台支持」原写 macOS 为「可运行的兼容版本」，与本次实测不符，已按事实改写。

---

## 附：本次检查的环境

| 项 | 值 |
|---|---|
| 主机 | Windows（x64） |
| 工具链 | `rustup 1.28.2`，target 为 `aarch64-apple-darwin` |
| 检查方式 | `cargo check --target aarch64-apple-darwin`（临时副本，去掉 Windows 资源构建与 `rusqlite` 的 `bundled`） |
| 未覆盖 | 链接、签名、真机运行、Finder Services、Terminal 弹窗 |
