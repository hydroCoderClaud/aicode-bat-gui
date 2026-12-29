# Codex 模型、推理档位与端点：完整解析

> 换 Key / 换模型的**操作流程**（预检、备份和回滚）见 [codex-switch.md](codex-switch.md)；本文只讲模型列表、档位与端点的解析规则。


> 面向排障的参考文档，由实测结论整理（端点请求、`state_5.sqlite`、`models_cache.json`、`app.asar`、`codex` 日志）。
> 代码实现在 `src/codex_model.rs`；启动入口的开关是 `main.rs` 的 `ENABLE_CODEX_MODEL`。

> 排障第一入口。以下结论均来自实测（端点请求、`state_5.sqlite`、`models_cache.json`、`app.asar`、日志）。

### 1. 文件与职责

| 数据 | 位置 | 由谁写 | 作用域 |
|---|---|---|---|
| 默认模型/端点/档位 | `config.toml` 的 `model`、`model_provider`、`model_reasoning_effort` | 用户/启动器/桌面版界面 | 全局默认（新会话继承） |
| 模型目录指针 | `config.toml` 的 `model_catalog_json` | 启动器 | **当前端点单值** |
| ACC 模型目录 | Codex 自己维护的 `models_cache.json`，以及端点 `/v1/models` | Codex / 启动器 | ACC 沿用 Codex 缓存与认证 |
| 其他端点配置 | 应用数据目录下 `codex-endpoints/<端点名称>.json.enc` | 启动器 | 每端点独立加密保存地址、模型目录和 Key |
| Codex 可读目录 | `config.toml` 同目录的 `zysaitools-models-<provider>-<摘要>.json` | 启动器，按需生成 | 由该端点加密配置中的目录生成 |
| 网关目录缓存 | `~/.codex/models_cache.json` | codex 自己（HTTP 缓存） | 当前 provider 的模型清单 |
| 客户端内置元数据 | `codex.exe` 内 | 编译期 | 补 `display_name`/上下文窗口/档位 |
| 每个会话的模型与端点 | `state_5.sqlite` 的 `threads.model` / `model_provider` / `reasoning_effort` | 桌面版 | **按会话** |
| 最近使用过的模型 | `.codex-global-state.json` 的 `composer-recent-model-configurations-v1` | 桌面版/启动器 | 仅列表，**不是当前选择** |

`.codex-global-state.json` 里那个 atom 是「最近使用」：实测当前模型（如 `grok-4.7`）根本不出现在里面，**不能拿它判断当前生效**。

### 2. 模型列表的来源

非 ACC 端点的模型目录保存在应用数据目录中的加密端点配置文件。界面刷新 `/v1/models` 后，会把模型 ID、支持的推理等级和默认等级写入该端点配置。切换时启动器从加密配置生成 Codex 可读的 JSON 文件，并将 `model_catalog_json` 指向该文件。DeepSeek、Kimi 和其他自定义端点使用同一流程。

ACC 沿用 Codex 的认证和目录来源。启动器可从 ACC `/v1/models` 读取模型列表，也可使用 Codex 的本地缓存；ACC 目录不会写入自定义端点配置文件。

实测差异（关键）：

| 端点 | `/v1/models` 返回 | Codex 能否解析 |
|---|---|---|
| `aicode.cat` | `{data:[{id,object,created,owned_by,type,display_name}]}`，14 个（含 grok-4.5/4.6/4.7） | ✅ |
| `api.deepseek.com` | `{object,data:[{id,object,owned_by,name,context_window,effort,…}]}`，2 个，**缺 `created`/`type`/`display_name`** | ❌ 整份解析失败（日志 `body: 802 bytes` 即它） |

所以 Codex 本身无法直接解析 DeepSeek 的目录响应。启动器会把响应整理为 Codex 目录格式并保存在该端点加密配置中，再生成 `model_catalog_json` 指向的本地文件。

首次配置地址并选择 Key 后，启动器会自动读取尚未保存的模型目录。手动刷新时，会按模型 ID 保留已保存的自定义档位。旧版 DeepSeek `models.json` 会在读取端点配置时迁入 DeepSeek 的端点配置。

### 3. 推理档位的来源

档位跟着**端点配置中的模型条目**走：

- 非 ACC 目录中每个模型带 `supported_reasoning_levels` 和 `default_reasoning_level`
- ACC 使用 Codex 返回的模型元数据
- 显示名由客户端本地化：`none → 无 / Off`、`low → Light / 轻度`、`high → 高`、`max → Max`（无中文文案）

本机 Codex 桌面版默认启用列表不包含 `none` 和 `max`。切换到非 ACC 端点时，启动器将目录中声明的档位补入 `[desktop].enabled-reasoning-efforts`；切回 ACC 时移除该键恢复桌面默认。模型选择器仍按当前模型支持的级别展示。启用账号同步的 Codex 可能优先读取账号的档位显示偏好。

默认等级来自该模型条目的 `default_reasoning_level`。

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

合并 `model`、`model_provider`、`model_reasoning_effort`、`model_catalog_json` 以及上述 `[desktop].enabled-reasoning-efforts` 调整。非 ACC provider 信息与 Key 直接写入 `config.toml`，ACC 清理 provider 内的旧 Key 字段并沿用 `auth.json` 认证。具体取值与恢复规则见 [codex-switch.md](codex-switch.md) 第 3 节。

### 7. 排障速查（解析类）

| 现象 | 原因 | 处理 |
|---|---|---|
| 标签 `custom` | 该会话的 `model` 不在它自己 provider 的目录里 | 新开会话 |
| 档位数既不是 4 也不是 6（如 5） | 模型查不到，档位回落到兜底模型（`gpt-5.6`） | 同上 |
| 报 `supported API model names are …` | `model` 与 `model_provider` 不匹配 | 新开会话，或用启动器切一次 |
| 找不到非 ACC 端点模型列表 | 端点加密配置中还没有模型目录 | 选 Key 后刷新 `/v1/models` |
| 推理档位比预期少 | 模型目录未声明该档位，或桌面账号侧白名单过滤了它 | 用「此模型可用档位」检查并保存档位，重启桌面版 |
| 没有「无 / Off」 | 模型目录条目没有包含 `none` | 端点需要在目录中声明 `none` |
| 切换后 Codex 找不到模型目录 | 生成目录文件或 `model_catalog_json` 指针无效 | 重新启动器切换该端点 |
| 网关拉取 429 / timeout / decode | 端点目录接口暂不可用 | 使用已保存的端点目录，或恢复端点服务后刷新 |

> 操作类问题（换 Key 报错、切完没生效等）见 [codex-switch.md](codex-switch.md) 第 4 节。

### 8. 能不能热切换（不关 ChatGPT 就换端点）

**结论：只有端点和模型目录能热切换（改 config + 重启 app-server，1~2 秒生效）；模型、推理档位、档位值都不行**——它们由桌面版自己的内存状态决定，只有整窗重启才会重新读配置。客户端内存也没有可外部修改的入口（无 DevTools 端口、无设置 IPC、菜单被隐藏）。

实验过程、失败的探测和直接查询 app-server 的方法见 [research-hot-switch.md](research-hot-switch.md)。
