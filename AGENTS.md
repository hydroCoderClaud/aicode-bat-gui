# AGENTS.md

This file provides guidance to Codex (Codex.ai/code) when working with code in this repository.

## Project Overview

`zysAITools`（仓库/包名仍为 `aicode-bat-gui`）是一个桌面 GUI 工具箱：最初是 Claude Code 启动器，
后来加入密码助手，现在主要用来切换 Codex 的 Key 与模型。用户配置多个 profile（不同端点、密钥、代理），
在新终端里启动 Claude Code 并注入对应环境变量。

## Tech Stack

- **Language**: Pure Rust
- **GUI**: eframe / egui 0.29 (glow backend)
- **Storage**: serde / serde_json / toml_edit; rusqlite (Codex `state_5.sqlite`)
- **System tray**: tray-icon 0.19 + image (ico decoding)，目前只接 Windows
- **Windows integration**: Win32 FFI (FindWindowW, ShowWindow, CreateMutexW, etc.)

## Development Commands

```bash
# Check compilation
cargo check

# Build debug
cargo build

# Build release (must copy to exe/ afterwards)
cargo build --release
cp target/release/zysAITools.exe exe/zysAITools.exe

# macOS: 构建 release → 打包 .app（含图标）→ 安装到 /Applications
./scripts/build-macos-app.sh
```

**重要**: `cargo build --release` 后必须复制到 `exe/` 目录。

## 文档约定

- **本文件（AGENTS.md）只放约定与索引**：面向开发者的简短规则、目录职责、关键设计决策。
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
| `ui_theme.rs` | 设计令牌（字号/间距/颜色）、全局样式与通用组件 |
| `config.rs` | 数据结构 (`Tool`, `Config`, `Global`, `LauncherConfigData`) + `ConfigManager` CRUD |
| `launcher.rs` | 启动机制：Windows 写 `.ps1` 并用 `wt` 开 PowerShell 窗口；macOS 写 `.command` 并 `open -a Terminal` |
| `keychain.rs` | 密码助手：加密 `keychain.json` 的 CRUD 与搜索 |
| `codex.rs` | Codex 进程控制与 `auth.json` 认证键读写辅助 |
| `codex_model.rs` | Codex 端点/模型/Key 统一切换：合并写入 `config.toml`、ACC 写 `auth.json`、加密快照/失败回滚、同步桌面模型选择 |
| `codex_threads.rs` | 旧会话迁移：读写 `~/.codex/state_5.sqlite` 的 `threads` 表 |

### Config File (`launcher_config.json`)

Persisted automatically. Location priority: exe directory (portable) → `%AppData%\zysAITools\` (installed).
首次启动时若新目录不存在，会依次检查 `zysAI1Tools` 与 `aicode-bat-gui` 旧目录并整目录迁移（`app_data_dir()`）。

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

- **Single instance**: 使用 Win32 命名 Mutex (`Global\zysAITools-single-instance`) 确保只运行一个实例，重复启动时激活已有窗口。
- **System tray**: Windows 关闭按钮隐藏窗口到托盘，使用 Win32 API 恢复；macOS 关闭按钮隐藏窗口并保留菜单栏状态图标，菜单可恢复窗口、切换功能页或退出。macOS tray-icon 在主线程创建，菜单回调通过 egui viewport 命令恢复窗口。
- **Encrypted app data**: `launcher_config.json`、`keychain.json` 与应用生成的 Codex 备份使用 Argon2id + XChaCha20-Poly1305；Codex 自己使用的 `.codex` 原文件保持原格式。迁移与备份边界见 [`docs/encrypted-storage.md`](docs/encrypted-storage.md)。
- **Launch mechanism**: Windows 写 `.ps1`（`$env:` 赋值 + 命令）到 `%TEMP%`，用 `wt -d <dir> powershell -NoExit -File` 在新终端执行；macOS 写 `.command`（`export` + `exec zsh -i`）并 `open -a Terminal`。
- **AICLI 只服务 Claude Code**: 启动命令固定为 `claude`，环境变量固定为 `ANTHROPIC_BASE_URL` / `ANTHROPIC_AUTH_TOKEN` 或 `ANTHROPIC_API_KEY` / `HTTPS_PROXY`，`extra_env` 最后覆盖。配置里的 `tool` 字段不再影响启动结果。
- **Window icon**: 窗口/任务栏用多尺寸 `assets/app.ico`（16–256，`image` 解码取最大的 256）；Windows 托盘用 `assets/app-tray.ico`（16–32），避免把 256 缩到 16px 发虚。两者均由 `python3 tools/gen_icon.py <ico> [tray]` 生成。
- **跨平台边界**: 主路径是 Windows；macOS 有独立分支（`.command` 启动、Unix socket 单实例、`open` 打开网址、菜单栏常驻及 Codex 进程控制代码），Linux 只有 `sh` 启动分支。macOS 的 Codex 进程控制未做真机验收；Finder 右键只在 Windows 提供。非 Windows 目标漏写 `#[cfg]` 只有做目标平台 typecheck 才发现，方法见 [`docs/macos-compat.md`](docs/macos-compat.md)。
- **Codex Key 与认证**: 按端点管理多把 Key，保存在应用加密配置与 `codex-endpoints/<名称>.json.enc` 中。ACC 切换时写入 `auth.json`（`requires_openai_auth = true`）并回读校验；非 ACC 端点直接写入 `[model_providers.<id>].experimental_bearer_token`。不使用系统凭据库或外部助手命令。细节见 [`docs/codex-switch.md`](docs/codex-switch.md)。
- **Codex 端点切换**: 任意端点可直接选择并启动。切换前加密快照，关闭 ChatGPT 后写入恢复记录并合并更新 `config.toml` 与所选会话（ACC 同时更新 `auth.json`），失败自动回滚并重新拉起。非 ACC 目录生成 Codex 格式 JSON 并把模型档位并入 `[desktop].enabled-reasoning-efforts`，切回 ACC 时移除该键恢复桌面默认。完整规则见 [`docs/codex-switch.md`](docs/codex-switch.md) 与 [`docs/codex-model-endpoint.md`](docs/codex-model-endpoint.md)，实现在 `src/codex_model.rs`。
