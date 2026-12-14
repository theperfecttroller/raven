//! Main window: sidebar, clip grid, settings.

use crossbeam_channel::{Receiver, Sender};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::*;
use gpui_kit::*;
use crate::widgets::*;
use gpui_kit::prelude::FluentBuilder as _;

use crate::app_audio;
use crate::audio;
use crate::changelog;
use crate::clip_view::{ClipView, ClipViewEvent};
use crate::config::{EncoderChoice, PopupCorner, Quality, Resolution, Settings};
use crate::events::AppEvent;
use crate::hotkey::{self, ClipTarget, HotkeyEvent};
use crate::library::{Album, Clip, Library};
use crate::disk;
use crate::medal;
use crate::monitors::{self, Monitor};
use crate::recorder::{Capture, RecStatus};
use crate::shell;
use crate::paths;
use crate::update;

#[derive(Clone, PartialEq)]
pub enum Page {
    All,
    Favorites,
    App(String),
    Album(i64),
    Tag(String),
    Trash,
    Settings,
}

#[derive(Clone, Copy, PartialEq)]
enum SortBy {
    Newest,
    Oldest,
    Longest,
    Largest,
    Title,
}

impl SortBy {
    const ALL: [SortBy; 5] = [SortBy::Newest, SortBy::Oldest, SortBy::Longest, SortBy::Largest, SortBy::Title];
    fn label(self) -> &'static str {
        match self {
            SortBy::Newest => "Newest first",
            SortBy::Oldest => "Oldest first",
            SortBy::Longest => "Longest first",
            SortBy::Largest => "Largest first",
            SortBy::Title => "Title (A–Z)",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTab { Recording, Audio, Storage, App, Advanced }

#[derive(Default)]
struct SidebarCounts {
    favorites: usize,
    groups: Vec<(String, usize)>,
    tags: Vec<String>,
    albums: HashMap<i64, usize>,
}

impl SidebarCounts {
    fn new(clips: &[Clip]) -> Self {
        let mut tags: Vec<_> = Library::tag_set(clips).into_iter().collect();
        tags.sort_by_cached_key(|t| t.to_lowercase());
        let mut albums = HashMap::new();
        for clip in clips {
            for &id in &clip.albums {
                *albums.entry(id).or_default() += 1;
            }
        }
        Self {
            favorites: clips.iter().filter(|c| c.favorite).count(),
            groups: Library::app_groups(clips),
            tags,
            albums,
        }
    }
}

pub struct RavenApp {
    settings_tab: SettingsTab,
    last_recording_alert: HashMap<String, std::time::Instant>,
    settings: Settings,
    monitors: Vec<Monitor>,
    capture: Capture,
    library: Arc<Mutex<Library>>,
    /// Clips in the library (not in the trash).
    clips: Vec<Clip>,
    /// Clips in Raven's trash, most recently deleted first.
    trash: Vec<Clip>,
    /// Indices into clips. Invalidated along with the sidebar counts on reload.
    grid: Vec<usize>,
    grid_key: Option<(Page, SortBy, String)>,
    grid_size: u64,
    sidebar: SidebarCounts,
    /// Clips being saved right now (key, game): placeholder cards lead the grid.
    saving: Vec<(u64, String)>,
    /// Their games, for the ones leading the grid on this page.
    grid_saving: Vec<String>,
    albums: Vec<Album>,
    statuses: Vec<(Monitor, RecStatus)>,
    page: Page,
    sort: SortBy,
    sort_select: Entity<SelectState<Vec<String>>>,
    search: Entity<InputState>,
    new_album: Entity<InputState>,
    show_new_album: bool,
    album_rename: Entity<InputState>,
    renaming_album: bool,
    clips_dir_input: Entity<InputState>,
    max_gb_input: Entity<InputState>,
    upload_server_input: Entity<InputState>,
    upload_key_input: Entity<InputState>,
    /// Settings → clip sound volume, in percent.
    clip_volume: Entity<SliderState>,
    capturing_for: Option<ClipTarget>,
    assignment: u64,
    mic_select: Entity<SelectState<Vec<String>>>,
    /// "Add app" for apps on their own track: apps playing sound right now.
    app_select: Entity<SelectState<Vec<String>>>,
    /// (exe name, display name) of the apps playing sound, refreshed every
    /// few seconds while Settings is open.
    apps_playing: Vec<(String, String)>,
    /// Display names seen for exe names ("spotify" → "Spotify").
    app_names: HashMap<String, String>,
    selects: SettingSelects,
    detail: Option<Entity<ClipView>>,
    hwnd: Option<isize>,
    /// Clips ticked in the library grid.
    selected: HashSet<i64>,
    /// Last clip clicked while selecting; Shift-click selects up to here.
    select_anchor: Option<i64>,
    /// The Delete button was pressed once and is asking for confirmation.
    confirm_delete: bool,
    /// Clip whose title is being edited in place on its card.
    renaming_clip: Option<i64>,
    clip_rename: Entity<InputState>,
    /// Card under the mouse (shows its rename pencil).
    hovered_card: Option<i64>,
    /// The open clip's player is fullscreen: show only it, no sidebar or title bar.
    fullscreen: bool,
    /// Trashed clip whose "Delete forever" was pressed once (asking to confirm).
    confirm_purge: Option<i64>,
    /// "Empty trash" was pressed once.
    confirm_empty: bool,
    /// Settings: the "Uninstall Raven" confirmation is open, and whether it
    /// should delete the clips too.
    confirm_uninstall: bool,
    uninstall_clips: bool,
    /// Version whose "ready to install" toast was already shown.
    update_toast_for: Option<String>,
    /// Medal albums ticked for import (`None` until a scan finds some).
    medal_albums: Option<HashSet<String>>,
    /// Medal import: also bring clips that aren't in a ticked album.
    medal_all: bool,
    /// Free space left on the clips drive, while it's nearly full.
    disk_low: Option<u64>,
    _tasks: Vec<Task<()>>,
}

impl RavenApp {
    pub fn new(
        settings: Settings,
        monitors: Vec<Monitor>,
        capture: Capture,
        library: Arc<Mutex<Library>>,
        events: Receiver<AppEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search clips, games, tags…"));
        let new_album = cx.new(|cx| InputState::new(window, cx).placeholder("Album name"));
        let album_rename = cx.new(|cx| InputState::new(window, cx).placeholder("New name"));
        let clip_rename = cx.new(|cx| InputState::new(window, cx).placeholder("Clip name"));

        let clip_len_label = |n: u32| {
            if n % 60 == 0 {
                format!("{} min", n / 60)
            } else if n > 60 {
                format!("{} min {} s", n / 60, n % 60)
            } else {
                format!("{n} seconds")
            }
        };
        let selects = SettingSelects {
            popup_corner: Self::setting_select(
                vec![(PopupCorner::TopRight, "Top right".into()), (PopupCorner::TopLeft, "Top left".into()),
                     (PopupCorner::BottomRight, "Bottom right".into()), (PopupCorner::BottomLeft, "Bottom left".into())],
                settings.popup.corner, false, |s, v| s.popup.corner = v, window, cx,
            ),
            popup_size: Self::setting_select(
                vec![(85, "Small".into()), (100, "Medium".into()), (125, "Large".into())],
                settings.popup.percent, false, |s, v| s.popup.percent = v, window, cx,
            ),
            popup_time: Self::setting_select(
                vec![(1200, "1.2 seconds".into()), (2400, "2.4 seconds".into()), (4000, "4 seconds".into()), (6000, "6 seconds".into())],
                settings.popup.duration_ms, false, |s, v| s.popup.duration_ms = v, window, cx,
            ),
            clip_len: Self::setting_select(
                [15u32, 30, 60, 90, 120, 300].map(|n| (n, clip_len_label(n))).to_vec(),
                settings.clip_secs,
                true,
                |s, v| s.clip_secs = v,
                window,
                cx,
            ),
            short_clip_len: Self::setting_select(
                [5u32, 10, 15, 20, 30].map(|n| (n, clip_len_label(n))).to_vec(),
                settings.short_clip_secs,
                false,
                |s, v| s.short_clip_secs = v,
                window,
                cx,
            ),
            fps: Self::setting_select(
                [30u32, 60, 120].map(|n| (n, format!("{n} fps"))).to_vec(),
                settings.fps,
                true,
                |s, v| s.fps = v,
                window,
                cx,
            ),
            quality: Self::setting_select(
                Quality::ALL.map(|q| (q, q.label().to_string())).to_vec(),
                settings.quality,
                true,
                |s, v| s.quality = v,
                window,
                cx,
            ),
            resolution: Self::setting_select(
                Resolution::ALL.map(|q| (q, q.label().to_string())).to_vec(),
                settings.resolution,
                true,
                |s, v| s.resolution = v,
                window,
                cx,
            ),
            encoder: Self::setting_select(
                EncoderChoice::ALL.map(|q| (q, q.label().to_string())).to_vec(),
                settings.encoder,
                true,
                |s, v| s.encoder = v,
                window,
                cx,
            ),
        };

        let sort_select = cx.new(|cx| {
            SelectState::new(SortBy::ALL.map(|s| s.label().to_string()).to_vec(), Some(IndexPath::new(0)), window, cx)
        });
        cx.subscribe_in(&sort_select, window, |this, _, ev: &SelectEvent<Vec<String>>, _, cx| {
            let SelectEvent::Confirm(Some(label)) = ev else { return };
            if let Some(s) = SortBy::ALL.into_iter().find(|s| s.label() == label) {
                this.sort = s;
                cx.notify();
            }
        })
        .detach();

        // Microphone dropdown: first entry is the Windows default device.
        let mic_devices = audio::input_device_names();
        let mic_select = {
            let mut items = vec![DEFAULT_MIC.to_string()];
            items.extend(mic_devices.iter().cloned());
            let current = settings.mic_device.as_ref().and_then(|n| mic_devices.iter().position(|d| d == n)).map(|i| i + 1).unwrap_or(0);
            cx.new(|cx| SelectState::new(items, Some(IndexPath::new(current)), window, cx))
        };
        cx.subscribe_in(&mic_select, window, |this, _, ev: &SelectEvent<Vec<String>>, _, cx| {
            let SelectEvent::Confirm(Some(name)) = ev else { return };
            let name = (name != DEFAULT_MIC).then(|| name.clone());
            if name != this.settings.mic_device {
                this.update_settings(true, cx, |s| s.mic_device = name);
            }
        })
        .detach();
        let app_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        cx.subscribe_in(&app_select, window, |this, _, ev: &SelectEvent<Vec<String>>, window, cx| {
            let SelectEvent::Confirm(Some(name)) = ev else { return };
            if let Some((exe, _)) = this.apps_playing.iter().find(|(_, n)| n == name).cloned() {
                if !this.settings.own_track_apps.contains(&exe) {
                    this.update_settings(true, cx, |s| s.own_track_apps.push(exe));
                }
            }
            this.app_select.update(cx, |s, cx| s.set_selected_index(None, window, cx));
            let playing = this.apps_playing.clone();
            this.set_apps_playing(playing, window, cx);
        })
        .detach();
        // Keep "Add app" up to date while Settings is open.
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let open = this.update(cx, |this, _| this.page == Page::Settings && this.settings_tab == SettingsTab::Audio).unwrap_or(false);
                if open {
                    let apps = cx.background_executor().spawn(async { app_audio::apps_with_sound() }).await;
                    if this.update_in(cx, |this, window, cx| this.set_apps_playing(apps, window, cx)).is_err() {
                        break;
                    }
                }
                cx.background_executor().timer(Duration::from_secs(3)).await;
            }
        })
        .detach();
        // Enter or clicking away saves the new clip title.
        cx.subscribe_in(&clip_rename, window, |this, _, ev: &InputEvent, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.finish_rename(true, window, cx);
            }
        })
        .detach();
        let clips_dir_input =
            cx.new(|cx| InputState::new(window, cx).default_value(settings.clips_dir.to_string_lossy().to_string()));
        let max_gb_input = cx.new(|cx| InputState::new(window, cx).default_value(format!("{}", settings.max_library_gb)));
        let upload_server_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://raven-clips.example.workers.dev")
                .default_value(settings.upload_server.clone())
        });
        let upload_key_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("rvn_…").masked(true).default_value(settings.upload_key.clone())
        });

        cx.subscribe_in(&search, window, |_, _, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        cx.subscribe_in(&new_album, window, |this, state, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                let name = state.read(cx).value().to_string();
                if !name.trim().is_empty() {
                    if let Ok(id) = this.library.lock().create_album(&name) {
                        this.page = Page::Album(id);
                    }
                    state.update(cx, |s, cx| s.set_value("", window, cx));
                    this.show_new_album = false;
                    this.reload(cx);
                }
            }
        })
        .detach();
        cx.subscribe_in(&album_rename, window, |this, state, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                let name = state.read(cx).value().trim().to_string();
                if !name.is_empty() {
                    match this.page.clone() {
                        Page::Album(id) => {
                            let _ = this.library.lock().rename_album(id, &name);
                        }
                        Page::App(old) if old != name => {
                            if this.library.lock().rename_game(&old, &name).is_ok() {
                                this.page = Page::App(name);
                            }
                        }
                        _ => {}
                    }
                }
                state.update(cx, |s, cx| s.set_value("", window, cx));
                this.renaming_album = false;
                this.reload(cx);
            }
        })
        .detach();
        cx.subscribe_in(&clips_dir_input, window, |this, state, ev: &InputEvent, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                let v = state.read(cx).value().trim().to_string();
                let Ok(p) = std::path::absolute(&v) else {
                    window.push_notification(Notification::error("Invalid clips folder"), cx);
                    return;
                };
                if !v.is_empty() && p != this.settings.clips_dir {
                    if std::fs::create_dir_all(&p).is_ok() {
                        this.update_settings(true, cx, |s| s.clips_dir = p);
                        window.push_notification(Notification::success("Clips folder changed"), cx);
                    } else {
                        window.push_notification(Notification::error("Couldn't create that folder"), cx);
                    }
                }
            }
        })
        .detach();
        cx.subscribe_in(&upload_server_input, window, |this, state, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                let v = state.read(cx).value().trim().trim_end_matches('/').to_string();
                let v = if v.is_empty() { v } else { crate::upload::normalize_server(&v).unwrap_or(v) };
                this.update_settings(false, cx, |s| s.upload_server = v);
            }
        })
        .detach();
        cx.subscribe_in(&upload_key_input, window, |this, state, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                let v = state.read(cx).value().trim().to_string();
                this.update_settings(false, cx, |s| s.upload_key = v);
            }
        })
        .detach();
        cx.subscribe_in(&max_gb_input, window, |this, state, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                if let Ok(gb) = state.read(cx).value().trim().parse::<f64>() {
                    if gb > 0.0 && gb != this.settings.max_library_gb {
                        this.update_settings(false, cx, |s| s.max_library_gb = gb);
                    }
                }
            }
        })
        .detach();

        let clip_volume = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(shell::MAX_CLIP_SOUND_VOLUME as f32)
                .step(10.0)
                .default_value(settings.clip_sound_volume.min(shell::MAX_CLIP_SOUND_VOLUME) as f32)
        });
        cx.subscribe_in(&clip_volume, window, |this, _, ev: &SliderEvent, _, cx| {
            // The label follows while dragging; letting go plays the sound at
            // the new volume so it can be judged by ear.
            if let SliderEvent::Release(v) = ev {
                let pct = v.start().round().max(0.0) as u32;
                this.update_settings(false, cx, |s| s.clip_sound_volume = pct);
                shell::set_clip_sound_volume(pct);
                shell::play_clip_sound();
            }
            cx.notify();
        })
        .detach();

        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.cancel_assignment();
                cx.notify();
            }
        }).detach();

        // Close button hides to tray instead of quitting.
        window.on_window_should_close(cx, {
            let this = cx.entity().downgrade();
            move |window, cx| {
                let to_tray = this.upgrade().map(|e| e.read(cx).settings.close_to_tray).unwrap_or(false);
                if to_tray {
                    if let Some(e) = this.upgrade() {
                        e.update(cx, |app, cx| {
                            app.cancel_assignment();
                            app.detail = None; // stop playback
                            app.fullscreen = false;
                            cx.notify();
                        });
                    }
                    if window.is_fullscreen() {
                        window.toggle_fullscreen();
                    }
                    hide_own_window();
                    false
                } else {
                    cx.quit();
                    true
                }
            }
        });

        // Pump background events.
        let pump = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(50)).await;
                let mut batch = Vec::new();
                while let Ok(ev) = events.try_recv() {
                    batch.push(ev);
                }
                if batch.is_empty() {
                    continue;
                }
                let ok = this.update_in(cx, |this, window, cx| {
                    for ev in batch {
                        this.handle_event(ev, window, cx);
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        });

        // The first start of a newer version shows what changed since the
        // last one this PC saw.
        let mut settings = settings;
        let current = update::current_version();
        let news = if settings.last_seen_version.is_empty() {
            // From before Raven remembered it: only right after an update.
            if std::env::args().any(|a| a == "--updated") { changelog::since(None, &current) } else { Vec::new() }
        } else {
            changelog::since(Some(&settings.last_seen_version), &current)
        };
        // Never lowered, so an update that was undone shows its news again
        // when it's installed for good.
        if settings.last_seen_version.is_empty() || update::is_newer(&current, &settings.last_seen_version) {
            settings.last_seen_version = current;
            settings.save();
        }

        let mut app = Self {
            settings,
            monitors,
            capture,
            library,
            clips: Vec::new(),
            trash: Vec::new(),
            grid: Vec::new(),
            grid_key: None,
            grid_size: 0,
            sidebar: SidebarCounts::default(),
            saving: Vec::new(),
            grid_saving: Vec::new(),
            albums: Vec::new(),
            settings_tab: SettingsTab::Recording,
            last_recording_alert: HashMap::new(),
            statuses: Vec::new(),
            page: Page::All,
            sort: SortBy::Newest,
            sort_select,
            search,
            new_album,
            show_new_album: false,
            album_rename,
            renaming_album: false,
            clips_dir_input,
            max_gb_input,
            upload_server_input,
            upload_key_input,
            clip_volume,
            capturing_for: None,
            assignment: 0,
            mic_select,
            app_select,
            apps_playing: Vec::new(),
            app_names: HashMap::new(),
            selects,
            detail: None,
            hwnd: None,
            selected: HashSet::new(),
            select_anchor: None,
            confirm_delete: false,
            renaming_clip: None,
            clip_rename,
            hovered_card: None,
            fullscreen: false,
            confirm_purge: None,
            confirm_empty: false,
            confirm_uninstall: false,
            uninstall_clips: false,
            update_toast_for: None,
            medal_albums: None,
            medal_all: false,
            disk_low: None,
            _tasks: vec![pump],
        };
        app.reload(cx);
        app.statuses = app.capture.statuses();
        if !news.is_empty() {
            // Dialogs need the window to be finished first.
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(300)).await;
                let _ = this.update_in(cx, |_, window, cx| {
                    let title = format!("What's new in Raven {}", update::current_version());
                    show_changelog(news, title, window, cx);
                });
            })
            .detach();
        }
        app
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let lib = self.library.lock();
        let (mut trash, clips): (Vec<Clip>, Vec<Clip>) = lib.clips().into_iter().partition(|c| c.trashed_at.is_some());
        trash.sort_by(|a, b| b.trashed_at.cmp(&a.trashed_at));
        self.grid.clear();
        self.grid_key = None;
        self.grid_saving.clear();
        self.clips = clips;
        self.trash = trash;
        self.albums = lib.albums();
        drop(lib);
        self.sidebar = SidebarCounts::new(&self.clips);
        if self.trash.is_empty() {
            self.confirm_empty = false;
        }
        if let Page::Album(id) = self.page {
            if !self.albums.iter().any(|a| a.id == id) {
                self.page = Page::All;
            }
        }
        let clips = &self.clips;
        if !self.selected.is_empty() {
            self.selected = clips.iter().map(|c| c.id).filter(|id| self.selected.contains(id)).collect();
        }
        if self.selected.is_empty() {
            self.confirm_delete = false;
        }
        cx.notify();
    }

    // ---------- inline rename ----------

    fn start_rename(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(title) = self.clips.iter().find(|c| c.id == id).map(|c| c.title.clone()) else { return };
        self.renaming_clip = Some(id);
        self.clip_rename.update(cx, |s, cx| {
            s.set_value(title, window, cx);
            s.focus(window, cx);
            s.select_all(window, cx);
        });
        cx.notify();
    }

    /// Leave rename mode, saving the typed title if `save` and it changed.
    fn finish_rename(&mut self, save: bool, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.renaming_clip.take() else { return };
        if save {
            let v = self.clip_rename.read(cx).value().trim().to_string();
            let old = self.clips.iter().find(|c| c.id == id).map(|c| c.title.clone());
            if !v.is_empty() && old.as_deref() != Some(v.as_str()) {
                let _ = self.library.lock().set_title(id, &v);
            }
        }
        self.reload(cx);
        cx.notify();
    }

    // ---------- selection ----------

    fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.selected.clear();
        self.select_anchor = None;
        self.confirm_delete = false;
        cx.notify();
    }

    /// Toggle one clip, or with `range` select everything between the anchor
    /// and this clip in the order the grid shows them.
    fn toggle_select(&mut self, id: i64, range: bool, cx: &mut Context<Self>) {
        self.confirm_delete = false;
        let anchor = self.select_anchor.filter(|_| range);
        if let Some(anchor) = anchor {
            self.refresh_grid(cx);
            let order: Vec<i64> = self.grid.iter().map(|&i| self.clips[i].id).collect();
            if let (Some(a), Some(b)) = (order.iter().position(|x| *x == anchor), order.iter().position(|x| *x == id)) {
                let (lo, hi) = (a.min(b), a.max(b));
                self.selected.extend(&order[lo..=hi]);
            }
        } else if !self.selected.remove(&id) {
            self.selected.insert(id);
        }
        self.select_anchor = Some(id);
        cx.notify();
    }

    fn select_all_visible(&mut self, cx: &mut Context<Self>) {
        self.refresh_grid(cx);
        self.selected.extend(self.grid.iter().map(|&i| self.clips[i].id));
        self.confirm_delete = false;
        cx.notify();
    }

    fn favorite_selected(&mut self, cx: &mut Context<Self>) {
        // If any selected clip isn't a favorite yet, favorite them all;
        // otherwise unfavorite them all.
        let make_fav = self.clips.iter().any(|c| self.selected.contains(&c.id) && !c.favorite);
        {
            let lib = self.library.lock();
            for id in &self.selected {
                let _ = lib.set_favorite(*id, make_fav);
            }
        }
        self.reload(cx);
    }

    fn delete_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ids: Vec<i64> = self.selected.iter().copied().collect();
        if ids.is_empty() {
            return;
        }
        self.clear_selection(cx);
        let result = self.library.lock().trash_clips(&ids, &crate::paths::trash_dir(&self.settings.clips_dir));
        self.reload(cx);
        match result {
            Ok(n) => self.notify_trashed(ids, n, window, cx),
            Err(e) => window.push_notification(Notification::error(format!("Couldn't delete: {e}")), cx),
        }
    }

    /// "Moved to trash" toast with a Restore button.
    fn notify_trashed(&self, ids: Vec<i64>, n: usize, window: &mut Window, cx: &mut Context<Self>) {
        if n == 0 {
            return;
        }
        let app = cx.entity().downgrade();
        let msg = if n == 1 { "Clip moved to the trash".to_string() } else { format!("{n} clips moved to the trash") };
        let toast = Notification::info(msg)
            .action(move |_, _, cx| {
                let toast = cx.entity().downgrade();
                let app = app.clone();
                let ids = ids.clone();
                Button::new("restore").label("Restore").icon(IconName::Undo2).small().on_click(move |_, window, cx| {
                    let _ = app.update(cx, |this, cx| this.restore_clips(&ids, window, cx));
                    let _ = toast.update(cx, |t, cx| t.dismiss(window, cx));
                })
            })
            // `action` turns autohide off; an undo toast should still go away.
            .autohide(true);
        window.push_notification(toast, cx);
    }

    fn restore_clips(&mut self, ids: &[i64], window: &mut Window, cx: &mut Context<Self>) {
        let result = self.library.lock().restore_clips(ids);
        self.reload(cx);
        match result {
            Ok(n) if n > 0 => window.push_notification(
                Notification::success(if n == 1 { "Clip restored".to_string() } else { format!("{n} clips restored") }),
                cx,
            ),
            Ok(_) => {}
            Err(e) => window.push_notification(Notification::error(e.to_string()), cx),
        }
    }

    /// Delete clips for good (no Recycle Bin).
    fn purge_clips(&mut self, ids: &[i64], window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_purge = None;
        self.confirm_empty = false;
        let result = self.library.lock().purge_clips(ids);
        self.reload(cx);
        match result {
            Ok(n) if n > 0 => window.push_notification(
                Notification::info(if n == 1 { "Removed from trash".to_string() } else { format!("Removed {n} clips from trash") }),
                cx,
            ),
            Ok(_) => {}
            Err(e) => window.push_notification(Notification::error(e.to_string()), cx),
        }
    }

    fn handle_event(&mut self, ev: AppEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            AppEvent::ClipSaving { key, app } => {
                self.saving.push((key, app));
                cx.notify();
            }
            AppEvent::ClipSettled(key) => {
                self.saving.retain(|(k, _)| *k != key);
                cx.notify();
            }
            AppEvent::ClipSaved(id) => {
                self.reload(cx);
                let name = self.clips.iter().find(|c| c.id == id).map(|c| c.app.clone()).unwrap_or_default();
                window.push_notification(Notification::success(format!("Clip saved ({name})")), cx);
            }
            AppEvent::ClipFailed(msg) => {
                window.push_notification(Notification::error(msg), cx);
            }
            AppEvent::LibraryChanged => self.reload(cx),
            AppEvent::OverLimit(bytes) => window.push_notification(Notification::warning(format!(
                "Recording saved. The library is {} over its limit. Recent clips are protected for a minute. Increase the limit or free space.",
                fmt_size(bytes)
            )), cx),
            AppEvent::StatusChanged => {
                let statuses = self.capture.statuses();
                for (i, (monitor, status)) in statuses.iter().enumerate() {
                    let RecStatus::Error(_) = status else { continue };
                    let device = &monitor.device_name;
                    let already_failed = self.statuses.iter().any(|(m, s)| {
                        &m.device_name == device && matches!(s, RecStatus::Error(_))
                    });
                    // A disconnected device can fail repeatedly while Raven retries.
                    if already_failed || self.last_recording_alert.get(device).is_some_and(|t| t.elapsed().as_secs() < 60) {
                        continue;
                    }
                    self.last_recording_alert.insert(device.clone(), std::time::Instant::now());
                    let msg = format!("Screen {} isn’t recording. Retrying…", i + 1);
                    window.push_notification(Notification::error(msg.clone()), cx);
                    if self.settings.popup_on_clip {
                        crate::popup::show(monitor, "Recording issue", &msg, false, self.settings.popup);
                    }
                }
                self.statuses = statuses;
                cx.notify();
            }
            AppEvent::Hotkey(HotkeyEvent::Captured(assignment, hk)) => {
                if self.assignment != assignment { return; }
                if self.page != Page::Settings || !window.is_window_active() {
                    self.cancel_assignment();
                    return;
                }
                if let Some(target) = self.capturing_for.take() {
                    self.update_settings(false, cx, |s| s.set_hotkey(&target, Some(hk)));
                    cx.notify(); // also when the same key was pressed again
                }
            }
            AppEvent::Hotkey(HotkeyEvent::CaptureCancelled(assignment)) => {
                if self.assignment != assignment { return; }
                self.capturing_for = None;
                cx.notify();
            }
            AppEvent::Hotkey(HotkeyEvent::Triggered(_)) => {}
            AppEvent::ShowWindow => {
                show_own_window();
                window.activate_window();
            }
            AppEvent::TogglePause => {
                let paused = !self.capture.is_paused();
                self.capture.set_paused(paused);
                self.statuses = self.capture.statuses();
                cx.notify();
            }
            AppEvent::Quit => {
                self.capture.stop_all();
                cx.quit();
            }
            AppEvent::UpdateChanged => {
                if let update::Status::Ready(v) = update::status() {
                    if self.update_toast_for.as_ref() != Some(&v) {
                        self.update_toast_for = Some(v.clone());
                        self.notify_update_ready(&v, window, cx);
                    }
                }
                cx.notify();
            }
            AppEvent::InstallUpdate => self.restart_for_update(window, cx),
            AppEvent::DiskLow(free) => {
                if self.disk_low.is_none() {
                    if let Some(free) = free {
                        window.push_notification(
                            Notification::warning(format!(
                                "{} is nearly full: {} left. Recording stops working once it's full.",
                                disk::drive_name(&self.settings.clips_dir),
                                fmt_size(free)
                            )),
                            cx,
                        );
                    }
                }
                self.disk_low = free;
                cx.notify();
            }
            AppEvent::MedalChanged => {
                // Tick the Medal albums that match a Raven album by default.
                if let (None, medal::Status::Found(scan)) = (&self.medal_albums, medal::status()) {
                    self.medal_albums = Some(
                        scan.albums
                            .iter()
                            .filter(|(name, _)| self.albums.iter().any(|a| a.name.eq_ignore_ascii_case(name)))
                            .map(|(name, _)| name.clone())
                            .collect(),
                    );
                }
                cx.notify();
            }
        }
    }

    /// "Raven x is ready" toast with a Restart button.
    fn notify_update_ready(&self, version: &str, window: &mut Window, cx: &mut Context<Self>) {
        let app = cx.entity().downgrade();
        let toast = Notification::info(format!("Raven {version} is ready to install"))
            .action(move |_, _, cx| {
                let toast = cx.entity().downgrade();
                let app = app.clone();
                Button::new("update-restart").label("Restart now").small().on_click(move |_, window, cx| {
                    let _ = toast.update(cx, |t, cx| t.dismiss(window, cx));
                    let _ = app.update(cx, |this, cx| this.restart_for_update(window, cx));
                })
            });
        window.push_notification(toast, cx);
    }

    /// Install the downloaded update and start the new version.
    fn restart_for_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((version, dir)) = update::staged() else { return };
        let hidden = !own_window_visible();
        paths::log(format!("update: restarting into Raven {version}"));
        // Stop ffmpeg first so its files are free to replace.
        self.capture.stop_all();
        match update::install(&dir).and_then(|_| update::relaunch(hidden)) {
            Ok(()) => cx.quit(),
            Err(e) => {
                window.push_notification(Notification::error(e.to_string()), cx);
                self.capture.apply(self.settings.clone(), self.monitors.clone());
                self.statuses = self.capture.statuses();
                cx.notify();
            }
        }
    }

    /// Text and button for Settings → App → Updates.
    fn render_update_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let status = update::status();
        let text = match &status {
            update::Status::Idle => "Raven checks for new versions every few hours.".to_string(),
            update::Status::Checking => "Checking for updates…".to_string(),
            update::Status::UpToDate => "You have the latest version.".to_string(),
            update::Status::Available(v) => {
                format!("Raven {v} is out. This copy was built from source: pull and rebuild to update.")
            }
            update::Status::Downloading { version, got, total } => {
                let pct = if *total > 0 { got * 100 / total } else { 0 };
                format!("Downloading Raven {version}… {pct}%")
            }
            update::Status::Ready(v) => format!("Raven {v} is downloaded. Restart Raven to install it."),
            update::Status::Failed(e) => e.clone(),
        };
        let control: AnyElement = match &status {
            update::Status::Ready(v) => button("update-restart")
                .label(format!("Restart to update to {v}"))
                .primary()
                .small()
                .on_click(cx.listener(|this, _, window, cx| this.restart_for_update(window, cx)))
                .into_any_element(),
            _ => {
                let busy = matches!(status, update::Status::Checking | update::Status::Downloading { .. });
                button("update-check")
                    .label("Check for updates")
                    .outline()
                    .small()
                    .disabled(busy)
                    .on_click(cx.listener(|_, _, _, cx| {
                        update::check_now(true);
                        cx.notify();
                    }))
                    .into_any_element()
            }
        };
        let whats_new = button("whats-new").label("What's new").ghost().small().on_click(cx.listener(|_, _, window, cx| {
            let current = update::current_version();
            show_changelog(changelog::up_to(&current), "What's new in Raven".into(), window, cx);
        }));
        let controls = h_flex().items_center().gap_2().child(whats_new).child(control);
        self.setting_row(&format!("Raven {}", update::current_version()), Some(&text), controls, cx)
            .into_any_element()
    }

    /// Apply a settings change. `restart` restarts the recorders.
    /// New list of apps playing sound: offer the ones not on a track yet.
    fn set_apps_playing(&mut self, apps: Vec<(String, String)>, window: &mut Window, cx: &mut Context<Self>) {
        for (exe, name) in &apps {
            self.app_names.insert(exe.clone(), name.clone());
        }
        let offer: Vec<String> = apps
            .iter()
            .filter(|(exe, _)| !self.settings.own_track_apps.iter().any(|a| app_audio::exe_is(exe, a)))
            .map(|(_, n)| n.clone())
            .collect();
        self.apps_playing = apps;
        self.app_select.update(cx, |s, cx| s.set_items(offer, window, cx));
        cx.notify();
    }

    /// The apps on their own track, each with a button to put it back in System.
    fn render_own_track_apps(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let apps = self.settings.own_track_apps.clone();
        h_flex()
            .flex_wrap()
            .gap_2()
            .py_3()
            .border_b_1()
            .border_color(theme.border)
            .when(apps.is_empty(), |d| {
                d.child(div().text_xs().text_color(theme.muted_foreground).child("None: every app's sound is in System."))
            })
            .children(apps.into_iter().enumerate().map(|(i, exe)| {
                let name = self.app_names.get(&exe).cloned().unwrap_or_else(|| {
                    let mut c = exe.chars();
                    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
                });
                h_flex()
                    .gap_1()
                    .pl_3()
                    .pr_1()
                    .py_0p5()
                    .items_center()
                    .rounded_full()
                    .border_1()
                    .border_color(theme.border)
                    .text_sm()
                    .child(name)
                    .child(
                        button(("own-app-remove", i))
                            .icon(IconName::Close)
                            .ghost()
                            .xsmall()
                            .tooltip("Back into System")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let exe = exe.clone();
                                this.update_settings(true, cx, |s| s.own_track_apps.retain(|a| *a != exe));
                                let playing = this.apps_playing.clone();
                                this.set_apps_playing(playing, window, cx);
                            })),
                    )
            }))
            .into_any_element()
    }

    fn update_settings(&mut self, restart: bool, cx: &mut Context<Self>, f: impl FnOnce(&mut Settings)) {
        let before = self.settings.clone();
        f(&mut self.settings);
        if self.settings == before {
            return;
        }
        self.settings.save();
        apply_hotkeys(&self.settings);
        if before.start_with_windows != self.settings.start_with_windows {
            let _ = shell::set_autostart(self.settings.start_with_windows);
        }
        let monitors_changed = before.monitors.iter().map(|m| (&m.device_name, m.enabled)).ne(self
            .settings
            .monitors
            .iter()
            .map(|m| (&m.device_name, m.enabled)));
        if restart || monitors_changed {
            self.capture.apply(self.settings.clone(), self.monitors.clone());
        } else {
            self.capture.set_settings(self.settings.clone());
        }
        if self.settings.auto_cleanup && (!before.auto_cleanup || before.max_library_gb != self.settings.max_library_gb) {
            let cleanup = self.library.lock().cleanup(self.settings.max_library_gb);
            if cleanup.removed > 0 {
                self.reload(cx);
            }
        }
        self.statuses = self.capture.statuses();
        cx.notify();
    }

    // Scrolling or toggling selection shouldn't re-run a library-wide search.
    fn refresh_grid(&mut self, cx: &App) {
        let query = self.search.read(cx).value().to_lowercase();
        if self.grid_key.as_ref().is_some_and(|(p, sort, q)| p == &self.page && *sort == self.sort && *q == query) {
            return;
        }
        self.grid = Self::filtered_grid(&self.clips, &self.page, self.sort, &query);
        self.grid_size = self.grid.iter().map(|&i| self.clips[i].size).sum();
        self.grid_key = Some((self.page.clone(), self.sort, query));
    }

    fn filtered_grid(clips: &[Clip], page: &Page, sort: SortBy, q: &str) -> Vec<usize> {
        let mut v: Vec<usize> = (0..clips.len())
            .filter(|&i| {
                let c = &clips[i];
                match page {
                    Page::All | Page::Settings | Page::Trash => true,
                    Page::Favorites => c.favorite,
                    Page::App(a) => &c.app == a,
                    Page::Album(id) => c.albums.contains(id),
                    Page::Tag(t) => c.tags.iter().any(|x| x.eq_ignore_ascii_case(t)),
                }
            })
            .filter(|&i| {
                let c = &clips[i];
                q.is_empty()
                    || c.title.to_lowercase().contains(q)
                    || c.app.to_lowercase().contains(q)
                    || c.monitor.to_lowercase().contains(q)
                    || c.tags.iter().any(|t| t.to_lowercase().contains(q))
                    || c.created_local().format("%Y-%m-%d").to_string().contains(q)
            })
            .collect();
        match sort {
            SortBy::Newest => v.sort_by(|&a, &b| clips[b].created_at.cmp(&clips[a].created_at)),
            SortBy::Oldest => v.sort_by(|&a, &b| clips[a].created_at.cmp(&clips[b].created_at)),
            SortBy::Longest => v.sort_by(|&a, &b| clips[b].duration.total_cmp(&clips[a].duration)),
            SortBy::Largest => v.sort_by(|&a, &b| clips[b].size.cmp(&clips[a].size)),
            SortBy::Title => v.sort_by_cached_key(|&i| clips[i].title.to_lowercase()),
        }
        v
    }

    fn open_clip(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clip) = self.library.lock().clip(id).filter(|c| c.trashed_at.is_none()) else { return };
        if !clip.path.is_file() {
            window.push_notification(Notification::warning("Clip unavailable. Reconnect its drive or restore the file."), cx);
            return;
        }
        let view = cx.new(|cx| {
            ClipView::new(clip, self.library.clone(), self.albums.clone(), self.settings.clone(), self.capture.encoder(), window, cx)
        });
        cx.subscribe_in(&view, window, |this, _, ev: &ClipViewEvent, window, cx| match ev {
            ClipViewEvent::Close => {
                this.detail = None;
                cx.notify();
            }
            ClipViewEvent::Changed => this.reload(cx),
            ClipViewEvent::Deleted(id) => {
                this.detail = None;
                this.reload(cx);
                this.notify_trashed(vec![*id], 1, window, cx);
            }
            ClipViewEvent::Open(id) => {
                this.reload(cx);
                let id = *id;
                this.open_clip(id, window, cx);
            }
            ClipViewEvent::Fullscreen(on) => {
                this.fullscreen = *on;
                if window.is_fullscreen() != *on {
                    window.toggle_fullscreen();
                }
                cx.notify();
            }
        })
        .detach();
        self.detail = Some(view);
        cx.notify();
    }

    // ---------- rendering ----------

    fn nav_item_el(
        &self,
        id: impl Into<ElementId>,
        icon: Option<Icon>,
        label: String,
        count: Option<usize>,
        page: Page,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.page == page && self.detail.is_none();
        let theme = cx.theme();
        h_flex()
            .id(id.into())
            .w_full()
            .px_2()
            .py_1()
            .gap_2()
            .rounded_md()
            .cursor_pointer()
            .text_sm()
            .when(active, |d| d.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground))
            .when(!active, |d| d.text_color(theme.sidebar_foreground).hover(|d| d.bg(theme.sidebar_accent.opacity(0.5))))
            .children(icon.map(|i| i.size_4()))
            .child(div().flex_1().overflow_hidden().text_ellipsis().whitespace_nowrap().child(label))
            .children(count.map(|n| div().text_xs().text_color(theme.muted_foreground).child(n.to_string())))
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.page != page {
                    this.clear_selection(cx);
                }
                this.cancel_assignment();
                this.page = page.clone();
                this.detail = None;
                this.renaming_album = false;
                this.confirm_purge = None;
                this.confirm_empty = false;
                cx.notify();
            }))
    }

    // Rust 2024 `impl Trait` captures every input lifetime, which would tie
    // these elements to `cx`; erasing to AnyElement lets them be built in loops.
    #[allow(clippy::too_many_arguments)]
    fn nav_item(
        &self,
        id: impl Into<ElementId>,
        icon: Option<Icon>,
        label: String,
        count: Option<usize>,
        page: Page,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.nav_item_el(id, icon, label, count, page, cx).into_any_element()
    }

    fn render_card(&self, clip: Clip, cx: &mut Context<Self>) -> AnyElement {
        self.render_card_el(clip, cx).into_any_element()
    }

    /// Stand-in for the `i`th clip still saving: a pulsing card the size of
    /// a real one, which the clip takes the place of once it's in.
    fn render_saving_card(&self, i: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let app = self.grid_saving.get(i).cloned().unwrap_or_default();
        v_flex()
            .id(("saving-card", i))
            .w(px(CARD_W))
            .flex_none()
            .rounded_lg()
            .overflow_hidden()
            .bg(theme.secondary)
            .border_2()
            .border_color(theme.border)
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(142.))
                    .child(skeleton::Skeleton::new().absolute().inset_0().size_full())
                    .child(
                        v_flex()
                            .absolute()
                            .inset_0()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(spinner::Spinner::new().color(theme.muted_foreground))
                            .child("Saving…"),
                    ),
            )
            .child(
                // Same rows and heights as a real card's details.
                v_flex()
                    .p_2()
                    .gap_0p5()
                    .child(h_flex().h(px(22.)).items_center().child(skeleton::Skeleton::new().w(px(150.)).h(px(12.)).rounded_sm()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(app),
                    )
                    .child(h_flex().h(px(26.)).pt_1().items_center().child(skeleton::Skeleton::new().w(px(90.)).h(px(10.)).rounded_sm())),
            )
            .into_any_element()
    }

    /// A settings dropdown. Picking an entry applies `set` (restarting capture
    /// if `restart`).
    fn setting_select<T: Copy + PartialEq + 'static>(
        options: Vec<(T, String)>,
        current: T,
        restart: bool,
        set: fn(&mut Settings, T),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<SelectState<Vec<String>>> {
        let labels: Vec<String> = options.iter().map(|(_, l)| l.clone()).collect();
        let idx = options.iter().position(|(v, _)| *v == current).unwrap_or(0);
        let state = cx.new(|cx| SelectState::new(labels, Some(IndexPath::new(idx)), window, cx));
        cx.subscribe_in(&state, window, move |this, _, ev: &SelectEvent<Vec<String>>, _, cx| {
            let SelectEvent::Confirm(Some(label)) = ev else { return };
            if let Some((v, _)) = options.iter().find(|(_, l)| l == label) {
                let v = *v;
                this.update_settings(restart, cx, |s| set(s, v));
            }
        })
        .detach();
        state
    }

    /// A dropdown sized to sit at the right of a settings row.
    fn dropdown(state: &Entity<SelectState<Vec<String>>>, width: f32) -> AnyElement {
        div().w(px(width)).flex_none().child(Select::new(state).small().menu_width(px(width))).into_any_element()
    }
    fn section_label(&self, label: &'static str, cx: &App) -> Div {
        h_flex()
            .px_2()
            .pt_3()
            .pb_1()
            .text_xs()
            .font_semibold()
            .text_color(cx.theme().muted_foreground)
            .child(label)
    }

    /// A sidebar section title ("GAMES & APPS", "ALBUMS"), clickable to fold
    /// its list away. `extra` sits just before the chevron (the new-album button).
    fn fold_header(
        &self,
        id: &'static str,
        label: &'static str,
        what: &'static str,
        count: usize,
        collapsed: bool,
        toggle: fn(&mut Settings),
        extra: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        h_flex()
            .id(id)
            .h(px(32.))
            .px_2()
            .pt_2()
            .gap_1()
            .items_center()
            .rounded_md()
            .cursor_pointer()
            .text_xs()
            .font_semibold()
            .text_color(theme.muted_foreground)
            .hover(|d| d.text_color(theme.sidebar_foreground))
            .child(div().flex_1().child(label))
            .when(collapsed, |d| d.child(count.to_string()))
            .children(extra)
            .child(Icon::new(if collapsed { IconName::ChevronRight } else { IconName::ChevronDown }).size_3p5())
            .tooltip(move |window, cx| {
                Tooltip::new(if collapsed { format!("Show {what}") } else { format!("Hide {what}") }).build(window, cx)
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.update_settings(false, cx, toggle);
            }))
            .into_any_element()
    }

    /// "GAMES & APPS", clickable to fold the list away (it gets long).
    fn games_header(&self, count: usize, cx: &mut Context<Self>) -> AnyElement {
        let collapsed = self.settings.games_collapsed;
        self.fold_header("games-header", "GAMES & APPS", "games & apps", count, collapsed, |s| s.games_collapsed = !s.games_collapsed, None, cx)
    }

    /// "ALBUMS", foldable like the games, with the new-album button.
    fn albums_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let collapsed = self.settings.albums_collapsed;
        let new = button("new-album")
            .icon(IconName::Plus)
            .ghost()
            .xsmall()
            .tooltip("New album")
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                this.show_new_album = !this.show_new_album;
                if this.show_new_album {
                    // The new album shows up in the list, so unfold it.
                    if this.settings.albums_collapsed {
                        this.update_settings(false, cx, |s| s.albums_collapsed = false);
                    }
                    this.new_album.update(cx, |s, cx| s.focus(window, cx));
                }
                cx.notify();
            }))
            .into_any_element();
        self.fold_header("albums-header", "ALBUMS", "albums", self.albums.len(), collapsed, |s| s.albums_collapsed = !s.albums_collapsed, Some(new), cx)
    }

    fn render_sidebar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let SidebarCounts { favorites, groups, tags, albums } = &self.sidebar;
        let theme = cx.theme().clone();
        let paused = self.capture.is_paused();
        let recording = self.statuses.iter().filter(|(_, s)| *s == RecStatus::Recording).count();
        let starting = self.statuses.iter().any(|(_, s)| *s == RecStatus::Starting);
        let errors: Vec<String> = self
            .statuses
            .iter()
            .filter_map(|(m, s)| match s {
                RecStatus::Error(e) => Some(format!("{}: {e}", m.friendly_name)),
                _ => None,
            })
            .collect();

        let (status, color) = if paused {
            ("Recording paused".to_string(), theme.muted_foreground)
        } else if !errors.is_empty() {
            (format!("Recording {recording} of {} screens", self.monitors.len()), theme.danger)
        } else if starting {
            ("Starting recording…".to_string(), theme.yellow)
        } else if recording == 0 {
            ("Recording off".to_string(), theme.muted_foreground)
        } else {
            (format!("Recording {recording} screen{}", if recording == 1 { "" } else { "s" }), theme.green)
        };

        v_flex()
            .w(px(SIDEBAR_W))
            .h_full()
            .flex_none()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(
                // Top of the sidebar doubles as part of the window's title bar.
                h_flex()
                    .id("sidebar-drag")
                    .h(px(TITLE_BAR_H + 16.))
                    .flex_none()
                    .px_4()
                    .gap_2()
                    .items_center()
                    .window_control_area(WindowControlArea::Drag)
                    .child(raven_logo(px(20.), !(paused || recording == 0), &theme))
                    .child(div().text_lg().font_bold().child("Raven")),
            )
            .child(
                v_flex()
                    .id("nav")
                    .flex_1()
                    .px_2()
                    .overflow_y_scroll()
                    .child(self.nav_item("nav-all", Some(IconName::LayoutDashboard.into()), "All clips".into(), Some(self.clips.len()), Page::All, cx))
                    .child(self.nav_item("nav-fav", Some(IconName::Star.into()), "Favorites".into(), Some(*favorites), Page::Favorites, cx))
                    .child(self.games_header(groups.len(), cx))
                    .children(groups.iter().enumerate().filter_map(|(i, (app, n))| {
                        // Folded away: only the game being looked at stays.
                        let shown = !self.settings.games_collapsed || matches!(&self.page, Page::App(a) if a == app);
                        shown.then(|| self.nav_item(("nav-app", i), None, app.clone(), Some(*n), Page::App(app.clone()), cx))
                    }))
                    .child(self.albums_header(cx))
                    .when(self.show_new_album, |d| d.child(div().px_1().pb_1().child(Input::new(&self.new_album).small())))
                    .children(self.albums.clone().into_iter().filter_map(|a| {
                        // Folded away: only the album being looked at stays.
                        let shown = !self.settings.albums_collapsed || self.page == Page::Album(a.id);
                        let n = albums.get(&a.id).copied().unwrap_or_default();
                        shown.then(|| self.nav_item(("nav-album", a.id as usize), Some(IconName::Folder.into()), a.name, Some(n), Page::Album(a.id), cx))
                    }))
                    .when(self.albums.is_empty() && !self.show_new_album && !self.settings.albums_collapsed, |d| {
                        d.child(div().px_2().text_xs().text_color(theme.muted_foreground).child("No albums yet"))
                    })
                    .when(!tags.is_empty(), |d| d.child(self.section_label("TAGS", cx)))
                    .children(tags.iter().enumerate().map(|(i, t)| {
                        self.nav_item(("nav-tag", i), None, format!("# {t}"), None, Page::Tag(t.clone()), cx)
                    })),
            )
            .child(
                v_flex()
                    .p_2()
                    .gap_1()
                    .border_t_1()
                    .border_color(theme.sidebar_border)
                    .when_some(self.disk_low, |d, free| {
                        d.child(
                            div()
                                .id("disk-low")
                                .mx_1()
                                .px_2()
                                .py_1p5()
                                .rounded_md()
                                .cursor_pointer()
                                .bg(theme.warning.opacity(0.15))
                                .text_xs()
                                .text_color(theme.warning)
                                .child(format!(
                                    "{} is nearly full ({} left). Free up space, or pick another clips folder in Settings → Storage.",
                                    disk::drive_name(&self.settings.clips_dir),
                                    fmt_size(free)
                                ))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_assignment();
                                    this.settings_tab = SettingsTab::Storage;
                                    this.page = Page::Settings;
                                    this.detail = None;
                                    cx.notify();
                                })),
                        )
                    })
                    .children(errors.into_iter().take(2).map(|e| {
                        div().px_2().text_xs().text_color(theme.danger).line_clamp(2).child(e)
                    }))
                    .child(
                        h_flex().px_2().py_1().gap_2().items_center()
                            .child(div().size(px(6.)).rounded_full().bg(color))
                            .child(div().text_xs().text_color(theme.muted_foreground).child(status)),
                    )
                    .child(self.nav_item(
                        "nav-trash",
                        Some(Icon::empty().path(crate::TRASH_ICON)),
                        "Trash".into(),
                        (!self.trash.is_empty()).then_some(self.trash.len()),
                        Page::Trash,
                        cx,
                    ))
                    .child(self.nav_item("nav-settings", Some(IconName::Settings.into()), "Settings".into(), None, Page::Settings, cx)),
            )
    }

    fn page_title(&self) -> String {
        match &self.page {
            Page::All => "All clips".into(),
            Page::Favorites => "Favorites".into(),
            Page::App(a) => a.clone(),
            Page::Album(id) => self.albums.iter().find(|a| a.id == *id).map(|a| a.name.clone()).unwrap_or_default(),
            Page::Tag(t) => format!("# {t}"),
            Page::Trash => "Trash".into(),
            Page::Settings => "Settings".into(),
        }
    }

    fn render_selection_bar(&self, visible: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let n = self.selected.len();
        let size: u64 = self.clips.iter().filter(|c| self.selected.contains(&c.id)).map(|c| c.size).sum();
        let all_fav = self.clips.iter().filter(|c| self.selected.contains(&c.id)).all(|c| c.favorite);
        let plural = if n == 1 { "" } else { "s" };
        h_flex()
            .mx_6()
            .flex_wrap()
            .mb_3()
            .px_3()
            .py_2()
            .gap_2()
            .items_center()
            .rounded_lg()
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.primary.opacity(0.6))
            .child(Icon::new(IconName::Check).size_4().text_color(theme.primary))
            .child(div().text_sm().font_medium().child(format!("{n} selected · {}", fmt_size(size))))
            .child(div().flex_1())
            .when(n < visible, |d| {
                d.child(button("sel-all").label("Select all").ghost().small().on_click(
                    cx.listener(|this, _, _, cx| this.select_all_visible(cx)),
                ))
            })
            .child(
                button("sel-fav")
                    .icon(if all_fav { IconName::Star } else { IconName::StarFill })
                    .label(if all_fav { "Unfavorite" } else { "Favorite" })
                    .ghost()
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| this.favorite_selected(cx))),
            )
            .child(if self.confirm_delete {
                button("sel-delete")
                    .icon(Icon::empty().path(crate::TRASH_ICON))
                    .label(format!("Move {n} clip{plural} to the trash?"))
                    .danger()
                    .small()
                    .on_click(cx.listener(|this, _, window, cx| this.delete_selected(window, cx)))
            } else {
                button("sel-delete")
                    .icon(Icon::empty().path(crate::TRASH_ICON))
                    .label(format!("Delete {n}"))
                    .outline()
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.confirm_delete = true;
                        cx.notify();
                    }))
            })
            .child(button("sel-cancel").label("Cancel").ghost().small().on_click(cx.listener(|this, _, _, cx| {
                if this.confirm_delete {
                    this.confirm_delete = false;
                    cx.notify();
                } else {
                    this.clear_selection(cx);
                }
            })))
            .into_any_element()
    }

    fn render_library(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.refresh_grid(cx);
        let clips = &self.grid;
        // Placeholders for clips still saving, on the pages they'll land on.
        let searching = !self.search.read(cx).value().is_empty();
        let saving: Vec<String> = self
            .saving
            .iter()
            .rev() // newest first, like the clips
            .filter(|(_, app)| {
                !searching
                    && match &self.page {
                        Page::All => true,
                        Page::App(a) => a == app,
                        _ => false,
                    }
            })
            .map(|(_, app)| app.clone())
            .collect();
        let theme = cx.theme().clone();
        let total = self.grid_size;
        let album_id = if let Page::Album(id) = self.page { Some(id) } else { None };

        // Title (and Rename / Delete album) on the left; search, sort and the
        // folder button on the right, or on a row of their own below when
        // the window is too narrow for both.
        let narrow = window.viewport_size().width < px(1150.);
        let heading = h_flex()
            .flex_1()
            .min_w_0()
            .gap_2()
            .items_center()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_xl().font_bold().overflow_hidden().text_ellipsis().whitespace_nowrap().child(self.page_title()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .whitespace_nowrap()
                            .child(format!("{} {}{} · {}", clips.len(),
                                if searching { "result" } else { "clip" },
                                if clips.len() == 1 { "" } else { "s" }, fmt_size(total))),
                    ),
            )
            // Albums and games can be renamed from their page.
            .when(matches!(self.page, Page::Album(_) | Page::App(_)), |d| {
                d.when(self.renaming_album, |d| d.child(div().w(px(180.)).flex_none().child(Input::new(&self.album_rename).small())))
                    .child(
                        button("rename-page").label("Rename").ghost().small().flex_none().on_click(cx.listener(
                            |this, _, window, cx| {
                                this.renaming_album = !this.renaming_album;
                                if this.renaming_album {
                                    let current = this.page_title();
                                    this.album_rename.update(cx, |s, cx| {
                                        s.set_value(current, window, cx);
                                        s.focus(window, cx);
                                    });
                                }
                                cx.notify();
                            },
                        )),
                    )
            })
            .when_some(album_id, |d, id| {
                d.child(button("delete-album").label("Delete album").ghost().small().flex_none().on_click(cx.listener(
                    move |this, _, window, cx| {
                        let _ = this.library.lock().delete_album(id);
                        this.page = Page::All;
                        this.reload(cx);
                        window.push_notification(Notification::info("Album deleted. Its clips are still in your library."), cx);
                    },
                )))
            });
        let controls = h_flex()
            .gap_2()
            .items_center()
            .when(narrow, |d| d.w_full())
            .child(
                div()
                    .when(narrow, |d| d.flex_1())
                    .when(!narrow, |d| d.w(px(260.)).flex_none())
                    .child(Input::new(&self.search).small().cleanable(true).prefix(Icon::new(IconName::Search).size_4())),
            )
            .child(Self::dropdown(&self.sort_select, 150.))
            .child(
                button("open-folder")
                    .icon(IconName::FolderOpen)
                    .flex_none()
                    .ghost()
                    .small()
                    .tooltip("Open clips folder")
                    .on_click(cx.listener(|this, _, _, _| shell::open_folder(&this.settings.clips_dir))),
            );
        let header = if narrow {
            v_flex().px_6().pb_4().gap_3().child(heading).child(controls).into_any_element()
        } else {
            h_flex().px_6().pb_4().gap_3().items_center().child(heading).child(controls).into_any_element()
        };

        v_flex()
            .size_full()
            .child(header)
            .when(!self.selected.is_empty(), |d| d.child(self.render_selection_bar(clips.len(), cx)))
            .child(if clips.is_empty() && saving.is_empty() {
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(IconName::Inbox).size(px(40.)))
                    .child(div().child(if self.clips.is_empty() {
                        let keys: Vec<String> = self
                            .settings
                            .monitors
                            .iter()
                            .filter(|m| m.enabled)
                            .filter_map(|m| m.hotkey.map(|h| h.display()))
                            .collect();
                        if keys.is_empty() {
                            "Enable a screen and assign a hotkey in Settings → Recording.".into()
                        } else {
                            format!("Press {} to save the last {} seconds.", keys.join(" / "), self.settings.clip_secs)
                        }
                    } else if album_id.is_some() && self.search.read(cx).value().is_empty() {
                        "No clips in this album yet. Add one from its page, under Albums.".to_string()
                    } else {
                        "No matching clips".to_string()
                    }))
                    .when(searching, |d| d.child(button("clear-search").label("Clear search").outline().small()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.search.update(cx, |input, cx| input.set_value("", window, cx));
                            cx.notify();
                        }))))
                    .into_any_element()
            } else {
                self.grid_saving = saving;
                self.render_grid(window, false, cx)
            })
    }

    // Keep both grids lazy. A large Trash should only load visible thumbnails.
    fn render_grid(&self, window: &Window, trash: bool, cx: &mut Context<Self>) -> AnyElement {
        let width = window.viewport_size().width - px(SIDEBAR_W) - px(GRID_PAD * 2.);
        let cols = ((width + px(CARD_GAP)) / px(CARD_W + CARD_GAP)).floor().max(1.) as usize;
        let count = if trash { self.trash.len() } else { self.grid_saving.len() + self.grid.len() };
        uniform_list(
            if trash { "trash-grid" } else { "grid" },
            count.div_ceil(cols),
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                range.map(|r| {
                    let start = r * cols;
                    let cards = (start..(start + cols).min(count)).filter_map(|i| {
                        if trash {
                            return this.trash.get(i).map(|c| this.render_trash_card(c.clone(), cx));
                        }
                        // Pending saves lead the grid on the pages they'll land on.
                        match i.checked_sub(this.grid_saving.len()) {
                            None => Some(this.render_saving_card(i, cx)),
                            Some(i) => this.grid.get(i).and_then(|&index| this.clips.get(index))
                                .map(|c| this.render_card(c.clone(), cx)),
                        }
                    });
                    h_flex()
                        .px(px(GRID_PAD))
                        .pb(px(CARD_GAP))
                        .gap(px(CARD_GAP))
                        .items_start()
                        .children(cards)
                }).collect::<Vec<_>>()
            }),
        )
        .flex_1()
        .into_any_element()
    }

    fn render_trash(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let n = self.trash.len();
        let total: u64 = self.trash.iter().map(|c| c.size).sum();
        let plural = if n == 1 { "" } else { "s" };
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .px_6()
                    .pb_4()
                    .gap_2()
                    .items_center()
                    .child(
                        v_flex()
                            .flex_1()
                            .child(div().text_xl().font_bold().child("Trash"))
                            .child(div().text_xs().text_color(theme.muted_foreground).child(format!(
                                "{n} clip{plural} · {} · Medal originals are kept when you empty the trash",
                                fmt_size(total)
                            ))),
                    )
                    .when(n > 0, |d| {
                        d.when(self.confirm_empty, |d| {
                            d.child(button("empty-cancel").label("Cancel").ghost().small().on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_empty = false;
                                cx.notify();
                            })))
                        })
                        .child(if self.confirm_empty {
                            button("empty-trash")
                                .icon(Icon::empty().path(crate::TRASH_ICON))
                                .label(format!("Delete {n} clip{plural} forever?"))
                                .danger()
                                .small()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let ids: Vec<i64> = this.trash.iter().map(|c| c.id).collect();
                                    this.purge_clips(&ids, window, cx);
                                }))
                        } else {
                            button("empty-trash").icon(Icon::empty().path(crate::TRASH_ICON)).label("Empty trash").outline().small().on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.confirm_empty = true;
                                    cx.notify();
                                }),
                            )
                        })
                    }),
            )
            .child(if n == 0 {
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_color(theme.muted_foreground)
                    .child(Icon::empty().path(crate::TRASH_ICON).size(px(40.)))
                    .child(div().child("The trash is empty. Deleted clips wait here until you restore them or delete them for good."))
                    .into_any_element()
            } else {
                self.render_grid(window, true, cx)
            })
            .into_any_element()
    }

    fn render_trash_card(&self, clip: Clip, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let id = clip.id;
        let deleted = clip
            .trashed_at
            .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
            .map(|t| t.with_timezone(&chrono::Local).format("%b %-d, %H:%M").to_string())
            .unwrap_or_default();
        let confirming = self.confirm_purge == Some(id);
        v_flex()
            .id(("trash-card", id as usize))
            .w(px(CARD_W))
            .rounded_lg()
            .overflow_hidden()
            .bg(theme.secondary)
            .border_2()
            .border_color(theme.border)
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(142.))
                    .bg(gpui_kit::black())
                    .when_some(clip.thumb.clone().filter(|p| p.exists()), |d, p| {
                        d.child(img(p).size_full().object_fit(ObjectFit::Cover).opacity(0.55))
                    })
                    .child(
                        div()
                            .absolute()
                            .bottom_1()
                            .right_1()
                            .px_1()
                            .rounded_sm()
                            .bg(gpui_kit::black().opacity(0.7))
                            .text_xs()
                            .text_color(gpui_kit::white())
                            .child(fmt_duration(clip.duration)),
                    ),
            )
            .child(
                v_flex()
                    .p_2()
                    .gap_0p5()
                    .child(
                        div()
                            .h(px(22.))
                            .text_sm()
                            .font_medium()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(clip.title.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(format!("{} · {} · deleted {deleted}", clip.app, fmt_size(clip.size))),
                    )
                    .child(
                        h_flex()
                            .pt_2()
                            .gap_2()
                            .child(
                                button(("restore", id as usize))
                                    .icon(IconName::Undo2)
                                    .label("Restore")
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(move |this, _, window, cx| this.restore_clips(&[id], window, cx))),
                            )
                            .child(div().flex_1())
                            .child(if confirming {
                                button(("purge", id as usize))
                                    .label(if clip.linked { "Remove link?" } else { "Delete forever?" })
                                    .danger()
                                    .small()
                                    .on_click(cx.listener(move |this, _, window, cx| this.purge_clips(&[id], window, cx)))
                            } else {
                                button(("purge", id as usize))
                                    .icon(Icon::empty().path(crate::TRASH_ICON))
                                    .label(if clip.linked { "Remove link" } else { "Delete forever" })
                                    .ghost()
                                    .small()
                                    .tooltip(if clip.linked { "Remove from Raven and keep the Medal file" } else { "Delete the file now (it won't go to the Recycle Bin)" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.confirm_purge = Some(id);
                                        cx.notify();
                                    }))
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_card_el(&self, clip: Clip, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let id = clip.id;
        let fav = clip.favorite;
        let selecting = !self.selected.is_empty();
        let is_selected = self.selected.contains(&id);
        v_flex()
            .id(("card", id as usize))
            .group("clip-card")
            .w(px(CARD_W))
            .rounded_lg()
            .overflow_hidden()
            .bg(theme.secondary)
            .border_2()
            .cursor_pointer()
            .when(is_selected, |d| d.border_color(theme.primary))
            .when(!is_selected, |d| d.border_color(theme.border).hover(|d| d.border_color(theme.ring)))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.hovered_card = Some(id);
                } else if this.hovered_card == Some(id) {
                    this.hovered_card = None;
                }
                cx.notify();
            }))
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                let m = ev.modifiers();
                // While anything is selected, clicks select; Ctrl/Shift-click
                // starts a selection. Otherwise a click opens the clip.
                if m.shift {
                    this.toggle_select(id, true, cx);
                } else if m.control || !this.selected.is_empty() {
                    this.toggle_select(id, false, cx);
                } else {
                    this.open_clip(id, window, cx);
                }
            }))
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(142.))
                    .bg(gpui_kit::black())
                    .when_some(clip.thumb.clone().filter(|p| p.exists()), |d, p| {
                        d.child(img(p).size_full().object_fit(ObjectFit::Cover))
                    })
                    .when(is_selected, |d| d.child(div().absolute().inset_0().bg(theme.primary.opacity(0.18))))
                    .child(
                        // Selection tick: shown on hover, and on every card
                        // once something is selected.
                        div()
                            .id(("select", id as usize))
                            .absolute()
                            .top_1p5()
                            .left_1p5()
                            .size(px(22.))
                            .rounded_md()
                            .border_2()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .when(is_selected, |d| {
                                d.bg(theme.primary).border_color(theme.primary).text_color(theme.primary_foreground)
                            })
                            .when(!is_selected, |d| {
                                d.bg(gpui_kit::black().opacity(0.45)).border_color(gpui_kit::white().opacity(0.85))
                            })
                            .when(!selecting, |d| d.opacity(0.).group_hover("clip-card", |s| s.opacity(1.)))
                            .when(is_selected, |d| d.child(Icon::new(IconName::Check).size_3p5()))
                            .tooltip(|window, cx| Tooltip::new("Select (Ctrl-click, Shift-click for a range)").build(window, cx))
                            .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                this.toggle_select(id, ev.modifiers().shift, cx);
                            })),
                    )
                    .child(
                        div()
                            .absolute()
                            .bottom_1()
                            .right_1()
                            .px_1()
                            .rounded_sm()
                            .bg(gpui_kit::black().opacity(0.7))
                            .text_xs()
                            .text_color(gpui_kit::white())
                            .child(fmt_duration(clip.duration)),
                    )
                    .child(
                        div().absolute().top_1().right_1().rounded_md().bg(gpui_kit::black().opacity(0.6))
                            .when(!fav, |d| d.opacity(0.).group_hover("clip-card", |s| s.opacity(1.)))
                            .child(button(("fav", id as usize))
                                .icon(if fav { IconName::StarFill } else { IconName::Star })
                                .ghost()
                                .xsmall()
                                .when(fav, |b| b.text_color(theme.yellow))
                                .tooltip(if fav { "Unfavorite" } else { "Favorite" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    let _ = this.library.lock().set_favorite(id, !fav);
                                    this.reload(cx);
                                })),
                        ),
                    ),
            )
            .child(
                v_flex()
                    .p_2()
                    .gap_0p5()
                    .child(if self.renaming_clip == Some(id) {
                        // Editing in place: Enter or clicking away saves, Esc cancels.
                        div()
                            .id(("rename", id as usize))
                            .h(px(22.))
                            .on_click(|_, _, cx| cx.stop_propagation())
                            // Clicking anywhere else saves (empty space doesn't take focus,
                            // so the input's Blur alone isn't enough).
                            .on_mouse_down_out(cx.listener(|this, _, window, cx| this.finish_rename(true, window, cx)))
                            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                                if ev.keystroke.key == "escape" {
                                    cx.stop_propagation();
                                    this.finish_rename(false, window, cx);
                                }
                            }))
                            .child(Input::new(&self.clip_rename).xsmall())
                            .into_any_element()
                    } else {
                        h_flex()
                            .h(px(22.))
                            .gap_1()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .font_medium()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(clip.title.clone()),
                            )
                            .child(
                                // Shown while the card is hovered (group_hover doesn't apply
                                // to an element without mouse listeners, so track it ourselves).
                                div().flex_none().when(self.hovered_card != Some(id), |d| d.opacity(0.)).child(
                                    button(("rename-btn", id as usize))
                                        .icon(Icon::empty().path(crate::PENCIL_ICON))
                                        .ghost()
                                        .xsmall()
                                        .tooltip("Rename")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.start_rename(id, window, cx);
                                        })),
                                ),
                            )
                            .into_any_element()
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(format!("{} · {}", clip.app, clip.created_local().format("%b %-d, %H:%M"))),
                    )
                    // Always there (empty if need be): the grid needs every card
                    // the same height.
                    .child(
                        h_flex()
                            .h(px(26.))
                            .flex_none()
                            .gap_1()
                            .pt_1()
                            .overflow_hidden()
                            .children(clip.tags.iter().take(3).map(|t| Tag::secondary().small().child(t.clone())))
                            .when(!clip.albums.is_empty(), |d| {
                                d.child(Tag::info().small().child(format!(
                                    "{} album{}",
                                    clip.albums.len(),
                                    if clip.albums.len() == 1 { "" } else { "s" }
                                )))
                            }),
                    ),
            )
    }

    fn setting_row(&self, title: &str, desc: Option<&str>, control: impl IntoElement, cx: &App) -> impl IntoElement {
        h_flex()
            .py_3()
            .gap_4()
            .items_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0() // let long descriptions wrap instead of pushing the control out
                    .child(div().text_sm().font_medium().child(title.to_string()))
                    .children(desc.map(|d| div().text_xs().text_color(cx.theme().muted_foreground).child(d.to_string()))),
            )
            .child(control)
    }

    /// Let the user pick their own clip sound file.
    fn choose_clip_sound(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Use as clip sound".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let result = shell::set_clip_sound(Some(&path), true);
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => {
                    this.update_settings(false, cx, |s| s.clip_sound = Some(path));
                    shell::play_clip_sound();
                }
                Err(e) => window.push_notification(Notification::error(e.to_string()), cx),
            });
        })
        .detach();
    }

    fn cancel_assignment(&mut self) {
        self.capturing_for = None;
        hotkey::set_capturing(None);
    }

    /// The button that shows and changes a clip hotkey, with an x to remove
    /// it. `i` keeps the buttons' ids apart.
    fn hotkey_button(&self, i: usize, target: ClipTarget, cx: &mut Context<Self>) -> Div {
        let hk = self.settings.hotkey(&target);
        let capturing = self.capturing_for.as_ref() == Some(&target);
        let to_clear = target.clone();
        h_flex()
            .flex_none()
            .gap_2()
            .items_center()
            .child(
                button(("hotkey", i))
                    .label(if capturing {
                        "Press a key… (Esc cancels)".to_string()
                    } else {
                        hk.map(|h| h.display()).unwrap_or_else(|| "Set hotkey".into())
                    })
                    .when(capturing, |b| b.primary())
                    .when(!capturing, |b| b.outline())
                    .small()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let start = this.capturing_for.as_ref() != Some(&target);
                        this.capturing_for = start.then(|| target.clone());
                        this.assignment = this.assignment.wrapping_add(1);
                        hotkey::set_capturing(start.then_some(this.assignment));
                        cx.notify();
                    })),
            )
            .when(hk.is_some(), |d| {
                d.child(button(("clear-hotkey", i)).icon(IconName::Close).ghost().xsmall().tooltip("Remove hotkey").on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.cancel_assignment();
                        this.update_settings(false, cx, |s| s.set_hotkey(&to_clear, None));
                    }),
                ))
            })
    }

    /// Each screen's optional second hotkey, for shorter clips.
    fn render_short_clips(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<AnyElement> = self
            .monitors
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let title = format!("Short clip of Screen {}", i + 1);
                let target = ClipTarget::ShortScreen(m.device_name.clone());
                let button = self.hotkey_button(100 + i, target, cx);
                self.setting_row(&title, Some(&m.friendly_name), button, cx).into_any_element()
            })
            .collect();
        v_flex()
            .child(self.setting_row(
                "Short clip length",
                Some("A second, optional hotkey for each screen that saves less. Never longer than the normal clip length."),
                Self::dropdown(&self.selects.short_clip_len, SELECT_W),
                cx,
            ))
            .children(rows)
    }

    /// Optional hotkey that clips every screen at once.
    fn render_all_screens_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        h_flex()
            .py_3()
            .gap_4()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .child(Icon::new(IconName::Copy).size_5())
            .child(
                v_flex()
                    .flex_1()
                    .overflow_hidden()
                    .child(div().text_sm().font_medium().child("All screens"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Saves a clip of every screen at once. Optional."),
                    ),
            )
            .child(self.hotkey_button(99, ClipTarget::AllScreens, cx))
            .child(
                button("clip-now-all")
                    .label("Clip now")
                    .disabled(!self.statuses.iter().any(|(_, s)| *s == RecStatus::Recording))
                    .ghost()
                    .small()
                    .on_click(cx.listener(|this, _, _, _| this.capture.save(&ClipTarget::AllScreens))),
            )
            // Lines up with the per-screen on/off switches above.
            .child(div().w(px(36.)))
    }

    fn render_settings(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let s = self.settings.clone();
        let encoder = self.capture.encoder().map(|e| e.label()).unwrap_or("detecting…");
        let tab = self.settings_tab;
        let (lib_size, linked_size) = if tab == SettingsTab::Storage {
            self.library.lock().total_size()
        } else { (0, 0) };
        let statuses = self.statuses.clone();

        let tabs = h_flex().flex_wrap().gap_1().pt_3().pb_2().border_b_1().border_color(theme.border)
            .children([
                (SettingsTab::Recording, "Recording"), (SettingsTab::Audio, "Audio"),
                (SettingsTab::Storage, "Storage"), (SettingsTab::App, "App"),
                (SettingsTab::Advanced, "Advanced"),
            ].into_iter().map(|(choice, title)| {
                button(title).label(title).small()
                    .when(tab == choice, |b| b.primary())
                    .when(tab != choice, |b| b.ghost())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.cancel_assignment();
                        this.confirm_uninstall = false;
                        this.settings_tab = choice;
                        cx.notify();
                    }))
            }));

        let monitors = v_flex().children(self.monitors.clone().into_iter().enumerate().map(|(i, m)| {
            let ms = s.monitor(&m.device_name).cloned();
            let enabled = ms.as_ref().map(|x| x.enabled).unwrap_or(true);
            let status = statuses.iter().find(|(x, _)| x.device_name == m.device_name).map(|(_, s)| s.clone());
            let can_clip = status == Some(RecStatus::Recording);
            let (status_text, status_color) = match status {
                Some(RecStatus::Recording) => ("Recording".to_string(), theme.green),
                Some(RecStatus::Starting) => ("Starting…".to_string(), theme.yellow),
                Some(RecStatus::Error(e)) => (format!("Error: {e}"), theme.danger),
                Some(RecStatus::Paused) => ("Paused".to_string(), theme.muted_foreground),
                _ => ("Off".to_string(), theme.muted_foreground),
            };
            let target = ClipTarget::Screen(m.device_name.clone());
            h_flex()
                .py_3()
                .gap_4()
                .items_center()
                .border_b_1()
                .border_color(theme.border)
                .child(Icon::new(IconName::Frame).size_5())
                .child(
                    v_flex()
                        .flex_1()
                        .overflow_hidden()
                        .child(div().text_sm().font_medium().child(format!("Screen {} — {}", i + 1, m.label())))
                        .child(div().text_xs().text_color(status_color).line_clamp(2).child(status_text)),
                )
                .child(self.hotkey_button(i, target.clone(), cx))
                .child(button(("clip-now", i)).label("Clip now").disabled(!can_clip).ghost().small().on_click(cx.listener(
                    move |this, _, _, _| this.capture.save(&target),
                )))
                .child(switch(("mon-enabled", i)).checked(enabled).on_click(cx.listener({
                    let dev = m.device_name.clone();
                    move |this, checked: &bool, _, cx| {
                        let dev = dev.clone();
                        let checked = *checked;
                        this.update_settings(true, cx, |s| {
                            if let Some(m) = s.monitor_mut(&dev) {
                                m.enabled = checked;
                            }
                        })
                    }
                })))
        }));

        v_flex()
            .size_full()
            .child(v_flex().flex_none().max_w(px(860.)).px_6()
                .child(div().text_xl().font_bold().child("Settings"))
                .child(tabs))
            .child(div().id(("settings", tab as usize)).flex_1().min_h_0().overflow_y_scroll()
                .child(v_flex().max_w(px(860.)).px_6().pb_10()
                    .when(tab == SettingsTab::Recording, |d| d
                        .child(h_flex().items_center().justify_between().pt_4().pb_1()
                            .child(div().text_base().font_semibold().child("Screens & hotkeys"))
                            .child(button("pause")
                                .label(if self.capture.is_paused() { "Resume recording" } else { "Pause recording" })
                                .outline()
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let p = !this.capture.is_paused();
                                    this.capture.set_paused(p);
                                    this.statuses = this.capture.statuses();
                                    cx.notify();
                                }))))
                        .child(div().text_xs().text_color(theme.muted_foreground).child(
                            "Hotkeys still reach your game. Raven retries if a screen stops recording.",
                        ))
                        .child(monitors)
                        .when(self.monitors.len() > 1, |d| d.child(self.render_all_screens_row(cx)))
                        .child(self.render_short_clips(cx))
                        .child(
                            h_flex().pt_2().child(button("refresh-monitors").label("Re-detect screens").ghost().small().on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.monitors = monitors::enumerate();
                                    let mons = this.monitors.clone();
                                    this.update_settings(true, cx, |s| s.sync_monitors(&mons));
                                    this.capture.apply(this.settings.clone(), this.monitors.clone());
                                    cx.notify();
                                }),
                            )),
                        )
                        .child(heading("Clips"))
                        .child(self.setting_row(
                            "Clip length",
                            Some("How far back each clip goes."),
                            Self::dropdown(&self.selects.clip_len, SELECT_W),
                            cx,
                        ))
                        .child(self.setting_row("Frame rate", None, Self::dropdown(&self.selects.fps, SELECT_W), cx))
                        .child(self.setting_row("Quality", None, Self::dropdown(&self.selects.quality, SELECT_W), cx))
                        .child(self.setting_row(
                            "Resolution",
                            Some("Native skips resizing. Desktop Duplication uses the CPU to scale down."),
                            Self::dropdown(&self.selects.resolution, SELECT_W),
                            cx,
                        ))
                        .child(self.setting_row(
                            "Show mouse cursor",
                            None,
                            switch("cursor").checked(s.draw_mouse).on_click(cx.listener(|this, v: &bool, _, cx| {
                                let v = *v;
                                this.update_settings(true, cx, |s| s.draw_mouse = v)
                            })),
                            cx,
                        ))
                    )
                    .when(tab == SettingsTab::Audio, |d| d
                        .child(heading("Audio sources"))
                        .child(self.setting_row(
                            "Record system audio",
                            Some("Saved as its own track."),
                            switch("sysaudio").checked(s.record_system_audio).on_click(cx.listener(|this, v: &bool, _, cx| {
                                let v = *v;
                                this.update_settings(true, cx, |s| s.record_system_audio = v)
                            })),
                            cx,
                        ))
                        .when(s.record_system_audio, |d| {
                            d.child(self.setting_row(
                                "Split System by app",
                                Some("Adjust up to 6 apps separately. Other sounds stay in System."),
                                switch("split-system").checked(s.split_system).on_click(cx.listener(|this, v: &bool, _, cx| {
                                    let v = *v;
                                    this.update_settings(true, cx, |s| s.split_system = v)
                                })),
                                cx,
                            ))
                            .child(self.setting_row(
                                "Apps on their own track",
                                Some("Kept out of System from the moment they start, with a track of their own. Clips only get an app's track if it made a sound. Add an app while it's playing sound."),
                                div()
                                    .w(px(SELECT_W))
                                    .flex_none()
                                    .child(Select::new(&self.app_select).small().placeholder("Add app").menu_width(px(240.)).empty(|_, cx: &App| {
                                        div().p_2().text_xs().text_color(cx.theme().muted_foreground).child("No other app is playing sound right now.")
                                    })),
                                cx,
                            ))
                            .child(self.render_own_track_apps(cx))
                        })
                        .child(self.setting_row(
                            "Record microphone",
                            Some("Saved as a separate track, so you can mute it later."),
                            switch("mic").checked(s.record_mic).on_click(cx.listener(|this, v: &bool, _, cx| {
                                let v = *v;
                                this.update_settings(true, cx, |s| s.record_mic = v)
                            })),
                            cx,
                        ))
                        .when(s.record_mic, |d| {
                            d.child(self.setting_row(
                                "Microphone",
                                Some("Which microphone to record."),
                                div().w(px(SELECT_W)).flex_none()
                                    .child(Select::new(&self.mic_select).small().menu_width(px(320.))),
                                cx,
                            ))
                        })
                    )
                    .when(tab == SettingsTab::Storage, |d| d
                        .child(heading("Clip storage"))
                        .child(self.setting_row(
                            "Clips folder",
                            Some("Press Enter to apply. Clips are sorted into one folder per game."),
                            h_flex()
                                .gap_2().items_center()
                                .w(px(TEXT_FIELD_W)).flex_none()
                                .child(div().flex_1().child(Input::new(&self.clips_dir_input).small()))
                                .child(button("open-clips").icon(IconName::FolderOpen).ghost().small().on_click(
                                    cx.listener(|this, _, _, _| shell::open_folder(&this.settings.clips_dir)),
                                )),
                            cx,
                        ))
                        .child(self.setting_row(
                            "Auto-cleanup",
                            Some("Clears trash first, then older clips. Favorites and albums are protected outside trash."),
                            switch("cleanup").checked(s.auto_cleanup).on_click(cx.listener(|this, v: &bool, _, cx| {
                                let v = *v;
                                this.update_settings(false, cx, |s| s.auto_cleanup = v)
                            })),
                            cx,
                        ))
                        .child(self.setting_row(
                            "Library size limit (GB)",
                            Some(&if linked_size > 0 {
                                format!(
                                    "Library is using {}. Clips linked from Medal ({}) don't count and are never cleaned up.",
                                    fmt_size(lib_size),
                                    fmt_size(linked_size)
                                )
                            } else {
                                format!("Library is using {}.", fmt_size(lib_size))
                            }),
                            div().w(px(SELECT_W)).flex_none().child(Input::new(&self.max_gb_input).small().disabled(!s.auto_cleanup)),
                            cx,
                        ))
                        .child(heading("Import"))
                        .child(self.render_medal(cx))
                    )
                    .when(tab == SettingsTab::App, |d| d
                        .child(heading("Updates & startup"))
                        .child(self.render_update_row(cx))
                        .child(self.setting_row(
                            "Install updates automatically",
                            Some(
                                "Checks every few hours. A new version installs when you've been away from the PC for \
                                 15 minutes, or the next time Raven starts.",
                            ),
                            switch("autoupdate").checked(s.auto_update).on_click(cx.listener(|this, v: &bool, _, cx| {
                                let v = *v;
                                this.update_settings(false, cx, |s| s.auto_update = v);
                                if v {
                                    update::check_now(false);
                                }
                            })),
                            cx,
                        ))
                        .child(self.setting_row(
                            "Start with Windows",
                            Some("Starts hidden in the tray and begins recording."),
                            switch("autostart").checked(s.start_with_windows).on_click(cx.listener(|this, v: &bool, _, cx| {
                                let v = *v;
                                this.update_settings(false, cx, |s| s.start_with_windows = v)
                            })),
                            cx,
                        ))
                        .child(self.setting_row(
                            "Close to tray",
                            Some("When off, closing the window quits Raven and stops recording."),
                            switch("totray").checked(s.close_to_tray).on_click(cx.listener(|this, v: &bool, _, cx| {
                                let v = *v;
                                this.update_settings(false, cx, |s| s.close_to_tray = v)
                            })),
                            cx,
                        ))
                        .child(heading("Notifications"))
                        .child(self.setting_row(
                            "Clip and recording popups",
                            Some("Shown on the affected screen and hidden from recordings."),
                            h_flex().items_center().gap_2().flex_none()
                                .when(s.popup_on_clip, |d| d.child(
                                    button("preview-popup").label("Preview popup").outline().small()
                                        .disabled(self.monitors.is_empty())
                                        .on_click(cx.listener(|this, _, _, _| {
                                            if let Some(m) = this.monitors.iter().find(|m| m.primary).or_else(|| this.monitors.first()) {
                                                let detail = format!("{} · {} s", m.friendly_name, this.settings.clip_secs);
                                                crate::popup::show(m, "Preview", &detail, true, this.settings.popup);
                                            }
                                        }))
                                ))
                                .child(switch("popup").checked(s.popup_on_clip).on_click(cx.listener(|this, v: &bool, _, cx| {
                                    this.update_settings(false, cx, |s| s.popup_on_clip = *v)
                                }))),
                            cx,
                        ))
                        .when(s.popup_on_clip, |d| d
                            .child(self.setting_row("Position", None, Self::dropdown(&self.selects.popup_corner, SELECT_W), cx))
                            .child(self.setting_row("Size", None, Self::dropdown(&self.selects.popup_size, SELECT_W), cx))
                            .child(self.setting_row("Duration", None, Self::dropdown(&self.selects.popup_time, SELECT_W), cx))
                        )
                        .child(heading("Clip sound"))
                        .child(self.setting_row(
                            "Play a sound when you clip",
                            None,
                            switch("sound").checked(s.sound_on_clip).on_click(cx.listener(|this, v: &bool, _, cx| {
                                let v = *v;
                                this.update_settings(false, cx, |s| s.sound_on_clip = v)
                            })),
                            cx,
                        ))
                        .when(s.sound_on_clip, |d| {
                            let current = match &s.clip_sound {
                                Some(p) => format!("Using {}", p.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()),
                                None => "Using the built-in sound.".to_string(),
                            };
                            d.child(self.setting_row(
                                "Sound file",
                                Some(&current),
                                h_flex().w(px(SELECT_W)).flex_none().items_center().gap_2()
                                    .child(button("play-sound").icon(IconName::Play).outline().small().tooltip("Play clip sound").on_click(
                                        cx.listener(|_, _, _, _| shell::play_clip_sound()),
                                    ))
                                    .child(button("choose-sound").label("Choose…").outline().small().flex_1().on_click(cx.listener(
                                        |this, _, window, cx| this.choose_clip_sound(window, cx),
                                    )))
                                    .when(s.clip_sound.is_some(), |d| {
                                        d.child(button("reset-sound").label("Use built-in").outline().small().on_click(cx.listener(
                                            |this, _, _, cx| {
                                                let _ = shell::set_clip_sound(None, false);
                                                this.update_settings(false, cx, |s| s.clip_sound = None);
                                            },
                                        )))
                                    }),
                                cx,
                            ))
                            .child(self.setting_row(
                                "Volume",
                                Some("Above 100% boosts the clip sound."),
                                h_flex().w(px(SELECT_W)).flex_none().gap_2().items_center()
                                    .child(div().flex_1().min_w_0().px_2().child(Slider::new(&self.clip_volume)))
                                    .child(div().w(px(48.)).text_sm().text_right().text_color(theme.muted_foreground)
                                        .child(format!("{:.0}%", self.clip_volume.read(cx).value().start()))),
                                cx,
                            ))
                        })
                        .child(
                            h_flex().pt_4().gap_2().items_center().justify_end()
                                .child(button("quit").label("Quit Raven").outline().small().on_click(cx.listener(|this, _, _, cx| {
                                    this.capture.stop_all();
                                    cx.quit();
                                })))
                                .child(button("uninstall").label("Uninstall Raven…").danger().small().on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.confirm_uninstall = !this.confirm_uninstall;
                                        this.uninstall_clips = false;
                                        cx.notify();
                                    },
                                ))),
                        )
                        .when(self.confirm_uninstall, |d| d.child(self.render_uninstall(cx)))
                    )
                    .when(tab == SettingsTab::Advanced, |d| d.child(self.render_advanced(encoder, cx)))
                )
            )
    }

    fn render_advanced(&self, encoder: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        v_flex()
            .child(heading("Recording"))
            .child(self.setting_row(
                "Encoder",
                Some(&format!("Auto picks the best one this PC has. In use: {encoder}")),
                Self::dropdown(&self.selects.encoder, SELECT_W),
                cx,
            ))
            .child(heading("Uploads"))
            .child(
                div().text_xs().text_color(theme.muted_foreground).child(
                    "To share clips by link, enter the address and key from your host.",
                ),
            )
            .child(
                h_flex().pt_1().child(button("upload-help").label("How to run your own clip host").link().small().on_click(
                    cx.listener(|_, _, _, _| {
                        shell::open_url(&format!("https://github.com/{}#uploads", update::GITHUB_REPO))
                    }),
                )),
            )
            .child(self.setting_row(
                "Upload server",
                Some("Press Enter to save."),
                div().w(px(TEXT_FIELD_W)).flex_none().child(Input::new(&self.upload_server_input).small()),
                cx,
            ))
            .child(self.setting_row(
                "Upload key",
                Some("Your personal key. Press Enter to save."),
                div().w(px(TEXT_FIELD_W)).flex_none().child(Input::new(&self.upload_key_input).small().mask_toggle()),
                cx,
            ))
            .child(heading("Troubleshooting"))
            .child(self.setting_row(
                "Log and settings",
                Some("Opens Raven's folder. When something goes wrong, send raven.log from there along with what happened."),
                button("open-log").label("Open log folder").outline().small().on_click(cx.listener(|_, _, _, _| {
                    shell::open_folder(&paths::data_dir())
                })),
                cx,
            ))
            .into_any_element()
    }

    /// Settings → Storage → Import: bring clips over from Medal.
    fn render_medal(&mut self, cx: &mut Context<Self>) -> AnyElement {
        const TITLE: &str = "Import from Medal";
        let find = |label: &'static str, disabled: bool, cx: &mut Context<Self>| {
            button("medal-find").label(label).outline().small().disabled(disabled).on_click(cx.listener(|this, _, _, cx| {
                this.medal_albums = None;
                medal::start_scan(this.library.clone());
                cx.notify();
            }))
        };
        let (desc, control) = match medal::status() {
            medal::Status::Found(scan) => return self.render_medal_found(scan, cx),
            medal::Status::Idle => (
                "Choose which albums to import. Your files stay in Medal’s folders."
                    .to_string(),
                find("Find Medal clips", false, cx),
            ),
            medal::Status::Scanning => ("Reading Medal's library…".to_string(), find("Find Medal clips", true, cx)),
            medal::Status::Importing { done, total } => {
                (format!("Importing… making thumbnails ({done} of {total})."), find("Find Medal clips", true, cx))
            }
            medal::Status::Done { imported } => (
                format!(
                    "Imported {imported} clip{}. {} in Medal's folders; Raven links to them.",
                    if imported == 1 { "" } else { "s" },
                    if imported == 1 { "It stays" } else { "They stay" }
                ),
                find("Look again", false, cx),
            ),
            medal::Status::Failed(e) => (e, find("Try again", false, cx)),
        };
        self.setting_row(TITLE, Some(&desc), control, cx).into_any_element()
    }

    /// What a Medal scan found, with the albums to bring over and Import.
    fn render_medal_found(&mut self, scan: Arc<medal::Scan>, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let chosen = self.medal_albums.clone().unwrap_or_default();
        let all = self.medal_all;
        let found = scan.clips.len();
        // What Import brings over with the current ticks.
        let (n, size) = scan
            .clips
            .iter()
            .filter(|c| c.wanted(all, |a| chosen.contains(a)))
            .fold((0, 0), |(n, s), c| (n + 1, s + c.size));
        let loose = scan.clips.iter().filter(|c| c.albums.is_empty() && !c.favorite).count();
        let plural = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });

        let mut notes = Vec::new();
        if found > 0 {
            notes.push(format!(
                "{} ({}) under {}. They stay where Medal saved them: Raven only links to them, so they take no \
                 extra space, and auto-cleanup never deletes them.",
                plural(found, "clip", "clips"),
                fmt_size(scan.size),
                plural(scan.games, "game or app", "games and apps"),
            ));
        } else {
            notes.push("Nothing new to import.".to_string());
        }
        if scan.already > 0 {
            notes.push(format!("{} already in Raven.", plural(scan.already, "clip is", "clips are")));
        }
        if scan.skipped_originals > 0 {
            notes.push(format!(
                "{} left out because you kept a trimmed edit of {}.",
                plural(scan.skipped_originals, "original recording", "original recordings"),
                if scan.skipped_originals == 1 { "it" } else { "them" }
            ));
        }
        if scan.missing > 0 {
            notes.push(format!(
                "{} that Medal lists {} on this PC (only in Medal's cloud, or deleted).",
                plural(scan.missing, "clip", "clips"),
                if scan.missing == 1 { "isn't" } else { "aren't" }
            ));
        }

        let albums: Vec<AnyElement> = scan
            .albums
            .iter()
            .enumerate()
            .map(|(i, (name, count))| {
                let on = chosen.contains(name);
                let existing = self.albums.iter().find(|a| a.name.eq_ignore_ascii_case(name));
                let effect = match (on, existing) {
                    (false, _) if all => "Left out (its clips still go under their games)".to_string(),
                    (false, _) => "Left out (its clips aren't imported)".to_string(),
                    (true, Some(a)) => format!("Adds them to your \u{201c}{}\u{201d} album", a.name),
                    (true, None) => "Creates this album in Raven".to_string(),
                };
                let name = name.clone();
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        div().w(px(240.)).flex_none().child(
                            checkbox(("medal-album", i))
                                .label(format!("{name} ({count})"))
                                .checked(on)
                                .on_click(cx.listener(move |this, v: &bool, _, cx| {
                                    let set = this.medal_albums.get_or_insert_with(HashSet::new);
                                    if *v {
                                        set.insert(name.clone());
                                    } else {
                                        set.remove(&name);
                                    }
                                    cx.notify();
                                })),
                        ),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(effect))
                    .into_any_element()
            })
            .collect();

        let import_scan = scan.clone();
        v_flex()
            .py_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(div().text_sm().font_medium().child("Import from Medal"))
            .children(notes.into_iter().map(|t| div().text_xs().text_color(theme.muted_foreground).child(t)))
            .when(found > 0 && !albums.is_empty(), |d| {
                d.child(div().pt_2().text_xs().font_semibold().text_color(theme.muted_foreground).child("MEDAL ALBUMS"))
                    .children(albums)
            })
            .when(found > 0 && loose > 0, |d| {
                d.child(
                    v_flex()
                        .pt_2()
                        .gap_0p5()
                        .child(
                            checkbox("medal-all")
                                .label(format!("Also import clips that aren't in an album ({loose})"))
                                .checked(all)
                                .on_click(cx.listener(|this, v: &bool, _, cx| {
                                    this.medal_all = *v;
                                    cx.notify();
                                })),
                        )
                        .child(div().pl_6().text_xs().text_color(theme.muted_foreground).child(
                            "Off: only clips in a ticked album (and Medal favorites) come over.",
                        )),
                )
            })
            .when(found > 0, |d| {
                d.child(div().pt_1().text_xs().text_color(theme.muted_foreground).child(
                    "Every clip also goes under its game or app, joining your own clips of it \
                     (Medal's \u{201c}Counter-Strike 2\u{201d} joins your \u{201c}Counter Strike 2\u{201d}).",
                ))
            })
            .child(
                h_flex()
                    .pt_1()
                    .gap_2()
                    .when(found > 0, |d| {
                        d.child(
                            button("medal-import")
                                .label(format!("Import {} ({})", plural(n, "clip", "clips"), fmt_size(size)))
                                .primary()
                                .small()
                                .disabled(n == 0)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let chosen = this.medal_albums.clone().unwrap_or_default();
                                    let mut albums = std::collections::HashMap::new();
                                    {
                                        let lib = this.library.lock();
                                        for name in chosen {
                                            match lib.create_album(&name) {
                                                Ok(id) => {
                                                    albums.insert(name, id);
                                                }
                                                Err(e) => window.push_notification(
                                                    Notification::error(format!("Couldn't make album {name}: {e}")),
                                                    cx,
                                                ),
                                            }
                                        }
                                    }
                                    medal::start_import(import_scan.clone(), albums, this.medal_all, this.library.clone());
                                    this.medal_albums = None;
                                    this.reload(cx);
                                })),
                        )
                    })
                    .child(button("medal-cancel").label(if found > 0 { "Cancel" } else { "Close" }).ghost().small().on_click(
                        cx.listener(|this, _, _, cx| {
                            medal::reset();
                            this.medal_albums = None;
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element()
    }

    /// Confirmation for "Uninstall Raven".
    fn render_uninstall(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let (count, size) = {
            let clips = &self.clips;
            let owned: Vec<&Clip> = clips.iter().filter(|c| c.owned()).collect();
            (owned.len(), owned.iter().map(|c| c.size).sum::<u64>())
        };
        let linked = self.clips.iter().chain(&self.trash).filter(|c| !c.owned()).count();
        v_flex()
            .mt_3()
            .p_4()
            .gap_3()
            .rounded(px(8.))
            .border_1()
            .border_color(theme.danger)
            .child(div().text_sm().font_bold().child("Uninstall Raven?"))
            .child(div().text_xs().text_color(theme.muted_foreground).child(
                "Raven stops recording and closes. It removes itself from startup, deletes its settings, library and \
                 thumbnails, its replay buffer and the clips in its trash, then deletes raven.exe and bundled FFmpeg.",
            ))
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(switch("uninstall-clips").checked(self.uninstall_clips).on_click(cx.listener(
                        |this, v: &bool, _, cx| {
                            this.uninstall_clips = *v;
                            cx.notify();
                        },
                    )))
                    .child(div().flex_1().overflow_hidden().text_sm().child(format!(
                        "Also delete my {count} clip{} ({}) in {}",
                        if count == 1 { "" } else { "s" },
                        fmt_size(size),
                        self.settings.clips_dir.display()
                    ))),
            )
            .child(div().text_xs().text_color(theme.muted_foreground).child(if self.uninstall_clips {
                "Clips are deleted permanently, not sent to the Recycle Bin. Other files in that folder are left alone."
            } else {
                "Your clips stay where they are."
            }))
            .when(linked > 0, |d| {
                d.child(div().text_xs().text_color(theme.muted_foreground).child(format!(
                    "The {linked} clip{} linked from Medal stay{} in Medal's folders either way.",
                    if linked == 1 { "" } else { "s" },
                    if linked == 1 { "s" } else { "" }
                )))
            })
            .child(
                h_flex().gap_2().items_center().justify_end()
                    .child(button("uninstall-cancel").label("Cancel").outline().small().on_click(cx.listener(
                        |this, _, _, cx| {
                            this.confirm_uninstall = false;
                            cx.notify();
                        },
                    )))
                    .child(button("uninstall-go").label("Uninstall").danger().small().on_click(cx.listener(
                        |this, _, window, cx| {
                            this.capture.stop_all();
                            let result = this.library.lock().uninstall_files(this.uninstall_clips)
                                .and_then(|files| shell::uninstall(&this.settings.clips_dir, &files, this.uninstall_clips));
                            match result {
                                Ok(()) => cx.quit(),
                                Err(e) => {
                                    window.push_notification(Notification::error(format!("Couldn't uninstall: {e}")), cx);
                                    this.capture.apply(this.settings.clone(), this.monitors.clone());
                                }
                            }
                        },
                    ))),
            )
    }
}

impl Render for RavenApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.page != Page::Settings && self.capturing_for.is_some() {
            self.cancel_assignment();
        }
        if self.hwnd.is_none() {
            self.hwnd = remember_own_window();
            if let Some(h) = self.hwnd {
                set_window_icon(h);
            }
        }
        let theme = cx.theme().clone();
        // Fullscreen player: nothing but the video.
        if self.fullscreen {
            if let Some(detail) = &self.detail {
                return div().size_full().bg(gpui_kit::black()).child(detail.clone()).into_any_element();
            }
            // The clip was closed while fullscreen: drop back to the window.
            self.fullscreen = false;
            if window.is_fullscreen() {
                window.toggle_fullscreen();
            }
        }
        let main: AnyElement = if let Some(detail) = &self.detail {
            detail.clone().into_any_element()
        } else if self.page == Page::Settings {
            self.render_settings(cx).into_any_element()
        } else if self.page == Page::Trash {
            self.render_trash(window, cx)
        } else {
            self.render_library(window, cx).into_any_element()
        };
        h_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_sidebar(cx))
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .overflow_hidden()
                    .child(
                        // Custom title bar: an empty strip to drag the window by,
                        // with the window buttons at the right.
                        h_flex()
                            .h(px(TITLE_BAR_H))
                            .flex_none()
                            .child(div().id("title-drag").flex_1().h_full().window_control_area(WindowControlArea::Drag))
                            .child(window_buttons()),
                    )
                    .child(div().flex_1().min_h_0().overflow_hidden().child(main)),
            )
            .into_any_element()
    }
}

/// Dropdowns for the settings that used to be rows of buttons.
struct SettingSelects {
    popup_corner: Entity<SelectState<Vec<String>>>,
    popup_size: Entity<SelectState<Vec<String>>>,
    popup_time: Entity<SelectState<Vec<String>>>,
    clip_len: Entity<SelectState<Vec<String>>>,
    short_clip_len: Entity<SelectState<Vec<String>>>,
    fps: Entity<SelectState<Vec<String>>>,
    quality: Entity<SelectState<Vec<String>>>,
    resolution: Entity<SelectState<Vec<String>>>,
    encoder: Entity<SelectState<Vec<String>>>,
}

// Keep simple settings in one column. Paths and server details need more room.
const SELECT_W: f32 = 220.;
const TEXT_FIELD_W: f32 = 360.;

fn heading(title: &'static str) -> Div {
    div().pt_4().pb_1().text_base().font_semibold().child(title)
}

/// First entry of the microphone dropdown: follow the Windows default device.
const DEFAULT_MIC: &str = "Windows default";

/// Height of the strip at the top of the window that replaces the Windows title bar.
pub const TITLE_BAR_H: f32 = 36.;
const SIDEBAR_W: f32 = 232.;
// Library grid: card width, the gap between cards, and the padding at its sides.
const CARD_W: f32 = 256.;
const CARD_GAP: f32 = 16.;
const GRID_PAD: f32 = 24.;

/// The app logo, matching the tray icon: a dark disc with a record dot.
fn raven_logo(size: Pixels, live: bool, theme: &Theme) -> AnyElement {
    div()
        .size(size)
        .flex_none()
        .rounded_full()
        .bg(rgb(0x1c1b22))
        .border_1()
        .border_color(theme.border)
        .flex()
        .items_center()
        .justify_center()
        .child(div().size(size * 0.42).rounded_full().bg(if live { rgb(0xe5484d) } else { rgb(0x6f6e77) }))
        .into_any_element()
}

/// Minimise / maximise / close as round coloured dots. Windows handles the
/// clicks itself (via the hit-test areas), including Snap Layouts on maximise.
fn window_buttons() -> AnyElement {
    let dot = |id: &'static str, area: WindowControlArea, color: u32, icon: IconName| {
        div()
            .id(id)
            .size(px(24.))
            .flex()
            .items_center()
            .justify_center()
            .window_control_area(area)
            .child(
                div()
                    .size(px(13.))
                    .rounded_full()
                    .bg(rgb(color))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(rgba(0x0000_0099))
                    .child(
                        div()
                            .opacity(0.)
                            .group_hover("window-buttons", |s| s.opacity(1.))
                            .child(Icon::new(icon).size(px(9.))),
                    ),
            )
    };
    h_flex()
        .group("window-buttons")
        .h_full()
        .flex_none()
        .items_center()
        .pr_3()
        .pl_2()
        .child(dot("win-min", WindowControlArea::Min, 0xfebc2e, IconName::WindowMinimize))
        .child(dot("win-max", WindowControlArea::Max, 0x28c840, IconName::WindowMaximize))
        .child(dot("win-close", WindowControlArea::Close, 0xff5f57, IconName::WindowClose))
        .into_any_element()
}

/// Give the window (title, taskbar, Alt+Tab) the same icon as the tray.
fn set_window_icon(hwnd: isize) {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{CreateIcon, ICON_BIG, ICON_SMALL, SendMessageW, WM_SETICON};
    for (size, kind) in [(32u32, ICON_SMALL), (64u32, ICON_BIG)] {
        // CreateIcon wants BGRA colour bits plus a (here empty) AND mask.
        let mut bgra = crate::tray::icon_rgba(size);
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let mask = vec![0u8; (size * size / 8) as usize];
        unsafe {
            if let Ok(icon) = CreateIcon(None, size as i32, size as i32, 1, 32, mask.as_ptr(), bgra.as_ptr()) {
                SendMessageW(HWND(hwnd as *mut _), WM_SETICON, Some(WPARAM(kind as usize)), Some(LPARAM(icon.0 as isize)));
            }
        }
    }
}

// ---------- helpers ----------

pub fn apply_hotkeys(settings: &Settings) {
    let on = |target: &ClipTarget| match target {
        ClipTarget::Screen(dev) | ClipTarget::ShortScreen(dev) => settings.monitor(dev).is_some_and(|m| m.enabled),
        ClipTarget::AllScreens => true,
    };
    hotkey::set_bindings(settings.hotkeys().into_iter().filter(|(_, t)| on(t)).collect());
}

/// Forward hook events: clip hotkeys go straight to the recorder (no UI
/// round-trip), the rest to the UI.
pub fn start_hotkey_dispatch(rx: Receiver<HotkeyEvent>, capture: Capture, ui: Sender<AppEvent>) {
    std::thread::spawn(move || {
        for ev in rx {
            match ev {
                HotkeyEvent::Triggered(target) => capture.save(&target),
                other => {
                    let _ = ui.send(AppEvent::Hotkey(other));
                }
            }
        }
    });
}

/// A dialog listing changelog entries, newest first.
fn show_changelog(entries: Vec<changelog::Entry>, title: String, window: &mut Window, cx: &mut App) {
    if entries.is_empty() {
        return;
    }
    let entries = std::rc::Rc::new(entries);
    window.open_dialog(cx, move |dialog, _, cx| {
        let muted = cx.theme().muted_foreground;
        let body = v_flex()
            .id("changelog")
            .w_full()
            .max_h(px(440.))
            .overflow_y_scroll()
            .pr_2()
            .gap_4()
            .children(entries.iter().map(|entry| {
                v_flex()
                    .w_full()
                    .gap_1p5()
                    .child(div().text_sm().font_semibold().child(format!("Raven {}", entry.version)))
                    .children(entry.items.iter().map(|item| {
                        // "**Bold:** rest" -> one text run with the bold part highlighted.
                        let mut text = String::new();
                        let mut bold = Vec::new();
                        for (piece, is_bold) in changelog::pieces(item) {
                            let start = text.len();
                            text.push_str(&piece);
                            if is_bold {
                                bold.push((start..text.len(), HighlightStyle { font_weight: Some(FontWeight::BOLD), ..Default::default() }));
                            }
                        }
                        // min_w_0 lets the text wrap instead of widening the row.
                        h_flex()
                            .w_full()
                            .items_start()
                            .gap_2()
                            .text_sm()
                            .child(div().text_color(muted).child("•"))
                            .child(div().flex_1().min_w_0().child(StyledText::new(text).with_highlights(bold)))
                    }))
            }));
        dialog.title(title.clone()).width(px(560.)).child(body).footer(
            h_flex().w_full().justify_end().child(
                button("changelog-ok")
                    .label("Got it")
                    .primary()
                    .small()
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            ),
        )
    });
}

#[cfg(test)]
mod grid_tests {
    use super::{Clip, Page, RavenApp, SortBy};

    fn clip(id: i64) -> Clip {
        Clip {
            id, created_at: id, duration: id as f64, size: id as u64,
            title: format!("Match {id}"), path: format!("clips/Match {id}.mp4").into(),
            monitor: "Screen 1".into(), app: format!("Game {}", id % 25),
            favorite: id % 2 == 0, thumb: Some(format!("thumbs/{id}.jpg").into()),
            tags: vec!["play".into()], albums: vec![id % 8], trashed_at: None,
            upload: None, revision: 0, earlier_uploads: vec![], linked: false,
        }
    }

    #[test]
    fn filter_and_sort_preserve_selection_order_and_counts() {
        let mut clips = vec![clip(10), clip(2), clip(1)];
        clips[0].title = "same".into();
        clips[1].title = "SAME".into();
        let rows = |page, sort, query| RavenApp::filtered_grid(&clips, &page, sort, query);
        assert_eq!(rows(Page::Favorites, SortBy::Title, "same"), [0, 1]);
        assert_eq!(rows(Page::Tag("PLAY".into()), SortBy::Oldest, ""), [2, 1, 0]);
        assert_eq!(rows(Page::Album(2), SortBy::Largest, "screen"), [0, 1]);
        assert_eq!(rows(Page::App("Game 2".into()), SortBy::Longest, ""), [1]);
        let summary = super::SidebarCounts::new(&clips);
        assert_eq!(summary.favorites, 2);
        assert_eq!(summary.albums.get(&2), Some(&2));
        assert_eq!(summary.tags, ["play"]);
    }

    #[test]
    #[ignore = "synthetic large library benchmark"]
    fn grid_cost() {
        let clips: Vec<_> = (1..=10_000).rev().map(clip).collect();
        for sort in [SortBy::Newest, SortBy::Title] {
            let t = std::time::Instant::now();
            for _ in 0..20 {
                let grid = RavenApp::filtered_grid(&clips, &Page::All, sort, "");
                assert_eq!(grid.len(), clips.len());
                std::hint::black_box(grid);
            }
            let grid = RavenApp::filtered_grid(&clips, &Page::All, sort, "");
            println!("{}: {:.2} ms/grid, {} bytes of entries", sort.label(),
                t.elapsed().as_secs_f64()*1000./21., std::mem::size_of_val(grid.as_slice()));
        }
    }
}

pub fn fmt_duration(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

pub fn fmt_size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} GB", b / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.0} MB", b / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB", b / 1024.0)
    }
}

// The GPUI window can't be hidden through its API on Windows, so use Win32.
static OWN_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

fn remember_own_window() -> Option<isize> {
    let known = OWN_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if known != 0 {
        return Some(known);
    }
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::BOOL;
    unsafe extern "system" fn cb(hwnd: HWND, _: LPARAM) -> BOOL {
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == std::process::id() {
                let mut buf = [0u16; 64];
                let n = GetWindowTextW(hwnd, &mut buf);
                if String::from_utf16_lossy(&buf[..n as usize]) == "Raven" {
                    OWN_HWND.store(hwnd.0 as isize, std::sync::atomic::Ordering::SeqCst);
                    return BOOL(0);
                }
            }
            BOOL(1)
        }
    }
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(0));
    }
    let h = OWN_HWND.load(std::sync::atomic::Ordering::SeqCst);
    (h != 0).then_some(h)
}

/// The main window is showing (not hidden in the tray).
pub fn own_window_visible() -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;
    match remember_own_window() {
        Some(h) => unsafe { IsWindowVisible(HWND(h as *mut _)).as_bool() },
        None => false,
    }
}

pub fn hide_own_window() {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
    let h = remember_own_window().unwrap_or(0);
    if h != 0 {
        unsafe {
            let _ = ShowWindow(HWND(h as *mut _), SW_HIDE);
        }
    }
}

pub fn show_own_window() {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow};
    let h = remember_own_window().unwrap_or(0);
    if h != 0 {
        unsafe {
            let hwnd = HWND(h as *mut _);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}
