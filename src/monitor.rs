//! 多显示器枚举、DPI 自适应计算与右下角“显示桌面”悬浮按钮窗口渲染。

use core::ptr::{null, null_mut};
use crate::config::{AppConfig, AppearanceMode};
use crate::win32::*;

pub const BUTTON_WINDOW_CLASS: &str = "PerMonitorDesk_CornerBtn_v1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorDescriptor {
    pub hmonitor: HMONITOR,
    pub device_name: String,
    pub rc_monitor: RECT,
    pub rc_work: RECT,
    pub is_primary: bool,
}

#[derive(Clone, Debug)]
pub struct CornerButton {
    pub hwnd: HWND,
    pub hmonitor: HMONITOR,
    pub device_name: String,
    pub rc_monitor: RECT,
    pub rc_work: RECT,
    pub rect: RECT,
    pub hovered: bool,
    pub pressed: bool,
    pub has_stashed: bool,
    pub hidden_for_fullscreen: bool,
}

/// 注册右下角悬浮按钮的窗口类
pub unsafe fn register_button_class(hinstance: HINSTANCE) -> bool {
    let cls_name = to_wide(BUTTON_WINDOW_CLASS);
    let wc = WNDCLASSEXW {
        cbSize: core::mem::size_of::<WNDCLASSEXW>() as UINT,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(button_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: null_mut(),
        hCursor: LoadCursorW(null_mut(), IDC_HAND),
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: cls_name.as_ptr(),
        hIconSm: null_mut(),
    };
    RegisterClassExW(&wc) != 0
}

/// 枚举系统中当前所有活动显示器及其物理像素工作区坐标
pub fn enumerate_monitors() -> Vec<MonitorDescriptor> {
    let mut list: Vec<MonitorDescriptor> = Vec::with_capacity(4);
    unsafe {
        let ptr = (&mut list as *mut Vec<MonitorDescriptor>) as LPARAM;
        let _ = EnumDisplayMonitors(null_mut(), null(), Some(monitor_enum_proc), ptr);
    }
    list
}

unsafe extern "system" fn monitor_enum_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _lprc: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = &mut *(lparam as *mut Vec<MonitorDescriptor>);
    let mut mi = MONITORINFOEXW {
        cbSize: core::mem::size_of::<MONITORINFOEXW>() as DWORD,
        rcMonitor: RECT::default(),
        rcWork: RECT::default(),
        dwFlags: 0,
        szDevice: [0u16; 32],
    };
    if GetMonitorInfoW(hmonitor, &mut mi) != FALSE {
        let device_name = from_wide_nul(&mi.szDevice);
        list.push(MonitorDescriptor {
            hmonitor,
            device_name,
            rc_monitor: mi.rcMonitor,
            rc_work: mi.rcWork,
            is_primary: (mi.dwFlags & MONITORINFOF_PRIMARY) != 0,
        });
    }
    TRUE
}

/// 检查当前按钮快照与最新枚举的显示器拓扑、工作区及当前 DPI 计算出的按钮矩形是否完全一致
pub fn monitors_match_buttons(
    monitors: &[MonitorDescriptor],
    buttons: &[CornerButton],
    width_dp: i32,
) -> bool {
    monitors_match_buttons_with_dpi(monitors, buttons, width_dp, |hwnd| unsafe {
        if IsWindow(hwnd) != FALSE {
            GetDpiForWindow(hwnd)
        } else {
            0
        }
    })
}

pub(crate) fn monitors_match_buttons_with_dpi(
    monitors: &[MonitorDescriptor],
    buttons: &[CornerButton],
    width_dp: i32,
    dpi_for_hwnd: impl Fn(HWND) -> UINT,
) -> bool {
    if monitors.len() != buttons.len() {
        return false;
    }
    monitors.iter().all(|m| {
        buttons.iter().any(|b| {
            b.hmonitor == m.hmonitor
                && b.device_name == m.device_name
                && b.rc_monitor == m.rc_monitor
                && b.rc_work == m.rc_work
                && b.rect == compute_button_rect(m, dpi_for_hwnd(b.hwnd), width_dp)
        })
    })
}

/// 根据该显示器的 `rcMonitor`、`rcWork` 与 DPI 计算右下角按钮的精确物理像素矩形
pub fn compute_button_rect(mon: &MonitorDescriptor, dpi: UINT, width_dp: i32) -> RECT {
    let effective_dpi = if dpi == 0 { USER_DEFAULT_SCREEN_DPI } else { dpi } as i32;
    let btn_w = ((width_dp * effective_dpi + 48) / 96).max(4);

    // 如果底部存在常驻任务栏（rcMonitor.bottom > rcWork.bottom），高度直接贴合该显示器任务栏高度；
    // 如果任务栏自动隐藏、位于顶部/侧面或副屏未开启任务栏，则使用 48dp 标准任务栏高度贴紧屏幕右下角。
    let bottom_taskbar_h = mon.rc_monitor.bottom - mon.rc_work.bottom;
    let btn_h = if (24..=160).contains(&bottom_taskbar_h) {
        bottom_taskbar_h
    } else {
        ((48 * effective_dpi + 48) / 96).max(36)
    };

    let right = mon.rc_monitor.right;
    let bottom = mon.rc_monitor.bottom;
    RECT {
        left: right - btn_w,
        top: bottom - btn_h,
        right,
        bottom,
    }
}

/// 为每块显示器创建右下角悬浮按钮（调用前应已销毁旧按钮）
pub unsafe fn create_buttons_for_monitors(
    hinstance: HINSTANCE,
    monitors: &[MonitorDescriptor],
    cfg: &AppConfig,
    stashed_lookup: impl Fn(&str) -> bool,
    fullscreen_lookup: impl Fn(&MonitorDescriptor) -> bool,
) -> Vec<CornerButton> {
    let cls_name = to_wide(BUTTON_WINDOW_CLASS);
    let title = to_wide("");
    let ex_style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED;

    let mut buttons = Vec::with_capacity(monitors.len());

    for mon in monitors {
        // 先以 96 DPI 初始尺寸在目标显示器右下角创建窗口，随后用 GetDpiForWindow 获取该屏精确物理 DPI 并微调尺寸
        let init_rc = compute_button_rect(mon, USER_DEFAULT_SCREEN_DPI, cfg.button_width_dp);
        let hwnd = CreateWindowExW(
            ex_style,
            cls_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            init_rc.left,
            init_rc.top,
            init_rc.width(),
            init_rc.height(),
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        );
        if hwnd.is_null() {
            continue;
        }

        let dpi = GetDpiForWindow(hwnd);
        let final_rc = compute_button_rect(mon, dpi, cfg.button_width_dp);
        if final_rc != init_rc {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                final_rc.left,
                final_rc.top,
                final_rc.width(),
                final_rc.height(),
                SWP_NOACTIVATE | SWP_NOSENDCHANGING,
            );
        }

        let has_stashed = stashed_lookup(&mon.device_name);
        let hidden_for_fullscreen = cfg.avoid_fullscreen && fullscreen_lookup(mon);
        let alpha = compute_alpha(cfg.appearance, false, false, has_stashed);
        let _ = SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA);
        if !hidden_for_fullscreen {
            let _ = ShowWindow(hwnd, SW_SHOWNA);
        }

        #[cfg(debug_assertions)]
        eprintln!(
            "[DEBUG] 已创建显示器按钮: {} (primary={}, dpi={}, rect={}x{} @ {},{}, hidden_fs={})",
            mon.device_name,
            mon.is_primary,
            dpi,
            final_rc.width(),
            final_rc.height(),
            final_rc.left,
            final_rc.top,
            hidden_for_fullscreen
        );

        buttons.push(CornerButton {
            hwnd,
            hmonitor: mon.hmonitor,
            device_name: mon.device_name.clone(),
            rc_monitor: mon.rc_monitor,
            rc_work: mon.rc_work,
            rect: final_rc,
            hovered: false,
            pressed: false,
            has_stashed,
            hidden_for_fullscreen,
        });
    }

    buttons
}

pub fn compute_alpha(
    mode: AppearanceMode,
    hovered: bool,
    pressed: bool,
    has_stashed: bool,
) -> u8 {
    if pressed {
        255
    } else if hovered {
        232
    } else if has_stashed && mode != AppearanceMode::Stealth {
        // 当前屏有暂存窗口待恢复时，适当提升一点可见度以提供视觉反馈
        mode.idle_alpha().saturating_add(45)
    } else {
        mode.idle_alpha()
    }
}

/// 刷新单个按钮的不透明度并触发重绘
pub unsafe fn refresh_button_visual(btn: &CornerButton, mode: AppearanceMode) {
    if IsWindow(btn.hwnd) == FALSE {
        return;
    }
    let alpha = compute_alpha(mode, btn.hovered, btn.pressed, btn.has_stashed);
    let _ = SetLayeredWindowAttributes(btn.hwnd, 0, alpha, LWA_ALPHA);
    let _ = InvalidateRect(btn.hwnd, null(), FALSE);
}

/// 应用按钮的显隐或置顶守护（全屏视频/游戏避让时临时隐藏，退出全屏后自动恢复并保持置顶高于任务栏）
pub unsafe fn sync_button_visibility_and_topmost(
    hwnd: HWND,
    was_hidden: bool,
    should_hide: bool,
) {
    if IsWindow(hwnd) == FALSE {
        return;
    }
    if should_hide {
        if !was_hidden {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    } else {
        if was_hidden {
            let _ = ShowWindow(hwnd, SW_SHOWNA);
        }
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOSENDCHANGING,
        );
    }
}

/// 右下角悬浮按钮的窗口过程
unsafe extern "system" fn button_wnd_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => {
            // 核心：点击按钮时绝不抢夺其他显示器上活动窗口的输入焦点
            MA_NOACTIVATE
        }
        WM_ERASEBKGND => 1,
        WM_MOUSEMOVE => {
            let became_hovered = crate::set_button_hover(hwnd, true);
            if became_hovered {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: core::mem::size_of::<TRACKMOUSEEVENT>() as DWORD,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
            }
            0
        }
        WM_MOUSELEAVE => {
            let _ = crate::set_button_hover(hwnd, false);
            0
        }
        WM_LBUTTONDOWN => {
            // 触屏点击或无前置 WM_MOUSEMOVE 时同样注册 TME_LEAVE，避免拖出按钮后 pressed 卡死
            if crate::set_button_hover(hwnd, true) {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: core::mem::size_of::<TRACKMOUSEEVENT>() as DWORD,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
            }
            crate::set_button_pressed(hwnd, true);
            0
        }
        WM_LBUTTONUP => {
            if crate::take_button_pressed(hwnd) {
                crate::on_corner_button_clicked(hwnd);
            }
            0
        }
        WM_RBUTTONUP => {
            crate::set_button_pressed(hwnd, false);
            let _ = crate::set_button_hover(hwnd, false);
            crate::open_shared_context_menu();
            0
        }
        WM_DPICHANGED => {
            // 副屏独立修改缩放比例时，仅对应副屏按钮窗口会收到 WM_DPICHANGED
            crate::schedule_monitor_rebuild();
            0
        }
        WM_PAINT => {
            paint_corner_button(hwnd);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn paint_corner_button(hwnd: HWND) {
    let (hovered, pressed, has_stashed) = crate::get_button_paint_state(hwnd);

    let mut ps = core::mem::zeroed::<PAINTSTRUCT>();
    let hdc = BeginPaint(hwnd, &mut ps);
    if !hdc.is_null() {
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);

        // 背景色：按下亮蓝 / 悬停深青蓝 / 暂存待恢复深墨绿 / 默认深灰蓝
        let bg_color = if pressed {
            rgb(2, 132, 199)
        } else if hovered {
            rgb(14, 116, 144)
        } else if has_stashed {
            rgb(6, 78, 59)
        } else {
            rgb(30, 41, 59)
        };

        // 左侧竖向细分割线与底部高亮边（模仿 Win11 原生角落条质感，同时区分普通青色 vs 待恢复翠绿色）
        let accent_color = if pressed {
            rgb(224, 242, 254)
        } else if has_stashed {
            rgb(52, 211, 153) // 翠绿色：提示该屏幕当前有已最小化的暂存窗口可一键恢复
        } else if hovered {
            rgb(125, 211, 252)
        } else {
            rgb(56, 189, 248) // 天青色：常规状态
        };

        let bg_brush = CreateSolidBrush(bg_color);
        let _ = FillRect(hdc, &rc, bg_brush);
        let _ = DeleteObject(bg_brush as HGDIOBJ);

        let accent_brush = CreateSolidBrush(accent_color);
        let border_w = if rc.width() >= 12 { 2 } else { 1 };
        let left_strip = RECT {
            left: 0,
            top: 0,
            right: border_w.min(rc.right),
            bottom: rc.bottom,
        };
        let _ = FillRect(hdc, &left_strip, accent_brush);

        let bottom_strip = RECT {
            left: 0,
            top: (rc.bottom - 2).max(0),
            right: rc.right,
            bottom: rc.bottom,
        };
        let _ = FillRect(hdc, &bottom_strip, accent_brush);
        let _ = DeleteObject(accent_brush as HGDIOBJ);
    }
    let _ = EndPaint(hwnd, &ps);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_mon(
        id: usize,
        name: &str,
        rc_monitor: RECT,
        rc_work: RECT,
        is_primary: bool,
    ) -> MonitorDescriptor {
        MonitorDescriptor {
            hmonitor: id as HMONITOR,
            device_name: name.to_string(),
            rc_monitor,
            rc_work,
            is_primary,
        }
    }

    #[test]
    fn test_compute_button_rect_mixed_dpi_and_taskbar_cases() {
        // 标准 1080p 主屏（底部任务栏高 40px），96 DPI，12dp 宽
        let primary = make_mon(
            1,
            "\\\\.\\DISPLAY1",
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            },
            true,
        );
        assert_eq!(
            compute_button_rect(&primary, 96, 12),
            RECT {
                left: 1908,
                top: 1040,
                right: 1920,
                bottom: 1080,
            }
        );
        // DPI=0 回退 96 DPI
        assert_eq!(
            compute_button_rect(&primary, 0, 12),
            compute_button_rect(&primary, 96, 12)
        );
        // 150% DPI (144) 下宽度四舍五入为 18px，高度仍贴合真实底部任务栏 40px
        assert_eq!(
            compute_button_rect(&primary, 144, 12),
            RECT {
                left: 1902,
                top: 1040,
                right: 1920,
                bottom: 1080,
            }
        );
        // 极窄宽度兜底 >= 4px
        assert_eq!(compute_button_rect(&primary, 96, 1).width(), 4);

        // 左侧负坐标副屏（无任务栏或自动隐藏任务栏，rc_work == rc_monitor），200% DPI (192)
        let left_secondary = make_mon(
            2,
            "\\\\.\\DISPLAY2",
            RECT {
                left: -2560,
                top: -200,
                right: 0,
                bottom: 1240,
            },
            RECT {
                left: -2560,
                top: -200,
                right: 0,
                bottom: 1240,
            },
            false,
        );
        assert_eq!(
            compute_button_rect(&left_secondary, 192, 12),
            RECT {
                left: -24,
                top: 1144, // 48dp * 2 = 96px
                right: 0,
                bottom: 1240,
            }
        );

        // 任务栏高度边界：23px 回退 48dp；24px 与 160px 直接贴合；161px 回退 48dp
        for (tb_h, expect_h) in [(23, 48), (24, 24), (160, 160), (161, 48)] {
            let m = make_mon(
                3,
                "\\\\.\\DISPLAY3",
                RECT {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                },
                RECT {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080 - tb_h,
                },
                false,
            );
            assert_eq!(compute_button_rect(&m, 96, 12).height(), expect_h);
        }
    }

    #[test]
    fn test_compute_alpha_precedence_and_stealth_invariant() {
        // Stealth 平时始终为 3 (>= 1)，即使有暂存窗口也不改变隐形特性
        assert_eq!(compute_alpha(AppearanceMode::Stealth, false, false, false), 3);
        assert_eq!(compute_alpha(AppearanceMode::Stealth, false, false, true), 3);
        assert_eq!(compute_alpha(AppearanceMode::Stealth, true, false, false), 232);
        assert_eq!(compute_alpha(AppearanceMode::Stealth, true, true, false), 255);

        // Subtle / AlwaysVisible 暂存态提升可见度；pressed > hovered > stashed > idle
        assert_eq!(compute_alpha(AppearanceMode::Subtle, false, false, false), 56);
        assert_eq!(compute_alpha(AppearanceMode::Subtle, false, false, true), 101);
        assert_eq!(
            compute_alpha(AppearanceMode::AlwaysVisible, false, false, true),
            200
        );
        assert_eq!(compute_alpha(AppearanceMode::Subtle, false, true, false), 255);
    }

    #[test]
    fn test_monitors_match_buttons_detects_order_and_dpi_changes() {
        let m1 = make_mon(
            1,
            "\\\\.\\DISPLAY1",
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            },
            true,
        );
        let m2 = make_mon(
            2,
            "\\\\.\\DISPLAY2",
            RECT {
                left: 1920,
                top: 0,
                right: 3840,
                bottom: 1080,
            },
            RECT {
                left: 1920,
                top: 0,
                right: 3840,
                bottom: 1080,
            },
            false,
        );
        let b1 = CornerButton {
            hwnd: 101usize as HWND,
            hmonitor: m1.hmonitor,
            device_name: m1.device_name.clone(),
            rc_monitor: m1.rc_monitor,
            rc_work: m1.rc_work,
            rect: compute_button_rect(&m1, 96, 12),
            hovered: false,
            pressed: false,
            has_stashed: false,
            hidden_for_fullscreen: false,
        };
        let b2 = CornerButton {
            hwnd: 102usize as HWND,
            hmonitor: m2.hmonitor,
            device_name: m2.device_name.clone(),
            rc_monitor: m2.rc_monitor,
            rc_work: m2.rc_work,
            rect: compute_button_rect(&m2, 144, 12),
            hovered: false,
            pressed: false,
            has_stashed: false,
            hidden_for_fullscreen: false,
        };

        // 乱序也能匹配
        assert!(monitors_match_buttons_with_dpi(
            &[m1.clone(), m2.clone()],
            &[b2.clone(), b1.clone()],
            12,
            |h| if h == b1.hwnd { 96 } else { 144 }
        ));

        // 副屏 DPI 从 144 变为 192 时，即使 rc_monitor/rc_work 未变也能检出不匹配
        assert!(!monitors_match_buttons_with_dpi(
            &[m1.clone(), m2.clone()],
            &[b1.clone(), b2.clone()],
            12,
            |h| if h == b1.hwnd { 96 } else { 192 }
        ));

        // 宽度配置变化时应检出不匹配
        assert!(!monitors_match_buttons_with_dpi(
            &[m1, m2],
            &[b1, b2],
            18,
            |_| 96
        ));
    }
}
