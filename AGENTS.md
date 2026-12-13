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
| `codex.rs` | Codex 换 Key：关闭/拉起 ChatGPT 桌面版、读写 `~/.codex/auth.json` |
| `codex_model.rs` | Codex 换模型：合并写入 `~/.codex/config.toml`、备份/回滚/还原、同步桌面版模型选择 |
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
- **System tray**: 关闭按钮隐藏窗口到托盘（`ShowWindow(SW_HIDE)`），而非退出程序。托盘左键单击或右键菜单中的“显示界面”可恢复窗口，右键菜单也提供功能页快捷入口和退出；使用 `tray_icon::set_event_handler` 回调，因为窗口隐藏后 egui 的 `update()` 不再被调用，轮询模式无法工作。
- **Encrypted app data**: `launcher_config.json`、`keychain.json` 与应用生成的 Codex 备份使用 Argon2id + XChaCha20-Poly1305；Codex 自己使用的 `.codex` 原文件保持原格式。迁移与备份边界见 [`docs/encrypted-storage.md`](docs/encrypted-storage.md)。
- **Launch mechanism**: Windows 写 `.ps1`（`$env:` 赋值 + 命令）到 `%TEMP%`，用 `wt -d <dir> powershell -NoExit -File` 在新终端执行；macOS 写 `.command`（`export` + `exec zsh -i`）并 `open -a Terminal`。
- **AICLI 只服务 Claude Code**: 启动命令固定为 `claude`，环境变量固定为 `ANTHROPIC_BASE_URL` / `ANTHROPIC_AUTH_TOKEN` 或 `ANTHROPIC_API_KEY` / `HTTPS_PROXY`，`extra_env` 最后覆盖。配置里的 `tool` 字段不再影响启动结果。
- **Window icon**: 窗口/任务栏用多尺寸 `assets/app.ico`（16–256，`image` 解码取最大的 256）；Windows 托盘用 `assets/app-tray.ico`（16–32），避免把 256 缩到 16px 发虚。两者均由 `python3 tools/gen_icon.py <ico> [tray]` 生成。
- **跨平台边界**: 主路径是 Windows；macOS 有独立分支（`.command` 启动、Unix socket 单实例、`open` 打开网址），Linux 只有 `sh` 启动分支。没有 macOS 托盘，也没有 macOS 上的进程控制（换 Key / 换模型会提示「仅支持 Windows」）；Finder 右键只在 Windows 提供，macOS 的 Automator Services 实现已删除。非 Windows 目标漏写 `#[cfg]` 只有做目标平台 typecheck 才发现，方法见 [`docs/macos-compat.md`](docs/macos-compat.md)。
- **Codex 换 Key**: 预检（`auth.json` 可解析且 key 与「当前 key」一致、备份目录可写）→ 关闭 ChatGPT → 备份 `auth.json` → 替换并回读校验（失败从备份回滚）→ 重新拉起 → 成功后对调「当前 key / 替换为 key」并落盘。「当前 key」只读，唯一来源是 `auth.json`；只影响 ACC（`requires_openai_auth`），DeepSeek 的 key 在 `config.toml` 的 `experimental_bearer_token`。细节见 [`docs/codex-switch.md`](docs/codex-switch.md)，实现在 `src/codex.rs`。
- **Codex 换模型**: 备份 4 个文件 → 关闭 ChatGPT → **合并写入**（只动 model / model_provider / model_catalog_json / [model_providers.deepseek] / [desktop].enabled-reasoning-efforts）→ 回读校验，失败自动回滚 → 同步最近使用列表 → 重新拉起。换 Key 与换模型的完整流程（预检、备份、回滚、对调、还原边界）见 [`docs/codex-switch.md`](docs/codex-switch.md)；模型列表/档位/端点的解析规则见 [`docs/codex-model-endpoint.md`](docs/codex-model-endpoint.md)。开关在 `main.rs` 的 `ENABLE_CODEX_MODEL`（当前 `true`），实现在 `src/codex_model.rs`。
