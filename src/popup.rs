//! The small "Clip saved" popup over the game, on the screen that was clipped.
//!
//! A plain always-on-top window that never takes focus, lets clicks through
//! and is hidden from screen capture, so it doesn't end up in the next clip.
//! Games in exclusive fullscreen draw over it.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::config::{PopupCorner, PopupSettings};
use crate::monitors::Monitor;
use crate::paths;

const FADE_IN: Duration = Duration::from_millis(140);
const FADE_OUT: Duration = Duration::from_millis(260);

/// The popup each screen (device name) is showing. A newer one takes over.
static CURRENT: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

fn is_current(screen: &str, id: u64) -> bool {
    CURRENT.lock().as_ref().and_then(|c| c.get(screen)) == Some(&id)
}

/// Show a capture-excluded popup on the affected screen.
pub fn show(monitor: &Monitor, title: &str, detail: &str, ok: bool, prefs: PopupSettings) {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let screen = monitor.device_name.clone();
    CURRENT.lock().get_or_insert_default().insert(screen.clone(), id);
    let (rect, hmonitor) = (monitor.rect, monitor.hmonitor);
    let (title, detail) = (title.to_string(), detail.to_string());
    let _ = std::thread::Builder::new().name("raven-popup".into()).spawn(move || {
        let scale = scale_of(hmonitor) * prefs.percent.clamp(85, 125) as f32 / 100.0;
        let Some(card) = Card::draw(&title, &detail, ok, scale) else { return };
        if let Err(e) = run(&card, rect, scale, prefs, true, || is_current(&screen, id)) {
            paths::log(format!("clip popup: {e}"));
        }
    });
}

/// 1.0 at 100% display scaling, 1.5 at 150%, ...
fn scale_of(hmonitor: u64) -> f32 {
    let (mut x, mut y) = (0u32, 0u32);
    let ok = unsafe { GetDpiForMonitor(HMONITOR(hmonitor as *mut _), MDT_EFFECTIVE_DPI, &mut x, &mut y) }.is_ok();
    if ok && x > 0 { x as f32 / 96.0 } else { 1.0 }
}

fn placement(screen: RECT, size: SIZE, scale: f32, corner: PopupCorner) -> (i32, i32, f32) {
    let margin = (20.0 * scale).round() as i32;
    let left = matches!(corner, PopupCorner::TopLeft | PopupCorner::BottomLeft);
    let top = matches!(corner, PopupCorner::TopLeft | PopupCorner::TopRight);
    let x = if left { screen.left + margin } else { screen.right - size.cx - margin };
    let y = if top { screen.top + margin } else { screen.bottom - size.cy - margin };
    (x, y, if left { -14.0 * scale } else { 14.0 * scale })
}

/// Show `card` until its time is up or `keep_going` says no.
fn run(card: &Card, screen: RECT, scale: f32, prefs: PopupSettings, hide_from_capture: bool, keep_going: impl Fn() -> bool) -> windows::core::Result<()> {
    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        let class = w!("RavenClipPopup");
        // Fails if an earlier popup already registered it, which is fine.
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance, lpszClassName: class, ..Default::default() });
        let (x, y, slide) = placement(screen, card.size, scale, prefs.corner);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            class,
            w!("Raven clip popup"),
            WS_POPUP,
            x,
            y,
            card.size.cx,
            card.size.cy,
            None,
            None,
            Some(instance),
            None,
        )?;
        struct Destroy(HWND);
        impl Drop for Destroy {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        let _destroy = Destroy(hwnd);
        if hide_from_capture {
            // Needs Windows 10 2004. Older ones would record the popup into
            // clips, so there it's better not to show it at all.
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)?;
        }

        let started = Instant::now();
        let hold = Duration::from_millis(prefs.duration_ms.clamp(1000, 6000) as u64);
        let total = FADE_IN + hold + FADE_OUT;
        let mut drawn = None;
        while started.elapsed() < total && keep_going() {
            let t = started.elapsed();
            let shown = if t < FADE_IN {
                t.as_secs_f32() / FADE_IN.as_secs_f32()
            } else {
                (total.saturating_sub(t).as_secs_f32() / FADE_OUT.as_secs_f32()).min(1.0)
            };
            let eased = 1.0 - (1.0 - shown).powi(3);
            // Slides in from the chosen side; fades out in place.
            let dx = if t < FADE_IN { (slide * (1.0 - eased)) as i32 } else { 0 };
            let frame = (dx, (eased * 255.0) as u8);
            if drawn != Some(frame) {
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: frame.1,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                UpdateLayeredWindow(
                    hwnd,
                    None,
                    Some(&POINT { x: x + dx, y }),
                    Some(&card.size),
                    Some(card.dc),
                    Some(&POINT::default()),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                )?;
                if drawn.is_none() {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
                drawn = Some(frame);
            }
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            let fading = t < FADE_IN || t >= FADE_IN + hold;
            std::thread::sleep(Duration::from_millis(if fading { 12 } else { 40 }));
        }
    }
    Ok(())
}

/// The popup's picture: premultiplied BGRA in a GDI bitmap.
struct Card {
    dc: HDC,
    bitmap: HBITMAP,
    size: SIZE,
    #[cfg_attr(not(test), allow(dead_code))]
    bits: *mut u8,
}

impl Drop for Card {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bitmap.into());
        }
    }
}

impl Card {
    fn draw(title: &str, detail: &str, ok: bool, scale: f32) -> Option<Self> {
        let px = |v: f32| (v * scale).round() as i32;
        let (pad, icon, gap) = (px(16.0), px(32.0), px(12.0));
        let title = format!("Raven  ·  {title}");
        let logo = crate::icon_art::icon_rgba(icon as u32);
        let (title_h, detail_h) = (px(20.0), px(17.0));
        let height = px(64.0);
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let title_font = font(px(15.0), 600);
            let detail_font = font(px(12.5), 400);
            let content = measure(dc, title_font, &title).max(measure(dc, detail_font, detail));
            let text_w = (content + px(2.0)).clamp(px(180.0), px(300.0));
            let size = SIZE { cx: pad + icon + gap + text_w + pad, cy: height };

            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: size.cx,
                    biHeight: -size.cy, // top row first
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            let card = Card { dc, bitmap, size, bits: bits as *mut u8 };
            SelectObject(dc, bitmap.into());

            // GDI can't draw text with transparency, so the text goes in first,
            // red (title) and green (detail) on black; how bright a pixel
            // came out is then how much of the text colour it gets.
            SetBkMode(dc, TRANSPARENT);
            let left = pad + icon + gap;
            let top = (height - title_h - detail_h - px(1.0)) / 2;
            text(dc, title_font, &title, 0x0000FF, RECT { left, top, right: left + text_w, bottom: top + title_h });
            let top = top + title_h + px(1.0);
            text(dc, detail_font, detail, 0x00FF00, RECT { left, top, right: left + text_w, bottom: top + detail_h });
            let _ = GdiFlush();
            SelectObject(dc, GetStockObject(SYSTEM_FONT));
            let _ = DeleteObject(title_font.into());
            let _ = DeleteObject(detail_font.into());

            let pixels = std::slice::from_raw_parts_mut(card.bits, (size.cx * size.cy * 4) as usize);
            let (w, h) = (size.cx as f32, size.cy as f32);
            // Mirror GPUI Kit's dark popover, border, foreground and muted text.
            let title_color = if ok { [0xfa; 3] } else { [0xf8, 0x71, 0x71] };
            for (i, p) in pixels.chunks_exact_mut(4).enumerate() {
                let x = (i as i32 % size.cx) as f32 + 0.5;
                let y = (i as i32 / size.cx) as f32 + 0.5;
                let (detail_cov, title_cov) = (p[1] as f32 / 255.0, p[2] as f32 / 255.0);
                // Distance inside the rounded card.
                let radius = 8.0 * scale;
                let qx = (x - w / 2.0).abs() - (w / 2.0 - radius);
                let qy = (y - h / 2.0).abs() - (h / 2.0 - radius);
                let edge = radius - (qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0));
                let card_cov = (edge + 0.5).clamp(0.0, 1.0);
                let border = (scale.max(1.0) - edge + 0.5).clamp(0.0, 1.0);

                let mut c = [0x0au8; 3].map(f32::from);
                let mut over = |color: [u8; 3], a: f32| {
                    for (c, n) in c.iter_mut().zip(color) {
                        *c += (n as f32 - *c) * a;
                    }
                };
                over([0x26; 3], border);
                let ix = i as i32 % size.cx - pad;
                let iy = i as i32 / size.cx - (height - icon) / 2;
                if (0..icon).contains(&ix) && (0..icon).contains(&iy) {
                    let j = ((iy * icon + ix) * 4) as usize;
                    over([logo[j], logo[j + 1], logo[j + 2]], logo[j + 3] as f32 / 255.0);
                }
                over(title_color, title_cov);
                over([0xa3; 3], detail_cov);
                let alpha = card_cov;
                p[0] = (c[2] * alpha).round() as u8;
                p[1] = (c[1] * alpha).round() as u8;
                p[2] = (c[0] * alpha).round() as u8;
                p[3] = (alpha * 255.0).round() as u8;
            }
            Some(card)
        }
    }
}

unsafe fn font(height: i32, weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            PCWSTR(w!("Segoe UI").as_ptr()),
        )
    }
}

const TEXT_FLAGS: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_SINGLELINE.0 | DT_NOPREFIX.0 | DT_VCENTER.0 | DT_END_ELLIPSIS.0);

unsafe fn measure(dc: HDC, font: HFONT, s: &str) -> i32 {
    // Measure the full line before applying DrawText's ellipsis at the width cap.
    let mut size = SIZE::default();
    unsafe {
        SelectObject(dc, font.into());
        let _ = GetTextExtentPoint32W(dc, &utf16(s), &mut size);
    }
    size.cx
}

unsafe fn text(dc: HDC, font: HFONT, s: &str, color: u32, mut at: RECT) {
    unsafe {
        SelectObject(dc, font.into());
        SetTextColor(dc, COLORREF(color));
        DrawTextW(dc, &mut utf16(s), &mut at, TEXT_FLAGS);
    }
}

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixels(card: &Card) -> &[u8] {
        unsafe { std::slice::from_raw_parts(card.bits, (card.size.cx * card.size.cy * 4) as usize) }
    }

    #[test]
    fn positions_on_offset_monitor() {
        let screen = RECT { left: -1920, top: -100, right: 0, bottom: 980 };
        let pos = |corner| placement(screen, SIZE { cx: 320, cy: 80 }, 1.25, corner);
        assert_eq!(pos(PopupCorner::TopLeft), (-1895, -75, -17.5));
        assert_eq!(pos(PopupCorner::TopRight), (-345, -75, 17.5));
        assert_eq!(pos(PopupCorner::BottomLeft), (-1895, 875, -17.5));
        assert_eq!(pos(PopupCorner::BottomRight), (-345, 875, 17.5));
    }

    #[test]
    fn raven_logo_and_failure_title_scale_with_display() {
        for scale in [1.0f32, 1.25, 1.5, 2.0] {
            for ok in [true, false] {
                let (title, detail) = if ok {
                    ("Clip saved", "Counter-Strike 2 · 30 s")
                } else {
                    ("No clip saved", "Recording is paused.")
                };
                let card = Card::draw(title, detail, ok, scale).unwrap();
                let w = card.size.cx as usize;
                let mid = card.size.cy as usize / 2;
                let center = (mid * w + mid) * 4;
                assert_eq!(&pixels(&card)[center..center + 4], &[0x4d, 0x48, 0xe5, 255]);
                let title_pixels = pixels(&card).chunks_exact(w * 4).take(mid)
                    .flat_map(|row| row[(card.size.cy as usize * 4)..].chunks_exact(4));
                let red = title_pixels.filter(|p| p[2] > 160 && p[1] < 130).count();
                assert_eq!(red > 20, !ok);
            }
        }
    }

    #[test]
    fn draws_a_card() {
        let card = Card::draw("Clip saved", "Counter-Strike 2 · 30 s", true, 1.0).unwrap();
        let px = pixels(&card);
        assert_eq!(px[3], 0, "the corners are see-through");
        let middle = ((card.size.cy / 2) * card.size.cx + card.size.cx - 8) as usize * 4;
        assert!(px[middle + 3] > 240);
        // Premultiplied: no colour is brighter than its alpha.
        assert!(px.chunks_exact(4).all(|p| p[..3].iter().all(|c| *c <= p[3])));
        // The text made it in.
        assert!(px.chunks_exact(4).filter(|p| p[0] > 230 && p[2] > 230).count() > 50);

        // A long name is cut off instead of stretching the popup.
        let long = Card::draw("Clip saved", &"A very long game name ".repeat(20), true, 1.0).unwrap();
        assert!(long.size.cx > card.size.cx);
        assert!(long.size.cx < 400);
    }

    /// Shows real popups on the main screen and records it with and without
    /// hiding them from capture. Pictures go to target\tmp to look at.
    #[test]
    #[ignore = "shows popups on the screen"]
    fn popup_is_not_recorded() {
        let monitor = crate::monitors::enumerate().into_iter().find(|m| m.primary).unwrap();
        let scale = scale_of(monitor.hmonitor);
        let grab = |name: &str, hidden: bool| {
            let card = Card::draw("Clip saved", "Counter-Strike 2 · 15 s", true, scale).unwrap();
            let size = card.size;
            let path = std::path::Path::new("target/tmp").join(name);
            let out = path.clone();
            let args = format!("ddagrab=output_idx={}:framerate=30,hwdownload,format=bgra", monitor.output);
            let grabber = std::thread::spawn(move || {
                std::process::Command::new(crate::paths::ffmpeg())
                    .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", &args])
                    .args(["-ss", "0.5", "-frames:v", "1", "-update", "1"])
                    .arg(out)
                    .status()
                    .unwrap()
            });
            run(&card, monitor.rect, scale, PopupSettings::default(), hidden, || true).unwrap();
            assert!(grabber.join().unwrap().success());
            (path, size)
        };
        let (seen, size) = grab("popup-seen.png", false);
        let (hidden, _) = grab("popup-hidden.png", true);
        // Check just the record dot, so red pixels elsewhere don't count.
        let dot = |path: &std::path::Path| {
            let margin = (20.0 * scale).round() as i32;
            let side = (8.0 * scale).round() as i32;
            let inset = (size.cy - side) / 2;
            let x = monitor.width() - size.cx - margin + inset;
            let y = margin + inset;
            let crop = format!("crop={side}:{side}:{x}:{y},format=rgb24");
            let out = std::process::Command::new(crate::paths::ffmpeg())
                .args(["-loglevel", "error", "-i"])
                .arg(path)
                .args(["-vf", &crop, "-f", "rawvideo", "-"])
                .output()
                .unwrap();
            assert!(out.status.success());
            let matches = out.stdout.chunks_exact(3).filter(|p| {
                p[0].abs_diff(0xe5) < 12 && p[1].abs_diff(0x48) < 12 && p[2].abs_diff(0x4d) < 12
            }).count();
            matches as f32 / (side * side) as f32
        };
        assert!(dot(&seen) > 0.8, "the popup shows on screen");
        assert!(dot(&hidden) < 0.2, "and isn't recorded");
    }
}
