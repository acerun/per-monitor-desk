# AGENTS.md — 开发与架构指南

`per-monitor-desk` 的架构设计、构建测试流程、Win32 底层不变量与维护指南。

## 1. 项目目标与技术约束

- **核心目标**：解决 Windows 10/11 原生右下角“显示桌面”按钮会同时最小化**所有显示器**窗口的痛点。在**每块显示器右下角**创建独立的轻量悬浮按钮，点击时**仅最小化或恢复该显示器上的窗口**，完全不影响其他显示器的窗口与键盘输入焦点。
- **零外部依赖（`[dependencies]` 必须为空）**：
  - 通过 `src/win32.rs` 直接 FFI 绑定 Windows 系统内置 DLL（`kernel32` / `user32` / `gdi32` / `dwmapi` / `shell32` / `advapi32`）。
  - 离线秒编（增量编译 `< 1s`），彻底规避 `windows-sys` 大版本升级导致的句柄类型变更。
  - 最低系统基线：Windows 10 1703+ / Windows 11（静态导入 `SetProcessDpiAwarenessContext`）。
- **体积、性能与分发红线**：
  - Release 单文件实测约 **134 KB**（常规范围 `130 KB ~ 200 KB`），空闲 CPU 占用 **0.0%**。
  - **严禁使用 UPX 等加壳工具**：`Cargo.toml` 已通过 `opt-level = "z"`、`lto = true`、`codegen-units = 1`、`panic = "abort"`、`strip = true` 原生压缩体积；加壳会触发 Windows Defender / 企业 EDR 误报。

## 2. 编译、测试与调试工作流

### 2.1 日常开发与质量门禁

```powershell
# 1. 单元测试（覆盖 Win32 C ABI 布局、DPI/负坐标矩形、Stealth 不变量、全屏/浮层过滤与状态机）
cargo test

# 2. 零警告静态检查（修改代码后必须通过）
cargo clippy --all-targets -- -D warnings

# 3. 调试运行（Debug 模式自动保留控制台 eprintln! 实时日志）
cargo run

# 4. 生产版本构建（无控制台纯 GUI 后台版，或直接运行 build_release.bat）
cargo build --release
```

- `src/main.rs` 顶部配置了 `#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`，Debug 模式会实时打印：
  1. 每块显示器的设备名（如 `\\.\DISPLAY1`）、主副屏标志、物理 DPI、像素矩形与初始全屏避让状态；
  2. 每次点击时被最小化/恢复的窗口 `HWND`、`was_maximized`、`class` 与 `title`；
  3. 因 UIPI 管理员权限或窗口拒不响应而被转入 `blocked_windows` 的警告，以及热键冲突警告。
- `build_release.bat` 内置 `setlocal` + `pushd "%~dp0"`，支持从任意工作目录或“以管理员身份运行”触发构建。

### 2.2 调试前注意：单实例互斥锁

程序启动时创建命名互斥锁 `Local\PerMonitorDesk_SingleInstance_v1`。若后台已有实例运行（包括高权限管理员实例导致普通权限返回 `NULL` + `ERROR_ACCESS_DENIED`），新进程会立即自动退出。连续修改并调试前请先结束旧实例：

```powershell
taskkill /F /IM per-monitor-desk.exe 2>$null; cargo run
```

### 2.3 工具链说明

推荐 `x86_64-pc-windows-msvc`；也支持 `x86_64-pc-windows-gnu` 与 `aarch64-pc-windows-msvc`。在 WSL/Linux 下做语法/类型检查可使用 `cargo check --target x86_64-pc-windows-gnu`。

## 3. 代码模块地图

```text
src/
├── main.rs        # 入口、单实例互斥锁（含跨提权拦截）、DPI V2、隐藏主控窗口、消息循环、5 类定时器与无重入状态协调
├── win32.rs       # 零依赖 Win32 C ABI #[repr(C)] 结构体、常量、extern "system" 声明与 x64 结构体布局单测
├── monitor.rs     # 多屏枚举、分屏 DPI 像素矩形计算、右下角分层悬浮窗绘制、副屏 WM_DPICHANGED 与几何/DPI 一致性校验
├── window_mgr.rs  # 顶层窗口过滤、无焦点最小化、防反序恢复栈、拒最小化核验、真全屏/HUD 浮层判定与纯逻辑单测
├── tray.rs        # 纯内存动态生成 32x32 预乘 ARGB+AND-mask 托盘图标、所有权标记与共用右键配置菜单
└── config.rs      # 注册表持久化 (HKCU\Software\PerMonitorDesk) 与开机自启 (HKCU\...\Run，支持缺失建键与长路径)
```

### 主控窗口定时器速查（`src/main.rs`）

| 定时器 | 周期 | 职责 |
| :--- | :--- | :--- |
| `TIMER_GUARD_AND_SYNC` (1) | 1500ms（周期） | 冷启动补注册托盘、同步手动恢复后的翠绿暂存色、轮询全屏避让与 `HWND_TOPMOST` 置顶守护 |
| `TIMER_DEBOUNCE_REBUILD` (2) | 250ms（单次） | `WM_DISPLAYCHANGE` / `WM_DPICHANGED` / `TaskbarCreated` 防抖后重建全部角落按钮 |
| `TIMER_SETTLE_CHECK` (3) | 350ms / 1500ms（单次） | 响应 `WM_SETTINGCHANGE` 及任务栏延迟动画，调用 `monitors_match_buttons`（含实时 DPI 矩形比对）决定是否重建 |
| `TIMER_ZORDER_FIXUP` (4) | 90ms（单次） | 遍历 `pending_top_fixups` 用 `SetWindowPos(..., HWND_TOP, ..., SWP_NOACTIVATE)` 校准各屏原顶层窗口 |
| `TIMER_MINIMIZE_VERIFY` (5) | 250ms（单次） | 调用 `reconcile_unminimized_windows` 将拒不响应最小化/卡死的普通权限窗口移入 `blocked_windows` |

## 4. 核心架构不变量（修改代码时务必严格遵守）

1. **禁止在 `APP.with` 借用期间调用同步触发 `WndProc` 的 Win32 API（防 `RefCell` 重入 Panic）**
   - `src/main.rs` 通过单线程 `thread_local! { static APP: RefCell<AppState> }` 管理状态。
   - `CreateWindowExW`、`DestroyWindow`、`SetWindowPos`、`ShowWindow`、`TrackPopupMenu` 等 API 会在同一线程内**同步重入 `WndProc`**。
   - **铁律**：一律采用三段式——① 短闭包拷贝快照/句柄或 `core::mem::take` 移出数据并立即释放借用 -> ② 闭包外调用 Win32 API -> ③ 短闭包回写状态。

2. **跨屏零焦点打断最小化、防反序恢复与顽固窗口隔离（`src/window_mgr.rs`）**
   - **最小化**：非当前前台焦点窗口（`hwnd != GetForegroundWindow()`）一律使用 `SW_SHOWMINNOACTIVE (7)`，避免点击副屏时打断主屏键盘焦点或引发窗口闪烁；仅当前台焦点恰好位于目标屏时，才在循环末尾对其调用 `SW_MINIMIZE (6)`。
   - **离屏过滤与同屏 Owner 校验**：归属显示器查询必须使用 `MONITOR_DEFAULTTONULL`（不可改回 `MONITOR_DEFAULTTONEAREST`），以过滤 `(-32000, -32000)` 离屏幽灵窗口；跳过附属子窗口前必须通过 `is_owner_minimizable_on_monitor` 确认其 `GW_OWNER` 在同一显示器、尺寸 `> 1x1`（规避 Delphi/WinForms `0x0` 宿主）且 Owner 本身满足可最小化条件（非 Cloaked / 非 Tool / 非系统类）。
   - **顽固/卡死窗口核验**：`ShowWindowAsync` 仅表示投递成功，不保证目标进程真正最小化。通过 250ms 后的 `TIMER_MINIMIZE_VERIFY` 将仍可见且未最小化的句柄移入 `blocked_windows`，并同步刷新 `has_stashed`，防止第二次点击时覆盖并丢失已收起的 `saved_windows`。
   - **恢复与 Z-order 校准**：按从底到顶（`rev()`）遍历 `restorable`；非最大化背景窗口用 `SW_SHOWNOACTIVATE (4)`，原最大化窗口与原顶层窗口 `restorable[0]` 用 `SW_RESTORE (9)`；`top_restored` 按从底到顶持续更新（原顶层关闭时平滑回退），并按显示器存入 `pending_top_fixups` 供 90ms 后无激活抬高（最小化同屏时先清理旧项防竞态）。

3. **系统壳层与副屏任务栏过滤（`window_mgr.rs::is_shell_or_system_class_name`）**
   - 必须保留 `Shell_TrayWnd`（主屏任务栏）、**`Shell_SecondaryTrayWnd`（副屏任务栏）**、`#32768`（弹出菜单）、`TaskSwitcherWnd`、`TaskListThumbnailWnd`、`Progman`、`WorkerW`、`Windows.UI.Core.CoreWindow` 等过滤项及 `DWMWA_CLOAKED`（其他虚拟桌面/挂起 UWP）过滤，切勿误删导致任务栏被最小化。

4. **全屏视频/PPT/游戏自动避让规则（`window_mgr.rs::is_fullscreen_candidate`）**
   - **`WS_CAPTION` 位掩码红线**：`WS_CAPTION = WS_BORDER | WS_DLGFRAME`（复合位标志），判断带标题栏普通最大化窗口时**必须写 `(style & WS_CAPTION) == WS_CAPTION`**，切勿误写成 `(style & WS_CAPTION) != 0`（否则会漏检仅含 `WS_BORDER` 或 `WS_DLGFRAME` 的无边框全屏应用）。
   - **防 HUD 浮层误隐藏**：必须跳过 `WS_EX_TRANSPARENT` 以及非 `WS_EX_APPWINDOW` 的 `WS_EX_TOOLWINDOW`/`WS_EX_NOACTIVATE` 全屏覆盖层（如 GeForce/Discord/PowerToys 浮层）。
   - **跨屏全屏与无闪烁重建**：全屏枚举直接比较窗口矩形覆盖 `mon_rect`（不加 `MonitorFromWindow` 过滤以兼容跨屏全景全屏）；`create_buttons_for_monitors` 创建按钮前通过 `fullscreen_lookup` 预先判断是否隐藏，避免重建时在全屏视频上闪现。

5. **控制器生命周期、副屏 DPI、隐形 Alpha 与托盘图标所有权**
   - **主控窗口与清理时机**：`controller_hwnd` 必须是未显示的顶层 `WS_POPUP`（不可改为 `HWND_MESSAGE`），否则收不到 `WM_DISPLAYCHANGE` / `WM_SETTINGCHANGE` / `TaskbarCreated` 广播；`cleanup_controller_resources`（删除托盘图标、销毁定时器、注销热键）**必须在 `WM_DESTROY` 中窗口尚未失效前执行**，避免退出残留幽灵托盘图标。
   - **副屏 DPI 与设置广播**：副屏独立修改缩放时仅该屏按钮窗口会收到 `WM_DPICHANGED`，由 `button_wnd_proc` 调用 `schedule_monitor_rebuild()`；`WM_SETTINGCHANGE` 仅触发 `TIMER_SETTLE_CHECK`（利用 `CornerButton.rect` 与实时 `GetDpiForWindow` 校验），避免主题/环境变量等无关广播引发按钮闪烁重建。
   - **隐形模式 Alpha 底线**：`AppearanceMode::Stealth` 的空闲 `bAlpha` 必须保持 `>= 1`（当前为 `3`），`0` 会导致 Win32 分层窗口鼠标点击穿透到底层原生“显示桌面”按钮。
   - **触屏按下防卡死与图标所有权**：`WM_LBUTTONDOWN` 需同样注册 `TME_LEAVE`；`create_custom_tray_icon()` 返回 `(HICON, owned)`，切勿对后备共享系统图标 `IDI_APPLICATION` 调用 `DestroyIcon`；`set_autostart(true)` 必须用 `RegCreateKeyExW` 兼容新用户缺失 `Run` 键。

## 5. 常见边界场景与维护指南

### 场景 A：管理员权限窗口无法最小化（UIPI）
- 普通权限下 `ShowWindowAsync` 会返回 `FALSE`，窗口自动进入 `blocked_windows`，第二次点击可正常恢复同屏其他普通窗口。
- 若需连管理员窗口一起最小化，可通过任务计划程序配置高权限自启（并取消普通注册表自启）：
  `schtasks /create /tn "PerMonitorDesk" /tr "\"C:\路径\per-monitor-desk.exe\"" /sc onlogon /rl highest /f`

### 场景 B：特殊软件悬浮框被误收起或漏收起
- 运行 `cargo run` 点击对应屏幕右下角，根据终端打印的 `[DEBUG] [\\.\DISPLAYx] ... (class='...', title='...')`，在 `src/window_mgr.rs` 的 `is_shell_or_system_class_name()` 或 `enum_windows_proc()` 中增补规则，并同步在 `window_mgr::tests` 补充回归单测。

### 场景 C：自定义按钮热区尺寸、位置或视觉样式
- 热区像素计算位于 `src/monitor.rs::compute_button_rect()`，颜色与双边强调线绘制位于 `paint_corner_button()`。调整尺寸/位置算法后请同步更新 `monitor::tests::test_compute_button_rect_mixed_dpi_and_taskbar_cases`。

### 场景 D：新增 Win32 API 绑定或修改核心逻辑后的交付检查
1. 若在 `src/win32.rs` 新增 `#[repr(C)]` 结构体，务必在 `win32::tests::test_win32_struct_abi_layouts` 中补充 `size_of` / `align_of` 断言；
2. 保持二进制内部 `unsafe` 跨模块函数使用 `pub(crate)`（无需暴露给外部 crate，避免 `clippy::missing_safety_doc`）；
3. 交付前确保以下三条命令全部 **0 错误、0 警告**通过：
   ```powershell
   cargo test; cargo clippy --all-targets -- -D warnings; cargo build --release
   ```
