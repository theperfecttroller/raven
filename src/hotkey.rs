//! Global hotkeys via low-level keyboard/mouse hooks.
//!
//! Low-level hooks (instead of `RegisterHotKey`) let the key pass through to the
//! game, work while fullscreen apps hold focus, and support mouse side buttons.

use crossbeam_channel::Sender;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::OnceLock;

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const VK_MOUSE_MIDDLE: u32 = 0x04;
pub const VK_MOUSE_X1: u32 = 0x05;
pub const VK_MOUSE_X2: u32 = 0x06;

/// What a clip hotkey saves. Screens are given by device name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipTarget {
    Screen(String),
    /// A screen's shorter clip.
    ShortScreen(String),
    AllScreens,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Hotkey {
    pub vk: u32,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

impl Hotkey {
    pub fn key(vk: u32) -> Self {
        Self { vk, ctrl: false, alt: false, shift: false, win: false }
    }

    pub fn display(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".into());
        }
        if self.alt {
            parts.push("Alt".into());
        }
        if self.shift {
            parts.push("Shift".into());
        }
        if self.win {
            parts.push("Win".into());
        }
        parts.push(vk_name(self.vk));
        parts.join(" + ")
    }
}

pub fn vk_name(vk: u32) -> String {
    match vk {
        VK_MOUSE_MIDDLE => return "Mouse Middle".into(),
        VK_MOUSE_X1 => return "Mouse 4".into(),
        VK_MOUSE_X2 => return "Mouse 5".into(),
        0x70..=0x87 => return format!("F{}", vk - 0x6F),
        0x30..=0x39 | 0x41..=0x5A => return char::from(vk as u8).to_string(),
        0x60..=0x69 => return format!("Num {}", vk - 0x60),
        0x20 => return "Space".into(),
        0x2C => return "Print Screen".into(),
        0x13 => return "Pause".into(),
        0x91 => return "Scroll Lock".into(),
        0x2D => return "Insert".into(),
        0x2E => return "Delete".into(),
        0x24 => return "Home".into(),
        0x23 => return "End".into(),
        0x21 => return "Page Up".into(),
        0x22 => return "Page Down".into(),
        _ => {}
    }
    // Ask Windows for the key's name on the current layout.
    unsafe {
        let scan = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC);
        let mut buf = [0u16; 64];
        let len = GetKeyNameTextW((scan << 16) as i32, &mut buf);
        if len > 0 {
            return String::from_utf16_lossy(&buf[..len as usize]);
        }
    }
    format!("Key 0x{vk:02X}")
}

fn is_modifier(vk: u32) -> bool {
    matches!(
        vk,
        0x10 | 0x11 | 0x12 | 0xA0..=0xA5 | 0x5B | 0x5C // shift/ctrl/alt (+ L/R), win
    )
}

/// What the hook reports back to the app.
#[derive(Debug, Clone)]
pub enum HotkeyEvent {
    /// A bound hotkey fired.
    Triggered(ClipTarget),
    /// Key captured while in "press a key" mode.
    Captured(u64, Hotkey),
    /// Capture cancelled with Escape.
    CaptureCancelled(u64),
}

struct HookState {
    bindings: Vec<(Hotkey, ClipTarget)>,
    capturing: Option<u64>,
    down: HashSet<u32>,
    tx: Sender<HotkeyEvent>,
}

static STATE: OnceLock<Mutex<HookState>> = OnceLock::new();

/// Start the hook thread. Call once.
pub fn start(tx: Sender<HotkeyEvent>) {
    let _ = STATE.set(Mutex::new(HookState {
        bindings: Vec::new(),
        capturing: None,
        down: HashSet::new(),
        tx,
    }));
    std::thread::Builder::new()
        .name("raven-hotkeys".into())
        .spawn(|| unsafe {
            let hmod = GetModuleHandleW(None).ok();
            let hinst = hmod.map(|h| windows::Win32::Foundation::HINSTANCE(h.0));
            let _kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), hinst, 0);
            let _ms = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), hinst, 0);
            let _ = GetCurrentThreadId();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .expect("spawn hotkey thread");
}

pub fn set_bindings(bindings: Vec<(Hotkey, ClipTarget)>) {
    if let Some(s) = STATE.get() {
        s.lock().bindings = bindings;
    }
}

pub fn set_capturing(capturing: Option<u64>) {
    if let Some(s) = STATE.get() {
        s.lock().capturing = capturing;
    }
}

fn mod_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { (GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000) != 0 }
}

fn current(vk: u32) -> Hotkey {
    Hotkey {
        vk,
        ctrl: mod_down(VK_CONTROL),
        alt: mod_down(VK_MENU),
        shift: mod_down(VK_SHIFT),
        win: mod_down(VK_LWIN) || mod_down(VK_RWIN),
    }
}

/// Returns true when the event should be swallowed.
fn on_press(vk: u32) -> bool {
    let Some(state) = STATE.get() else { return false };
    let mut s = state.lock();
    if !s.down.insert(vk) {
        return s.capturing.is_some(); // auto-repeat
    }
    if let Some(assignment) = s.capturing {
        if vk == 0x1B {
            s.capturing = None;
            let _ = s.tx.send(HotkeyEvent::CaptureCancelled(assignment));
            return true;
        }
        if is_modifier(vk) {
            return false;
        }
        s.capturing = None;
        let _ = s.tx.send(HotkeyEvent::Captured(assignment, current(vk)));
        return true;
    }
    if is_modifier(vk) {
        return false;
    }
    let hk = current(vk);
    for (b, target) in &s.bindings {
        if *b == hk {
            let _ = s.tx.send(HotkeyEvent::Triggered(target.clone()));
        }
    }
    false // always let the key reach the game
}

fn on_release(vk: u32) {
    if let Some(state) = STATE.get() {
        state.lock().down.remove(&vk);
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let msg = wparam.0 as u32;
        let swallow = match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN => on_press(info.vkCode),
            WM_KEYUP | WM_SYSKEYUP => {
                on_release(info.vkCode);
                false
            }
            _ => false,
        };
        if swallow {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        let msg = wparam.0 as u32;
        let xbutton = (info.mouseData >> 16) & 0xFFFF;
        let vk = match msg {
            WM_MBUTTONDOWN | WM_MBUTTONUP => Some(VK_MOUSE_MIDDLE),
            WM_XBUTTONDOWN | WM_XBUTTONUP => Some(if xbutton == 1 { VK_MOUSE_X1 } else { VK_MOUSE_X2 }),
            _ => None,
        };
        if let Some(vk) = vk {
            let pressed = matches!(msg, WM_MBUTTONDOWN | WM_XBUTTONDOWN);
            if pressed {
                // Middle click is too common to bind alone; only allow it in capture
                // mode if the user really wants it (they can).
                if on_press(vk) {
                    return LRESULT(1);
                }
            } else {
                on_release(vk);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
