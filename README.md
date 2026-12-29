# zysAITools

跨平台桌面 GUI 工具箱（Windows 为主、macOS 可用）：启动 Claude Code、保存常用网站密码、
切换 Codex 的 Key 与模型。仓库名/包名沿用历史代号 `aicode-bat-gui`。

## 功能

- **多配置管理**：为 Claude Code 配置多个 profile，支持不同的 API 端点、密钥和代理设置
- **一键启动**：在新终端窗口中启动 Claude Code，自动注入 `ANTHROPIC_*` 环境变量
- **系统托盘/菜单栏**：Windows 托盘和 macOS 菜单栏图标均可恢复主界面、直达功能页或退出；macOS 点窗口关闭按钮会隐藏到菜单栏
- **右键菜单**：在 Windows 文件浏览器中右键快速启动
- **数据备份**：一键备份配置和密码数据，支持打开备份目录；本机自动备份按类别保留最近 20 组并清理旧备份
- **加密存储与迁移**：本地数据使用主密码加密保存，可导出加密迁移包并在其他机器导入
- **密码管理**：安全存储 API 密钥和认证令牌
- **Codex 模型与端点 Key**：在同一页面选择 ACC、DeepSeek 或兼容端点，再选模型、推理等级和 Key；可添加或删除 Key，也可添加自定义端点。切换前自动加密备份，支持失败恢复和会话迁移。所有配置与凭据均由 `zysAITools.exe` 单文件管理，无需额外助手程序。详见 [切换流程](docs/codex-switch.md)。

首次启动会要求设置至少 12 个字符的主密码，之后每次启动都需要解锁。默认 15 分钟无操作自动锁定，可在“更多 → 闲置自动锁定”中调整。忘记主密码无法恢复本地加密数据，请妥善保存。跨机器迁移请在“更多”中导出加密迁移包，并在另一台机器创建本地加密库后导入，使用导出时设置的迁移密码。

> 本地加密、迁移包格式、旧数据迁移和备份范围见 [docs/encrypted-storage.md](docs/encrypted-storage.md)。

> 换 Key / 换模型的完整行为（预检项、回滚和快照保留）见
> [docs/codex-switch.md](docs/codex-switch.md)。
> 遇到界面显示 `custom`、模型列表缺失、旧会话报错「supported API model names are …」、或推理档位数不对，见
> [docs/codex-model-endpoint.md](docs/codex-model-endpoint.md)。

## 技术栈

- **语言**：Pure Rust
- **GUI**：eframe / egui 0.29（glow 后端）
- **配置与存储**：serde / `serde_json` / `toml_edit`；`rusqlite`（读写 Codex 的 `state_5.sqlite`）
- **系统托盘/菜单栏**：tray-icon 0.19（Windows 托盘、macOS 菜单栏）
- **Windows 集成**：Win32 FFI（`FindWindowW` / `ShellExecuteW` / 进程快照）、`winreg`

## 开发

### 编译

```bash
# 检查编译
cargo check

# 调试构建
cargo build

# Release 构建（必须复制到 exe/ 目录）
cargo build --release
cp target/release/zysAITools.exe exe/zysAITools.exe
```

### macOS App

```bash
chmod +x scripts/build-macos-app.sh
./scripts/build-macos-app.sh          # 构建 + 打包 + 安装到 /Applications
./scripts/build-macos-app.sh --no-install   # 只产出到 dist/
```

产物为 `dist/zysAITools.app`，默认安装到 `/Applications/zysAITools.app`（含图标与 ad-hoc 签名）。

### 项目结构

| 文件 | 职责 |
|------|------|
| `src/main.rs` | 入口、Win32 FFI、单实例检测、系统托盘、egui UI |
| `src/ui_theme.rs` | 设计令牌（字号/间距/颜色）与全局样式、通用组件 |
| `src/config.rs` | 配置数据结构和 CRUD 操作 |
| `src/launcher.rs` | 启动机制（Windows `wt`/PowerShell、macOS `.command` + Terminal） |
| `src/keychain.rs` | 密码存储管理 |
| `src/codex.rs` | Codex 进程控制与 `auth.json` 认证辅助 |
| `src/codex_model.rs` | Codex 端点/模型/Key 切换：合并写入 `config.toml`、备份和失败回滚 |
| `src/codex_threads.rs` | 旧会话迁移：读写 `~/.codex/state_5.sqlite` 的 `threads` 表 |

### 配置文件

配置自动保存到 `launcher_config.json`，位置优先级：exe 目录（便携版）→ `%AppData%\aicode-bat-gui\`（安装版）。

## 平台支持

- **Windows**：完全支持，包含右键菜单注册、托盘隐藏与恢复、Codex 端点 Key 与模型切换
- **macOS**：支持配置管理、密码助手、菜单栏和在 `Terminal.app` 中启动 CLI。Codex 端点切换与进程控制包含 macOS 代码分支，尚未做真机验收。详见 [macOS 兼容性](docs/macos-compat.md)。
- **Linux**：基础兼容，非主要支持平台
