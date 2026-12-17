//! 注册表配置持久化 (`HKCU\Software\PerMonitorDesk`) 与开机自启管理 (`HKCU\...\Run`)。
//! 不生成外部配置文件，保持单文件 `.exe` 随处放置即可运行。

use core::ptr::{null, null_mut};
use crate::win32::*;

const SETTINGS_SUBKEY: &str = "Software\\PerMonitorDesk";
const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const APP_RUN_NAME: &str = "PerMonitorDesk";

/// 右下角悬浮按钮的平时外观模式
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AppearanceMode {
    /// 默认：微透细线指示条（约 22% 不透明度），悬停时高亮，方便在多屏交界处定位
    Subtle = 0,
    /// 隐形：平时近乎完全透明（alpha=3，肉眼不可见但可接收点击），仅鼠标移入时高亮显示
    Stealth = 1,
    /// 醒目：常驻半透明高亮条（约 60% 不透明度）
    AlwaysVisible = 2,
}

impl AppearanceMode {
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::Stealth,
            2 => Self::AlwaysVisible,
            _ => Self::Subtle,
        }
    }

    pub fn idle_alpha(self) -> u8 {
        match self {
            Self::Subtle => 56,
            Self::Stealth => 3, // 注意：Layered Window alpha=0 会鼠标穿透，alpha=3 肉眼不可见且能稳定捕获点击
            Self::AlwaysVisible => 155,
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub struct AppConfig {
    pub appearance: AppearanceMode,
    /// 96 DPI 基准下的按钮逻辑宽度（像素），默认 12px 可完整覆盖 Win10/11 原生显示桌面窄条防误触
    pub button_width_dp: i32,
    /// 是否开启全局快捷键 Ctrl + Alt + D（最小化/恢复鼠标当前所在显示器的窗口，默认关闭防冲突）
    pub hotkey_enabled: bool,
    /// 当前显示器运行全屏视频/PPT/游戏时是否自动隐藏该屏角落按钮（避免遮挡视频播放器右下角退出全屏按钮，默认开启）
    pub avoid_fullscreen: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            appearance: AppearanceMode::Subtle,
            button_width_dp: 12,
            hotkey_enabled: false,
            avoid_fullscreen: true,
        }
    }
}

impl AppConfig {
    pub fn load() -> Self {
        let mut cfg = Self::default();
        unsafe {
            let subkey = to_wide(SETTINGS_SUBKEY);
            let mut hkey: HKEY = null_mut();
            if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey)
                == ERROR_SUCCESS
            {
                if let Some(v) = read_dword(hkey, "AppearanceMode") {
                    cfg.appearance = AppearanceMode::from_u32(v);
                }
                if let Some(w) = read_dword(hkey, "ButtonWidthDp") {
                    cfg.button_width_dp = (w as i32).clamp(4, 48);
                }
                if let Some(hk) = read_dword(hkey, "HotkeyEnabled") {
                    cfg.hotkey_enabled = hk != 0;
                }
                if let Some(af) = read_dword(hkey, "AvoidFullscreen") {
                    cfg.avoid_fullscreen = af != 0;
                }
                RegCloseKey(hkey);
            }
        }
        cfg
    }

    pub fn save(&self) {
        unsafe {
            let subkey = to_wide(SETTINGS_SUBKEY);
            let mut hkey: HKEY = null_mut();
            let mut disposition: DWORD = 0;
            if RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                null(),
                &mut hkey,
                &mut disposition,
            ) == ERROR_SUCCESS
            {
                write_dword(hkey, "AppearanceMode", self.appearance as u32);
                write_dword(hkey, "ButtonWidthDp", self.button_width_dp as u32);
                write_dword(hkey, "HotkeyEnabled", if self.hotkey_enabled { 1 } else { 0 });
                write_dword(
                    hkey,
                    "AvoidFullscreen",
                    if self.avoid_fullscreen { 1 } else { 0 },
                );
                RegCloseKey(hkey);
            }
        }
    }
}

unsafe fn read_dword(hkey: HKEY, name: &str) -> Option<u32> {
    let name_w = to_wide(name);
    let mut val: u32 = 0;
    let mut reg_type: DWORD = 0;
    let mut size: DWORD = core::mem::size_of::<u32>() as DWORD;
    let status = RegQueryValueExW(
        hkey,
        name_w.as_ptr(),
        null(),
        &mut reg_type,
        (&mut val as *mut u32) as *mut BYTE,
        &mut size,
    );
    if status == ERROR_SUCCESS
        && reg_type == REG_DWORD
        && size == core::mem::size_of::<u32>() as DWORD
    {
        Some(val)
    } else {
        None
    }
}

unsafe fn write_dword(hkey: HKEY, name: &str, val: u32) {
    let name_w = to_wide(name);
    let _ = RegSetValueExW(
        hkey,
        name_w.as_ptr(),
        0,
        REG_DWORD,
        (&val as *const u32) as *const BYTE,
        core::mem::size_of::<u32>() as DWORD,
    );
}

/// 获取当前可执行文件的完整路径（带双引号，防止路径含空格导致自启失败；支持 Windows 长路径自动扩容）
fn current_exe_quoted() -> Option<String> {
    const MAX_WCHARS: usize = 32_768;
    unsafe {
        let mut cap = 1024usize;
        loop {
            let mut buf = vec![0u16; cap];
            let len = GetModuleFileNameW(null_mut(), buf.as_mut_ptr(), buf.len() as DWORD) as usize;
            if len == 0 {
                return None;
            }
            if len < buf.len() {
                let path = String::from_utf16_lossy(&buf[..len]);
                return Some(format!("\"{}\"", path));
            }
            if cap >= MAX_WCHARS {
                return None;
            }
            cap = (cap * 2).min(MAX_WCHARS);
        }
    }
}

/// 检查当前是否已开启开机自启（并且路径与当前 .exe 位置一致）
pub fn is_autostart_enabled() -> bool {
    const MAX_BYTES: DWORD = 65_536;
    let expected = match current_exe_quoted() {
        Some(p) => p,
        None => return false,
    };
    unsafe {
        let subkey = to_wide(RUN_SUBKEY);
        let mut hkey: HKEY = null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey)
            != ERROR_SUCCESS
        {
            return false;
        }
        let val_name = to_wide(APP_RUN_NAME);
        let mut reg_type: DWORD = 0;
        let mut buf = vec![0u16; 1024];
        let mut byte_len: DWORD = (buf.len() * 2) as DWORD;
        let mut status = RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            null(),
            &mut reg_type,
            buf.as_mut_ptr() as *mut BYTE,
            &mut byte_len,
        );
        if status == ERROR_MORE_DATA && byte_len > 0 && byte_len <= MAX_BYTES {
            let needed_wchars = (byte_len as usize).div_ceil(2);
            buf.resize(needed_wchars, 0);
            byte_len = (buf.len() * 2) as DWORD;
            status = RegQueryValueExW(
                hkey,
                val_name.as_ptr(),
                null(),
                &mut reg_type,
                buf.as_mut_ptr() as *mut BYTE,
                &mut byte_len,
            );
        }
        RegCloseKey(hkey);
        if status != ERROR_SUCCESS || reg_type != REG_SZ {
            return false;
        }
        let word_len = (byte_len as usize) / 2;
        let actual = from_wide_nul(&buf[..word_len.min(buf.len())]);
        actual.eq_ignore_ascii_case(&expected)
    }
}

/// 开启或关闭开机自启（写入 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`，无需管理员权限）
pub fn set_autostart(enable: bool) -> bool {
    unsafe {
        let subkey = to_wide(RUN_SUBKEY);
        let mut hkey: HKEY = null_mut();
        if enable {
            let mut disposition: DWORD = 0;
            if RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                null(),
                &mut hkey,
                &mut disposition,
            ) != ERROR_SUCCESS
            {
                return false;
            }
        } else {
            let open_st = RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_WRITE, &mut hkey);
            if open_st == ERROR_FILE_NOT_FOUND {
                return true;
            }
            if open_st != ERROR_SUCCESS {
                return false;
            }
        }
        let val_name = to_wide(APP_RUN_NAME);
        let ok = if enable {
            if let Some(exe_cmd) = current_exe_quoted() {
                let wide_val = to_wide(&exe_cmd);
                let cb_data = (wide_val.len() * 2) as DWORD;
                RegSetValueExW(
                    hkey,
                    val_name.as_ptr(),
                    0,
                    REG_SZ,
                    wide_val.as_ptr() as *const BYTE,
                    cb_data,
                ) == ERROR_SUCCESS
            } else {
                false
            }
        } else {
            let st = RegDeleteValueW(hkey, val_name.as_ptr());
            st == ERROR_SUCCESS || st == ERROR_FILE_NOT_FOUND
        };
        RegCloseKey(hkey);
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_appearance_mode_conversion_and_stealth_invariant() {
        assert_eq!(AppearanceMode::from_u32(0), AppearanceMode::Subtle);
        assert_eq!(AppearanceMode::from_u32(1), AppearanceMode::Stealth);
        assert_eq!(AppearanceMode::from_u32(2), AppearanceMode::AlwaysVisible);
        assert_eq!(AppearanceMode::from_u32(99), AppearanceMode::Subtle);

        // AGENTS.md §4.5 不变量：Stealth 模式下 alpha 绝不能为 0，否则点击会穿透到原生全局显示桌面按钮
        assert!(AppearanceMode::Stealth.idle_alpha() >= 1);
        assert!(AppearanceMode::Subtle.idle_alpha() > AppearanceMode::Stealth.idle_alpha());
        assert!(
            AppearanceMode::AlwaysVisible.idle_alpha() > AppearanceMode::Subtle.idle_alpha()
        );
    }

    #[test]
    fn test_default_config() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.appearance, AppearanceMode::Subtle);
        assert_eq!(cfg.button_width_dp, 12);
        assert!(!cfg.hotkey_enabled);
        assert!(cfg.avoid_fullscreen);
    }
}
