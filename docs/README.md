# 文档索引

技术细节文档都放在 `docs/` 下；`AGENTS.md` 只保留约定与索引，`README.md` 面向用户。

| 文档 | 内容 | 什么时候看 |
|---|---|---|
| [codex-switch.md](codex-switch.md) | Codex 端点切换流程：端点与 Key 存储、配置写入、加密快照、失败回滚、会话迁移边界 | 想弄清一次切换到底动了哪些文件、失败后如何恢复 |
| [encrypted-storage.md](encrypted-storage.md) | 本地加密格式、主密码解锁、旧数据迁移、Codex 备份范围与跨机器迁移包 | 设置主密码、迁移电脑、诊断加密数据或备份恢复问题 |
| [codex-model-endpoint.md](codex-model-endpoint.md) | ACC 与自定义端点的模型目录来源、端点加密配置、推理等级解析、切换时写入的键和排障速查 | 管理端点配置、模型目录缺失或推理等级异常 |
| [research-hot-switch.md](research-hot-switch.md) | 热切换可行性的实验记录：app-server 重拉、端点热切实测、前端内存探测（fiber/hook/context）、直接查询 app-server 的方法 | 想确认某个方案是否试过、为什么放弃 |
| [ui-redesign.md](ui-redesign.md) | 界面重构方案：现状诊断、字号/间距/颜色令牌、布局与组件规范、四个页面的信息架构、egui 落地步骤与验收清单 | 觉得界面拥挤、字号小、想统一视觉时 |
| [tray-quit.md](tray-quit.md) | Windows 托盘「退出」先闪现主界面的原因（`ShowWindow(SW_SHOW)` 唤醒事件循环）与修复方案（隐藏唤醒 + 退出标志一次性读取） | 改托盘退出流程、排查托盘相关闪现/无法退出问题时 |
| [macos-compat.md](macos-compat.md) | macOS 兼容性实测：能编译到什么程度、本次修掉的 3 个编译错误、仍然缺失的托盘与 Codex 进程控制、打包与真机复验清单 | 要在 Mac 上构建、排查「Mac 上某个功能没反应」、或改平台相关代码时 |
