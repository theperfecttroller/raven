//! Figure out which game/app is showing on a given monitor.

use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow};
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PWSTR};

fn window_monitor(hwnd: HWND) -> String {
    unsafe {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut info as *mut _ as *mut _).as_bool() {
            let end = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
            return String::from_utf16_lossy(&info.szDevice[..end]);
        }
    }
    String::new()
}

fn process_path(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 || pid == std::process::id() {
        return None;
    }
    exe_path(pid)
}

/// Full path of a running process's exe.
pub fn exe_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        ok.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// "Counter-Strike 2" from the exe's version info, else the exe stem.
pub fn app_display_name(exe: &str) -> String {
    let stem = Path::new(exe)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "Unknown".into());
    unsafe {
        let wide = HSTRING::from(exe);
        let size = GetFileVersionInfoSizeW(&wide, None);
        if size == 0 {
            return stem;
        }
        let mut data = vec![0u8; size as usize];
        if GetFileVersionInfoW(&wide, None, size, data.as_mut_ptr() as *mut _).is_err() {
            return stem;
        }
        // Read the first language/codepage pair.
        let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut len = 0u32;
        let mut lang = (0x0409u16, 0x04B0u16);
        if VerQueryValueW(data.as_ptr() as *const _, &HSTRING::from(r"\VarFileInfo\Translation"), &mut ptr, &mut len).as_bool()
            && len >= 4
        {
            let p = ptr as *const u16;
            lang = (*p, *p.add(1));
        }
        for key in ["FileDescription", "ProductName"] {
            let q = format!(r"\StringFileInfo\{:04x}{:04x}\{key}", lang.0, lang.1);
            if VerQueryValueW(data.as_ptr() as *const _, &HSTRING::from(q), &mut ptr, &mut len).as_bool() && len > 1 {
                let s = std::slice::from_raw_parts(ptr as *const u16, len as usize);
                let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
                let name = String::from_utf16_lossy(&s[..end]).trim().to_string();
                if !name.is_empty() && name.len() < 60 {
                    return name;
                }
            }
        }
    }
    stem
}

fn usable(hwnd: HWND) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 {
            return false;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut _, 4);
        if cloaked != 0 {
            return false;
        }
        let mut r = RECT::default();
        let _ = GetWindowRect(hwnd, &mut r);
        (r.right - r.left) > 200 && (r.bottom - r.top) > 150
    }
}

const SHELL_APPS: [&str; 4] = ["explorer", "ShellExperienceHost", "StartMenuExperienceHost", "SearchHost"];

fn name_for(hwnd: HWND) -> Option<String> {
    let path = process_path(hwnd)?;
    let stem = Path::new(&path).file_stem()?.to_string_lossy().to_string();
    if SHELL_APPS.iter().any(|s| s.eq_ignore_ascii_case(&stem)) {
        return Some("Desktop".into());
    }
    Some(app_display_name(&path))
}

/// Name of the app most likely being clipped on `device` (`\\.\DISPLAYn`).
pub fn app_on_monitor(device: &str) -> String {
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.is_invalid() && window_monitor(fg) == device {
            if let Some(n) = name_for(fg) {
                return n;
            }
        }
        // Otherwise the top-most real window on that monitor (EnumWindows walks
        // in z-order).
        struct Ctx {
            device: String,
            found: Option<HWND>,
        }
        unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
            let ctx = unsafe { &mut *(lp.0 as *mut Ctx) };
            if usable(hwnd) && window_monitor(hwnd) == ctx.device && process_path(hwnd).is_some() {
                ctx.found = Some(hwnd);
                return BOOL(0);
            }
            BOOL(1)
        }
        let mut ctx = Ctx { device: device.to_string(), found: None };
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut _ as isize));
        ctx.found.and_then(name_for).unwrap_or_else(|| "Desktop".into())
    }
}
