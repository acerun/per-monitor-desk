//! 系统托盘图标（纯内存动态绘制 32-bit 高清小图标，无需外部 `.ico` 资源文件）与右键配置菜单。
//! 右键菜单在“系统托盘图标”与“任意显示器右下角按钮”上共用，操作更顺手。

use core::ffi::c_void;
use core::ptr::{null, null_mut};
use crate::config::{is_autostart_enabled, AppConfig, AppearanceMode};
use crate::win32::*;

pub const WM_TRAYICON: UINT = WM_APP + 1;
const TRAY_ICON_UID: UINT = 1001;

// 菜单命令 ID
pub const CMD_TOGGLE_CURSOR_MON: usize = 2001;
pub const CMD_MODE_SUBTLE: usize = 2010;
pub const CMD_MODE_STEALTH: usize = 2011;
pub const CMD_MODE_VISIBLE: usize = 2012;
pub const CMD_WIDTH_8: usize = 2020;
pub const CMD_WIDTH_12: usize = 2021;
pub const CMD_WIDTH_18: usize = 2022;
pub const CMD_WIDTH_28: usize = 2023;
pub const CMD_TOGGLE_HOTKEY: usize = 2030;
pub const CMD_TOGGLE_AUTOSTART: usize = 2031;
pub const CMD_REFRESH_MONITORS: usize = 2032;
pub const CMD_TOGGLE_AVOID_FULLSCREEN: usize = 2033;
pub const CMD_EXIT: usize = 2099;

/// 在内存中直接生成 32x32 ARGB 多屏“右下角显示桌面”托盘图标（深石板底 + 青蓝屏幕框 + 右下角翠绿高亮块）。
/// 返回 `(HICON, owned)`：仅当 `owned == true` 时退出阶段可调用 `DestroyIcon`（共享系统后备图标不可销毁）。
pub unsafe fn create_custom_tray_icon() -> (HICON, bool) {
    const SIZE: i32 = 32;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: core::mem::size_of::<BITMAPINFOHEADER>() as DWORD,
            biWidth: SIZE,
            biHeight: -SIZE, // 负值表示 top-down 位图
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: (SIZE * SIZE * 4) as DWORD,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbReserved: 0,
        }],
    };

    let mut bits_ptr: *mut c_void = null_mut();
    let hdc = GetDC(null_mut());
    let hbm_color = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, null_mut(), 0);
    if !hdc.is_null() {
        let _ = ReleaseDC(null_mut(), hdc);
    }

    if hbm_color.is_null() || bits_ptr.is_null() {
        if !hbm_color.is_null() {
            let _ = DeleteObject(hbm_color as HGDIOBJ);
        }
        return (LoadIconW(null_mut(), IDI_APPLICATION), false);
    }

    let pixels = core::slice::from_raw_parts_mut(bits_ptr as *mut u32, (SIZE * SIZE) as usize);
    let transparent = argb(0, 0, 0, 0);
    let frame_border = argb(255, 56, 189, 248);  // #38BDF8 青蓝边框
    let screen_fill = argb(245, 14, 22, 40);     // #0F172A 预乘 Alpha 深色屏幕内底
    let taskbar_fill = argb(255, 51, 65, 85);    // #334155 任务栏条
    let corner_accent = argb(255, 52, 211, 153); // #34D399 右下角显示桌面高亮块
    let stand_color = argb(255, 148, 163, 184);  // #94A3B8 显示器底座

    let mut mask_bytes = [0u8; ((SIZE * SIZE) / 8) as usize];

    for y in 0..SIZE {
        for x in 0..SIZE {
            let idx = (y * SIZE + x) as usize;
            let mut px = transparent;

            // 显示器外框 (x: 2..30, y: 4..24)
            if (2..30).contains(&x) && (4..24).contains(&y) {
                let on_border = x <= 3 || x >= 28 || y <= 5 || y >= 22;
                if on_border {
                    px = frame_border;
                } else if y >= 19 {
                    // 底部任务栏区域 (y: 19..22)
                    if x >= 24 {
                        // 右下角独立“显示桌面”按钮高亮块
                        px = corner_accent;
                    } else {
                        px = taskbar_fill;
                    }
                } else {
                    px = screen_fill;
                }
            }
            // 右下角按钮向上延伸一格视觉强调 (x: 24..28, y: 16..22)
            if (24..28).contains(&x) && (16..22).contains(&y) {
                px = corner_accent;
            }
            // 显示器支架与底座
            if (14..18).contains(&x) && (24..27).contains(&y) {
                px = stand_color;
            }
            if (9..23).contains(&x) && (27..29).contains(&y) {
                px = stand_color;
            }

            pixels[idx] = px;
            if px == transparent {
                let byte_idx = (y * (SIZE / 8) + (x / 8)) as usize;
                mask_bytes[byte_idx] |= 0x80u8 >> (x & 7);
            }
        }
    }

    let hbm_mask = CreateBitmap(SIZE, SIZE, 1, 1, mask_bytes.as_ptr() as *const c_void);

    let icon_info = ICONINFO {
        fIcon: TRUE,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: hbm_mask,
        hbmColor: hbm_color,
    };
    let hicon = CreateIconIndirect(&icon_info);

    let _ = DeleteObject(hbm_color as HGDIOBJ);
    if !hbm_mask.is_null() {
        let _ = DeleteObject(hbm_mask as HGDIOBJ);
    }

    if hicon.is_null() {
        (LoadIconW(null_mut(), IDI_APPLICATION), false)
    } else {
        (hicon, true)
    }
}

/// 添加或更新系统托盘图标；返回是否注册成功（开机极速自启时若 Explorer 托盘尚未就绪可能暂时返回 false，交由定时器重试）
pub unsafe fn add_or_update_tray_icon(
    controller_hwnd: HWND,
    hicon: HICON,
    monitor_count: usize,
    already_registered: bool,
) -> bool {
    let mut nid = core::mem::zeroed::<NOTIFYICONDATAW>();
    nid.cbSize = core::mem::size_of::<NOTIFYICONDATAW>() as DWORD;
    nid.hWnd = controller_hwnd;
    nid.uID = TRAY_ICON_UID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAYICON;
    nid.hIcon = hicon;

    let tip = format!(
        "分屏显示桌面 (已激活 {} 块屏幕) - 右键配置",
        monitor_count
    );
    let tip_w = to_wide(&tip);
    let copy_len = tip_w.len().min(nid.szTip.len() - 1);
    nid.szTip[..copy_len].copy_from_slice(&tip_w[..copy_len]);

    if already_registered && Shell_NotifyIconW(NIM_MODIFY, &nid) != FALSE {
        return true;
    }
    Shell_NotifyIconW(NIM_ADD, &nid) != FALSE
}

pub unsafe fn remove_tray_icon(controller_hwnd: HWND) {
    let mut nid = core::mem::zeroed::<NOTIFYICONDATAW>();
    nid.cbSize = core::mem::size_of::<NOTIFYICONDATAW>() as DWORD;
    nid.hWnd = controller_hwnd;
    nid.uID = TRAY_ICON_UID;
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
}

/// 弹出配置菜单并返回用户选中的命令 ID（未选中则返回 0）
pub unsafe fn show_popup_menu(
    controller_hwnd: HWND,
    cfg: &AppConfig,
    monitor_count: usize,
) -> usize {
    let hmenu = CreatePopupMenu();
    if hmenu.is_null() {
        return 0;
    }

    let header = to_wide(&format!("分屏显示桌面 (当前 {} 块显示器)", monitor_count));
    let _ = AppendMenuW(hmenu, MF_STRING | MF_GRAYED, 0, header.as_ptr());

    let act_now = to_wide("切换鼠标所在屏幕桌面");
    let _ = AppendMenuW(hmenu, MF_STRING, CMD_TOGGLE_CURSOR_MON, act_now.as_ptr());
    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, null());

    // 外观子菜单
    let appearance_menu = CreatePopupMenu();
    if !appearance_menu.is_null() {
        let m0 = to_wide("微透细线指示 + 悬停高亮 (推荐)");
        let m1 = to_wide("平时完全隐形 + 悬停高亮");
        let m2 = to_wide("常亮醒目指示条");
        let _ = AppendMenuW(
            appearance_menu,
            MF_STRING
                | if cfg.appearance == AppearanceMode::Subtle {
                    MF_CHECKED
                } else {
                    0
                },
            CMD_MODE_SUBTLE,
            m0.as_ptr(),
        );
        let _ = AppendMenuW(
            appearance_menu,
            MF_STRING
                | if cfg.appearance == AppearanceMode::Stealth {
                    MF_CHECKED
                } else {
                    0
                },
            CMD_MODE_STEALTH,
            m1.as_ptr(),
        );
        let _ = AppendMenuW(
            appearance_menu,
            MF_STRING
                | if cfg.appearance == AppearanceMode::AlwaysVisible {
                    MF_CHECKED
                } else {
                    0
                },
            CMD_MODE_VISIBLE,
            m2.as_ptr(),
        );
        let sub_title = to_wide("右下角按钮外观");
        if AppendMenuW(
            hmenu,
            MF_POPUP,
            appearance_menu as usize,
            sub_title.as_ptr(),
        ) == FALSE
        {
            let _ = DestroyMenu(appearance_menu);
        }
    }

    // 宽度子菜单（默认 12px 完整覆盖 Win10/11 原生显示桌面窄条防误触，多屏拼接处可调宽至 18/28px）
    let width_menu = CreatePopupMenu();
    if !width_menu.is_null() {
        let w8 = to_wide("窄 (8 px)");
        let w12 = to_wide("标准 (12 px - 默认完整覆盖原生按钮)");
        let w18 = to_wide("宽 (18 px - 多屏拼接易点)");
        let w28 = to_wide("加宽 (28 px)");
        for (dp, cmd, label) in [
            (8, CMD_WIDTH_8, &w8),
            (12, CMD_WIDTH_12, &w12),
            (18, CMD_WIDTH_18, &w18),
            (28, CMD_WIDTH_28, &w28),
        ] {
            let flag = if cfg.button_width_dp == dp {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(width_menu, flag, cmd, label.as_ptr());
        }
        let sub_title = to_wide("按钮触发宽度");
        if AppendMenuW(hmenu, MF_POPUP, width_menu as usize, sub_title.as_ptr()) == FALSE {
            let _ = DestroyMenu(width_menu);
        }
    }

    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, null());

    let fs_label = to_wide("全屏视频/游戏时自动避让");
    let _ = AppendMenuW(
        hmenu,
        MF_STRING
            | if cfg.avoid_fullscreen {
                MF_CHECKED
            } else {
                0
            },
        CMD_TOGGLE_AVOID_FULLSCREEN,
        fs_label.as_ptr(),
    );

    let hk_label = to_wide("全局快捷键 Ctrl+Alt+D (切换鼠标所在屏)");
    let _ = AppendMenuW(
        hmenu,
        MF_STRING | if cfg.hotkey_enabled { MF_CHECKED } else { 0 },
        CMD_TOGGLE_HOTKEY,
        hk_label.as_ptr(),
    );

    let autostart = is_autostart_enabled();
    let auto_label = to_wide("开机自动启动");
    let _ = AppendMenuW(
        hmenu,
        MF_STRING | if autostart { MF_CHECKED } else { 0 },
        CMD_TOGGLE_AUTOSTART,
        auto_label.as_ptr(),
    );

    let refresh_label = to_wide("重新检测显示器位置");
    let _ = AppendMenuW(hmenu, MF_STRING, CMD_REFRESH_MONITORS, refresh_label.as_ptr());

    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, null());

    let exit_label = to_wide("退出");
    let _ = AppendMenuW(hmenu, MF_STRING, CMD_EXIT, exit_label.as_ptr());

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);

    // Win32 托盘菜单规范：弹出前必须 SetForegroundWindow，关闭后投递 WM_NULL，否则点击外部无法收起菜单
    let _ = SetForegroundWindow(controller_hwnd);
    let selected = TrackPopupMenu(
        hmenu,
        TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_NONOTIFY | TPM_RETURNCMD,
        pt.x,
        pt.y,
        0,
        controller_hwnd,
        null(),
    ) as usize;
    let _ = PostMessageW(controller_hwnd, WM_NULL, 0, 0);
    let _ = DestroyMenu(hmenu);

    selected
}
