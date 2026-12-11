# 热切换研究记录（2026-12-11）

> 这是一次性调研的实验记录，结论已固化到 [codex-model-endpoint.md](codex-model-endpoint.md) 第 8 节。
> 保留原文是为了让后续判断有据可查：哪些方案试过、卡在哪、为什么放弃。

## 0. 结论摘要

**结论：端点和模型目录可以热切换；模型、推理档位、档位值不行（需要整窗重启）。**

## 1.1 app-server 是「临时模式」的 stdio 子进程

- 进程树：`ChatGPT.exe` → node utility → `codex.exe … app-server`（stdio 传输）
- `codex doctor`：`app-server not running (ephemeral mode)`
- `codex app-server proxy --sock` 报错找不到
  `C:\Users\<user>\.codex\app-server-control\app-server-control.sock`
- app-server 支持 `--listen stdio://|unix://PATH|ws://IP:PORT`，但桌面版 spawn 时只给 stdio

## 1.2 杀掉 app-server，Electron 会自动重拉

连续多次实测：`taskkill /F /PID <app-server>` 后 **1.0–1.9 秒**出现新 pid，
UI 不关闭（10 个进程与主窗口都在），可继续使用。

## 1.3 热切换端点：可行

外部改 `model_provider` + `model_catalog_json`（成对修改）→ 只重启 app-server → 新建会话：

| 方向 | 结果 |
|---|---|
| acc → deepseek | 新会话 `provider=deepseek`、`model=deepseek-flash`，正常收发 |
| deepseek → acc | 新会话 `provider=acc`，正常收发（模型是 UI 记住的 `gpt-6.2-sol`） |

结论：**provider 与模型目录跟随 config，热重启即生效**。

## 1.4 热切换覆盖范围（逐项实测）

| 配置项 | 热重启 app-server | 原因 |
|---|---|---|
| `model_provider` | ✅ 生效 | app-server 启动时读 config |
| `model_catalog_json` | ✅ 生效 | 同上，模型列表立即变 |
| `model` | ❌ | 桌面版在 `thread/start` 里显式带上自己的选择 |
| `[desktop].enabled-reasoning-efforts` | ❌ | UI 启动时缓存，见 1.5 |
| `model_reasoning_effort` | ❌ | UI 状态，启动时会**写回** config |

单变量实验（1.5）是判定 `enabled-reasoning-efforts` 的关键。

## 1.5 单变量实验：允许池改小后热重启，档位不变

- 基线：DeepSeek + 允许池 7 项（含 `none`），界面显示 **4 档**
- 只把允许池改成 `["low","high"]`，其余不动 → 热重启 app-server（1.9s）
- 界面仍是 **4 档**（未变）
- 再把窗口整窗重启（配置不变）→ 变成 **2 档**

结论：**允许池在 UI 启动时读取并缓存**，热重启 app-server 不会刷新它。

## 1.6 直接查询 app-server 的 `model/list`（方法见附录）

用 stdio JSON-RPC 直接问 app-server（当前配置允许池只有 `low/high` 时）：

```
deepseek-flash  -> ['none', 'low', 'high', 'max']
deepseek-v4-pro -> ['none', 'low', 'high', 'max']
```

**app-server 返回的是模型声明的全部档位，不受允许池过滤**——过滤发生在 UI 侧。
这也解释了为什么档位列表会出现“模型声明 ∩ UI 缓存允许池”的结果。

## 1.7 危险状态：provider 与目录不一致会让 UI 进错误页

在 `model_provider = "acc"` 状态下强加只含 DeepSeek 模型的 `model_catalog_json`，
重启后 UI 显示 `ChatGPT hit a snag / We couldn't load your account`；还原并 `Retry` 后恢复。
**切换时必须成对修改 provider 与 catalog**（启动器的合并写入正是这样）。

## 1.8 实践建议

| 目标 | 做法 |
|---|---|
| 快速换端点（不关窗口） | 合并写入 provider + catalog → 杀掉 app-server → 等 1–2s 重拉 |
| 指定模型、指定档位、改允许池 | **整窗重启**（关闭 ChatGPT → 写入 → 重新拉起） |
| 旧会话跨 provider 续用 | 不支持，新开会话 |

热切换后 UI 的模型是「该 provider 上次用的那个」，档位与档位值来自启动时缓存；
若与预期不符，整窗重启即可完全对齐。

## 1.9 前端内存是否可改（2026-12-11 探测，结论：不可行）

目标是只更新“推理档位”而不重启 UI。依次探测了渲染进程的三处可能位置：

| 探测 | 方法 | 结果 |
|---|---|---|
| React fiber 全量 | `__codexRoot._internalRoot.current` 递归 1148 个节点，检查 `memoizedProps` / `memoizedState` 是否含 `enabled-reasoning-efforts`、`xhigh`、`persistent`、`enabledReasoningEfforts` | 0 命中 |
| 从 DOM 回溯 hook 链 | 取 composer 模型 pill 的 `__reactFiber$`，向上 40 层组件、每层 80 个 hook，检查是否为档位数组 | 0 命中 |
| React context | 60 个 context 的 `_currentValue` | 0 命中 |

其他入口同样不可用：

- `window.electronBridge` 只有通用 IPC（`sendMessageFromView`、文件拖拽、主题等），**没有设置接口**
- asar 中不存在 `settings/update` 一类消息类型
- 应用自带快捷键 `Ctrl+Shift+M`（`composer.openModelPicker`）确实能打开模型选择器，但列表里**只有模型、没有档位**

因此允许池要么在主进程内存、要么在渲染进程的模块级闭包中，均需逆混淆，且随版本失效。
**DOM 文本只是渲染结果，修改它不会改变状态。**

结论：局部热更新不可行，整窗重启是唯一可靠路径（也是启动器当前实现）。

#### 附录：直接查询 app-server（stdio JSON-RPC）

```python
import json, subprocess, time, threading, queue
codex = r"...\codex.exe"
p = subprocess.Popen([codex, "app-server", "--listen", "stdio://"],
                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf-8", bufsize=1)
q = queue.Queue(); threading.Thread(target=lambda: [q.put(l) for l in p.stdout], daemon=True).start()
send = lambda o: (p.stdin.write(json.dumps(o) + "\n"), p.stdin.flush())
send({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"probe","version":"0"}}})
time.sleep(1)
send({"jsonrpc":"2.0","id":2,"method":"model/list",
      "params":{"modelProvider":"deepseek","cursor":None,"includeHidden":True,"limit":100}})
# 读响应：模型名 + supportedReasoningEfforts
```
