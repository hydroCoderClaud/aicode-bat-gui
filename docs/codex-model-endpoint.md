# Codex 模型、推理档位与端点：完整解析

> 换 Key / 换模型的**操作流程**（预检、备份、回滚、对调、还原边界）见 [codex-switch.md](codex-switch.md)；本文只讲模型列表、档位与端点的解析规则。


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

### 6. 启动器切换时写了哪些键

只写 5 处（`model` / `model_provider` / `model_catalog_json` / `[model_providers.deepseek]` / `[desktop].enabled-reasoning-efforts`），`[projects.*]`、MCP、plugins 等一律不动；具体取值与恢复规则见 [codex-switch.md](codex-switch.md) 第 3.2 节。

### 7. 排障速查（解析类）

| 现象 | 原因 | 处理 |
|---|---|---|
| 标签 `custom` | 该会话的 `model` 不在它自己 provider 的目录里 | 新开会话 |
| 档位数既不是 4 也不是 6（如 5） | 模型查不到，档位回落到兜底模型（`gpt-5.6`） | 同上 |
| 报 `supported API model names are …` | `model` 与 `model_provider` 不匹配 | 新开会话，或用启动器切一次 |
| 找不到 DeepSeek 模型列表 | 缺少 `model_catalog_json` 或 `models.json` | 用启动器重新切一次 |
| 推理档位比预期少 | 允许池不足，或被模型声明的档位限制 | 切一次对应端点让模板补齐；或检查 `models.json` |
| 没有「无 / Off」 | `none` 不在 `models.json` 或不在允许池 | 两处都补 `none` |
| 切到 DeepSeek 后只有 2 个模型 | `model_catalog_json` 指向 `models.json`，顶掉其他目录 | 设计如此（不合并目录） |
| 网关拉取 429 / timeout / decode | 目录接口不可用或格式不兼容 | 用旧缓存；DeepSeek 用本地目录 |

> 操作类问题（换 Key 报错、切完没生效等）见 [codex-switch.md](codex-switch.md) 第 4 节。

### 8. 能不能热切换（不关 ChatGPT 就换端点）

**结论：只有端点和模型目录能热切换（改 config + 重启 app-server，1~2 秒生效）；模型、推理档位、档位值都不行**——它们由桌面版自己的内存状态决定，只有整窗重启才会重新读配置。客户端内存也没有可外部修改的入口（无 DevTools 端口、无设置 IPC、菜单被隐藏）。

实验过程、失败的探测和直接查询 app-server 的方法见 [research-hot-switch.md](research-hot-switch.md)。
