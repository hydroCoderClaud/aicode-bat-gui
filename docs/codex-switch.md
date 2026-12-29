# Codex 端点、Key 与模型切换：设计与使用

本文描述「Codex 模型」页的端点 Key 管理、模型与档位设置、切换启动、失败回滚和自动备份行为，代码实现在 `src/codex_model.rs`，进程与认证文件辅助在 `src/codex.rs`。
模型目录与档位的解析细节见 [codex-model-endpoint.md](codex-model-endpoint.md)。

---

## 1. 端点与 Key 存储

- 「Codex 模型」页是唯一入口，可直接选择 ACC、DeepSeek、Kimi 或自定义 Responses API 端点并启动，不要求固定顺序切换。
- 非 ACC 端点（`provider != "acc"`）的地址、名称、模型目录和多把 Key 保存在应用数据目录的 `codex-endpoints/<名称>.json.enc` 加密文件中，同时冗余保存在加密的 `launcher_config.json` 里。文件命名跟随端点显示名称并做小写规范化，重名时追加 provider ID 或序号；显示名称改变时同步改名，内部 `provider` ID 不变。
- 若某个 `.json.enc` 文件损坏或解密失败，解锁时会跳过它并回退使用 `launcher_config.json` 中的副本，然后由后续保存自动修复，不会阻止整个密码库解锁。
- Key 只使用程序现有的 Argon2id + XChaCha20-Poly1305 加密配置机制，不使用操作系统凭据库或外部凭据助手。
- 首次解锁时会一次性导入旧配置里的 ACC 当前 Key、备用 Key、历史 Key 记录和 DeepSeek Token 到按端点分组的 Key 列表（由 `codex_provider_keys_migrated` 控制只执行一次）。旧版 `config.deepseek.toml` 模板里的明文 Token 在解锁迁移时导入加密配置并从模板中移除。

### Key 管理规则

- 每个端点记住上次成功启用并落盘的 Key（`selected`）。在下拉框切换 Key 只改变本次草稿选择，启动成功后才写为 `selected`。
- 界面标注「当前实际使用」来自对当前端点真实生效凭据的读取：ACC 读取 `auth.json` 的 `OPENAI_API_KEY`，非 ACC 读取 `config.toml` 对应 `[model_providers.<id>]` 的 `experimental_bearer_token`。
- 当前实际正在使用的 Key 不允许删除；删除当前持久化选择的 Key 时，会自动把 `selected` 落到剩余的第一把 Key（或置空）。

---

## 2. 切换时写入的内容

### ACC

- `[model_providers.acc]` 保留 `base_url`、`name`、`wire_api = "responses"`，清理 `auth`（旧助手命令）、`experimental_bearer_token`、`env_key` 等字段，并确保 `requires_openai_auth = true`。
- 选中的 Key 通过更新 `auth.json` 的 `OPENAI_API_KEY` 生效，写入前记录原文件内容用于回滚，写入后回读校验。
- 移除 `model_catalog_json`，并移除 `[desktop].enabled-reasoning-efforts`，让桌面版恢复使用 Codex 内置默认档位集合（若 `[desktop]` 已无其他键则一并移除空表）。

### 非 ACC 端点

- `[model_providers.<id>]` 写入 `base_url`、`name`、`wire_api = "responses"` 和 `experimental_bearer_token = <选中 Key>`，清理 `auth`、`requires_openai_auth` 等认证字段。
- 生成 `zysaitools-models-<provider>-<内容哈希>.json` 模型目录文件（补齐 Codex 解析需要的 `description`、`display_name` 等字段），并将 `model_catalog_json` 指向它。
- 将该端点模型目录声明的推理档位并入 `[desktop].enabled-reasoning-efforts`（与默认列表取并集，保留原有项），使桌面选择器能显示 `none`、`max` 等档位。若登录账号的云端 `reasoningEffortVisibility` 开启，桌面端可能优先使用账号侧白名单。

### 启动时保存哪些偏好

- 切换前会校验端点地址格式、Key 非空与字符合法性（`validate_api_key`）、模型在目录中存在及所选档位在模型可用档位列表内。
- 模型/默认档位偏好只在启动成功后才保存到端点加密配置。切换失败不会覆盖原来保存的默认模型和默认档位。

---

## 3. 切换、回滚与自动备份流程

### 切换执行顺序

1. 若存在上一次未完成的切换恢复记录（`<config>.zysaitools-model-switch`），先关闭 ChatGPT 并执行恢复。
2. 预计算目标 `config.toml` 文本（`prepare_target_with_auth`）和 ACC 的 `auth.json` 变更（`CredentialChange`），与当前文件比较并查询勾选会话的迁移计划（`plan_migration`）。
3. 若配置、会话和 Key 都无变化且 ChatGPT 正在运行，直接返回「已在运行」，不重启。
4. 若需要应用变更：关闭 ChatGPT → 创建加密快照 → 写入加密的 `PendingSwitch` 恢复记录（包含原/新 `config.toml`、会话变更计划、`CredentialChange`）→ 原子写入 `auth.json`（如需要）→ 原子写入 `config.toml` → 事务更新会话 `threads` 表 → 同步桌面最近模型选择 → 拉起 ChatGPT 并确认进程启动时间。
5. 全部成功后删除恢复记录。拉起失败会触发回滚。

### 失败回滚规则（`rollback_pending`）

- 若 `config.toml` 既不是切换前的内容也不是本次写入的内容（被第三方程序改过），为保护数据不强行覆盖，保留恢复记录供稍后处理。
- 回滚先恢复原 `config.toml` 和原 `auth.json`（均带比较与回读校验），再撤销会话迁移。
- 会话撤销使用 `plan_undo`：**仅回退当前值仍等于「本次迁移后值」的会话**。若某条会话在切换后被用户或 Codex 改过模型/档位/已归档，跳过该会话并保留现状，在日志中注明跳过条数，不会因此卡住整个恢复流程。
- 回滚完成后删除恢复记录，下次启动不会再重复触发恢复。

### 快照保留上限

- 每次真正写入配置前会创建 `backup/codex_model/<时间戳>/` 快照：保存 `config.toml`，并备份当时存在的 `models.json`、`auth.json` 和 `.codex-global-state.json`；敏感文件由本机 vault 密钥加密。只有本次确有选中会话需要迁移时，才会把 `state_5.sqlite` 一致性副本写入快照；失败回滚会依据会话变更记录撤销本次迁移。
- 模型切换快照最多保留最近 **20 份**，超出后按时间清理最旧的快照目录（`enforce_snapshot_retention`）。

---

## 4. 会话列表与迁移

- 会话来自 `state_5.sqlite` 的 `threads` 表（关联 `projects` 表），只列未归档会话。
- 列表标题及标题搜索使用 `threads.name`、`threads.title`、`threads.first_user_message` 的首个非空值，依次回退；因此 Codex 已保存的短标题优先于初始标题和首条消息。
- 列表每行单行显示工程与会话标题，超出可用宽度时以省略号截断，悬停可查看完整标题；模型名称在行尾右对齐。
- 筛选条件为工程、Provider、标题/ID 搜索的交集（AND），不做「排除当前端点」的隐式过滤。切换目标端点也不会自动清空用户勾选的会话 ID（仅剔除已归档或不存在的 ID）。
- 勾选确认框会提示勾选总数以及当前筛选结果之外的勾选条数；只有勾选且当前 `model_provider / model / reasoning_effort` 与目标不完全一致的会话才会被迁移。
- 更新会话时三列 `model_provider`、`model`、`reasoning_effort` 同步写入目标值。
