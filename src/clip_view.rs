//! Clip detail page: player, trim, and metadata (title, game, tags, albums).

use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_kit::component::*;
use gpui_kit::*;
use crate::widgets::*;
use gpui_kit::prelude::FluentBuilder as _;

use crate::config::Settings;
use crate::ffmpeg::{self, Encoder};
use crate::library::{Album, Clip, Library};
use crate::player::{MediaInfo, ScrubCache, Session, StillWorker};
use crate::shell;
use crate::upload;
use crate::ui::{fmt_duration, fmt_size};

pub enum ClipViewEvent {
    Close,
    Changed,
    /// The clip was moved to Raven's trash.
    Deleted(i64),
    Open(i64),
    /// The player entered (true) or left (false) fullscreen.
    Fullscreen(bool),
}

impl EventEmitter<ClipViewEvent> for ClipView {}

pub struct ClipView {
    clip: Clip,
    library: Arc<Mutex<Library>>,
    albums: Vec<Album>,
    settings: Settings,
    encoder: Option<Encoder>,
    info: MediaInfo,
    /// False until the background probe has filled in info.
    ready: bool,
    /// Play was pressed before the probe finished.
    play_when_ready: bool,
    session: Option<Session>,
    /// Decodes exact still frames while paused / scrubbing.
    stills: Option<StillWorker>,
    /// Low-res keyframes shown instantly while the seek bar is dragged.
    scrub_cache: Option<Arc<ScrubCache>>,
    /// Position the exact frame was last requested for.
    want_still: Option<f64>,
    /// Timestamp of the picture currently on screen.
    shown_pts: f64,
    /// Playback was paused by grabbing the seek bar; resume on release.
    resume_after_scrub: bool,
    frame: Option<Arc<RenderImage>>,
    old_frames: Vec<Arc<RenderImage>>,
    playing: bool,
    position: f64,
    scrubbing: bool,
    seek: Entity<SliderState>,
    trim: Entity<SliderState>,
    tracks_on: Vec<bool>,
    /// Per-track volume in percent (0–200), one slider per audio track.
    track_vol: Vec<Entity<SliderState>>,
    /// Master volume of the apps grouped under System ("System · Chrome"),
    /// if the clip has any; it multiplies theirs.
    group_vol: Option<Entity<SliderState>>,
    group_on: bool,
    /// The System group is unfolded.
    group_open: bool,
    audio_tab: bool,
    title_input: Entity<InputState>,
    app_input: Entity<InputState>,
    tag_input: Entity<InputState>,
    busy: Option<String>,
    /// Height of the video box: the video's shape at the width it gets.
    player_h: Pixels,
    /// Video fills the screen; the rest of the editor is hidden.
    fullscreen: bool,
    /// Fullscreen controls stay visible until this time (while playing).
    controls_until: Instant,
    controls_shown: bool,
    /// Receives keys (Esc, Space, arrows) in fullscreen.
    focus: FocusHandle,
    /// Watches a running upload of this clip (see `upload.rs`).
    upload_poll: Option<Task<()>>,
    deleting_upload: bool,
    /// "Keep forever" / "Let it expire" is waiting for the host.
    keeping_upload: bool,
    _tasks: Vec<Task<()>>,
}

/// How long fullscreen controls stay up after the mouse stops moving.
const CONTROLS_HIDE_AFTER: Duration = Duration::from_millis(2500);

impl ClipView {
    pub fn new(
        clip: Clip,
        library: Arc<Mutex<Library>>,
        albums: Vec<Album>,
        settings: Settings,
        encoder: Option<Encoder>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Open instantly with what the library already knows; the probe (track
        // names, exact size) runs in the background and fills in the rest.
        let info = MediaInfo::placeholder(&clip.path, clip.duration);
        let dur = info.duration.max(0.1) as f32;
        let seek = cx.new(|_| SliderState::new().min(0.0).max(dur).step(0.05).default_value(0.0));
        let trim = cx.new(|_| {
            SliderState::new().min(0.0).max(dur).step(0.05).default_value(SliderValue::Range(0.0, dur))
        });
        let title_input = cx.new(|cx| InputState::new(window, cx).default_value(clip.title.clone()));
        let app_input = cx.new(|cx| InputState::new(window, cx).default_value(clip.app.clone()));
        let tag_input = cx.new(|cx| InputState::new(window, cx).placeholder("Add a tag and press Enter"));

        cx.subscribe_in(&seek, window, |this, _, ev: &SliderEvent, window, cx| match ev {
            SliderEvent::Change(v) => {
                if this.playing {
                    this.pause(cx);
                    this.resume_after_scrub = true;
                }
                this.scrubbing = true;
                this.position = v.start() as f64;
                this.show_still(this.position, window, cx);
                cx.notify();
            }
            SliderEvent::Release(v) => {
                this.scrubbing = false;
                this.seek_to(v.start() as f64, window, cx);
                if std::mem::take(&mut this.resume_after_scrub) {
                    this.play(cx);
                }
            }
        })
        .detach();
        // The range label and save buttons depend on the current handles.
        cx.subscribe_in(&trim, window, |_, _, _: &SliderEvent, _, cx| cx.notify()).detach();
        cx.subscribe_in(&title_input, window, |this, state, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                let v = state.read(cx).value().trim().to_string();
                if !v.is_empty() && v != this.clip.title {
                    let _ = this.library.lock().set_title(this.clip.id, &v);
                    this.clip.title = v;
                    cx.emit(ClipViewEvent::Changed);
                }
            }
        })
        .detach();
        cx.subscribe_in(&app_input, window, |this, state, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                let v = state.read(cx).value().trim().to_string();
                if !v.is_empty() && v != this.clip.app {
                    let _ = this.library.lock().set_app(this.clip.id, &v);
                    this.clip.app = v;
                    cx.emit(ClipViewEvent::Changed);
                }
            }
        })
        .detach();
        cx.subscribe_in(&tag_input, window, |this, state, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                let v = state.read(cx).value().trim().trim_start_matches('#').to_string();
                if !v.is_empty() {
                    let _ = this.library.lock().add_tag(this.clip.id, &v);
                    if !this.clip.tags.iter().any(|t| t.eq_ignore_ascii_case(&v)) {
                        this.clip.tags.push(v);
                    }
                    state.update(cx, |s, cx| s.set_value("", window, cx));
                    cx.emit(ClipViewEvent::Changed);
                    cx.notify();
                }
            }
        })
        .detach();

        let tick = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(8)).await;
                if this.update_in(cx, |this, window, cx| this.tick(window, cx)).is_err() {
                    break;
                }
            }
        });

        let (id, path, known) = (clip.id, clip.path.clone(), clip.duration);
        let library2 = library.clone();
        let probe_job = cx.background_executor().spawn(async move {
            let info = MediaInfo::probe(&path);
            // The file was replaced outside Raven (an original put back from
            // the Recycle Bin, say): update the library's length and picture.
            let differs = |d: f64| (d - info.duration).abs() > 0.5;
            let replaced = info.duration > 0.0 && differs(known) && {
                let mut library = library2.lock();
                library.refresh_clip(id).is_ok() && library.clip(id).is_some_and(|c| !differs(c.duration))
            };
            (info, replaced)
        });
        let probe = cx.spawn_in(window, async move |this, cx| {
            let (info, replaced) = probe_job.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if replaced {
                    // Start over: the sliders were made for the old length.
                    cx.emit(ClipViewEvent::Open(id));
                    return;
                }
                this.tracks_on = vec![true; info.tracks.len()];
                let mut volume_slider = || {
                    let s = cx.new(|_| SliderState::new().min(0.0).max(200.0).step(5.0).default_value(100.0));
                    cx.subscribe_in(&s, window, |this, _, ev: &SliderEvent, _, cx| {
                        // Live label while dragging; the player picks up the
                        // new mix when the handle is let go.
                        if matches!(ev, SliderEvent::Release(_)) && this.playing {
                            this.pause(cx);
                            this.play(cx);
                        }
                        cx.notify();
                    })
                    .detach();
                    s
                };
                this.track_vol = (0..info.tracks.len()).map(|_| volume_slider()).collect();
                this.group_vol = info.tracks.iter().any(|t| in_system_group(t)).then(&mut volume_slider);
                let still_size = if this.fullscreen { info.full } else { info.size };
                this.stills = Some(StillWorker::new(&info.path, still_size));
                this.scrub_cache = Some(ScrubCache::build(&info.path, info.duration, info.size));
                this.info = info;
                this.ready = true;
                if this.play_when_ready {
                    this.play(cx);
                } else {
                    this.show_still(this.position, window, cx);
                }
                cx.notify();
            });
        });

        let tracks_on = Vec::new();
        let mut view = Self {
            clip,
            library,
            albums,
            settings,
            encoder,
            info,
            ready: false,
            play_when_ready: false,
            session: None,
            stills: None,
            scrub_cache: None,
            want_still: None,
            shown_pts: f64::NAN,
            resume_after_scrub: false,
            frame: None,
            old_frames: Vec::new(),
            playing: false,
            position: 0.0,
            scrubbing: false,
            seek,
            trim,
            tracks_on,
            track_vol: Vec::new(),
            group_vol: None,
            group_on: true,
            group_open: false,
            audio_tab: false,
            title_input,
            app_input,
            tag_input,
            busy: None,
            player_h: px(440.),
            fullscreen: false,
            controls_until: Instant::now(),
            controls_shown: true,
            focus: cx.focus_handle(),
            upload_poll: None,
            deleting_upload: false,
            keeping_upload: false,
            _tasks: vec![tick, probe],
        };
        // An upload started earlier may still be running, or have finished
        // while this clip was closed.
        if upload::state(view.clip.id).is_some() {
            view.watch_upload(window, cx);
        }
        // Arrow keys and Space work straight away.
        view.focus.focus(window, cx);
        view
    }

    /// Effective volume of every track (muted = 0.0, 1.0 = unchanged); the
    /// System group's master scales the apps in it.
    fn track_volumes<'a>(&'a self, cx: &'a App) -> impl Iterator<Item = f32> + 'a {
        let group = match &self.group_vol {
            Some(s) if self.group_on => s.read(cx).value().start() / 100.0,
            Some(_) => 0.0,
            None => 1.0,
        };
        (0..self.info.tracks.len())
            .map(move |i| {
                let on = self.tracks_on.get(i).copied().unwrap_or(true);
                let pct = self.track_vol.get(i).map(|s| s.read(cx).value().start()).unwrap_or(100.0);
                let own = if on { pct / 100.0 } else { 0.0 };
                if in_system_group(&self.info.tracks[i]) { own * group } else { own }
            })
    }

    /// Audible tracks for the player, with their volumes.
    fn playback_tracks(&self, cx: &App) -> Vec<(usize, f32)> {
        self.track_volumes(cx).enumerate().filter(|(_, v)| *v > 0.001).collect()
    }

    fn trim_range(&self, cx: &App) -> (f64, f64) {
        let v = self.trim.read(cx).value();
        (v.start() as f64, v.end() as f64)
    }

    fn play(&mut self, cx: &mut Context<Self>) {
        if !self.ready {
            self.play_when_ready = true;
            return;
        }
        let (start, end) = self.trim_range(cx);
        if self.position < start || self.position >= end - 0.05 {
            self.position = start;
        }
        self.want_still = None;
        self.session = Session::start(&self.info.path, self.position, self.play_size(), &self.playback_tracks(cx)).ok();
        self.playing = self.session.is_some();
        cx.notify();
    }

    fn pause(&mut self, cx: &mut Context<Self>) {
        self.play_when_ready = false;
        if let Some(s) = &self.session {
            self.position = s.position();
        }
        self.session = None;
        self.playing = false;
        cx.notify();
    }

    fn seek_to(&mut self, pos: f64, window: &mut Window, cx: &mut Context<Self>) {
        self.position = pos.clamp(0.0, self.info.duration);
        if self.playing {
            self.session = None;
            self.play(cx);
        } else {
            self.show_still(self.position, window, cx);
        }
    }

    fn show_still(&mut self, pos: f64, window: &mut Window, cx: &mut Context<Self>) {
        if self.playing || !self.ready {
            return;
        }
        if let Some(w) = &self.stills {
            w.request(pos);
            self.want_still = Some(pos);
        }
        // While dragging, show the nearest cached keyframe right away; the
        // exact frame replaces it once the worker catches up.
        if self.scrubbing {
            if let Some(f) = self.scrub_cache.as_ref().and_then(|c| c.nearest(pos)) {
                if f.pts != self.shown_pts {
                    self.set_frame(f, window);
                    cx.notify();
                }
            }
        }
    }

    /// Decode size: native-ish in fullscreen, preview size otherwise.
    fn play_size(&self) -> (u32, u32) {
        if self.fullscreen { self.info.full } else { self.info.size }
    }

    pub fn set_fullscreen(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.fullscreen == on {
            return;
        }
        self.fullscreen = on;
        self.poke_controls(cx);
        if on {
            self.focus.focus(window, cx);
        }
        // Re-decode at the new size so fullscreen isn't an upscaled preview.
        if self.ready {
            self.stills = Some(StillWorker::new(&self.info.path, self.play_size()));
            if self.playing {
                self.pause(cx);
                self.play(cx);
            } else {
                self.show_still(self.position, window, cx);
            }
        }
        cx.emit(ClipViewEvent::Fullscreen(on));
        cx.notify();
    }

    /// Show the fullscreen controls (they hide again after a pause in mouse movement).
    fn poke_controls(&mut self, cx: &mut Context<Self>) {
        self.controls_until = Instant::now() + CONTROLS_HIDE_AFTER;
        if !self.controls_shown {
            self.controls_shown = true;
            cx.notify();
        }
    }

    fn seek_by(&mut self, delta: f64, window: &mut Window, cx: &mut Context<Self>) {
        let pos = (self.position + delta).clamp(0.0, self.info.duration);
        self.seek.update(cx, |s, cx| s.set_value(pos as f32, window, cx));
        self.seek_to(pos, window, cx);
        self.poke_controls(cx);
        cx.notify();
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.playing || self.play_when_ready {
            self.pause(cx)
        } else {
            self.play(cx)
        }
    }

    /// Click the video to play/pause; double-click toggles fullscreen (the
    /// double-click's first click already toggled play, so undo that).
    fn video_clicked(&mut self, ev: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.toggle_play(cx);
        if ev.click_count() == 2 {
            let on = !self.fullscreen;
            self.set_fullscreen(on, window, cx);
        }
        self.poke_controls(cx);
    }

    /// The video alone, filling the window, with controls that fade out while playing.
    fn render_fullscreen(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let dur = self.info.duration;
        let show_controls = self.controls_shown || !self.playing;
        div()
            .id("clip-fullscreen")
            .track_focus(&self.focus)
            .size_full()
            .relative()
            .bg(gpui_kit::black())
            .on_key_down(cx.listener(Self::on_key))
            .on_mouse_move(cx.listener(|this, _, _, cx| this.poke_controls(cx)))
            .child(
                div()
                    .id("video-full")
                    .size_full()
                    .on_click(cx.listener(|this, ev: &ClickEvent, window, cx| this.video_clicked(ev, window, cx)))
                    .when_some(self.frame.clone(), |d, f| d.child(img(ImageSource::Render(f)).size_full().object_fit(ObjectFit::Contain))),
            )
            .when(show_controls, |d| {
                d.child(
                    h_flex()
                        .id("fs-controls")
                        // Without this the video underneath also gets the click
                        // and toggles play straight back.
                        .occlude()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .px_5()
                        .py_4()
                        .gap_3()
                        .items_center()
                        .bg(gpui_kit::black().opacity(0.65))
                        .text_color(gpui_kit::white())
                        .child(
                            button("fs-play")
                                .icon(if self.playing || self.play_when_ready { IconName::Pause } else { IconName::Play })
                                .primary()
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_play(cx))),
                        )
                        .child(div().text_sm().w(px(90.)).child(format!("{} / {}", fmt_duration(self.position), fmt_duration(dur))))
                        .child(div().flex_1().child(Slider::new(&self.seek)))
                        .child(
                            button("fs-exit")
                                .icon(IconName::Minimize)
                                .ghost()
                                .small()
                                .tooltip("Exit fullscreen (Esc)")
                                .on_click(cx.listener(|this, _, window, cx| this.set_fullscreen(false, window, cx))),
                        ),
                )
            })
            .into_any_element()
    }

    /// Player shortcuts. Outside fullscreen they only apply while the player
    /// itself has focus, so typing in the title or tag boxes is left alone.
    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.fullscreen && !self.focus.is_focused(window) {
            return;
        }
        let m = &ev.keystroke.modifiers;
        if m.control || m.alt || m.platform {
            return;
        }
        match ev.keystroke.key.as_str() {
            "escape" if self.fullscreen => self.set_fullscreen(false, window, cx),
            "f" => {
                let on = !self.fullscreen;
                self.set_fullscreen(on, window, cx);
            }
            "space" => {
                self.toggle_play(cx);
                self.poke_controls(cx);
            }
            "left" => self.seek_by(-5.0, window, cx),
            "right" => self.seek_by(5.0, window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn restore_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.playing = false;
        self.stills = Some(StillWorker::new(&self.info.path, self.play_size()));
        self.scrub_cache = Some(ScrubCache::build(&self.info.path, self.info.duration, self.info.size));
        self.show_still(self.position, window, cx);
    }

    /// Stop every ffmpeg reading the clip so the file can be replaced or deleted.
    fn release_file(&mut self) {
        self.session = None;
        self.stills = None;
        self.scrub_cache = None;
        self.want_still = None;
    }

    fn set_frame(&mut self, f: crate::player::VideoFrame, window: &mut Window) {
        self.shown_pts = f.pts;
        let Some(buf) = image::RgbaImage::from_raw(f.width, f.height, f.data) else { return };
        let img = Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
        if let Some(old) = self.frame.replace(img) {
            self.old_frames.push(old);
        }
        // Free GPU textures of frames that are no longer on screen (keep the
        // last one for a frame in case it's still being presented).
        while self.old_frames.len() > 1 {
            let old = self.old_frames.remove(0);
            let _ = window.drop_image(old);
        }
    }

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.fullscreen && self.controls_shown && self.playing && !self.scrubbing && Instant::now() >= self.controls_until {
            self.controls_shown = false;
            cx.notify();
        }
        if let Some(f) = self.stills.as_ref().and_then(|w| w.poll()) {
            // Use it if it's the frame we asked for, or (mid-drag) if it's
            // closer to the playhead than what's on screen now.
            let wanted = self.want_still.is_some_and(|p| p == f.pts);
            let closer = self.scrubbing && (f.pts - self.position).abs() < (self.shown_pts - self.position).abs();
            if !self.playing && (wanted || closer || self.shown_pts.is_nan()) {
                if wanted {
                    self.want_still = None;
                }
                self.set_frame(f, window);
                cx.notify();
            }
        }
        let Some(session) = &mut self.session else { return };
        let mut changed = false;
        if let Some(f) = session.poll_frame() {
            self.set_frame(f, window);
            changed = true;
        }
        let pos = self.session.as_ref().map(|s| s.position()).unwrap_or(self.position);
        let (_, end) = self.trim_range(cx);
        let done = self.session.as_ref().map(|s| s.finished()).unwrap_or(false);
        if (pos - self.position).abs() > 0.05 {
            self.position = pos;
            changed = true;
            if !self.scrubbing {
                self.seek.update(cx, |s, cx| s.set_value(pos as f32, window, cx));
            }
        }
        if pos >= end - 0.03 || done {
            self.position = end.min(self.info.duration);
            self.session = None;
            self.playing = false;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    fn toggle_group(&mut self, cx: &mut Context<Self>) {
        self.group_on = !self.group_on;
        if self.playing {
            self.pause(cx);
            self.play(cx);
        }
        cx.notify();
    }

    fn toggle_track(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(t) = self.tracks_on.get_mut(i) {
            *t = !*t;
        }
        if self.playing {
            self.pause(cx);
            self.play(cx);
        }
        cx.notify();
    }

    fn reset_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.audio_tab {
            self.group_on = true;
            self.tracks_on.fill(true);
            for slider in self.track_vol.iter().chain(self.group_vol.iter()) {
                slider.update(cx, |s, cx| s.set_value(100.0, window, cx));
            }
            if self.playing {
                self.pause(cx);
                self.play(cx);
            }
        } else {
            let end = self.info.duration as f32;
            self.trim.update(cx, |s, cx| s.set_value(SliderValue::Range(0., end), window, cx));
        }
        cx.notify();
    }

    /// Save the trim and/or track volumes, as a new clip or over the original.
    fn save_edit(&mut self, replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ready || self.busy.is_some() || (replace && self.clip.linked) {
            return;
        }
        let (start, end) = self.trim_range(cx);
        if end - start < 0.5 {
            window.push_notification(Notification::warning("Pick a trim range of at least half a second."), cx);
            return;
        }
        let volumes: Vec<_> = self.track_volumes(cx).collect();
        let (trimmed, remixed) = edit_changes(start, end, self.info.duration, volumes.iter().copied());
        if !trimmed && !remixed {
            window.push_notification(
                Notification::info("Nothing to save yet: move the trim handles or change a track's volume."),
                cx,
            );
            return;
        }
        let range = trimmed.then_some((start, end));
        let mix: Option<Vec<ffmpeg::TrackMix>> = remixed.then(|| {
            self.info.tracks.iter().zip(&volumes).map(|(n, v)| ffmpeg::TrackMix { name: n.clone(), volume: *v }).collect()
        });
        let suffix = if trimmed { "trim" } else { "edit" };
        self.pause(cx);
        self.release_file();
        self.busy = Some("Saving…".into());
        cx.notify();
        let src = self.clip.path.clone();
        let revision = self.clip.revision;
        let id = self.clip.id;
        let library = self.library.clone();
        let quality = self.settings.quality;
        let encoder_choice = self.settings.encoder;
        let encoder = self.encoder;
        // Progress in tenths of a percent, shown on the "Saving…" label.
        let done = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let report = {
            let done = done.clone();
            move |f: f32| done.store((f * 1000.0) as u32, std::sync::atomic::Ordering::Relaxed)
        };
        let job = cx.background_executor().spawn(async move {
            let encoder = encoder.unwrap_or_else(|| ffmpeg::resolve_encoder(encoder_choice));
            let stem = src.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            let dir = src.parent().map(|p| p.to_path_buf()).unwrap_or_default();
            let work = tempfile::Builder::new().prefix(".raven-edit-").tempdir_in(&dir)?;
            let tmp = work.path().join("edited.mp4");
            ffmpeg::export(&src, &tmp, range, mix.as_deref(), encoder, quality, &report)?;
            anyhow::ensure!(ffmpeg::probe(&tmp).is_some_and(|p| p.duration > 0.0 && p.width > 0),
                "The exported video could not be verified");
            if replace {
                let mut lib = library.lock();
                let current = lib.clip(id).ok_or_else(|| anyhow::anyhow!("Clip was removed"))?;
                anyhow::ensure!(current.revision == revision && current.path == src && current.trashed_at.is_none() && !current.linked,
                    "The clip has changed. Save a new copy instead.");
                let backup = replace_with_backup(&src, &tmp, || lib.refresh_clip(id))?;
                drop(lib);
                if let Err(e) = shell::recycle(&backup) {
                    anyhow::bail!("Edit saved. The original is at {} ({e})", backup.display());
                }
                Ok::<Option<i64>, anyhow::Error>(None)
            } else {
                let out = crate::paths::publish(&tmp, &dir, &format!("{stem} ({suffix})"))?;
                let new_id = library.lock().add_derived(id, &out)?;
                Ok(Some(new_id))
            }
        });
        let ticker = cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor().timer(std::time::Duration::from_millis(250)).await;
            let pct = done.load(std::sync::atomic::Ordering::Relaxed) / 10;
            let still_saving = this.update(cx, |this, cx| {
                if this.busy.is_none() {
                    return false;
                }
                let label = if pct > 0 { format!("Saving… {pct}%") } else { "Saving…".to_string() };
                if this.busy.as_deref() != Some(label.as_str()) {
                    this.busy = Some(label);
                    cx.notify();
                }
                true
            });
            if !matches!(still_saving, Ok(true)) {
                break;
            }
        });
        self._tasks.push(ticker);
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = None;
                match result {
                    Ok(Some(new_id)) => {
                        window.push_notification(Notification::success("Saved as a new clip"), cx);
                        cx.emit(ClipViewEvent::Open(new_id));
                    }
                    Ok(None) => {
                        window.push_notification(Notification::success("Clip saved. The original is in the Recycle Bin."), cx);
                        cx.emit(ClipViewEvent::Open(this.clip.id));
                    }
                    Err(e) => {
                        let changed = this.library.lock().clip(this.clip.id).is_some_and(|c| c.revision != this.clip.revision);
                        if changed {
                            cx.emit(ClipViewEvent::Open(this.clip.id));
                            window.push_notification(Notification::warning(e.to_string()), cx);
                        } else {
                            this.restore_preview(window, cx);
                            window.push_notification(Notification::error(format!("Saving failed: {e}")), cx);
                        }
                    }
                }
                cx.notify();
            });
        });
        self._tasks.push(task);
    }

    fn start_upload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let s = &self.settings;
        match upload::start(&self.clip, &s.upload_server, &s.upload_key, self.library.clone()) {
            Ok(()) => self.watch_upload(window, cx),
            Err(e) => window.push_notification(Notification::warning(e.to_string()), cx),
        }
        cx.notify();
    }

    /// Redraw the progress while this clip uploads, then copy the link.
    fn watch_upload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.clip.id;
        self.upload_poll = Some(cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(200)).await;
            let more = this.update_in(cx, |this, window, cx| {
                // Only a live clip view can consume a completed result.
                match upload::take_finished(id) {
                    None => return upload::state(id).is_some(),
                    Some(upload::State::Done(up)) => {
                        let row = this.library.lock().clip(id);
                        if row.as_ref().and_then(|c| c.upload.as_ref()).is_none_or(|u| u.url != up.url)
                            || row.as_ref().is_none_or(|c| c.revision != this.clip.revision) {
                            cx.emit(ClipViewEvent::Open(id));
                            return false;
                        }
                        cx.write_to_clipboard(ClipboardItem::new_string(up.url.clone()));
                        this.clip.upload = Some(up);
                        window.push_notification(Notification::success("Uploaded. The link is copied."), cx);
                        cx.emit(ClipViewEvent::Changed);
                    }
                    Some(upload::State::Failed(msg)) => {
                        if let Some(row) = this.library.lock().clip(id) {
                            this.clip.earlier_uploads = row.earlier_uploads;
                        }
                        window.push_notification(Notification::error(format!("Upload failed: {msg}")), cx);
                    }
                    Some(_) => window.push_notification(Notification::info("Upload cancelled"), cx),
                }
                cx.notify();
                false
            });
            if let Ok(true) = more {
                let _ = this.update(cx, |_, cx| cx.notify());
            } else {
                break;
            }
        }));
    }

    fn delete_upload(&mut self, up: crate::library::Upload, window: &mut Window, cx: &mut Context<Self>) {
        let library = self.library.clone();
        let id = self.clip.id;
        let url = up.url.clone();
        self.deleting_upload = true;
        cx.notify();
        let job = cx.background_executor().spawn(async move {
            upload::delete(&up)?;
            library.lock().update_upload(id, &up.url, None)
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.deleting_upload = false;
                match result {
                    Ok(()) => {
                        if this.clip.upload.as_ref().is_some_and(|u| u.url == url) {
                            this.clip.upload = None;
                        }
                        this.clip.earlier_uploads.retain(|u| u.url != url);
                        window.push_notification(Notification::success("Upload deleted. The link no longer works."), cx);
                        cx.emit(ClipViewEvent::Changed);
                    }
                    Err(e) => window.push_notification(Notification::error(format!("Couldn't delete the upload: {e}")), cx),
                }
                cx.notify();
            });
        });
        self._tasks.push(task);
    }

    /// Keep the uploaded clip for good, or let it expire again.
    fn set_upload_kept(&mut self, keep: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(up) = self.clip.upload.clone() else { return };
        self.keeping_upload = true;
        cx.notify();
        let job = cx.background_executor().spawn({
            let up = up.clone();
            let library = self.library.clone();
            let id = self.clip.id;
            async move {
                let expiry = upload::set_kept(&up, keep)?;
                library.lock().update_upload(id, &up.url, Some(expiry))?;
                Ok::<_, anyhow::Error>(expiry)
            }
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.keeping_upload = false;
                match result {
                    Ok(expires_at) => {
                        let up = crate::library::Upload { expires_at, ..up };
                        this.clip.upload = Some(up);
                        let msg = if keep {
                            "This link will stay up for good."
                        } else {
                            "The link expires again, 7 days from now."
                        };
                        window.push_notification(Notification::success(msg), cx);
                        cx.emit(ClipViewEvent::Changed);
                    }
                    Err(e) => window.push_notification(Notification::error(format!("Couldn't change that: {e}")), cx),
                }
                cx.notify();
            });
        });
        self._tasks.push(task);
    }

    fn render_upload(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let muted = |t: String| div().text_xs().text_color(theme.muted_foreground).child(t);
        let col = v_flex()
            .gap_1()
            .child(div().text_xs().font_semibold().text_color(theme.muted_foreground).child("Share"));

        let col = col.children(self.clip.earlier_uploads.iter().enumerate().map(|(i, up)| {
            let up = up.clone();
            let url = up.url.clone();
            h_flex().gap_2().items_center().flex_wrap()
                .child(muted(format!("Earlier version · {}", up.id)))
                .child(button(("earlier-open", i)).label("Open").ghost().xsmall()
                    .on_click(move |_, _, _| shell::open_url(&url)))
                .child(button(("earlier-delete", i)).label("Delete upload").ghost().xsmall()
                    .disabled(self.deleting_upload || self.keeping_upload)
                    .on_click(cx.listener(move |this, _, window, cx| this.delete_upload(up.clone(), window, cx))))
        }));

        if let Some(upload::State::Running { sent, total }) = upload::state(self.clip.id) {
            let frac = if total > 0 { (sent as f32 / total as f32).clamp(0.0, 1.0) } else { 0.0 };
            return col
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().text_sm().w(px(110.)).child(format!("Uploading… {:.0}%", frac * 100.0)))
                        .child(
                            div()
                                .flex_1()
                                .h(px(6.))
                                .rounded_full()
                                .bg(theme.secondary)
                                .child(div().h_full().rounded_full().bg(theme.primary).w(relative(frac))),
                        )
                        .child(button("cancel-upload").label("Cancel").ghost().xsmall().on_click(cx.listener(
                            |this, _, _, cx| {
                                upload::cancel(this.clip.id);
                                cx.notify();
                            },
                        ))),
                )
                .child(muted(format!("{} of {}", fmt_size(sent), fmt_size(total))))
                .into_any_element();
        }

        if let Some(up) = self.clip.upload.clone().filter(|u| !u.expired()) {
            let left = up.expires_at - chrono::Utc::now().timestamp();
            let expires = if up.kept() {
                "Kept forever: this link won't expire.".to_string()
            } else if left < 3600 {
                "The link expires within the hour.".to_string()
            } else if left < 86400 {
                format!("The link expires in {} hours.", left / 3600)
            } else {
                let days = (left + 86399) / 86400;
                format!("The link expires in {days} day{}.", if days == 1 { "" } else { "s" })
            };
            let url = up.url.clone();
            let url2 = up.url.clone();
            return col
                .child(
                    div()
                        .text_xs()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(up.url.clone()),
                )
                .child(
                    h_flex()
                        .gap_2().items_center().flex_wrap()
                        .child(button("copy-link").label("Copy link").icon(IconName::Copy).primary().small().on_click(
                            cx.listener(move |_, _, window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
                                window.push_notification(Notification::success("Link copied"), cx);
                            }),
                        ))
                        .child(button("open-link").icon(IconName::ExternalLink).ghost().small().tooltip("Open in browser").on_click(
                            cx.listener(move |_, _, _, _| shell::open_default(std::path::Path::new(&url2))),
                        ))
                        .child(
                            button("delete-upload")
                                .label(if self.deleting_upload { "Deleting…" } else { "Delete upload" })
                                .ghost()
                                .small()
                                .disabled(self.deleting_upload || self.keeping_upload)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if let Some(up) = this.clip.upload.clone() {
                                        this.delete_upload(up, window, cx);
                                    }
                                })),
                        ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .flex_wrap()
                        .child(muted(expires))
                        .child(
                            button("keep-upload")
                                .label(match (self.keeping_upload, up.kept()) {
                                    (true, _) => "Saving…",
                                    (false, false) => "Keep forever",
                                    (false, true) => "Let it expire",
                                })
                                .when(!up.kept(), |b| b.icon(IconName::Star))
                                .ghost()
                                .xsmall()
                                .disabled(self.keeping_upload || self.deleting_upload)
                                .tooltip(if up.kept() {
                                    "Let the link expire again, 7 days from now"
                                } else {
                                    "Keep this link up for good instead of deleting it after 7 days"
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let keep = !this.clip.upload.as_ref().is_some_and(|u| u.kept());
                                    this.set_upload_kept(keep, window, cx)
                                })),
                        ),
                )
                .into_any_element();
        }

        let configured = !self.settings.upload_server.trim().is_empty() && !self.settings.upload_key.trim().is_empty();
        col.child(
            button("upload")
                .label(if self.clip.earlier_uploads.is_empty() { "Upload and copy link" } else { "Upload edited version" })
                .icon(IconName::ArrowUp)
                .outline()
                .small()
                .on_click(cx.listener(|this, _, window, cx| this.start_upload(window, cx))),
        )
        .when(!configured, |d| d.child(muted("Set up uploads in Settings → Advanced → Uploads first.".into())))
        .when(configured && self.clip.upload.as_ref().is_some_and(|u| u.expired()), |d| {
            d.child(muted("The last upload expired.".into()))
        })
        .into_any_element()
    }

    fn render_player(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let (ts, te) = self.trim_range(cx);
        let dur = self.info.duration;
        let audio = self.audio_tab && !self.track_vol.is_empty();
        let (trimmed, remixed) = edit_changes(ts, te, dur, self.track_volumes(cx));
        let changed = trimmed || remixed;
        let can_save = self.ready && self.busy.is_none() && changed && te - ts >= 0.5;
        let audio_modified = !self.group_on || self.tracks_on.contains(&false)
            || self.track_vol.iter().chain(self.group_vol.iter()).any(|s| s.read(cx).value().start() != 100.);
        v_flex()
            .gap_2()
            .child(
                div()
                    .id("video")
                    .relative()
                    .w_full()
                    .h(self.player_h)
                    .rounded_lg()
                    .overflow_hidden()
                    .bg(gpui_kit::black())
                    .on_click(cx.listener(|this, ev: &ClickEvent, window, cx| this.video_clicked(ev, window, cx)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .when_some(self.frame.clone(), |d, f| d.child(img(ImageSource::Render(f)).size_full().object_fit(ObjectFit::Contain)))
                    .when(self.frame.is_none(), |d| {
                        d.when_some(self.clip.thumb.clone().filter(|p| p.exists()), |d, p| {
                            d.child(img(p).size_full().object_fit(ObjectFit::Contain))
                        })
                    })
                    .when_some(self.busy.clone(), |d, msg| {
                        d.child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .bg(gpui_kit::black().opacity(0.6))
                                .text_color(gpui_kit::white())
                                .child(msg),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        button("play")
                            .icon(if self.playing || self.play_when_ready { IconName::Pause } else { IconName::Play })
                            .primary()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.playing || this.play_when_ready {
                                    this.pause(cx)
                                } else {
                                    this.play(cx)
                                }
                            })),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .w(px(90.))
                            .child(format!("{} / {}", fmt_duration(self.position), fmt_duration(dur))),
                    )
                    .child(div().flex_1().child(Slider::new(&self.seek)))
                    .child(
                        button("fullscreen")
                            .icon(IconName::Maximize)
                            .ghost()
                            .small()
                            .tooltip("Fullscreen (or double-click the video)")
                            .on_click(cx.listener(|this, _, window, cx| this.set_fullscreen(true, window, cx))),
                    ),
            )
            .child(
                v_flex()
                    .gap_3().p_3().rounded_lg().border_1().border_color(theme.border)
                    .child(h_flex().items_center().gap_2()
                        .child(h_flex().p_1().gap_1().rounded_md().bg(theme.secondary)
                            .child(button("trim-tab").small().label(if trimmed { "Trim •" } else { "Trim" })
                                .when(!audio, |b| b.primary()).when(audio, |b| b.ghost())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.audio_tab = false;
                                    cx.notify();
                                })))
                            .when(!self.track_vol.is_empty(), |d| d.child(
                                button("audio-tab").small().label(if audio_modified { "Audio •" } else { "Audio" })
                                    .when(audio, |b| b.primary()).when(!audio, |b| b.ghost())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.audio_tab = true;
                                        cx.notify();
                                    }))
                            )))
                        .child(div().flex_1())
                        .child(div().text_xs().text_color(theme.muted_foreground).child(if audio {
                            let n = self.track_vol.len();
                            format!("{n} track{}", if n == 1 { "" } else { "s" })
                        } else {
                            format!("{} – {}", fmt_duration(ts), fmt_duration(te))
                        }))
                        .child(button("edit-reset").label("Reset").small().ghost()
                            .disabled(self.busy.is_some() || !(if audio { audio_modified } else { trimmed }))
                            .tooltip(if audio { "Reset all volumes and mutes" } else { "Restore full length" })
                            .on_click(cx.listener(|this, _, window, cx| this.reset_panel(window, cx)))))
                    .when(audio, |d| d.child(self.render_audio(cx)))
                    .when(!audio, |d| d
                        .child(div().px_2().child(Slider::new(&self.trim)))
                        .child(h_flex().items_center().justify_between()
                            .child(button("set-start").label("Start here").ghost().small().on_click(cx.listener(|this, _, window, cx| {
                                let (_, e) = this.trim_range(cx);
                                let p = this.position.min(e - 0.5).max(0.0) as f32;
                                this.trim.update(cx, |s, cx| s.set_value(SliderValue::Range(p, e as f32), window, cx));
                                cx.notify();
                            })))
                            .child(button("set-end").label("End here").ghost().small().on_click(cx.listener(|this, _, window, cx| {
                                let (s0, _) = this.trim_range(cx);
                                let p = this.position.max(s0 + 0.5).min(this.info.duration) as f32;
                                this.trim.update(cx, |s, cx| s.set_value(SliderValue::Range(s0 as f32, p), window, cx));
                                cx.notify();
                            })))
                        ))
                    .child(h_flex().pt_2().border_t_1().border_color(theme.border)
                        .gap_2().items_center().flex_wrap()
                        .child(div().text_xs().text_color(theme.muted_foreground)
                            .child(if te - ts < 0.5 { "Min. 0.5 s".to_string() }
                                else if remixed { format!("{} · Mixed", fmt_duration(te - ts)) }
                                else { fmt_duration(te - ts) }))
                        .child(div().flex_1())
                        .when(!self.clip.linked, |d| d.child(
                            button("trim-replace").label("Replace original").ghost().small()
                                .disabled(!can_save)
                                .tooltip("Save changes and move the original to the Recycle Bin")
                                .on_click(cx.listener(|this, _, window, cx| this.save_edit(true, window, cx)))
                        ))
                        .child(button("trim-copy").label("Save copy").primary().small()
                            .disabled(!can_save)
                            .tooltip("Save the trim and audio mix as a new clip")
                            .on_click(cx.listener(|this, _, window, cx| this.save_edit(false, window, cx))))),
            )
    }

    /// One row per audio track: mute button, name, volume slider, percentage.
    /// Apps inside System sit under a System row (folded away at first) whose
    /// slider turns all of them up or down.
    fn render_audio(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tracks = self.info.tracks.clone();
        let mut members: Vec<usize> = (0..tracks.len()).filter(|&i| in_system_group(&tracks[i])).collect();
        // Other (Windows sounds and the rest) last.
        members.sort_by_key(|&i| tracks[i].ends_with("Other"));
        let mut rows: Vec<AnyElement> = Vec::new();
        let mut group_done = false;
        for (i, name) in tracks.iter().enumerate() {
            if in_system_group(name) {
                if group_done {
                    continue;
                }
                group_done = true;
                let Some(slider) = self.group_vol.clone() else { continue };
                let open = self.group_open;
                let header = self
                    .volume_row(("group-mute", 0usize), "System".into(), self.group_on, &slider, cx.listener(|this, _, _, cx| this.toggle_group(cx)), cx)
                    .child(div().w(px(24.)).flex().justify_center().child(
                        button("group-open")
                            .icon(if open { IconName::ChevronDown } else { IconName::ChevronRight })
                            .ghost()
                            .xsmall()
                            .tooltip(if open { "Hide the apps" } else { "Show each app" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.group_open = !this.group_open;
                                cx.notify();
                            })),
                    ));
                rows.push(header.into_any_element());
                if open {
                    for &m in &members {
                        let Some(slider) = self.track_vol.get(m).cloned() else { continue };
                        let on = self.tracks_on.get(m).copied().unwrap_or(true);
                        let label = tracks[m].strip_prefix(crate::recorder::SYSTEM_PREFIX).unwrap_or(&tracks[m]).to_string();
                        let row = self.volume_row(("track", m), label, on, &slider, cx.listener(move |this, _, _, cx| this.toggle_track(m, cx)), cx);
                        rows.push(div().bg(cx.theme().secondary.opacity(0.5)).rounded_md()
                            .child(row.child(div().w(px(24.)))).into_any_element());
                    }
                }
                continue;
            }
            let Some(slider) = self.track_vol.get(i).cloned() else { continue };
            let on = self.tracks_on.get(i).copied().unwrap_or(true);
            let row = self.volume_row(("track", i), name.clone(), on, &slider, cx.listener(move |this, _, _, cx| this.toggle_track(i, cx)), cx);
            let row = row.when(self.group_vol.is_some(), |r| r.child(div().w(px(24.))));
            rows.push(row.into_any_element());
        }
        v_flex().gap_1().children(rows).into_any_element()
    }

    /// Mute button, name, volume slider and percentage.
    fn volume_row(
        &self,
        id: impl Into<ElementId>,
        name: String,
        on: bool,
        slider: &Entity<SliderState>,
        toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        cx: &App,
    ) -> Div {
        let theme = cx.theme();
        let pct = slider.read(cx).value().start();
        h_flex()
            .py_1()
            .gap_2()
            .items_center()
            .child(
                button(id)
                    .icon(Icon::empty().path(if on { crate::VOLUME_ICON } else { crate::MUTED_ICON }))
                    .ghost()
                    .small()
                    .when(!on, |b| b.text_color(theme.muted_foreground))
                    .tooltip(if on { "Mute" } else { "Unmute" })
                    .on_click(toggle),
            )
            .child(
                div()
                    .w(px(110.))
                    .text_sm()
                    .when(!on, |d| d.text_color(theme.muted_foreground))
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(name),
            )
            .child(div().flex_1().min_w_0().px_2().when(!on, |d| d.opacity(0.4)).child(Slider::new(slider)))
            .child(
                div()
                    .w(px(48.))
                    .text_sm()
                    .text_right()
                    .text_color(theme.muted_foreground)
                    .child(if on { format!("{pct:.0}%") } else { "Muted".into() }),
            )
    }

    /// Title, game, tags, albums and sharing: a 300 px column beside the
    /// player, or the full width under it when `below`.
    fn render_details(&mut self, below: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let clip = self.clip.clone();
        let label = |t: &str| div().text_xs().font_semibold().text_color(theme.muted_foreground).child(t.to_string());
        v_flex()
            .when(below, |d| d.w_full())
            .when(!below, |d| d.w(px(300.)).flex_none())
            .gap_3()
            .child(v_flex().gap_1().child(label("Title")).child(Input::new(&self.title_input).small()))
            .child(v_flex().gap_1().child(label("Game or app")).child(Input::new(&self.app_input).small()))
            .child(
                div().text_xs().text_color(theme.muted_foreground).child(format!(
                    "{} · {} · {} · {}",
                    clip.created_local().format("%Y-%m-%d %H:%M"),
                    fmt_duration(clip.duration),
                    fmt_size(clip.size),
                    clip.monitor
                )),
            )
            .child(
                checkbox("favorite")
                    .label("Favorite")
                    .checked(clip.favorite)
                    .on_click(cx.listener(|this, v: &bool, _, cx| {
                        let _ = this.library.lock().set_favorite(this.clip.id, *v);
                        this.clip.favorite = *v;
                        cx.emit(ClipViewEvent::Changed);
                        cx.notify();
                    })),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(label("Tags"))
                    .child(h_flex().flex_wrap().gap_1().children(clip.tags.iter().enumerate().map(|(i, t)| {
                        let tag = t.clone();
                        h_flex()
                            .gap_0p5()
                            .items_center()
                            .pl_2()
                            .rounded_full()
                            .bg(theme.secondary)
                            .text_xs()
                            .child(format!("# {t}"))
                            .child(button(("rm-tag", i)).icon(IconName::Close).ghost().xsmall().on_click(cx.listener(
                                move |this, _, _, cx| {
                                    let _ = this.library.lock().remove_tag(this.clip.id, &tag);
                                    this.clip.tags.retain(|x| x != &tag);
                                    cx.emit(ClipViewEvent::Changed);
                                    cx.notify();
                                },
                            )))
                    })))
                    .child(Input::new(&self.tag_input).small()),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(label("Albums"))
                    .when(self.albums.is_empty(), |d| {
                        d.child(div().text_xs().text_color(theme.muted_foreground).child("Create albums with + in the sidebar."))
                    })
                    .children(self.albums.clone().into_iter().map(|a| {
                        let inside = clip.albums.contains(&a.id);
                        checkbox(("album", a.id as usize)).label(a.name.clone()).checked(inside).on_click(cx.listener(
                            move |this, v: &bool, _, cx| {
                                let _ = this.library.lock().set_in_album(this.clip.id, a.id, *v);
                                if *v {
                                    this.clip.albums.push(a.id);
                                } else {
                                    this.clip.albums.retain(|x| *x != a.id);
                                }
                                cx.emit(ClipViewEvent::Changed);
                                cx.notify();
                            },
                        ))
                    })),
            )
            .child(
                div().text_xs().text_color(theme.muted_foreground).child(if clip.is_kept() {
                    "Protected from auto-cleanup."
                } else if clip.linked {
                    "Linked from Medal. Removing this entry leaves the original file in place."
                } else {
                    "Favorite or add to an album to prevent auto-cleanup."
                }),
            )
            .child(self.render_upload(cx))
            .child(
                v_flex()
                    .gap_1()
                    .pt_2()
                    .child(button("reveal").label("Show in Explorer").icon(IconName::FolderOpen).ghost().small().on_click(
                        cx.listener(|this, _, _, _| shell::reveal_in_explorer(&this.clip.path)),
                    ))
                    .child(button("open-ext").label("Open in default player").icon(IconName::ExternalLink).ghost().small().on_click(
                        cx.listener(|this, _, _, _| shell::open_default(&this.clip.path)),
                    ))
                    .child(button("delete").label(if clip.linked { "Remove from Raven" } else { "Delete clip" }).icon(Icon::empty().path(crate::TRASH_ICON)).ghost().small().on_click(cx.listener(
                        |this, _, window, cx| {
                            this.release_file();
                            let trash = crate::paths::trash_dir(&this.settings.clips_dir);
                            let result = this.library.lock().trash_clips(&[this.clip.id], &trash);
                            match result {
                                Ok(_) => cx.emit(ClipViewEvent::Deleted(this.clip.id)),
                                Err(e) => {
                                    this.restore_preview(window, cx);
                                    window.push_notification(Notification::error(e.to_string()), cx);
                                }
                            }
                        },
                    ))),
            )
    }
}

impl Render for ClipView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.fullscreen {
            return self.render_fullscreen(cx);
        }
        // Side by side the player and the 300 px details need about 1180 px
        // of window (with the sidebar); narrower, the details go below.
        let viewport = window.viewport_size();
        let stacked = viewport.width < px(1180.);
        // The video box takes the video's shape at the width it gets (window
        // minus sidebar and padding, minus the details beside it).
        let width = viewport.width - px(232. + 48.) - if stacked { px(0.) } else { px(24. + 300.) };
        let (vw, vh) = self.info.size;
        let shape = if vw > 0 && vh > 0 { vh as f32 / vw as f32 } else { 9.0 / 16.0 };
        // Keep the timeline and save actions in view on shorter windows.
        self.player_h = (width * shape).min(viewport.height - px(338.)).max(px(200.));
        let player = div()
            .flex_1()
            .min_w(px(400.))
            .when(stacked, |d| d.w_full())
            // Clicking anywhere on the player gives it the keyboard
            // (Space, arrows, F).
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| this.focus.focus(window, cx)))
            .child(self.render_player(cx));
        let details = self.render_details(stacked, cx);
        let body = if stacked {
            v_flex().gap_6().child(player).child(details).into_any_element()
        } else {
            h_flex().gap_6().items_start().child(player).child(details).into_any_element()
        };
        div()
            .id("clip-view")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .size_full()
            .overflow_y_scroll()
            .child(
            v_flex()
                .px_6()
                .pb_6()
                .gap_4()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(button("back").icon(IconName::ArrowLeft).ghost().small().on_click(
                            cx.listener(|_, _, _, cx| cx.emit(ClipViewEvent::Close)),
                        ))
                        .child(div().text_lg().font_bold().overflow_hidden().text_ellipsis().whitespace_nowrap().child(self.clip.title.clone())),
                )
                .child(body),
        )
        .into_any_element()
    }
}

impl Drop for ClipView {
    fn drop(&mut self) {
        self.release_file();
    }
}

/// Back up beside the source before replacing it with a same-volume rename.
fn replace_with_backup(
    src: &std::path::Path,
    edited: &std::path::Path,
    commit: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<std::path::PathBuf> {
    let dir = src.parent().ok_or_else(|| anyhow::anyhow!("Missing clip folder"))?;
    let backup = tempfile::Builder::new().prefix("Raven original-").suffix(".mp4").tempfile_in(dir)?.into_temp_path();
    std::fs::copy(src, &backup)?;
    let backup = backup.keep()?;
    if let Err(e) = std::fs::rename(edited, src) {
        let _ = std::fs::remove_file(&backup);
        return Err(e.into());
    }
    if let Err(e) = commit() {
        if let Err(restore) = std::fs::rename(&backup, src) {
            anyhow::bail!("Couldn't update the library ({e}) or restore the original ({restore}). Backup: {}", backup.display());
        }
        return Err(e);
    }
    Ok(backup)
}

/// Keep the editor indicators and the export decision in sync. A group gain
/// can cancel an individual track's gain, leaving the saved mix unchanged.
fn edit_changes(start: f64, end: f64, duration: f64, mut volumes: impl Iterator<Item = f32>) -> (bool, bool) {
    (start > 0.05 || end < duration - 0.05, volumes.any(|v| (v - 1.0).abs() > 0.001))
}

#[cfg(test)]
mod tests {
    #[test]
    fn trim_and_audio_can_be_reset_independently() {
        use super::edit_changes;
        let edits = |end, mic| edit_changes(0., end, 30., [1., mic].into_iter());
        assert_eq!(edits(30., 1.), (false, false));
        assert_eq!(edits(24., 0.), (true, true));
        assert_eq!(edits(30., 0.), (false, true));
        assert_eq!(edits(24., 1.), (true, false));
        assert_eq!(edit_changes(1., 30., 30., std::iter::empty()), (true, false));
    }

    use super::replace_with_backup;

    #[test]
    fn failed_replacement_keeps_the_original() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("one.mp4");
        let edited = root.path().join("edited.mp4");
        std::fs::write(&path, b"original").unwrap();
        assert!(replace_with_backup(&path, &edited, || Ok(())).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        std::fs::write(&edited, b"edit").unwrap();
        assert!(replace_with_backup(&path, &edited, || anyhow::bail!("DB error")).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        std::fs::write(&edited, b"edited").unwrap();
        let backup = replace_with_backup(&path, &edited, || Ok(())).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"edited");
        assert_eq!(std::fs::read(&backup).unwrap(), b"original");
    }
}

/// A track of an app inside System ("System · Chrome", "System · Other").
fn in_system_group(track: &str) -> bool {
    track.starts_with(crate::recorder::SYSTEM_PREFIX)
}
