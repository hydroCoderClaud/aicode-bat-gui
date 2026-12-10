# aicode-bat-gui

Windows 桌面 GUI 应用，用于管理和启动 Claude Code，并保存常用网站密码。

## 功能

- **多配置管理**：为 Claude Code 配置多个 profile，支持不同的 API 端点、密钥和代理设置
- **一键启动**：在新终端窗口中启动 Claude Code，自动注入 `ANTHROPIC_*` 环境变量
- **API 连接测试**：支持 Anthropic、OpenAI 兼容、Gemini 等多种 API 的连接测试
- **系统托盘**：最小化到托盘，支持快速恢复
- **右键菜单**：在 Windows 文件浏览器中右键快速启动
- **数据备份**：一键备份配置和密码数据，支持打开备份目录
- **密码管理**：安全存储 API 密钥和认证令牌
- **Codex 换 Key**：一键关闭 ChatGPT 桌面版、替换 `~/.codex/auth.json` 中的 `OPENAI_API_KEY`、互换 oldkey/newkey 并重启 ChatGPT；也可只重启不换 Key（仅 Windows）
- **历史 Key 管理**：保存多个历史 key，可增删、记录并编辑来源/备注、一键填入 oldkey/newkey，避免遗忘
- **Codex 换模型**：独立的「Codex 换模型」tab，两个按钮分别用 `config.gpt.toml` / `config.deepseek.toml` 覆盖 `~/.codex/config.toml`；若 ChatGPT 已启动会先关闭，覆盖前自动备份旧 config.toml，然后重新拉起（仅 Windows）

## 技术栈

- **语言**：Pure Rust
- **GUI**：eframe / egui 0.29
- **HTTP**：reqwest（异步，支持 SOCKS 代理）
- **异步运行时**：tokio
- **系统托盘**：tray-icon 0.19
- **Windows 集成**：Win32 FFI

## 开发

### 编译

```bash
# 检查编译
cargo check

# 调试构建
cargo build

# Release 构建（必须复制到 exe/ 目录）
cargo build --release
cp target/release/aicode-bat-gui.exe exe/aicode-bat-gui.exe
```

### macOS App

```bash
chmod +x scripts/build-macos-app.sh
./scripts/build-macos-app.sh
open "dist/AICode BAT GUI.app"
```

生成产物位于 `dist/AICode BAT GUI.app`。

### 项目结构

| 文件 | 职责 |
|------|------|
| `src/main.rs` | 入口、Win32 FFI、单实例检测、系统托盘、egui UI |
| `src/config.rs` | 配置数据结构和 CRUD 操作 |
| `src/launcher.rs` | Windows 启动机制 |
| `src/api_test.rs` | 异步 HTTP 连接测试 |
| `src/keychain.rs` | 密码存储管理 |
| `src/codex.rs` | Codex 换 Key：关闭/拉起 ChatGPT、读写 `~/.codex/auth.json` |
| `src/codex_model.rs` | Codex 换模型：按模板覆盖 `~/.codex/config.toml`、备份与回读校验 |

### 配置文件

配置自动保存到 `launcher_config.json`，位置优先级：exe 目录（便携版）→ `%AppData%\aicode-bat-gui\`（安装版）。

### Codex 换模型模板

两个模板放在程序目录（exe 同级）：`config.gpt.toml`、`config.deepseek.toml`；找不到时回退到 `%USERPROFILE%\.codex\` 下的同名文件。它们会随程序目录一起分发，尤其 DeepSeek 模板里的 API Key，注意不要提交到仓库（`/exe/` 已在 `.gitignore` 中）。

## 平台支持

- **Windows**：完全支持，包含右键菜单注册、托盘隐藏与恢复、Codex 换 Key、Codex 换模型
- **macOS**：可运行的兼容版本，支持配置管理、密码助手、在 `Terminal.app` 中启动 CLI，以及通过应用内按钮安装 Finder 右键 Quick Action
- **Linux**：基础兼容，非主要支持平台
