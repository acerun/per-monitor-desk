// Debug 模式 (`cargo run`) 保留控制台输出便于本地 AI 与开发者实时观察窗口过滤日志；
// Release 模式 (`cargo build --release`) 自动切换为纯 GUI 子系统，无黑框、极低内存后台运行。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod monitor;
mod tray;
mod win32;
mod window_mgr;

use core::cell::RefCell;
use core::ptr::{null, null_mut};
use config::{is_autostart_enabled, set_autostart, AppConfig, AppearanceMode};
use monitor::{
    create_buttons_for_monitors, enumerate_monitors, monitors_match_buttons,
    refresh_button_visual, register_button_class, sync_button_visibility_and_topmost,
    CornerButton,
};
use tray::{
    add_or_update_tray_icon, create_custom_tray_icon, remove_tray_icon, show_popup_menu,
    CMD_EXIT, CMD_MODE_STEALTH, CMD_MODE_SUBTLE, CMD_MODE_VISIBLE, CMD_REFRESH_MONITORS,
    CMD_TOGGLE_AUTOSTART, CMD_TOGGLE_AVOID_FULLSCREEN, CMD_TOGGLE_CURSOR_MON, CMD_TOGGLE_HOTKEY,
    CMD_WIDTH_12, CMD_WIDTH_18, CMD_WIDTH_28, CMD_WIDTH_8, WM_TRAYICON,
};
use win32::*;
use window_mgr::{
    monitor_has_fullscreen_app, monitor_has_stashed_windows, reconcile_unminimized_windows,
    toggle_monitor_desktop, MonitorWindowStack,
};

const CONTROLLER_CLASS: &str = "PerMonitorDesk_Controller_v1";
const SINGLE_INSTANCE_MUTEX: &str = "Local\\PerMonitorDesk_SingleInstance_v1";

const TIMER_GUARD_AND_SYNC: usize = 1;
const TIMER_DEBOUNCE_REBUILD: usize = 2;
const TIMER_SETTLE_CHECK: usize = 3;
const TIMER_ZORDER_FIXUP: usize = 4;
const TIMER_MINIMIZE_VERIFY: usize = 5;

const HOTKEY_ID_TOGGLE_CURRENT: INT = 1;

struct AppState {
    hinstance: HINSTANCE,
    controller_hwnd: HWND,
    tray_icon: HICON,
    tray_registered: bool,
    menu_open: bool,
    pending_top_fixups: Vec<(String, HWND)>,
    pending_verify_devices: Vec<String>,
    taskbar_created_msg: UINT,
    config: AppConfig,
    buttons: Vec<CornerButton>,
    stacks: Vec<MonitorWindowStack>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            hinstance: null_mut(),
            controller_hwnd: null_mut(),
            tray_icon: null_mut(),
            tray_registered: false,
            menu_open: false,
            pending_top_fixups: Vec::new(),
            pending_verify_devices: Vec::new(),
            taskbar_created_msg: 0,
            config: AppConfig::default(),
            buttons: Vec::new(),
            stacks: Vec::new(),
        }
    }
}

// 重要安全约定：
// 绝不在 `APP.with(|app| app.borrow_mut()...)` 闭包内部调用任何会同步触发 `WndProc` 重入的 Win32 API
// （如 CreateWindowExW / DestroyWindow / SetWindowPos / TrackPopupMenu / ShowWindow）。
// 先从闭包复制出所需句柄或快照，释放借用后再调用 Win32 API，最后回写状态。
thread_local! {
    static APP: RefCell<AppState> = RefCell::new(AppState::default());
}

fn main() {
    #[cfg(not(target_os = "windows"))]
    {
        eprintln!("per-monitor-desk 仅支持在 Windows 10/11 上编译与运行。");
        return;
    }

    #[cfg(target_os = "windows")]
    unsafe {
        run_app();
    }
}

#[cfg(target_os = "windows")]
unsafe fn run_app() {
    // 1. 单实例互斥锁：防止重复运行产生多个托盘图标或重叠角落按钮
    // 注意：若后台已有管理员权限实例运行，普通权限调用 CreateMutexW 会返回 NULL 且 GetLastError() == ERROR_ACCESS_DENIED
    let mutex_name = to_wide(SINGLE_INSTANCE_MUTEX);
    let mutex_handle = CreateMutexW(null(), TRUE, mutex_name.as_ptr());
    let mutex_err = GetLastError();
    if (!mutex_handle.is_null() && mutex_err == ERROR_ALREADY_EXISTS)
        || (mutex_handle.is_null() && mutex_err == ERROR_ACCESS_DENIED)
    {
        #[cfg(debug_assertions)]
        eprintln!("[INFO] per-monitor-desk 已在后台运行，本次启动自动退出。");
        if !mutex_handle.is_null() {
            let _ = CloseHandle(mutex_handle);
        }
        return;
    }

    // 2. 开启 Per-Monitor DPI Awareness V2（必须在创建任何窗口前调用，确保主副屏不同缩放比下像素坐标精确）
    let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

    let hinstance = GetModuleHandleW(null());
    if !register_controller_class(hinstance) || !register_button_class(hinstance) {
        if !mutex_handle.is_null() {
            let _ = CloseHandle(mutex_handle);
        }
        return;
    }

    // 3. 创建隐藏顶层控制器窗口（注意：不使用 HWND_MESSAGE，以便接收 WM_DISPLAYCHANGE / TaskbarCreated 等顶层广播消息）
    let cls_w = to_wide(CONTROLLER_CLASS);
    let title_w = to_wide("PerMonitorDeskController");
    let controller_hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW,
        cls_w.as_ptr(),
        title_w.as_ptr(),
        WS_POPUP,
        0,
        0,
        0,
        0,
        null_mut(),
        null_mut(),
        hinstance,
        null(),
    );
    if controller_hwnd.is_null() {
        if !mutex_handle.is_null() {
            let _ = CloseHandle(mutex_handle);
        }
        return;
    }

    let taskbar_created_msg = RegisterWindowMessageW(to_wide("TaskbarCreated").as_ptr());
    let (tray_icon, tray_icon_owned) = create_custom_tray_icon();
    let mut cfg = AppConfig::load();

    if cfg.hotkey_enabled && !apply_hotkey_setting(controller_hwnd, true) {
        #[cfg(debug_assertions)]
        eprintln!("[WARN] 启动时注册全局快捷键 Ctrl+Alt+D 失败（可能已被其他软件占用）。");
        cfg.hotkey_enabled = false;
    }

    APP.with(|app| {
        let mut st = app.borrow_mut();
        st.hinstance = hinstance;
        st.controller_hwnd = controller_hwnd;
        st.tray_icon = tray_icon;
        st.taskbar_created_msg = taskbar_created_msg;
        st.config = cfg;
    });

    // 4. 初始化所有显示器右下角按钮、托盘图标与守护同步定时器
    rebuild_all_monitor_buttons();
    let _ = SetTimer(controller_hwnd, TIMER_GUARD_AND_SYNC, 1500, None);

    #[cfg(debug_assertions)]
    eprintln!(
        "[INFO] per-monitor-desk 已启动 (Debug 控制台日志模式)。开机自启={}",
        is_autostart_enabled()
    );

    // 5. 原生阻塞式消息循环（空闲时零 CPU 占用）
    let mut msg = core::mem::zeroed::<MSG>();
    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        let _ = TranslateMessage(&msg);
        let _ = DispatchMessageW(&msg);
    }

    // 6. 退出清理（定时器、热键与托盘图标已在 WM_DESTROY 控制器窗口尚有效时提前清理；此处兜底处理其余句柄）
    if IsWindow(controller_hwnd) != FALSE {
        cleanup_controller_resources(controller_hwnd);
    }
    destroy_existing_buttons();
    if tray_icon_owned && !tray_icon.is_null() {
        let _ = DestroyIcon(tray_icon);
    }
    if !mutex_handle.is_null() {
        let _ = CloseHandle(mutex_handle);
    }
}

unsafe fn register_controller_class(hinstance: HINSTANCE) -> bool {
    let cls_w = to_wide(CONTROLLER_CLASS);
    let wc = WNDCLASSEXW {
        cbSize: core::mem::size_of::<WNDCLASSEXW>() as UINT,
        style: 0,
        lpfnWndProc: Some(controller_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: null_mut(),
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: cls_w.as_ptr(),
        hIconSm: null_mut(),
    };
    RegisterClassExW(&wc) != 0
}

unsafe fn cleanup_controller_resources(controller_hwnd: HWND) {
    let _ = KillTimer(controller_hwnd, TIMER_GUARD_AND_SYNC);
    let _ = KillTimer(controller_hwnd, TIMER_DEBOUNCE_REBUILD);
    let _ = KillTimer(controller_hwnd, TIMER_SETTLE_CHECK);
    let _ = KillTimer(controller_hwnd, TIMER_ZORDER_FIXUP);
    let _ = KillTimer(controller_hwnd, TIMER_MINIMIZE_VERIFY);
    let _ = UnregisterHotKey(controller_hwnd, HOTKEY_ID_TOGGLE_CURRENT);
    remove_tray_icon(controller_hwnd);
    APP.with(|app| {
        app.borrow_mut().tray_registered = false;
    });
}

unsafe fn apply_hotkey_setting(controller_hwnd: HWND, enable: bool) -> bool {
    let _ = UnregisterHotKey(controller_hwnd, HOTKEY_ID_TOGGLE_CURRENT);
    if enable {
        RegisterHotKey(
            controller_hwnd,
            HOTKEY_ID_TOGGLE_CURRENT,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            VK_D,
        ) != FALSE
    } else {
        true
    }
}

pub(crate) unsafe fn schedule_monitor_rebuild() {
    let controller_hwnd = APP.with(|app| app.borrow().controller_hwnd);
    if !controller_hwnd.is_null() && IsWindow(controller_hwnd) != FALSE {
        let _ = SetTimer(controller_hwnd, TIMER_DEBOUNCE_REBUILD, 250, None);
        let _ = SetTimer(controller_hwnd, TIMER_SETTLE_CHECK, 1500, None);
    }
}

unsafe fn destroy_existing_buttons() {
    let old_hwnds: Vec<HWND> = APP.with(|app| {
        let mut st = app.borrow_mut();
        st.buttons.drain(..).map(|b| b.hwnd).collect()
    });
    for hwnd in old_hwnds {
        if IsWindow(hwnd) != FALSE {
            let _ = DestroyWindow(hwnd);
        }
    }
}

/// 重新枚举所有显示器并重建右下角按钮（在启动、插拔副屏、修改分辨率/任务栏位置或调整按钮宽度后调用）
pub(crate) unsafe fn rebuild_all_monitor_buttons() {
    destroy_existing_buttons();

    let (hinstance, controller_hwnd, tray_icon, tray_registered, cfg) = APP.with(|app| {
        let st = app.borrow();
        (
            st.hinstance,
            st.controller_hwnd,
            st.tray_icon,
            st.tray_registered,
            st.config,
        )
    });

    let excluded_base: Vec<HWND> = if controller_hwnd.is_null() {
        Vec::new()
    } else {
        vec![controller_hwnd]
    };
    let monitors = enumerate_monitors();
    let new_buttons = create_buttons_for_monitors(
        hinstance,
        &monitors,
        &cfg,
        |dev| APP.with(|app| monitor_has_stashed_windows(&app.borrow().stacks, dev)),
        |mon| monitor_has_fullscreen_app(mon.rc_monitor, &excluded_base),
    );
    let count = new_buttons.len();

    let reg_ok = add_or_update_tray_icon(controller_hwnd, tray_icon, count, tray_registered);

    APP.with(|app| {
        let mut st = app.borrow_mut();
        st.buttons = new_buttons;
        st.tray_registered = reg_ok;
    });

    // 同步一次全屏避让状态
    periodic_guard_and_state_sync();
}

/// 轻量周期守护（每 1.5s 执行一次，耗时微秒级）：
/// 1. 若开机自启极早期托盘尚未就绪，自动补注册托盘图标；
/// 2. 同步用户手动从任务栏恢复窗口后的翠绿色暂存指示状态；
/// 3. 检测每块屏幕是否有全屏视频/游戏覆盖（动态避让或重申置顶高于任务栏）。
unsafe fn periodic_guard_and_state_sync() {
    let (menu_open, controller_hwnd, tray_icon, tray_registered, cfg, buttons_snap, excluded) =
        APP.with(|app| {
            let st = app.borrow();
            (
                st.menu_open,
                st.controller_hwnd,
                st.tray_icon,
                st.tray_registered,
                st.config,
                st.buttons.clone(),
                collect_excluded_hwnds(&st),
            )
        });

    // 弹出菜单打开期间不改动 TOPMOST Z-order，防止打断模态菜单
    if menu_open {
        return;
    }

    if !tray_registered && !controller_hwnd.is_null() {
        let ok = add_or_update_tray_icon(controller_hwnd, tray_icon, buttons_snap.len(), false);
        if ok {
            APP.with(|app| app.borrow_mut().tray_registered = true);
        }
    }

    for old_btn in buttons_snap {
        let actual_stashed =
            APP.with(|app| monitor_has_stashed_windows(&app.borrow().stacks, &old_btn.device_name));
        let should_hide =
            cfg.avoid_fullscreen && monitor_has_fullscreen_app(old_btn.rc_monitor, &excluded);

        let stashed_changed = actual_stashed != old_btn.has_stashed;
        let hide_changed = should_hide != old_btn.hidden_for_fullscreen;

        if stashed_changed || hide_changed {
            let mut updated_copy: Option<CornerButton> = None;
            APP.with(|app| {
                let mut st = app.borrow_mut();
                if let Some(b) = st.buttons.iter_mut().find(|x| x.hwnd == old_btn.hwnd) {
                    b.has_stashed = actual_stashed;
                    b.hidden_for_fullscreen = should_hide;
                    updated_copy = Some(b.clone());
                }
            });
            if stashed_changed {
                if let Some(ref b) = updated_copy {
                    refresh_button_visual(b, cfg.appearance);
                }
            }
        }

        // 若正处于全屏隐藏状态且未变化，则不重复调用 ShowWindow/SetWindowPos，零打扰全屏应用
        if !(should_hide && old_btn.hidden_for_fullscreen) {
            sync_button_visibility_and_topmost(
                old_btn.hwnd,
                old_btn.hidden_for_fullscreen,
                should_hide,
            );
        }
    }
}

/// 控制器隐藏主窗口消息处理
unsafe extern "system" fn controller_wnd_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_created = APP.with(|app| app.borrow().taskbar_created_msg);
    if taskbar_created != 0 && msg == taskbar_created {
        // Explorer.exe 崩溃重启后自动恢复托盘图标并校准角落按钮
        let (icon, count) = APP.with(|app| {
            let mut st = app.borrow_mut();
            st.tray_registered = false;
            (st.tray_icon, st.buttons.len())
        });
        let ok = add_or_update_tray_icon(hwnd, icon, count, false);
        APP.with(|app| app.borrow_mut().tray_registered = ok);
        let _ = SetTimer(hwnd, TIMER_DEBOUNCE_REBUILD, 500, None);
        let _ = SetTimer(hwnd, TIMER_SETTLE_CHECK, 1600, None);
        return 0;
    }

    match msg {
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            // 防抖 250ms 后重排角落按钮，并在 1500ms 后做二次工作区校验（兼容 Win11 任务栏慢速伸缩动画）
            let _ = SetTimer(hwnd, TIMER_DEBOUNCE_REBUILD, 250, None);
            let _ = SetTimer(hwnd, TIMER_SETTLE_CHECK, 1500, None);
            0
        }
        WM_SETTINGCHANGE => {
            // 仅触发轻量几何/DPI 校验，避免主题/环境变量等无关广播引发不必要的窗口销毁重建
            let _ = SetTimer(hwnd, TIMER_SETTLE_CHECK, 350, None);
            0
        }
        WM_TIMER => {
            match wparam {
                TIMER_GUARD_AND_SYNC => {
                    periodic_guard_and_state_sync();
                }
                TIMER_DEBOUNCE_REBUILD => {
                    let _ = KillTimer(hwnd, TIMER_DEBOUNCE_REBUILD);
                    rebuild_all_monitor_buttons();
                }
                TIMER_SETTLE_CHECK => {
                    let _ = KillTimer(hwnd, TIMER_SETTLE_CHECK);
                    let latest = enumerate_monitors();
                    let matches = APP.with(|app| {
                        let st = app.borrow();
                        monitors_match_buttons(&latest, &st.buttons, st.config.button_width_dp)
                    });
                    if !matches {
                        rebuild_all_monitor_buttons();
                    }
                }
                TIMER_ZORDER_FIXUP => {
                    let _ = KillTimer(hwnd, TIMER_ZORDER_FIXUP);
                    let fixups = APP.with(|app| {
                        core::mem::take(&mut app.borrow_mut().pending_top_fixups)
                    });
                    for (_, top_w) in fixups {
                        if !top_w.is_null() && IsWindow(top_w) != FALSE && IsIconic(top_w) == FALSE
                        {
                            let _ = SetWindowPos(
                                top_w,
                                HWND_TOP,
                                0,
                                0,
                                0,
                                0,
                                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                            );
                        }
                    }
                }
                TIMER_MINIMIZE_VERIFY => {
                    let _ = KillTimer(hwnd, TIMER_MINIMIZE_VERIFY);
                    let devices = APP.with(|app| {
                        core::mem::take(&mut app.borrow_mut().pending_verify_devices)
                    });
                    let mut to_refresh: Vec<(CornerButton, AppearanceMode)> = Vec::new();
                    APP.with(|app| {
                        let mut st = app.borrow_mut();
                        let mode = st.config.appearance;
                        for dev in &devices {
                            if reconcile_unminimized_windows(&mut st.stacks, dev) {
                                let actual_stashed =
                                    monitor_has_stashed_windows(&st.stacks, dev);
                                if let Some(btn) =
                                    st.buttons.iter_mut().find(|b| b.device_name == *dev)
                                {
                                    if btn.has_stashed != actual_stashed {
                                        btn.has_stashed = actual_stashed;
                                        to_refresh.push((btn.clone(), mode));
                                    }
                                }
                            }
                        }
                    });
                    for (btn, mode) in to_refresh {
                        refresh_button_visual(&btn, mode);
                    }
                }
                _ => {}
            }
            0
        }
        WM_HOTKEY => {
            if wparam as INT == HOTKEY_ID_TOGGLE_CURRENT {
                toggle_monitor_at_cursor();
            }
            0
        }
        WM_TRAYICON => {
            let event = (lparam as u32) & 0xFFFF;
            match event {
                WM_LBUTTONUP => {
                    toggle_monitor_at_cursor();
                }
                WM_RBUTTONUP => {
                    open_shared_context_menu();
                }
                _ => {}
            }
            0
        }
        WM_DESTROY => {
            cleanup_controller_resources(hwnd);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// === 供 monitor.rs 与 tray.rs 调用的无重入冲突状态接口 ===

pub fn set_button_hover(btn_hwnd: HWND, hovered: bool) -> bool {
    let mut changed_btn: Option<(CornerButton, AppearanceMode)> = None;
    let mut became_hovered = false;

    APP.with(|app| {
        let mut st = app.borrow_mut();
        let mode = st.config.appearance;
        if let Some(btn) = st.buttons.iter_mut().find(|b| b.hwnd == btn_hwnd) {
            if btn.hovered != hovered {
                btn.hovered = hovered;
                if !hovered {
                    btn.pressed = false;
                }
                became_hovered = hovered;
                changed_btn = Some((btn.clone(), mode));
            }
        }
    });

    if let Some((btn, mode)) = changed_btn {
        unsafe {
            refresh_button_visual(&btn, mode);
        }
    }
    became_hovered
}

pub fn set_button_pressed(btn_hwnd: HWND, pressed: bool) {
    let mut changed_btn: Option<(CornerButton, AppearanceMode)> = None;
    APP.with(|app| {
        let mut st = app.borrow_mut();
        let mode = st.config.appearance;
        if let Some(btn) = st.buttons.iter_mut().find(|b| b.hwnd == btn_hwnd) {
            if btn.pressed != pressed {
                btn.pressed = pressed;
                changed_btn = Some((btn.clone(), mode));
            }
        }
    });

    if let Some((btn, mode)) = changed_btn {
        unsafe {
            refresh_button_visual(&btn, mode);
        }
    }
}

pub fn take_button_pressed(btn_hwnd: HWND) -> bool {
    let mut was_pressed = false;
    let mut changed_btn: Option<(CornerButton, AppearanceMode)> = None;
    APP.with(|app| {
        let mut st = app.borrow_mut();
        let mode = st.config.appearance;
        if let Some(btn) = st.buttons.iter_mut().find(|b| b.hwnd == btn_hwnd) {
            if btn.pressed {
                was_pressed = true;
                btn.pressed = false;
                changed_btn = Some((btn.clone(), mode));
            }
        }
    });

    if let Some((btn, mode)) = changed_btn {
        unsafe {
            refresh_button_visual(&btn, mode);
        }
    }
    was_pressed
}

pub fn get_button_paint_state(btn_hwnd: HWND) -> (bool, bool, bool) {
    APP.with(|app| {
        let st = app.borrow();
        st.buttons
            .iter()
            .find(|b| b.hwnd == btn_hwnd)
            .map(|b| (b.hovered, b.pressed, b.has_stashed))
            .unwrap_or((false, false, false))
    })
}

/// 点击某块屏幕右下角按钮时触发该屏幕独立的最小化/恢复
pub fn on_corner_button_clicked(btn_hwnd: HWND) {
    let target = APP.with(|app| {
        let st = app.borrow();
        let excluded = collect_excluded_hwnds(&st);
        st.buttons
            .iter()
            .find(|b| b.hwnd == btn_hwnd)
            .map(|b| (b.hmonitor, b.device_name.clone(), excluded))
    });

    if let Some((hmonitor, device_name, excluded)) = target {
        execute_toggle_for_monitor(hmonitor, &device_name, &excluded);
    }
}

/// 切换当前鼠标指针所在显示器的桌面状态
pub(crate) unsafe fn toggle_monitor_at_cursor() {
    let mut pt = POINT::default();
    if GetCursorPos(&mut pt) == FALSE {
        return;
    }
    let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
    if hmon.is_null() {
        return;
    }

    let (known_dev, excluded) = APP.with(|app| {
        let st = app.borrow();
        let excluded = collect_excluded_hwnds(&st);
        let dev = st
            .buttons
            .iter()
            .find(|b| b.hmonitor == hmon)
            .map(|b| b.device_name.clone());
        (dev, excluded)
    });

    let dev = known_dev.unwrap_or_else(|| {
        let mut mi = MONITORINFOEXW {
            cbSize: core::mem::size_of::<MONITORINFOEXW>() as DWORD,
            rcMonitor: RECT::default(),
            rcWork: RECT::default(),
            dwFlags: 0,
            szDevice: [0u16; 32],
        };
        if GetMonitorInfoW(hmon, &mut mi) != FALSE {
            let name = from_wide_nul(&mi.szDevice);
            if !name.is_empty() {
                return name;
            }
        }
        format!("HMON_{:p}", hmon)
    });

    execute_toggle_for_monitor(hmon, &dev, &excluded);
}

fn execute_toggle_for_monitor(hmonitor: HMONITOR, device_name: &str, excluded: &[HWND]) {
    // 移出 stacks 以避免在 ShowWindowAsync 期间持有 APP 借用
    let mut stacks = APP.with(|app| core::mem::take(&mut app.borrow_mut().stacks));

    let outcome = toggle_monitor_desktop(hmonitor, device_name, excluded, &mut stacks);

    let mut updated_btn: Option<(CornerButton, AppearanceMode)> = None;
    let mut controller_for_zorder: HWND = null_mut();
    let mut controller_for_verify: HWND = null_mut();

    APP.with(|app| {
        let mut st = app.borrow_mut();
        st.stacks = stacks;
        let mode = st.config.appearance;
        if let Some(btn) = st.buttons.iter_mut().find(|b| b.device_name == device_name) {
            btn.has_stashed = outcome.has_stashed;
            updated_btn = Some((btn.clone(), mode));
        }

        // 先清除本屏旧的待校准项，避免刚恢复后紧接着最小化时被延迟定时器误抬高
        st.pending_top_fixups.retain(|(dev, _)| dev != device_name);

        if !outcome.top_restored_hwnd.is_null() {
            st.pending_verify_devices.retain(|dev| dev != device_name);
            st.pending_top_fixups
                .push((device_name.to_string(), outcome.top_restored_hwnd));
            controller_for_zorder = st.controller_hwnd;
        } else if outcome.minimized_count > 0 {
            if !st.pending_verify_devices.iter().any(|dev| dev == device_name) {
                st.pending_verify_devices.push(device_name.to_string());
            }
            controller_for_verify = st.controller_hwnd;
        }
    });

    if let Some((btn, mode)) = updated_btn {
        unsafe {
            refresh_button_visual(&btn, mode);
        }
    }

    // 延迟 90ms 校准原顶层窗口 Z-order（应对大型最大化窗口比轻量小浮窗慢几十毫秒完成恢复的竞态）
    if !controller_for_zorder.is_null() {
        unsafe {
            let _ = SetTimer(controller_for_zorder, TIMER_ZORDER_FIXUP, 90, None);
        }
    }

    // 延迟 250ms 核验是否所有普通权限窗口均已真正进入最小化态，隔离拒最小化/卡死窗口
    if !controller_for_verify.is_null() {
        unsafe {
            let _ = SetTimer(controller_for_verify, TIMER_MINIMIZE_VERIFY, 250, None);
        }
    }

    #[cfg(debug_assertions)]
    eprintln!(
        "[INFO] [{}] 切换完成: minimized={}, restored={}, blocked={}, has_stashed={}",
        device_name,
        outcome.minimized_count,
        outcome.restored_count,
        outcome.blocked_count,
        outcome.has_stashed
    );
}

fn collect_excluded_hwnds(st: &AppState) -> Vec<HWND> {
    let mut v = Vec::with_capacity(st.buttons.len() + 1);
    if !st.controller_hwnd.is_null() {
        v.push(st.controller_hwnd);
    }
    for b in &st.buttons {
        v.push(b.hwnd);
    }
    v
}

/// 打开托盘与角落按钮共用的右键配置菜单（带重入保护）
pub(crate) unsafe fn open_shared_context_menu() {
    let maybe_ctx = APP.with(|app| {
        let mut st = app.borrow_mut();
        if st.menu_open {
            None
        } else {
            st.menu_open = true;
            Some((st.controller_hwnd, st.config, st.buttons.len()))
        }
    });

    let (controller_hwnd, cfg, mon_count) = match maybe_ctx {
        Some(v) => v,
        None => return,
    };

    let cmd = show_popup_menu(controller_hwnd, &cfg, mon_count);

    APP.with(|app| {
        app.borrow_mut().menu_open = false;
    });

    if cmd == 0 {
        return;
    }

    match cmd {
        CMD_TOGGLE_CURSOR_MON => {
            toggle_monitor_at_cursor();
        }
        CMD_MODE_SUBTLE | CMD_MODE_STEALTH | CMD_MODE_VISIBLE => {
            let new_mode = match cmd {
                CMD_MODE_STEALTH => AppearanceMode::Stealth,
                CMD_MODE_VISIBLE => AppearanceMode::AlwaysVisible,
                _ => AppearanceMode::Subtle,
            };
            let buttons_snapshot = APP.with(|app| {
                let mut st = app.borrow_mut();
                st.config.appearance = new_mode;
                st.config.save();
                st.buttons.clone()
            });
            for btn in &buttons_snapshot {
                refresh_button_visual(btn, new_mode);
            }
        }
        CMD_WIDTH_8 | CMD_WIDTH_12 | CMD_WIDTH_18 | CMD_WIDTH_28 => {
            let new_w = match cmd {
                CMD_WIDTH_8 => 8,
                CMD_WIDTH_18 => 18,
                CMD_WIDTH_28 => 28,
                _ => 12,
            };
            APP.with(|app| {
                let mut st = app.borrow_mut();
                st.config.button_width_dp = new_w;
                st.config.save();
            });
            rebuild_all_monitor_buttons();
        }
        CMD_TOGGLE_AVOID_FULLSCREEN => {
            APP.with(|app| {
                let mut st = app.borrow_mut();
                st.config.avoid_fullscreen = !st.config.avoid_fullscreen;
                st.config.save();
            });
            periodic_guard_and_state_sync();
        }
        CMD_TOGGLE_HOTKEY => {
            let want_hk = APP.with(|app| !app.borrow().config.hotkey_enabled);
            let applied = apply_hotkey_setting(controller_hwnd, want_hk);
            let final_hk = if want_hk && !applied {
                #[cfg(debug_assertions)]
                eprintln!("[WARN] 注册全局快捷键 Ctrl+Alt+D 失败（可能已被其他软件占用），已保持关闭。");
                false
            } else {
                want_hk
            };
            APP.with(|app| {
                let mut st = app.borrow_mut();
                st.config.hotkey_enabled = final_hk;
                st.config.save();
            });
        }
        CMD_TOGGLE_AUTOSTART => {
            let currently_on = is_autostart_enabled();
            let _ = set_autostart(!currently_on);
        }
        CMD_REFRESH_MONITORS => {
            rebuild_all_monitor_buttons();
        }
        CMD_EXIT => {
            let _ = DestroyWindow(controller_hwnd);
        }
        _ => {}
    }
}
