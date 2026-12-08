//! Watches free space on the drive the clips go to. Once it's full, the
//! replay buffer and every clip fail over and over, so warn well before that:
//! in the tray icon's tooltip and in the app.

use crossbeam_channel::Sender;
use std::path::Path;
use std::time::Duration;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::core::HSTRING;

use crate::config::Settings;
use crate::events::AppEvent;
use crate::{paths, tray};

/// Warn below this much free space...
const LOW: u64 = 2 * 1024 * 1024 * 1024;
/// ...and stop warning once there's this much again (so it doesn't flicker).
const OK_AGAIN: u64 = 3 * 1024 * 1024 * 1024;
const CHECK_EVERY: Duration = Duration::from_secs(30);

/// Free bytes on the drive holding `dir` (or the nearest folder above it that
/// exists).
pub fn free_space(dir: &Path) -> Option<u64> {
    let existing = dir.ancestors().find(|d| d.exists())?;
    let mut free = 0u64;
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(existing.as_os_str()), Some(&mut free), None, None).ok()? };
    Some(free)
}

/// "D:" for a path on D:.
pub fn drive_name(dir: &Path) -> String {
    dir.components()
        .next()
        .map(|c| c.as_os_str().to_string_lossy().trim_end_matches('\\').to_string())
        .unwrap_or_default()
}

/// Check every so often; sends `AppEvent::DiskLow(Some(free bytes))` when the
/// clips drive runs low (and as it keeps shrinking), `DiskLow(None)` once
/// there's room again.
pub fn start(events: Sender<AppEvent>) {
    std::thread::Builder::new()
        .name("raven-disk".into())
        .spawn(move || {
            let mut low = false;
            let mut last_sent: Option<u64> = None;
            loop {
                let dir = Settings::load().clips_dir;
                if let Some(free) = free_space(&dir) {
                    let now_low = if low { free < OK_AGAIN } else { free < LOW };
                    if now_low != low {
                        paths::log(format!(
                            "clips drive {} has {} MB free{}",
                            drive_name(&dir),
                            free / (1024 * 1024),
                            if now_low { ": warning that it's nearly full" } else { " again" }
                        ));
                    }
                    if now_low {
                        // Update the numbers as it fills, but not for every byte.
                        let moved = last_sent.is_none_or(|l| l.abs_diff(free) >= 100 * 1024 * 1024);
                        if !low || moved {
                            last_sent = Some(free);
                            let _ = events.send(AppEvent::DiskLow(Some(free)));
                            tray::set_tooltip(&format!(
                                "Raven: {} is nearly full ({} left)",
                                drive_name(&dir),
                                crate::ui::fmt_size(free)
                            ));
                        }
                    } else if low {
                        last_sent = None;
                        let _ = events.send(AppEvent::DiskLow(None));
                        tray::set_tooltip(tray::TOOLTIP);
                    }
                    low = now_low;
                }
                std::thread::sleep(CHECK_EVERY);
            }
        })
        .expect("spawn disk thread");
}
