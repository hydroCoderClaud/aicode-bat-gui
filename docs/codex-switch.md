# Codex 换 Key 与换模型：设计与使用

本文描述启动器里两条 Codex 相关功能的**实际行为**（与 `src/codex.rs`、`src/codex_model.rs` 一致）。
模型目录、档位与端点的底层解析规则见 [codex-model-endpoint.md](codex-model-endpoint.md)。

---

## 0. 两条功能线的关系

| | 换 Key | 换模型 |
|---|---|---|
| 目标文件 | `~/.codex/auth.json` | `~/.codex/config.toml`（合并写入） |
| 改什么 | `OPENAI_API_KEY` 的值 | 5 个模型相关键 |
| 影响谁 | **仅 ACC**（`requires_openai_auth = true`，key 从 auth.json 读） | 端点、模型、目录、档位 |
| 备份位置 | `<配置目录>/backup/<时间戳>_auth.json` | `<配置目录>/backup/codex_model/<时间戳>/` |
| 是否重启 ChatGPT | 是 | 是（目标配置与现状一致时跳过） |

两个功能都会**关闭并重新拉起 ChatGPT**；任一正在执行时，另一个按钮禁用。

> DeepSeek 的 key 不在这里：它写在 `config.toml` 的 `experimental_bearer_token`，由换模型模板带入，
> 所以「换 Key」页签对 DeepSeek 无效。

---

## 1. 共用机制

### 1.1 关闭与拉起

- 进程名默认 `ChatGPT.exe`，启动入口 `shell:AppsFolder\OpenAI.Codex_2p2nqsd0c76g0!App`
- 温和结束对它是无效的（会报 `can only be terminated forcefully`），因此**强制结束**
- 结束后要求进程**连续一段时间不存在**才算真的关闭，避免"刚杀掉又被拉起"的假关闭
- 拉起后校验：新进程的启动时间必须晚于文件写入时间；否则提示"可能仍在用旧配置，请手动重开"
- 非 Windows 平台不支持进程控制，功能会直接中止并提示

### 1.2 备份、写入与回滚

两条线都遵循同一套规则：

1. **先备份，再动文件**
2. 写入走**临时文件 + 原子改名**，避免写一半损坏
3. 写后**回读比对**，内容不一致即失败
4. 失败时**自动从本次备份回滚**；回滚失败会打印备份路径，便于手工恢复

---

## 2. 换 Key

### 2.1 目标

把 `auth.json` 里的 `OPENAI_API_KEY` 从「当前 key」换成「替换为 key」。

### 2.2 预检（全部在关闭 ChatGPT 之前完成）

| 检查 | 失败时 |
|---|---|
| 两个 key 非空且不相同 | 中止，不动进程 |
| `auth.json` 存在且能解析出 `OPENAI_API_KEY` | 中止 |
| 文件里的 key **等于「当前 key」** | 中止（避免覆盖一个未知的 key） |
| `auth.json` 可写（被占用会提示"关闭后会释放"，继续） | 中止 |
| 备份目录可创建、可写 | 中止 |

预检通过才关闭 ChatGPT——避免白关一次。

### 2.3 执行步骤

```
关闭 ChatGPT
  → 备份 auth.json 到 backup/<时间戳>_auth.json
  → 替换所有与「当前 key」完全相同的值；若一个都没有，则只替换 OPENAI_API_KEY 字段
  → 原子写入 + 回读校验
  → 失败：从备份回滚，重新拉起 ChatGPT
  → 成功：重新拉起 ChatGPT，对调「当前 key / 替换为」
```

### 2.4 成功后的对调

- 「当前 key」= 刚写入的新 key
- 「替换为 key」= 原来的 key
- 对调结果**立即写盘**，不依赖窗口是否还开着；再点一次即可换回
- 若上次执行成功但对调没落盘，刷新「当前 key」时会自动修复

### 2.5 「读取」与记录列表

- 「当前 key」是**只读**的，唯一来源是 `auth.json`
- 「🔄 读取」重新读取并同步界面
- 记录列表仅用于查看/复制/填入「替换为 key」，**不会写 `auth.json`**

### 2.6 还原

- 从 `backup/*_auth.json` 里选一份（默认最近一份）
- 先校验备份可解析且含 key，再备份当前文件，最后覆盖并拉起
- **不自动清理旧备份**（只备份 `auth.json`，体积很小）

---

## 3. 换模型

### 3.1 两个端点

| 端点 | provider | 模型 |
|---|---|---|
| ACC | `acc` | 由网关目录决定（gpt / grok） |
| DeepSeek | `deepseek` | `deepseek-flash` |

### 3.2 只写这 5 处

| 键 | 切 DeepSeek | 切 ACC |
|---|---|---|
| `model` | `deepseek-flash` | 切换前记录的 ACC 模型（缺失时用记录/常量并告警） |
| `model_provider` | `deepseek` | `acc` |
| `model_catalog_json` | 绝对路径指向 `models.json` | 删除 |
| `[model_providers.deepseek]` | 写入/覆盖 | 保留（不删） |
| `[desktop].enabled-reasoning-efforts` | 写入并**自动补 `none`** | 删除 |

**始终不动**：`[projects.*]`、`[mcp_servers.*]`、`[plugins.*]`、`[marketplaces.*]`、
`notify`、`node_repl`、`[windows]`、`auth.json`、历史会话库。

### 3.3 模板

- 文件名：`config.gpt.toml` / `config.deepseek.toml`
- 查找顺序：**程序所在目录** → `~/.codex/`
- 模板提供 `[model_providers.deepseek]` 段与允许池；`model_catalog_json` 的 `~` 会被换成绝对路径
- 允许池缺少 `none` 时自动补在数组开头（否则「关闭思考」会被过滤掉）
- 模板**不在仓库里**（含 key，`/exe/` 整目录被 gitignore），首次使用需自备；最小可用示例：

```toml
model = "deepseek-flash"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com"
wire_api = "responses"          # 非 responses 会被校验拒绝
requires_openai_auth = false
experimental_bearer_token = ""  # 页内「💾 保存 Key」就是改写这一行

[desktop]
enabled-reasoning-efforts = ["none", "low", "high"]
```

- 切 DeepSeek 还要求 `config.toml` 同目录有 `models.json`（模型目录，启动器只读），
  缺它会在读取阶段中止；格式可用 `codex debug models -c model_catalog_json=<路径>` 验证。
  目录里每个模型的 `supported_reasoning_levels` 决定可选档位，与允许池求交集。

### 3.4 执行步骤

```
读 config.toml → 计算合并结果
  ├─ 与现状完全一致 → 跳过关闭/备份/重启，只同步界面选择
  └─ 否则：
      1. 备份 config.toml / models.json / auth.json / .codex-global-state.json
         （含每个文件的 sha256 与 meta.json）
      2. 关闭 ChatGPT（强制 + 确认真的退出）
      3. 原子写入合并后的 config.toml
      4. 回读比对，失败则用本次备份回滚并重新拉起
      5. 清理超过 20 份的旧快照
      6. 同步桌面版"最近使用"里的模型选择
      7. 重新拉起 ChatGPT，并校验进程启动时间晚于配置写入时间
```

### 3.5 模型与档位的记忆

| 方向 | 模型 | 档位 |
|---|---|---|
| 切回 ACC | 取"切到 DeepSeek 之前"记录的模型名 | 取离开 ACC 时的实际档位；`none/off` 不传给 GPT，回落 `high` |
| 切到 DeepSeek | 固定 `deepseek-flash` | 取离开 DeepSeek 时的实际档位；无记录或不合法则用 `low` |

> 档位记忆读的是**离开该端点时实际生效的值**（`from_effort`），
> 不是"上次切进来时工具写入的值"——后者会把一次错误默认值永久传播。

### 3.6 还原

- 只还原 **`config.toml` 整个文件**（`models.json` / `auth.json` / `.codex-global-state.json` 虽在备份里，但不会写回）
- 还原前先把当前配置另存一份，因此还原也可撤销
- 会覆盖该快照之后对 `config.toml` 的所有改动（新增的项目、MCP、notify 等）
- 快照列表显示 `时间 · 端点 · 模型 · 档位 → 端点 · 模型 · 档位`
- 最多保留 **20 份**，超出后删除最旧的

### 3.7 跨 provider 的旧会话

Codex 把 provider 绑定在会话（thread）上：

- 切换端点后，**旧会话不能继续用**，会报 `supported API model names are … but you passed …`
- 新会话一定用新配置
- 同 provider 内换模型不受影响

详见 [codex-model-endpoint.md](codex-model-endpoint.md) 第 5 节。

### 3.8 与桌面版界面状态的关系

桌面版把模型/档位保存在自己的内存里，**只在启动时读一次 `config.toml`**，
之后还会把自己的值写回配置。因此：

- 切换必须"关闭 → 写配置 → 重新拉起"，只改文件不会生效
- 界面上的 `custom` 表示"当前会话的模型在目录里找不到"，不是配置错误

### 3.9 旧会话迁移（可选，随切换执行）

切换端点后，旧会话仍绑定原 provider，续聊会报 `supported API model names are …`。
页面上的「旧会话迁移（可选）」可以**勾选**需要跟随迁移的会话，随下一次切换一起处理。

- **列表来源**：`state_5.sqlite` 的 `threads` 表中 `model_provider` **或** `model` 与当前 config 不一致、且未归档的会话
- **筛选**：可按 provider 过滤（`acc` / `openai` / `custom` …），「全选本页」只选当前筛选结果
- **执行时机**：切换流程里「关闭 ChatGPT 之后、写入 `config.toml` 之前」
- **写库前**：用 SQLite backup API 把 `state_5.sqlite` 备份到本次快照目录（能正确处理 WAL）
- **只改** `model` 与 `model_provider`，**不动** `reasoning_effort`（实测会被客户端改写）
- **跳过规则**：provider 和 model **都与目标一致**的会话保持原样；同 provider 但 model 不同的也会迁移
- **失败处理**：迁移失败则中止切换并重新拉起 ChatGPT，`config.toml` 尚未改动
- **不可撤销**：迁移后如需回退，用快照目录里的 `state_5.sqlite` 整库恢复（需关闭 ChatGPT）

注意：迁移只解决“能继续聊”，历史轮次的模型记录不会改写；跨模型续聊时上下文里的工具调用格式
可能不被新模型识别，属于预期行为。

---

## 4. 常见问题

| 现象 | 原因 | 处理 |
|---|---|---|
| 换 Key 提示"当前 key 与文件不一致" | 文件里的值不是界面以为的那个 | 先点「🔄 读取」再换 |
| 换 Key 后仍提示旧账号 | 拉起的进程没有真正读到新文件 | 确认 ChatGPT 已退出后再手动打开 |
| 换模型后界面仍是旧模型 | 切换时 ChatGPT 没真正关闭 | 手动退出 ChatGPT 再打开 |
| 换模型后需要"新开会话" | thread 绑定了 provider | 新开对话 |
| 旧会话能不能换到新端点继续用 | Codex 把 provider 绑定在会话上 | 可以改 `threads` 表（需关应用、改后整窗重启），但会话的模型必须与当前 config 的目录一致，否则显示 `custom`；详见 [research-hot-switch.md](research-hot-switch.md) 第 2 节 |

> 解析类问题（`custom`、模型列表缺失、档位数异常）见 [codex-model-endpoint.md](codex-model-endpoint.md) 第 7 节。
