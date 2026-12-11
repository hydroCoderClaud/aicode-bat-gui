# AGENTS.md

This file provides guidance to Codex (Codex.ai/code) when working with code in this repository.

## Project Overview

`aicode-bat-gui` is a Windows desktop GUI application for managing Claude Code launch profiles and a local password vault. Users configure multiple profiles with different API endpoints, keys, and proxy settings, then launch Claude Code in a new terminal window with the correct environment variables injected.

## Tech Stack

- **Language**: Pure Rust
- **GUI**: eframe / egui 0.29
- **HTTP**: reqwest (async, with socks proxy support)
- **Async runtime**: tokio
- **System tray**: tray-icon 0.19 + image (ico decoding)
- **Windows integration**: Win32 FFI (FindWindowW, ShowWindow, CreateMutexW, etc.)

## Development Commands

```bash
# Check compilation
cargo check

# Build debug
cargo build

# Build release (must copy to exe/ afterwards)
cargo build --release
cp target/release/aicode-bat-gui.exe exe/aicode-bat-gui.exe
```

**重要**: `cargo build --release` 后必须复制到 `exe/` 目录。

## Architecture

### Source Files (`src/`)

| File | Responsibility |
|------|----------------|
| `main.rs` | 入口、Win32 FFI、单实例检测、系统托盘、egui UI（单文件应用，所有状态在 `LauncherApp` 中） |
| `config.rs` | 数据结构 (`Tool`, `Config`, `Global`, `LauncherConfigData`) + `ConfigManager` CRUD |
| `launcher.rs` | Windows 启动机制：写 `.bat` 到 `%TEMP%`，通过 `cmd /c` + `CREATE_NEW_CONSOLE` 启动 |
| `api_test.rs` | 异步 HTTP 连接测试：Anthropic、OpenAI 兼容、Gemini、通用 API |
| `codex.rs` | Codex 换 Key：关闭/拉起 ChatGPT 桌面版、读写 `~/.codex/auth.json` |

### Config File (`launcher_config.json`)

Persisted automatically. Location priority: exe directory (portable) → `%AppData%\aicode-bat-gui\` (installed).

Structure:
```json
{
  "global": { "last_directory": "...", "default_config": "<id>" },
  "tools": [{ "vendor": "Anthropic", "command": "claude", "env_base_url": "ANTHROPIC_BASE_URL", "env_auth_token": "ANTHROPIC_AUTH_TOKEN", "env_api_key": "ANTHROPIC_API_KEY", "env_proxy": "HTTPS_PROXY" }],
  "configs": [{ "id": "abc12345", "name": "My Config", "tool": "claude", "base_url": "...", "key": "...", "key_type": "auth_token|api_key", "proxy": "...", "extra_env": {}, "command_args": "" }]
}
```

`tools` 与 `configs[].tool` 是历史字段，仅用于原样保留旧数据，不再参与启动逻辑。

### Key Design Decisions

- **Single instance**: 使用 Win32 命名 Mutex (`Global\aicode-bat-gui-single-instance`) 确保只运行一个实例，重复启动时激活已有窗口。
- **System tray**: 关闭按钮隐藏窗口到托盘（`ShowWindow(SW_HIDE)`），而非退出程序。使用 `tray_icon::set_event_handler` 回调处理托盘事件（双击恢复、右键菜单退出），因为窗口隐藏后 egui 的 `update()` 不再被调用，轮询模式无法工作。
- **Launch mechanism**: `.bat` 文件写入 `%TEMP%` 并在新 CMD 窗口执行，用户可看到输出并与 CLI 交互。
- **AICLI 只服务 Claude Code**: 启动命令固定为 `claude`，环境变量固定为 `ANTHROPIC_BASE_URL` / `ANTHROPIC_AUTH_TOKEN` 或 `ANTHROPIC_API_KEY` / `HTTPS_PROXY`，`extra_env` 最后覆盖。配置里的 `tool` 字段不再影响启动结果。
- **Window icon**: 窗口标题栏、任务栏、托盘图标统一使用 `assets/app.ico`。
- **Codex 换模型**: 备份 `config.toml`/`models.json`/`auth.json`/`.codex-global-state.json` 到 `backup/codex_model/<时间戳>/`（含 `meta.json` 与 sha256）→ 关闭 ChatGPT → **合并写入** → 回读校验（失败自动从本次备份回滚）→ 同步桌面版模型选择 → 重新拉起。写入走临时文件 + 原子改名，绝不整文件覆盖。**只动这五处**：`model`、`model_provider`、`model_catalog_json`（绝对路径指向 `models.json`；缺它桌面版看不到自定义模型）、`[model_providers.deepseek]`、`[desktop].enabled-reasoning-efforts`（**必须保留 `none`**，界面显示为「无」；丢了会被客户端过滤、回落 `high`，关闭思考失效）；`[projects.*]`、MCP、plugins 原样保留。`model_reasoning_effort` 按 provider 记忆：`meta.json` 记录 `from_effort`/`to_effort`，切回某 provider 时恢复它上次的档位；切回 GPT 时 `none/off` 不传递，回落 `high`。桌面版界面标签取自 `.codex-global-state.json` 中每个 `electron-owner-atoms*` 段的 `composer-recent-model-configurations-v1`；键带身份后缀（`signed-out` 或账号 id），因此写入时遍历全部匹配段、不写死后缀，否则登录后同步会静默失效。**推理档位来源**：GPT 侧由客户端在线 gateway 目录 → `models_cache.json` → 内置兜底（本机在线拉取长期失败于 429/解析错误，实际走缓存）；DeepSeek 侧完全由 `model_catalog_json` 指向的 `models.json` 决定（官方声明 `none/low/high/max`），界面文案由客户端本地化，`max` 无中文文案所以显示英文。开关在 `main.rs` 的 `ENABLE_CODEX_MODEL`（当前 `true`），实现在 `src/codex_model.rs`。**进程探测分两级**：轮询「是否还在运行」走 Win32 `CreateToolhelp32Snapshot`（微秒级），只有取启动时间时才启动一次 PowerShell，且进程名先过白名单校验（仅字母数字与 `.` `-` `_`）。备份采用「读一次 → 写一次 → 回读比对」，避免 ChatGPT 运行中改写 config.toml 造成误判；还原时会为「还原前的当前配置」另存一份并写 `meta.json`，同样受 20 份上限约束；若目标配置与现状完全一致，则跳过关闭与重启，只同步界面选择。ACC 侧不需要模板：`[model_providers.acc]` 本来就在用户的 `config.toml` 里，合并时保留；`config.gpt.toml` 仅作遗留文件保留，**不参与任何切换逻辑**（缺失也不影响）。两个必须知道的行为：① **跨 provider 切换后必须新开会话**——Codex 把 provider 绑定在 thread 上，旧会话会变成「新模型名 + 旧端点」，报 `supported API model names are ... but you passed ...`；同 provider 内换模型不受影响。② 界面显示 `custom` 表示选中项在当前模型目录里解析不出名称（例如切回 `acc` 后旧会话残留 `deepseek-flash`），新开会话即正常，不是配置错误。
