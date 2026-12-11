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

## 文档约定

- **本文件（AGENTS.md / CLAUDE.md）只放约定与索引**：面向开发者的简短规则、目录职责、关键设计决策。
  单条约 1–3 句，超过就抽成独立文档，不要在这里堆长文。
- **技术细节放 `docs/<主题>.md`**：排障手册、协议/格式分析、外部行为实测结论等。
  在对应条目里用相对链接指向它，例如 `[docs/codex-model-endpoint.md](docs/codex-model-endpoint.md)`。
- **用户可见的功能说明放 `README.md`**：功能列表 + 常见问题入口；同样用链接指向 `docs/`。
- 新增文档后，在 [`docs/README.md`](docs/README.md) 里补一行索引（一句话说明适用范围）。
- 文档里的结论要能追溯到实测证据（命令、文件、日志），避免只写推测。

当前文档索引见 [`docs/README.md`](docs/README.md)。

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
- **Codex 换 Key**: 预检（`auth.json` 可解析且 key 与「当前 key」一致、备份目录可写）→ 关闭 ChatGPT → 备份 `auth.json` → 替换并回读校验（失败从备份回滚）→ 重新拉起 → 成功后对调「当前 key / 替换为 key」并落盘。「当前 key」只读，唯一来源是 `auth.json`；只影响 ACC（`requires_openai_auth`），DeepSeek 的 key 在 `config.toml` 的 `experimental_bearer_token`。细节见 [`docs/codex-switch.md`](docs/codex-switch.md)，实现在 `src/codex.rs`。
- **Codex 换模型**: 备份 4 个文件 → 关闭 ChatGPT → **合并写入**（只动 model / model_provider / model_catalog_json / [model_providers.deepseek] / [desktop].enabled-reasoning-efforts）→ 回读校验，失败自动回滚 → 同步最近使用列表 → 重新拉起。换 Key 与换模型的完整流程（预检、备份、回滚、对调、还原边界）见 [`docs/codex-switch.md`](docs/codex-switch.md)；模型列表/档位/端点的解析规则见 [`docs/codex-model-endpoint.md`](docs/codex-model-endpoint.md)。开关在 `main.rs` 的 `ENABLE_CODEX_MODEL`（当前 `true`），实现在 `src/codex_model.rs`。
