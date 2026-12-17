//! 窗口枚举、过滤（虚拟桌面 / DWM Cloaked / Shell 系统窗口）与按显示器独立最小化/恢复状态机。

use core::ffi::c_void;
use core::ptr::null_mut;
use crate::win32::*;

#[derive(Copy, Clone, Debug)]
pub struct SavedWindow {
    pub hwnd: HWND,
    pub was_maximized: bool,
}

/// 单块显示器的窗口状态栈（按设备名如 `\\.\DISPLAY1` 索引，跨分辨率/句柄刷新仍稳定保留）
pub struct MonitorWindowStack {
    pub device_name: String,
    /// 上一次由本屏按钮成功发出最小化指令的窗口列表（按 Z-order 从顶到底排列，index 0 为原最顶层活动窗口）
    pub saved_windows: Vec<SavedWindow>,
    /// 上一次点击时因 UIPI（管理员权限隔离）拒绝最小化的窗口句柄，避免第二次点击卡死在恢复前
    pub blocked_windows: Vec<HWND>,
}

pub struct ToggleOutcome {
    pub minimized_count: usize,
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    pub restored_count: usize,
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    pub blocked_count: usize,
    pub has_stashed: bool,
    /// 若本次执行了恢复，返回原先位于该屏最顶层的窗口句柄（用于延迟 Z-order 兜底校准）
    pub top_restored_hwnd: HWND,
}

struct EnumCtx<'a> {
    target_monitor: HMONITOR,
    excluded_hwnds: &'a [HWND],
    out_windows: Vec<HWND>,
}

struct FullscreenCheckCtx<'a> {
    mon_rect: RECT,
    excluded_hwnds: &'a [HWND],
    found_fullscreen: bool,
}

/// 查询指定显示器当前是否有暂存待恢复的最小化窗口（用于按钮指示条翠绿色状态提示）
pub fn monitor_has_stashed_windows(stacks: &[MonitorWindowStack], device_name: &str) -> bool {
    if let Some(st) = stacks.iter().find(|s| s.device_name == device_name) {
        st.saved_windows
            .iter()
            .any(|s| unsafe { IsWindow(s.hwnd) != FALSE && IsIconic(s.hwnd) != FALSE })
    } else {
        false
    }
}

/// 在最小化指令发出短暂延迟后，检查是否有普通权限窗口拒不响应最小化（如钉在桌面的无边框组件或卡死窗口）。
/// 将仍可见且未最小化的句柄从 `saved_windows` 移入 `blocked_windows`，避免第二次点击时覆盖并丢失已收起的窗口栈。
pub fn reconcile_unminimized_windows(
    stacks: &mut [MonitorWindowStack],
    device_name: &str,
) -> bool {
    let stack = match stacks.iter_mut().find(|s| s.device_name == device_name) {
        Some(s) => s,
        None => return false,
    };
    let mut stubborn = Vec::new();
    let before_len = stack.saved_windows.len();
    stack.saved_windows.retain(|item| unsafe {
        if IsWindow(item.hwnd) == FALSE {
            return false;
        }
        if IsWindowVisible(item.hwnd) != FALSE && IsIconic(item.hwnd) == FALSE {
            stubborn.push(item.hwnd);
            false
        } else {
            true
        }
    });
    let removed = stack.saved_windows.len() != before_len;
    for hwnd in stubborn {
        if !stack.blocked_windows.contains(&hwnd) {
            #[cfg(debug_assertions)]
            eprintln!(
                "[WARN]  [{}] 窗口未响应最小化，转入忽略列表防阻塞恢复: {:?} ({})",
                device_name,
                hwnd,
                debug_window_desc(hwnd)
            );
            stack.blocked_windows.push(hwnd);
        }
    }
    removed
}

/// 纯逻辑判断单个窗口是否属于应触发全屏避让的真全屏应用窗口。
pub(crate) fn is_fullscreen_candidate(
    style: DWORD,
    ex_style: DWORD,
    win_rc: RECT,
    mon_rc: RECT,
) -> bool {
    if mon_rc.width() <= 0 || mon_rc.height() <= 0 {
        return false;
    }
    // 普通最大化应用同时带有 WS_BORDER | WS_DLGFRAME (= WS_CAPTION)，保留角落按钮；
    // 仅无标题栏的真全屏应用（包括仅含 WS_BORDER 或 WS_DLGFRAME 的无边框全屏窗口）才触发自动避让。
    if (style & WS_CAPTION) == WS_CAPTION {
        return false;
    }
    // 过滤穿透层与非应用型浮层（如 GeForce/Discord/PowerToys 屏幕 HUD、护眼遮罩等），防止空桌面误藏按钮
    if (ex_style & WS_EX_TRANSPARENT) != 0 {
        return false;
    }
    if (ex_style & WS_EX_APPWINDOW) == 0
        && ((ex_style & WS_EX_TOOLWINDOW) != 0 || (ex_style & WS_EX_NOACTIVATE) != 0)
    {
        return false;
    }
    win_rc.left <= mon_rc.left
        && win_rc.top <= mon_rc.top
        && win_rc.right >= mon_rc.right
        && win_rc.bottom >= mon_rc.bottom
}

/// 检测目标显示器上是否正有全屏无边框窗口覆盖（如 F11 浏览器全屏视频、PPT 放映、全屏游戏、跨屏全景全屏）
/// 注意：普通带标题栏 (`WS_CAPTION`) 的最大化窗口即使配合自动隐藏任务栏覆盖全屏，也不会误判为全屏视频/游戏。
pub fn monitor_has_fullscreen_app(mon_rect: RECT, excluded_hwnds: &[HWND]) -> bool {
    let mut ctx = FullscreenCheckCtx {
        mon_rect,
        excluded_hwnds,
        found_fullscreen: false,
    };
    unsafe {
        let ptr = (&mut ctx as *mut FullscreenCheckCtx) as LPARAM;
        let _ = EnumWindows(Some(fullscreen_enum_proc), ptr);
    }
    ctx.found_fullscreen
}

unsafe extern "system" fn fullscreen_enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam as *mut FullscreenCheckCtx);

    if ctx.excluded_hwnds.contains(&hwnd) {
        return TRUE;
    }
    if IsWindowVisible(hwnd) == FALSE || IsIconic(hwnd) != FALSE {
        return TRUE;
    }

    let mut rc = RECT::default();
    if GetWindowRect(hwnd, &mut rc) == FALSE {
        return TRUE;
    }
    let style = GetWindowLongW(hwnd, GWL_STYLE) as DWORD;
    let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as DWORD;
    if !is_fullscreen_candidate(style, ex_style, rc, ctx.mon_rect) {
        return TRUE;
    }
    if is_window_cloaked(hwnd) || is_shell_or_system_class(hwnd) {
        return TRUE;
    }

    ctx.found_fullscreen = true;
    FALSE // 已找到，提前终止遍历
}

#[inline]
pub(crate) fn should_minimize_action(
    active_count: usize,
    has_minimizable_active: bool,
    restorable_count: usize,
) -> bool {
    active_count > 0 && (has_minimizable_active || restorable_count == 0)
}

pub(crate) fn deduplicate_across_stacks(
    stacks: &mut [MonitorWindowStack],
    target_idx: usize,
    newly_saved: &[SavedWindow],
) {
    for (idx, other_stack) in stacks.iter_mut().enumerate() {
        if idx != target_idx {
            other_stack
                .saved_windows
                .retain(|item| !newly_saved.iter().any(|nw| nw.hwnd == item.hwnd));
        }
    }
}

/// 切换指定显示器上的窗口状态：有普通可见窗口则全部最小化；否则按原 Z-order 逆序恢复上次最小化的窗口
pub fn toggle_monitor_desktop(
    target_monitor: HMONITOR,
    device_name: &str,
    excluded_hwnds: &[HWND],
    stacks: &mut Vec<MonitorWindowStack>,
) -> ToggleOutcome {
    let active_windows = collect_active_windows(target_monitor, excluded_hwnds);

    let stack_idx = match stacks.iter().position(|s| s.device_name == device_name) {
        Some(i) => i,
        None => {
            stacks.push(MonitorWindowStack {
                device_name: device_name.to_string(),
                saved_windows: Vec::new(),
                blocked_windows: Vec::new(),
            });
            stacks.len() - 1
        }
    };

    // 先利用不可变/可变借用读取当前栈的待恢复列表与阻塞判断
    let (restorable, has_minimizable_active) = {
        let stack = &stacks[stack_idx];
        let rest: Vec<SavedWindow> = stack
            .saved_windows
            .iter()
            .copied()
            .filter(|s| unsafe { IsWindow(s.hwnd) != FALSE && IsIconic(s.hwnd) != FALSE })
            .collect();
        let has_min = active_windows
            .iter()
            .any(|w| !stack.blocked_windows.contains(w));
        (rest, has_min)
    };

    if should_minimize_action(active_windows.len(), has_minimizable_active, restorable.len()) {
        // === 执行最小化当前显示器窗口 ===
        // 焦点保护优化：对于非当前前台焦点的窗口，使用 `SW_SHOWMINNOACTIVE` 静默最小化，
        // 既避免多个窗口逐个最小化时的焦点闪烁跳跃，又保证点击副屏按钮时绝不打断主屏正在输入代码的焦点！
        let fg_hwnd = unsafe { GetForegroundWindow() };
        let mut fg_target: Option<SavedWindow> = None;

        let mut newly_saved = Vec::with_capacity(active_windows.len());
        let mut newly_blocked = Vec::new();

        for hwnd in active_windows {
            let was_maximized =
                unsafe { ((GetWindowLongW(hwnd, GWL_STYLE) as DWORD) & WS_MAXIMIZE) != 0 };

            if hwnd == fg_hwnd {
                // 若前台焦点窗口恰好在本屏上，留到循环末尾用 SW_MINIMIZE 收起以干净释放前台焦点
                fg_target = Some(SavedWindow {
                    hwnd,
                    was_maximized,
                });
                newly_saved.push(SavedWindow {
                    hwnd,
                    was_maximized,
                });
                continue;
            }

            let ok = unsafe { ShowWindowAsync(hwnd, SW_SHOWMINNOACTIVE) != FALSE };
            if ok {
                #[cfg(debug_assertions)]
                eprintln!(
                    "[DEBUG] [{}] 静默最小化窗口: {:?} (max={}, {})",
                    device_name,
                    hwnd,
                    was_maximized,
                    debug_window_desc(hwnd)
                );
                newly_saved.push(SavedWindow {
                    hwnd,
                    was_maximized,
                });
            } else {
                #[cfg(debug_assertions)]
                eprintln!(
                    "[WARN]  [{}] 无法最小化 (可能受 UIPI 管理员权限保护): {:?} ({})",
                    device_name,
                    hwnd,
                    debug_window_desc(hwnd)
                );
                newly_blocked.push(hwnd);
            }
        }

        // 最后处理本屏上的前台焦点窗口（若存在）
        if let Some(fg_item) = fg_target {
            let ok = unsafe { ShowWindowAsync(fg_item.hwnd, SW_MINIMIZE) != FALSE };
            if ok {
                #[cfg(debug_assertions)]
                eprintln!(
                    "[DEBUG] [{}] 最小化前台窗口: {:?} (max={}, {})",
                    device_name,
                    fg_item.hwnd,
                    fg_item.was_maximized,
                    debug_window_desc(fg_item.hwnd)
                );
            } else {
                #[cfg(debug_assertions)]
                eprintln!(
                    "[WARN]  [{}] 无法最小化前台窗口 (UIPI): {:?} ({})",
                    device_name,
                    fg_item.hwnd,
                    debug_window_desc(fg_item.hwnd)
                );
                newly_saved.retain(|x| x.hwnd != fg_item.hwnd);
                newly_blocked.push(fg_item.hwnd);
            }
        }

        let minimized_count = newly_saved.len();
        let blocked_count = newly_blocked.len();

        if minimized_count > 0 {
            // 跨屏去重：如果某个窗口此前曾被其他显示器记录过、后来被用户拖到了本屏，从其他屏栈中移除它
            deduplicate_across_stacks(stacks, stack_idx, &newly_saved);
            stacks[stack_idx].saved_windows = newly_saved;
        } else {
            // 本次未能成功最小化新窗口时，清理已手动恢复/关闭的失效暂存记录，避免指示条误显翠绿色
            stacks[stack_idx].saved_windows = restorable;
        }
        stacks[stack_idx].blocked_windows = newly_blocked;

        ToggleOutcome {
            minimized_count,
            restored_count: 0,
            blocked_count,
            has_stashed: !stacks[stack_idx].saved_windows.is_empty(),
            top_restored_hwnd: null_mut(),
        }
    } else {
        // === 执行恢复当前显示器上次最小化的窗口 ===
        // Z-order 稳定恢复策略：
        // - restorable[0] 是原先最顶层窗口，其余是底层背景窗口。
        // - 按从底到顶（rev）遍历：非最大化的背景窗口使用 `SW_SHOWNOACTIVATE` 无激活恢复，
        //   防止响应较慢的大型软件（如 Java/Electron/EDA）晚唤醒时抢占顶层盖住小窗口；
        // - 原先已最大化的窗口和最顶层窗口 restorable[0] 使用 `SW_RESTORE` 还原最大化/激活状态。
        let total = restorable.len();
        let mut restored_count = 0usize;
        let mut top_restored: HWND = null_mut();

        for (rev_i, item) in restorable.iter().rev().enumerate() {
            let is_topmost_target = rev_i + 1 == total;
            let cmd = if is_topmost_target || item.was_maximized {
                SW_RESTORE
            } else {
                SW_SHOWNOACTIVATE
            };

            let ok = unsafe { ShowWindowAsync(item.hwnd, cmd) != FALSE };
            if ok {
                #[cfg(debug_assertions)]
                eprintln!(
                    "[DEBUG] [{}] 恢复窗口: {:?} (top={}, max={}, {})",
                    device_name,
                    item.hwnd,
                    is_topmost_target,
                    item.was_maximized,
                    debug_window_desc(item.hwnd)
                );
                restored_count += 1;
                // 按从底到顶顺序更新：即使原最顶层窗口已关闭，也能平滑回退到实际恢复的最高层窗口
                top_restored = item.hwnd;
            }
        }

        let stack = &mut stacks[stack_idx];
        stack.saved_windows.clear();
        stack.blocked_windows.clear();

        ToggleOutcome {
            minimized_count: 0,
            restored_count,
            blocked_count: 0,
            has_stashed: false,
            top_restored_hwnd: top_restored,
        }
    }
}

/// 枚举当前显示器上所有正常可见、未最小化的用户窗口（保持 Z-order 从顶到底）
fn collect_active_windows(target_monitor: HMONITOR, excluded_hwnds: &[HWND]) -> Vec<HWND> {
    let mut ctx = EnumCtx {
        target_monitor,
        excluded_hwnds,
        out_windows: Vec::with_capacity(16),
    };
    unsafe {
        let ptr = (&mut ctx as *mut EnumCtx) as LPARAM;
        let _ = EnumWindows(Some(enum_windows_proc), ptr);
    }
    ctx.out_windows
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam as *mut EnumCtx);

    if ctx.excluded_hwnds.contains(&hwnd) {
        return TRUE;
    }

    // 1. 必须可见且当前未最小化
    if IsWindowVisible(hwnd) == FALSE || IsIconic(hwnd) != FALSE {
        return TRUE;
    }

    // 2. 必须归属于目标显示器（使用 MONITOR_DEFAULTTONULL 过滤完全离屏的 (-32000,-32000) 幽灵窗口）
    let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL);
    if mon != ctx.target_monitor {
        return TRUE;
    }

    // 3. 过滤扩展样式与同屏附属子窗口
    let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as DWORD;
    let is_app_window = (ex_style & WS_EX_APPWINDOW) != 0;
    if !is_app_window {
        if (ex_style & WS_EX_TOOLWINDOW) != 0 || (ex_style & WS_EX_NOACTIVATE) != 0 {
            return TRUE;
        }
        // 仅当 Owner 窗口真实可见、非 0x0 隐藏宿主（规避 Delphi/WinForms 0x0 TApplication 宿主陷阱）、
        // 位于【同一块显示器】上且本身符合可最小化条件时才跳过（此时最小化同屏 Owner 会自动收起该附属对话框；
        // 若 Owner 在另一块屏或属于不可最小化宿主，则单独最小化本窗口）
        let owner = GetWindow(hwnd, GW_OWNER);
        if is_owner_minimizable_on_monitor(owner, ctx.target_monitor, ctx.excluded_hwnds) {
            return TRUE;
        }
    }

    // 4. 过滤 DWM Cloaked 窗口（如其他虚拟桌面上的窗口、后台挂起的 UWP 宿主窗口）
    if is_window_cloaked(hwnd) {
        return TRUE;
    }

    // 5. 过滤 0x0 或 1x1 隐藏辅助窗口
    let mut rc = RECT::default();
    if GetWindowRect(hwnd, &mut rc) == FALSE || rc.width() <= 1 || rc.height() <= 1 {
        return TRUE;
    }

    // 6. 过滤桌面、主副屏任务栏（Shell_TrayWnd / Shell_SecondaryTrayWnd）、弹出菜单、Alt+Tab 及 Shell 组件
    if is_shell_or_system_class(hwnd) {
        return TRUE;
    }

    ctx.out_windows.push(hwnd);
    TRUE
}

unsafe fn is_owner_minimizable_on_monitor(
    owner: HWND,
    target_monitor: HMONITOR,
    excluded_hwnds: &[HWND],
) -> bool {
    if owner.is_null() || excluded_hwnds.contains(&owner) {
        return false;
    }
    if IsWindowVisible(owner) == FALSE || IsIconic(owner) != FALSE {
        return false;
    }
    if MonitorFromWindow(owner, MONITOR_DEFAULTTONULL) != target_monitor {
        return false;
    }
    let owner_ex = GetWindowLongW(owner, GWL_EXSTYLE) as DWORD;
    if (owner_ex & WS_EX_APPWINDOW) == 0
        && ((owner_ex & WS_EX_TOOLWINDOW) != 0 || (owner_ex & WS_EX_NOACTIVATE) != 0)
    {
        return false;
    }
    let mut owner_rc = RECT::default();
    if GetWindowRect(owner, &mut owner_rc) == FALSE
        || owner_rc.width() <= 1
        || owner_rc.height() <= 1
    {
        return false;
    }
    !is_window_cloaked(owner) && !is_shell_or_system_class(owner)
}

unsafe fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: DWORD = 0;
    let hr = DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED,
        (&mut cloaked as *mut DWORD) as *mut c_void,
        core::mem::size_of::<DWORD>() as DWORD,
    );
    hr == 0 && cloaked != 0
}

pub(crate) fn is_shell_or_system_class_name(cls: &str) -> bool {
    matches!(
        cls,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "SecondaryTrayWnd"
            | "#32768"
            | "ComboLBox"
            | "tooltips_class32"
            | "TaskSwitcherWnd"
            | "TaskSwitcherOverlayWnd"
            | "TaskListThumbnailWnd"
            | "Windows.UI.Core.CoreWindow"
            | "XamlExplorerHostIslandWindow"
            | "Xaml_WindowedPopupClass"
            | "TopLevelWindowForOverflowXamlIsland"
            | "NotifyIconOverflowWindow"
            | "MultitaskingViewFrame"
            | "ForegroundStaging"
            | "ApplicationManager_DesktopShellWindow"
            | "RainmeterMeterWindow"
    )
}

unsafe fn is_shell_or_system_class(hwnd: HWND) -> bool {
    let mut buf = [0u16; 96];
    let len = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as INT) as usize;
    if len == 0 {
        return false;
    }
    let cls = String::from_utf16_lossy(&buf[..len]);
    is_shell_or_system_class_name(&cls)
}

#[cfg(debug_assertions)]
fn debug_window_desc(hwnd: HWND) -> String {
    unsafe {
        let mut cls_buf = [0u16; 64];
        let cls_len = GetClassNameW(hwnd, cls_buf.as_mut_ptr(), cls_buf.len() as INT) as usize;
        let cls = String::from_utf16_lossy(&cls_buf[..cls_len]);

        let mut title_buf = [0u16; 128];
        let title_len =
            GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as INT) as usize;
        let title = String::from_utf16_lossy(&title_buf[..title_len]);

        format!("class='{}', title='{}'", cls, title)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS_BORDER_ONLY: DWORD = 0x0080_0000;
    const WS_DLGFRAME_ONLY: DWORD = 0x0040_0000;

    #[test]
    fn test_is_fullscreen_candidate_caption_and_overlay_rules() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };

        // 1. 无标题栏真全屏（WS_POPUP）-> 触发避让
        assert!(is_fullscreen_candidate(WS_POPUP | WS_VISIBLE, 0, mon, mon));

        // 2. 仅含 WS_BORDER 或仅含 WS_DLGFRAME 的无边框全屏窗口 -> 同样触发避让（回归测试）
        assert!(is_fullscreen_candidate(
            WS_POPUP | WS_VISIBLE | WS_BORDER_ONLY,
            0,
            mon,
            mon
        ));
        assert!(is_fullscreen_candidate(
            WS_POPUP | WS_VISIBLE | WS_DLGFRAME_ONLY,
            0,
            mon,
            mon
        ));

        // 3. 普通最大化窗口（含完整 WS_CAPTION）即使铺满屏幕也不触发避让
        assert!(!is_fullscreen_candidate(
            WS_VISIBLE | WS_CAPTION | WS_MAXIMIZE,
            0,
            mon,
            mon
        ));

        // 4. 穿透型 / 工具型 / 非激活型全屏 HUD 浮层 -> 不误触发避让
        assert!(!is_fullscreen_candidate(
            WS_POPUP | WS_VISIBLE,
            WS_EX_TRANSPARENT | WS_EX_TOPMOST,
            mon,
            mon
        ));
        assert!(!is_fullscreen_candidate(
            WS_POPUP | WS_VISIBLE,
            WS_EX_TOOLWINDOW,
            mon,
            mon
        ));
        assert!(!is_fullscreen_candidate(
            WS_POPUP | WS_VISIBLE,
            WS_EX_NOACTIVATE,
            mon,
            mon
        ));
        // 若显式声明 WS_EX_APPWINDOW（非穿透），仍视为应用全屏
        assert!(is_fullscreen_candidate(
            WS_POPUP | WS_VISIBLE,
            WS_EX_APPWINDOW | WS_EX_NOACTIVATE,
            mon,
            mon
        ));

        // 5. 跨屏全屏（覆盖多块屏幕）-> 触发避让；差 1px 未覆盖 -> 不触发
        let spanned = RECT {
            left: -1920,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert!(is_fullscreen_candidate(WS_POPUP, 0, spanned, mon));

        let short_by_1px = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1079,
        };
        assert!(!is_fullscreen_candidate(WS_POPUP, 0, short_by_1px, mon));

        // 6. 负坐标副屏全屏检测与空显示器矩形保护
        let neg_mon = RECT {
            left: -1920,
            top: -1080,
            right: 0,
            bottom: 0,
        };
        assert!(is_fullscreen_candidate(WS_POPUP, 0, neg_mon, neg_mon));
        assert!(!is_fullscreen_candidate(
            WS_POPUP,
            0,
            mon,
            RECT::default()
        ));
    }

    #[test]
    fn test_shell_or_system_class_filter() {
        for sys_cls in [
            "Progman",
            "WorkerW",
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "SecondaryTrayWnd",
            "#32768",
            "TaskSwitcherWnd",
            "TaskListThumbnailWnd",
            "Windows.UI.Core.CoreWindow",
            "RainmeterMeterWindow",
        ] {
            assert!(
                is_shell_or_system_class_name(sys_cls),
                "expected system class {} to be filtered",
                sys_cls
            );
        }

        for app_cls in [
            "Chrome_WidgetWin_1",
            "ApplicationFrameWindow",
            "Notepad",
            "CabinetWClass",
        ] {
            assert!(
                !is_shell_or_system_class_name(app_cls),
                "expected user app class {} to pass",
                app_cls
            );
        }
    }

    #[test]
    fn test_toggle_decision_and_cross_monitor_dedup() {
        // 有可最小化窗口 -> 最小化
        assert!(should_minimize_action(2, true, 1));
        // 仅剩 UIPI/拒最小化窗口且存在待恢复窗口 -> 转入恢复分支（不卡死）
        assert!(!should_minimize_action(1, false, 2));
        // 仅剩被记录忽略的窗口但无待恢复窗口 -> 允许再次尝试最小化
        assert!(should_minimize_action(1, false, 0));
        // 当前屏无活动窗口 -> 恢复分支
        assert!(!should_minimize_action(0, false, 3));

        // 跨屏去重：窗口 0x20 从 DISPLAY1 拖到 DISPLAY2 并最小化后，应从 DISPLAY1 栈中移除
        let h1 = 0x10usize as HWND;
        let h2 = 0x20usize as HWND;
        let h3 = 0x30usize as HWND;
        let mut stacks = vec![
            MonitorWindowStack {
                device_name: "\\\\.\\DISPLAY1".to_string(),
                saved_windows: vec![
                    SavedWindow {
                        hwnd: h1,
                        was_maximized: false,
                    },
                    SavedWindow {
                        hwnd: h2,
                        was_maximized: true,
                    },
                ],
                blocked_windows: Vec::new(),
            },
            MonitorWindowStack {
                device_name: "\\\\.\\DISPLAY2".to_string(),
                saved_windows: Vec::new(),
                blocked_windows: Vec::new(),
            },
        ];
        let newly_saved = vec![
            SavedWindow {
                hwnd: h2,
                was_maximized: true,
            },
            SavedWindow {
                hwnd: h3,
                was_maximized: false,
            },
        ];
        deduplicate_across_stacks(&mut stacks, 1, &newly_saved);
        assert_eq!(stacks[0].saved_windows.len(), 1);
        assert_eq!(stacks[0].saved_windows[0].hwnd, h1);
    }
}
