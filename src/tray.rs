//! System tray icon on its own thread (it needs a Win32 message loop).

use crossbeam_channel::Sender;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, MSG, PostThreadMessageW, TranslateMessage, WM_APP};

use crate::events::AppEvent;

pub use crate::icon_art::icon_rgba;

/// The tray icon's usual tooltip.
pub const TOOLTIP: &str = "Raven: recording";
/// Asks the tray thread to pick up `NEW_TOOLTIP`.
const WM_SET_TOOLTIP: u32 = WM_APP + 1;
static TRAY_THREAD: AtomicU32 = AtomicU32::new(0);
static NEW_TOOLTIP: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);

/// Change the tray icon's tooltip (from any thread).
pub fn set_tooltip(text: &str) {
    *NEW_TOOLTIP.lock() = Some(text.to_string());
    let thread = TRAY_THREAD.load(Ordering::SeqCst);
    if thread != 0 {
        unsafe {
            let _ = PostThreadMessageW(thread, WM_SET_TOOLTIP, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn start(events: Sender<AppEvent>) {
    std::thread::Builder::new()
        .name("raven-tray".into())
        .spawn(move || {
            let menu = Menu::new();
            let open = MenuItem::new("Open Raven", true, None);
            let pause = MenuItem::new("Pause / resume recording", true, None);
            let quit = MenuItem::new("Quit", true, None);
            let _ = menu.append_items(&[&open, &pause, &PredefinedMenuItem::separator(), &quit]);
            let icon = Icon::from_rgba(icon_rgba(32), 32, 32).ok();
            let mut builder = TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_tooltip(NEW_TOOLTIP.lock().take().unwrap_or_else(|| TOOLTIP.to_string()))
                .with_menu_on_left_click(false);
            if let Some(icon) = icon {
                builder = builder.with_icon(icon);
            }
            let _tray = match builder.build() {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("tray icon failed: {e}");
                    return;
                }
            };
            let (open_id, pause_id, quit_id) = (open.id().clone(), pause.id().clone(), quit.id().clone());
            let tx = events.clone();
            MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
                let ev = if e.id == open_id {
                    AppEvent::ShowWindow
                } else if e.id == pause_id {
                    AppEvent::TogglePause
                } else if e.id == quit_id {
                    AppEvent::Quit
                } else {
                    return;
                };
                let _ = tx.send(ev);
            })));
            let tx = events.clone();
            TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
                if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                    let _ = tx.send(AppEvent::ShowWindow);
                }
            }));
            TRAY_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
            unsafe {
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    if msg.message == WM_SET_TOOLTIP {
                        if let Some(t) = NEW_TOOLTIP.lock().take() {
                            let _ = _tray.set_tooltip(Some(t));
                        }
                        continue;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        })
        .expect("spawn tray thread");
}
