#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app_audio;
mod audio;
mod changelog;
mod clip_view;
mod config;
mod disk;
mod events;
mod ffmpeg;
mod foreground;
mod hotkey;
mod icon_art;
mod library;
mod medal;
mod monitors;
mod paths;
mod player;
mod popup;
mod proc_audio;
mod recorder;
#[cfg(test)]
mod regression;
mod shell;
mod tray;
mod ui;
mod update;
mod upload;
mod widgets;

use parking_lot::Mutex;
use std::sync::Arc;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;

use crate::config::Settings;
use crate::events::AppEvent;
use crate::library::Library;
use crate::recorder::Capture;
use crate::ui::RavenApp;

/// GPUI Kit's default icons plus the few extra ones Raven ships itself (the
/// full icon catalog would add ~1,600 SVGs to the exe).
struct RavenAssets;

/// Asset paths of Raven's own icons, for `Icon::empty().path(..)`.
pub const PENCIL_ICON: &str = "raven/pencil.svg";
pub const VOLUME_ICON: &str = "raven/volume-2.svg";
pub const MUTED_ICON: &str = "raven/volume-x.svg";
pub const TRASH_ICON: &str = "raven/trash-2.svg";

const OWN_ICONS: &[(&str, &[u8])] = &[
    (TRASH_ICON, include_bytes!("../assets/trash-2.svg")),
    (PENCIL_ICON, include_bytes!("../assets/pencil.svg")),
    (VOLUME_ICON, include_bytes!("../assets/volume-2.svg")),
    (MUTED_ICON, include_bytes!("../assets/volume-x.svg")),
];

impl AssetSource for RavenAssets {
    fn load(&self, path: &str) -> anyhow::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if let Some((_, bytes)) = OWN_ICONS.iter().find(|(p, _)| *p == path) {
            return Ok(Some(std::borrow::Cow::Borrowed(bytes)));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        gpui_kit::assets::Assets.list(path)
    }
}

fn main() {
    let updated = std::env::args().any(|a| a == "--updated");
    let wait = std::time::Duration::from_secs(if updated { 30 } else { 0 });
    if !shell::claim_single_instance(wait) {
        return; // the running copy will show its window
    }
    paths::exe_dir(); // remember where we were started from, before any update renames us
    // Release builds have no console, so record panics where they can be read.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        paths::log(format!("panic: {info}"));
        default_hook(info);
    }));
    let start_hidden = std::env::args().any(|a| a == "--minimized");

    // A fresh update that didn't survive its first start: the previous
    // version has been put back and started instead.
    if update::check_trial(start_hidden) {
        return;
    }
    if updated {
        paths::log(format!("started Raven {} after an update", update::current_version()));
    } else if !update::is_source_build() {
        // An update that was downloaded but not installed yet goes in now,
        // before anything is running.
        if let Some((version, dir)) = update::staged() {
            paths::log(format!("installing the downloaded update to Raven {version}"));
            if update::install(&dir).is_ok() && update::relaunch(start_hidden).is_ok() {
                return;
            }
        }
    }
    update::clean_up();

    let (events_tx, events_rx) = crossbeam_channel::unbounded::<AppEvent>();
    let (hotkey_tx, hotkey_rx) = crossbeam_channel::unbounded();

    let library = Arc::new(Mutex::new(Library::open().expect("open library database")));
    let mut settings = Settings::load();
    let monitors = monitors::enumerate();
    settings.sync_monitors(&monitors);
    settings.save();
    if let Some(sound) = &settings.clip_sound {
        if let Err(e) = shell::set_clip_sound(Some(sound), false) {
            paths::log(format!("custom clip sound {}: {e}; using the built-in one", sound.display()));
        }
    }
    shell::set_clip_sound_volume(settings.clip_sound_volume);
    let _ = std::fs::create_dir_all(&settings.clips_dir);
    // Missing files can live on another, temporarily disconnected drive.
    // Their metadata stays until the user explicitly removes them.
    if settings.start_with_windows {
        let _ = shell::set_autostart(true); // keep the path current if the exe moved
    }

    let capture = Capture::new(library.clone(), events_tx.clone());
    if !ffmpeg::available() {
        let _ = events_tx.send(AppEvent::ClipFailed(
            "ffmpeg.exe wasn't found. Put it next to raven.exe (or in a bin folder beside it).".into(),
        ));
    }
    capture.apply(settings.clone(), monitors.clone());

    hotkey::start(hotkey_tx);
    ui::apply_hotkeys(&settings);
    ui::start_hotkey_dispatch(hotkey_rx, capture.clone(), events_tx.clone());
    tray::start(events_tx.clone());
    upload::init(events_tx.clone());
    update::start(events_tx.clone());
    medal::init(events_tx.clone());
    disk::start(events_tx.clone());
    {
        let tx = events_tx.clone();
        shell::on_show_request(move || {
            let _ = tx.send(AppEvent::ShowWindow);
        });
    }

    gpui_kit::application()
        .with_assets(RavenAssets)
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            gpui_kit::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);

            let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                // Raven draws its own title bar (see ui::window_buttons).
                titlebar: Some(TitlebarOptions { title: Some("Raven".into()), appears_transparent: true, ..Default::default() }),
                window_min_size: Some(size(px(900.), px(600.))),
                show: !start_hidden,
                ..Default::default()
            };
            let capture2 = capture.clone();
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| RavenApp::new(settings, monitors, capture2, library, events_rx, window, cx))
            })
            .expect("open main window");
            let capture3 = capture.clone();
            cx.on_app_quit(move |_| {
                capture3.stop_all();
                // Quitting normally also proves a fresh update works.
                update::trial_passed();
                async {}
            })
            .detach();
        });
}
