# Codex 模型、推理档位与端点：完整解析

> 面向排障的参考文档，由实测结论整理（端点请求、`state_5.sqlite`、`models_cache.json`、`app.asar`、`codex` 日志）。
> 代码实现在 `src/codex_model.rs`；启动入口的开关是 `main.rs` 的 `ENABLE_CODEX_MODEL`。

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

### 8. 能不能热切换（不关 ChatGPT 就换端点）

**结论：热切换不可行。** 8.1–8.4 均为 2026-12-11 的实测结果。

#### 8.1 app-server 是「临时模式」的 stdio 子进程

- 进程树：`ChatGPT.exe` → node utility → `codex.exe … app-server`（stdio 传输）
- `codex doctor`：`app-server not running (ephemeral mode)`
- 因此 `codex app-server proxy --sock` 报错：
  `failed to connect to C:\Users\<user>\.codex\app-server-control\app-server-control.sock`（该文件不存在）
- app-server 本身支持 `--listen stdio://|unix://PATH|ws://IP:PORT`，但桌面版 spawn 时只给 stdio，外部拿不到 RPC 通道

#### 8.2 杀掉 app-server，Electron 会自动重拉

- 实测：`taskkill /F /PID <app-server>` 后 **约 1.8 秒**出现新 pid
- UI 未关闭（进程数与主窗口都在），可继续使用
- 但这只解决「进程重启」，不解决「配置由谁说了算」

#### 8.3 外部改配置 + 重启 app-server：模型仍按界面走（干净复测）

复测条件：改完配置后**只重启 app-server**，用户全程不触碰模型选择器。

- 14:17:26 外部把 `config.toml` 的 `model` 改成 `gpt-6.2-astra`
- 14:17:26 杀掉 app-server，Electron 1.8s 后拉起新 pid；配置未被改写
- 14:20:42 用户新建会话发送，**未触碰选择器**
- 日志：`model=grok-4.7`，新会话 `threads.model=grok-4.7`
- `config.toml` 仍是 `gpt-6.2-astra`（mtime 未变，说明这轮没有回写）

结论：**app-server 确实重读了配置，但桌面版在 `thread/start` 里显式带上了自己的模型**，
所以 `config.toml` 只是「客户端不指定时的默认值」，对 UI 创建的会话无效。

代码层证据（`app.asar`）：

```js
// thread/start 的校验：请求里可以直接带 model
if (!check(t.model ?? t.config?.model, ...)) return t;

// 每次改设置都显式下发
updateThreadSettingsForNextTurn(threadId, { effort, model })
sendRequest("thread/settings/update", { threadId, ...t })
```

provider 的解析优先级同样是「请求参数优先」：

```js
["request", e.modelProvider],
["restored_thread", thread.modelProvider],
["request_config", e.config?.model_provider],
["effective_config", config?.model_provider],
].find(([, v]) => v != null) ?? ["default", "openai"]
```

因此**模型与端点都由 UI 内存决定**；这份内存是在 UI 启动时初始化、之后由用户操作更新的，
不会因为外部改文件或重启 app-server 而变化。

#### 8.4 制造「不一致的目录指针」会让 UI 进错误页

- 在 `model_provider = "acc"` 状态下外部加入 `model_catalog_json` 指向只含 DeepSeek 模型的 `models.json`
- 重启 app-server 后 UI 显示 `ChatGPT hit a snag / We couldn't load your account`
- 还原配置并重启 app-server 后，点 `Retry` 即恢复
- 说明：**目录与 provider 不一致属于危险状态**，切换时必须成对修改（启动器的合并写入正是这么做的）

#### 8.5 结论与替代方案

| 方案 | 可行性 | 说明 |
|---|---|---|
| 外部改文件 + 重启 app-server | ❌ | app-server 会重读，但 UI 在 `thread/start` 里显式覆盖 model/provider |
| 通过 app-server RPC（`config/batchWrite`） | ❌ | 需要控制套接字，ephemeral 模式不提供 |
| 让桌面版连接外部 app-server（`--listen ws://` + remote host） | 🔬 未验证 | 需摸清 host 注册与认证，收益仅为省一次窗口重启 |
| **整窗重启（当前做法）** | ✅ | 目前唯一确定可靠的路径 |

**实践建议**：切换端点/模型只能走「关闭 ChatGPT → 合并写入 → 重新拉起」，
因为 UI 的模型与 provider 是启动时初始化到内存的，外部改文件不影响它；
同时不要制造 provider 与 catalog 不一致的中间状态（8.4 已证会进错误页）。
