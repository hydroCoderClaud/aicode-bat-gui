# 托盘「退出」先闪现主界面：原因分析与修改方案

范围：Windows 托盘（`tray-icon 0.19` + `eframe 0.29` / `glow`）。macOS 菜单栏的退出走 `egui::ViewportCommand::Close`，不经过 `ShowWindow`，不受此问题影响。

## 1. 现象

窗口已隐藏到托盘后，右键托盘图标 → 点「退出」，主窗口会先显示出来（约一帧），然后才退出。

## 2. 原因

`src/main.rs` 中托盘菜单回调（Windows 首帧初始化，`self.hwnd == 0` 分支）对「退出」的处理：

```rust
} else if event.id == quit_id {
    // 设标志 + 显示窗口唤醒事件循环，由 update() 正常 drop 托盘图标
    quit_flag.store(true, Ordering::Relaxed);
    unsafe { ShowWindow(hwnd_val2, SW_SHOW); }
}
```

随后 `LauncherApp::update()` 里：

```rust
// ── 托盘"退出"：drop 托盘图标后正常关闭窗口 ──────────────────
#[cfg(windows)]
if self.tray_quit.load(Ordering::Relaxed) {
    self.tray_icon.take(); // Drop → 移除托盘图标
    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
}
```

链路：

1. 窗口隐藏后，egui 不再被重绘（`eframe` 的 `EventResult::Wait`，`ControlFlow::Wait`），所以「退出」不能在 `update()` 里直接做——需要先唤醒事件循环。
2. 当前用 **`ShowWindow(hwnd, SW_SHOW)`** 来唤醒：窗口立刻变为可见。
3. `ShowWindow` 产生的重绘触发 `update()`；`update()` 只发 `ViewportCommand::Close`，还要再走完本帧（渲染、`glutin.handle_viewport_output` 在命令处理阶段才 `window.close()`，发出 `WM_CLOSE`），下一轮事件循环才 `EventResult::Exit`。
4. 因此「可见」状态至少保持一帧被真正画出来，肉眼看到主界面闪一下。

关键点：退出真正需要的是「推进事件循环」，不是「让窗口可见」。

## 3. 修改方案（推荐：不改可见性，只唤醒事件循环）

### 3.1 把「退出」回调改为隐藏唤醒

```rust
} else if event.id == quit_id {
    quit_flag.store(true, Ordering::Release);
    unsafe {
        // 用隐藏代替显示：只触发一次 egui 重绘，让 update() 走到退出分支
        ShowWindow(hwnd_val2, SW_HIDE);
        // 可选：若 SW_HIDE 在个别环境下不产生重绘，补一条空消息兜底
        // PostMessageW(hwnd_val2, WM_NULL, 0, 0);
    }
}
```

`ShowWindow(SW_HIDE)`：窗口本来就隐藏时是无操作，但仍向 winit 投递 `WM_SHOWWINDOW`，主事件循环被唤醒并处理；隐藏窗口的 `RedrawRequested` 同样会调用 `run_ui_and_paint` → `App::update()`，此时 `tray_quit` 已置位，`update()` 执行 `tray_icon.take()`（`tray-icon` 的 `Drop` 做 `Shell_NotifyIconW(NIM_DELETE)` 并 `DestroyWindow` 自己的隐藏窗口）后发 `Close`。即使这一帧被合成器丢弃，也看不到窗口出现。

为避免依赖 `SW_HIDE` 恰好唤醒，再加一条空消息作保险（需在 `extern "system"` 块里补 `fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;` 和 `const WM_NULL: u32 = 0;`，`user32` 已在链接的 DLL 中）。

同步调整：

- `update()` 中 `tray_quit.load` → `tray_quit.swap(false, Ordering::Acquire)`，一次性消费，避免退出被关闭按钮拦截分支误判。
- 菜单回调里 `quit_flag.store(true, Ordering::Release)`，与 `update()` 的 `Acquire` 配对。
- 注释改为「设置标志 + 以隐藏方式唤醒事件循环」。

### 3.2 备选 A：回调里直接销毁托盘图标 + 退出进程

在回调里用 `PostMessageW(hwnd_val2, WM_CLOSE, 0, 0)`：会走 winit 的 `CloseRequested` → `close_requested()`，但 `update()` 的拦截分支看到 `tray_icon.is_some()` 会 `CancelClose`，必须把判断改成 `self.tray_icon.is_some() && !self.tray_quit.load(..)`；即使如此，窗口销毁前也不可见，但退出路径要跨两轮消息，比 3.1 复杂，不推荐。

### 3.3 备选 B：只 drop 托盘图标后 `std::process::exit(0)`

回调里先删托盘图标再立即 `exit(0)`——最干脆，但进程直接结束，`LauncherApp::drop`（内存中密钥 `zeroize`）与 eframe 的 `save_and_destroy` 都不会执行；而应用状态（`config_mgr`）每次修改已即时 `save()` 落盘，密钥清零只是纵深防御。若选此路，需要先 `tray_icon` 无法从回调访问（它归 `LauncherApp` 所有，回调是 `'static` 闭包），得把 `TrayIcon` 放进 `Arc<Mutex<Option<..>>>` 才能提前删除图标；不如 3.1 改动小。

## 4. 验收

1. `cargo build --release`，复制 `target/release/zysAITools.exe` 到 `exe/`。
2. 启动后点窗口关闭按钮隐藏到托盘；右键托盘 → 退出：主界面不再出现，托盘图标消失，进程退出（任务管理器无残留）。
3. 同样检查窗口处于**可见**状态时点退出（应直接关闭）；以及隐藏后左键单击托盘仍能恢复窗口（不受影响）。
