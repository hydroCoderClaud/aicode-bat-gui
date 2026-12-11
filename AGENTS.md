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
- **Codex 换模型**: 备份 4 个文件 → 关闭 ChatGPT → **合并写入**（只动 model / model_provider / model_catalog_json / [model_providers.deepseek] / [desktop].enabled-reasoning-efforts）→ 回读校验，失败自动回滚 → 同步最近使用列表 → 重新拉起。**模型列表、推理档位与端点的完整解析逻辑见文末「Codex 模型、推理档位与端点：完整解析」一节**（custom 成因、档位兜底、跨 provider 会话限制都在那里）。开关在 `main.rs` 的 `ENABLE_CODEX_MODEL`（当前 `true`），实现在 `src/codex_model.rs`。

## Codex 模型、推理档位与端点：完整解析

> 排障第一入口。以下结论均来自实测（端点请求、`state_5.sqlite`、`models_cache.json`、`app.asar`、日志）。

### 1. 文件与职责

| 数据 | 位置 | 由谁写 | 作用域 |
|---|---|---|---|
| 默认模型/端点/档位 | `config.toml` 的 `model`、`model_provider`、`model_reasoning_effort` | 用户/启动器/桌面版界面 | 全局默认（新会话继承） |
| 模型目录指针 | `config.toml` 的 `model_catalog_json` | 启动器（切 DeepSeek 写、切 ACC 删） | **全局单值** |
| DeepSeek 模型目录 | `~/.codex/models.json` | 官方脚本/用户（启动器只读） | 仅指针指向它时生效 |
| 网关目录缓存 | `~/.codex/models_cache.json` | codex 自己（HTTP 缓存） | 当前 provider 的模型清单 |
| 客户端内置元数据 | `codex.exe` 内 | 编译期 | 补 `display_name`/上下文窗口/档位 |
| 每个会话的模型与端点 | `state_5.sqlite` 的 `threads.model` / `model_provider` / `reasoning_effort` | 桌面版 | **按会话** |
| 最近使用过的模型 | `.codex-global-state.json` 的 `composer-recent-model-configurations-v1` | 桌面版/启动器 | 仅列表，**不是当前选择** |

`.codex-global-state.json` 里那个 atom 是「最近使用」：实测当前模型（如 `grok-4.7`）根本不出现在里面，**不能拿它判断当前生效**。

### 2. 模型列表的来源（优先级从高到低）

1. `config.toml` 有 `model_catalog_json` → 直接读该本地文件，**完全跳过网络**
2. 否则 `GET {model_provider.base_url}/v1/models`（OpenAI 兼容格式）
   - 成功 → 写 `models_cache.json`（`fetched_at` / `etag` / `client_version` / `identity`，TTL 300 秒）
   - 失败或格式不兼容 → 继续用旧缓存（哪怕已过期）
3. 连缓存都没有 → `codex.exe` 内置列表

实测差异（关键）：

| 端点 | `/v1/models` 返回 | Codex 能否解析 |
|---|---|---|
| `aicode.cat` | `{data:[{id,object,created,owned_by,type,display_name}]}`，14 个（含 grok-4.5/4.6/4.7） | ✅ |
| `api.deepseek.com` | `{object,data:[{id,object,owned_by,name,context_window,effort,…}]}`，2 个，**缺 `created`/`type`/`display_name`** | ❌ 整份解析失败（日志 `body: 802 bytes` 即它） |

所以 DeepSeek **必须**靠 `model_catalog_json` 指向本地 `models.json`——这是接口不兼容下的必要替代，不是绕过机制。

### 3. 推理档位的来源

档位跟着**模型条目**走，不是独立文件：

- 目录里每个模型带 `supported_reasoning_levels`（DeepSeek 来自 `models.json`；GPT/Grok 来自客户端内置元数据）
- 再与 `[desktop].enabled-reasoning-efforts` 求**交集**（app-server 在 `model/list` 返回前过滤）
- 显示名由客户端本地化：`none → 无 / Off`、`low → Light / 轻度`、`high → 高`、`max → Max`（无中文文案）

因此 **模型声明了但允许池没有的档位不会出现**。要让 DeepSeek 的 `none`（关闭思考）可用，两处都要有：

1. `models.json` 里该模型的 `supported_reasoning_levels` 含 `none`
2. `[desktop].enabled-reasoning-efforts` 含 `none`

缺任一，`none` 被过滤后回落到 `default_reasoning_level`（DeepSeek 为 `high`），表现为“关不掉思考”。

### 4. 界面如何解析模型与档位（含兜底链）

渲染层调用：

```js
sendRequest("model/list", { modelProvider: getThreadModelProvider(thread), ... })
```

关键：**按“该会话的 provider”查，不是按当前 config 的 provider 查**。随后：

1. 在返回列表里按 `thread.model` 找模型
2. 找到 → 用该模型的 `supportedReasoningEfforts`，当前值取 `thread.reasoning_effort`
3. **找不到 → 模型名显示 `custom`**，档位回落到「第一个非隐藏且带 `low` 档的模型」
4. 实测该兜底模型是 `gpt-5.6`（`low/medium/high/xhigh/max`，**5 档**）——于是出现“既不是当前目录、也不是旧会话”的档位列表

这条兜底链解释了此前所有“档位数量怪怪的”现象：`custom` + 5 档 = 落到 `gpt-5.6`；Grok 是 3~4 档，不参与。

### 5. 会话与端点：为什么跨 provider 必须新开会话

| `threads` 字段 | 决定 | 不匹配时 |
|---|---|---|
| `model` | 界面标签、请求里的模型名 | 目录里找不到 → `custom` |
| `model_provider` | 请求打到哪个端点 | 与模型名不匹配 → `supported API model names are … but you passed …` |
| `reasoning_effort` | 该会话档位当前值 | 无（只是一个值） |

- 新会话继承 `config.toml` 的 model/provider，切完端点立刻可用
- 旧会话仍用自己保存的 provider，**config 改了也不影响它** → 跨 provider 续用必然错配
- 在旧会话的选择器里换模型，**只改 `thread.model`（顺带改 `config.toml`），不改 `model_provider`** → 名字换、端点没换，仍然失败
- 同 provider 内换模型不受影响

### 6. 启动器切换时写了什么

| 键 | 切 DeepSeek | 切 ACC | 原因 |
|---|---|---|---|
| `model` | `deepseek-flash` | 切换前记录值（缺失则最近一次 ACC 快照，仍无则常量并告警） | 指定模型 |
| `model_provider` | `deepseek` | `acc` | 指定端点 |
| `model_catalog_json` | 写绝对路径指向 `models.json` | 移除 | DeepSeek 目录接口不兼容 |
| `[model_providers.deepseek]` | 新增/覆盖 | 保留不删 | 供下次切换 |
| `[desktop].enabled-reasoning-efforts` | 写入并**保留 `none`** | 移除 | 决定界面可选档位 |
| `model_reasoning_effort` | 恢复该 provider 上次档位 | 恢复记录值；`none/off` 回落 `high` | 档位按 provider 记忆 |

始终不动：`[projects.*]`、`[mcp_servers.*]`、`[plugins.*]`、`[marketplaces.*]`、`notify`、`node_repl`、`[windows]`、`auth.json`、历史会话库。

鉴权差异（容易踩）：ACC 用 `requires_openai_auth = true` → key 在 `auth.json`；DeepSeek 用 `experimental_bearer_token` → key 在 `config.toml`。所以「换 Key」页签只影响 ACC，改模板只影响 DeepSeek。

### 7. 排障速查

| 现象 | 原因 | 处理 |
|---|---|---|
| 标签 `custom` | 该会话 `model` 不在“该会话 provider”的目录里 | 新开会话；或改 `threads.model`（需备份 DB） |
| 档位数既不是 4 也不是 6（如 5） | 模型查不到，回落到 `gpt-5.6` 的档位 | 同上 |
| 报 `supported API model names are …` | `model` 与 `model_provider` 不匹配 | 新开会话，或用启动器切一次对齐 |
| 没有「无 / Off」 | `none` 不在 `models.json` 或不在 `[desktop]` 允许池 | 两处都补 `none` |
| 切完看起来没变化 | 在看旧会话；旧会话按自己的 provider 走 | 看新会话 |
| 切 DeepSeek 后只有 2 个模型 | `model_catalog_json` 指向 `models.json`，顶掉其他目录 | 设计如此（不合并目录） |
| 网关拉取 429/timeout/decode | 目录接口不可用/格式不兼容 | 用旧缓存；DeepSeek 用本地目录 |
