//! Per-monitor replay buffers and clip saving.

use anyhow::{Result, bail};
use crossbeam_channel::Sender;
use parking_lot::Mutex;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};

use crate::audio::{self, PipeFeed, Source, SourceKind};
use crate::config::Settings;
use crate::events::AppEvent;
use crate::hotkey::ClipTarget;
use crate::ffmpeg::{self, Encoder};
use crate::foreground;
use crate::library::Library;
use crate::monitors::{self, CaptureGpu, Monitor};
use crate::paths;
use crate::app_audio;
use crate::popup;
use crate::shell;

const SEGMENT_SECS: u32 = 2;

/// Screens (by `\\.\DISPLAYn`) that Desktop Duplication refused since Raven
/// started; they go straight to Graphics Capture when recording restarts.
static NEEDS_GRAPHICS_CAPTURE: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());

/// When this run of Raven set ffmpeg to the power-saving GPU (see
/// `power_saving_set_at`); `Some(None)` once it was tried and changed nothing.
static POWER_SAVING: parking_lot::Mutex<Option<Option<Instant>>> = parking_lot::Mutex::new(None);

/// Windows refuses Desktop Duplication of a two-GPU laptop's screen to programs
/// on the other GPU, and Graphics Capture (the fallback) draws a yellow border
/// on Windows 10. So the first refusal sets ffmpeg to the power-saving GPU in
/// Windows' graphics settings; ffmpegs started before that get another try.
/// Returns when that happened, or `None` if it was already set (or couldn't be).
fn power_saving_set_at() -> Option<Instant> {
    let mut state = POWER_SAVING.lock();
    if state.is_none() {
        let exe = paths::ffmpeg();
        *state = Some(match shell::prefer_power_saving_gpu(&exe) {
            Ok(true) => {
                paths::log(format!("set {} to the power-saving GPU (Windows graphics settings)", exe.display()));
                Some(Instant::now())
            }
            Ok(false) => None,
            Err(e) => {
                paths::log(format!("couldn't set ffmpeg to the power-saving GPU: {e:#}"));
                None
            }
        });
    }
    state.flatten()
}
/// ffmpeg's knock-on errors after the real one, which say nothing about the cause.
fn is_generic_error(line: &str) -> bool {
    const GENERIC: [&str; 6] = [
        "Nothing was written into output file",
        "Terminating thread with error",
        "Task finished with error",
        "Error sending frames to consumers",
        "Could not open encoder before EOF",
        "Error requesting a frame from the filtergraph",
    ];
    GENERIC.iter().any(|g| line.contains(g))
}

/// GPU encoders need the frames to be on their own GPU, and the frames are on
/// the GPU the screen is found at. On a two-GPU laptop that takes one encoder
/// per screen: NVENC only takes frames from the NVIDIA GPU, and Media
/// Foundation uses the encoder of the GPU ffmpeg runs on (the first one).
fn encoder_for_gpu(encoder: Encoder, gpu: CaptureGpu) -> Encoder {
    const NVIDIA: u32 = 0x10DE;
    match encoder {
        Encoder::Nvenc if gpu.vendor != 0 && gpu.vendor != NVIDIA => Encoder::MediaFoundation,
        Encoder::MediaFoundation if gpu.vendor == NVIDIA && gpu.adapter != 0 => Encoder::Nvenc,
        e => e,
    }
}

/// Keep the error to show for a screen: the first line that names a cause,
/// not the generic ones ffmpeg ends with.
fn note_error(err: &mut String, line: String) {
    if err.is_empty() || (is_generic_error(err) && !is_generic_error(&line)) {
        *err = line;
    }
}

/// A second press on the same screen within this is ignored.
const CLIP_COOLDOWN: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq)]
pub enum RecStatus {
    Starting,
    Recording,
    Error(String),
    Disabled,
    Paused,
}

// The rolling CSV is republished when FFmpeg closes a video segment. Watching
// this small file works on still desktops and avoids scanning every .ts file.
// Count consecutive observations rather than time asleep across suspend.
#[derive(Default)]
struct BufferHealth {
    last_index: Option<SystemTime>,
    last: Option<SystemTime>,
    missed: u32,
}

#[derive(Debug, PartialEq)]
enum Progress { Waiting, FirstSegment, Stalled }

impl BufferHealth {
    fn poll(&mut self, index: &Path) -> Progress {
        let mut stamp = std::fs::metadata(index).ok().filter(|m| m.len() > 0)
            .and_then(|m| m.modified().ok());
        // A locked or missing CSV needn't stop capture. Every five missed polls
        // check for closed segments, excluding the newest (possibly open) one.
        if stamp.is_some() && stamp != self.last_index {
            self.last_index = stamp;
            return self.observe(stamp);
        }
        stamp = None;
        if self.missed % 5 == 4 {
            if let Some(dir) = index.parent().and_then(|p| std::fs::read_dir(p).ok()) {
                let mut times: Vec<_> = dir.flatten()
                    .filter(|e| e.path().extension().is_some_and(|ext| ext == "ts"))
                    .filter_map(|e| e.metadata().ok().filter(|m| m.len() > 0)?.modified().ok())
                    .collect();
                times.sort_unstable();
                if let Some(&t) = times.iter().rev().nth(1) {
                    if self.last.is_none_or(|last| t > last) {
                        stamp = Some(t);
                    }
                }
            }
        }
        self.observe(stamp)
    }

    fn observe(&mut self, stamp: Option<SystemTime>) -> Progress {
        if stamp.is_some() && stamp != self.last {
            let first = self.last.is_none();
            self.last = stamp;
            self.missed = 0;
            return if first { Progress::FirstSegment } else { Progress::Waiting };
        }
        self.missed += 1;
        // Poll once per second. Allow extra time for the GPU and audio to start.
        let limit = if self.last.is_none() { 30 } else { 15 };
        if self.missed >= limit { Progress::Stalled } else { Progress::Waiting }
    }
}

// The marker is exclusively open until both FFmpeg and all saves finish.
// After an abrupt exit, only Raven's numbered segments in a marked buffer
// may be reclaimed. Never sweep other files under a shared .buffer folder.
const BUFFER_MARKER: &str = ".raven-replay-v1";

struct ReplayBuffer {
    _marker: std::fs::File,
    dir: tempfile::TempDir,
    sources: Vec<Arc<Source>>,
}

impl ReplayBuffer {
    fn new(root: &Path) -> std::io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::create_dir_all(root)?;
        let dir = tempfile::Builder::new().prefix("raven-").tempdir_in(root)?;
        let marker = std::fs::OpenOptions::new().write(true).create_new(true)
            .share_mode(0).open(dir.path().join(BUFFER_MARKER))?;
        Ok(Self { _marker: marker, dir, sources: Vec::new() })
    }
}

fn reclaim_buffers(root: &Path) {
    let Ok(dirs) = std::fs::read_dir(root) else { return };
    for d in dirs.flatten() {
        if !d.file_name().to_string_lossy().starts_with("raven-") || !d.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let marker = d.path().join(BUFFER_MARKER);
        let Ok(lock) = std::fs::File::open(&marker) else { continue };
        let Ok(files) = std::fs::read_dir(d.path()) else { continue };
        let mut failed = false;
        for file in files.flatten() {
            let name = file.file_name();
            let Some(n) = name.to_str().and_then(|s| s.strip_prefix("seg_")).and_then(|s| s.strip_suffix(".ts")) else { continue };
            if n.len() >= 3 && n.bytes().all(|b| b.is_ascii_digit()) && std::fs::remove_file(file.path()).is_err() {
                failed = true;
            }
        }
        drop(lock);
        if !failed {
            let _ = std::fs::remove_file(d.path().join(ffmpeg::SEGMENT_TIMES));
            let _ = std::fs::remove_file(marker);
            let _ = std::fs::remove_dir(d.path());
        }
    }
}

struct MonitorRecorder {
    monitor: Monitor,
    // A save holds the exact generation it saw at the hotkey, across restarts.
    buffer: Arc<Mutex<Option<Arc<ReplayBuffer>>>>,
    thread: Option<std::thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<RecStatus>>,
}

impl Drop for MonitorRecorder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

struct Inner {
    settings: Settings,
    monitors: Vec<Monitor>,
    recorders: Vec<MonitorRecorder>,
    /// How late the per-app audio tracks run (see `app_audio`); the video
    /// and microphone are shifted by as much to stay in sync.
    delay: Duration,
    encoder: Option<Encoder>,
    paused: bool,
    /// Counts `apply` calls, so one that's still starting up can tell that a
    /// newer one replaced it.
    applied: u64,
    /// When each screen (device name) was last clipped, for the cooldown.
    last_clip: HashMap<String, Instant>,
}

#[derive(Clone)]
pub struct Capture {
    inner: Arc<Mutex<Inner>>,
    library: Arc<Mutex<Library>>,
    events: Sender<AppEvent>,
}

impl Capture {
    pub fn new(library: Arc<Mutex<Library>>, events: Sender<AppEvent>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                settings: Settings::default(),
                monitors: Vec::new(),
                recorders: Vec::new(),
                delay: Duration::ZERO,
                encoder: None,
                paused: false,
                applied: 0,
                last_clip: HashMap::new(),
            })),
            library,
            events,
        }
    }

    pub fn encoder(&self) -> Option<Encoder> {
        self.inner.lock().encoder
    }

    pub fn is_paused(&self) -> bool {
        self.inner.lock().paused
    }

    pub fn statuses(&self) -> Vec<(Monitor, RecStatus)> {
        let inner = self.inner.lock();
        inner
            .monitors
            .iter()
            .map(|m| {
                let st = inner
                    .recorders
                    .iter()
                    .find(|r| r.monitor.device_name == m.device_name)
                    .map(|r| r.status.lock().clone())
                    .unwrap_or(if inner.paused { RecStatus::Paused } else { RecStatus::Disabled });
                (m.clone(), st)
            })
            .collect()
    }

    pub fn set_paused(&self, paused: bool) {
        // `apply` takes the lock itself, so it has to be free again by then.
        let (settings, monitors) = {
            let mut inner = self.inner.lock();
            inner.paused = paused;
            (inner.settings.clone(), inner.monitors.clone())
        };
        self.apply(settings, monitors);
    }

    /// Take over settings that don't affect what's being recorded (the clip
    /// sound, the popup, ...) without restarting it.
    pub fn set_settings(&self, settings: Settings) {
        self.inner.lock().settings = settings;
    }

    /// (Re)start everything for the given settings. Runs the slow parts
    /// (encoder probe, audio device open) on a background thread.
    pub fn apply(&self, settings: Settings, monitors: Vec<Monitor>) {
        let applied = {
            let mut inner = self.inner.lock();
            inner.recorders.clear(); // stops old ffmpeg processes
            inner.applied += 1;
            inner.settings = settings.clone();
            inner.monitors = monitors.clone();
            if inner.paused {
                let _ = self.events.send(AppEvent::StatusChanged);
                return;
            }
            inner.applied
        };
        let this = self.clone();
        std::thread::spawn(move || {
            reclaim_buffers(&paths::buffer_dir(&settings.clips_dir));
            let encoder = ffmpeg::resolve_encoder(settings.encoder);
            let mut sources = Vec::new();
            let mut delay = Duration::ZERO;
            if settings.record_system_audio {
                // A slot isn't handed to another app while its sound could
                // still end up in a clip.
                let hold = Duration::from_secs(settings.clip_secs as u64 + 15);
                let per_app = settings.split_system || !settings.own_track_apps.is_empty();
                let tracks = if per_app { app_audio::open(&settings.own_track_apps, settings.split_system, hold) } else { None };
                if let Some(t) = tracks {
                    sources.push(t.system);
                    sources.extend(t.apps);
                    delay = app_audio::DELAY;
                } else if let Some(s) = audio::open_source(SourceKind::System, None) {
                    sources.push(s);
                }
            }
            if settings.record_mic {
                if let Some(s) = audio::open_source(SourceKind::Mic, settings.mic_device.as_deref()) {
                    sources.push(s);
                }
            }
            let mut inner = this.inner.lock();
            if inner.applied != applied || inner.paused {
                return; // superseded by a newer apply()
            }
            inner.encoder = Some(encoder);
            inner.delay = delay;
            for m in &monitors {
                let enabled = settings.monitor(&m.device_name).map(|s| s.enabled).unwrap_or(true);
                if !enabled {
                    continue;
                }
                let mut rec = MonitorRecorder {
                    monitor: m.clone(),
                    buffer: Default::default(),
                    thread: None,
                    stop: Arc::new(AtomicBool::new(false)),
                    status: Arc::new(Mutex::new(RecStatus::Starting)),
                };
                rec.thread = Some(spawn_recorder_thread(
                    m.clone(),
                    rec.buffer.clone(),
                    settings.clone(),
                    encoder,
                    sources.clone(),
                    rec.stop.clone(),
                    rec.status.clone(),
                    this.events.clone(),
                ));
                inner.recorders.push(rec);
            }
            drop(inner);
            let _ = this.events.send(AppEvent::StatusChanged);
        });
    }

    pub fn stop_all(&self) {
        let mut inner = self.inner.lock();
        inner.applied += 1;
        let mut recorders = std::mem::take(&mut inner.recorders);
        drop(inner);
        for r in &recorders {
            r.stop.store(true, Ordering::SeqCst);
        }
        for r in &mut recorders {
            if let Some(thread) = r.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// Save the last seconds of a screen (or of all of them) as a clip (async).
    pub fn save(&self, target: &ClipTarget) {
        let only = match target {
            ClipTarget::Screen(device) | ClipTarget::ShortScreen(device) => Some(device.as_str()),
            ClipTarget::AllScreens => None,
        };
        let pressed = SystemTime::now();
        let now = Instant::now();
        let (jobs, settings, secs, delay) = {
            let mut inner = self.inner.lock();
            let recs: Vec<_> = inner
                .recorders
                .iter()
                .filter(|r| only.is_none_or(|d| r.monitor.device_name == d))
                .filter_map(|r| Some((r.buffer.lock().clone()?, r.monitor.clone())))
                .collect();
            if recs.is_empty() {
                let msg = match only {
                    _ if inner.paused => "Recording is paused.",
                    Some(_) => "That monitor isn't recording.",
                    None => "No screen is recording.",
                };
                let _ = self.events.send(AppEvent::ClipFailed(msg.into()));
                if inner.settings.popup_on_clip {
                    let clipped = inner.monitors.iter().filter(|m| only.map_or(m.primary, |d| m.device_name == d));
                    clipped.for_each(|m| popup::show(m, "No clip saved", msg, false, inner.settings.popup));
                }
                return;
            }
            // Ignore a second press on the same screen within the cooldown.
            let recs: Vec<_> = recs
                .into_iter()
                .filter(|(_, m)| inner.last_clip.get(&m.device_name).is_none_or(|t| now.duration_since(*t) >= CLIP_COOLDOWN))
                .collect();
            if recs.is_empty() {
                return;
            }
            for (_, m) in &recs {
                inner.last_clip.insert(m.device_name.clone(), now);
            }
            let secs = inner.settings.secs_for(target);
            (recs, inner.settings.clone(), secs, inner.delay)
        };
        if settings.sound_on_clip {
            shell::play_clip_sound();
        }
        for (dir, monitor) in jobs {
            let app = foreground::app_on_monitor(&monitor.device_name);
            let library = self.library.clone();
            let events = self.events.clone();
            let settings = settings.clone();
            // A placeholder card shows in the library until this clip is in.
            static NEXT_KEY: AtomicU64 = AtomicU64::new(1);
            let key = NEXT_KEY.fetch_add(1, Ordering::Relaxed);
            let filed_as = library.lock().game_name(&app);
            let _ = events.send(AppEvent::ClipSaving { key, app: filed_as });
            std::thread::spawn(move || {
                // Clears the placeholder however this ends (a panic included).
                struct Settle(Sender<AppEvent>, u64);
                impl Drop for Settle {
                    fn drop(&mut self) {
                        let _ = self.0.send(AppEvent::ClipSettled(self.1));
                    }
                }
                let settle = Settle(events.clone(), key);
                // Let the current segment pick up the moment the key was pressed.
                std::thread::sleep(Duration::from_millis(600) + delay);
                // The app mixer has now emitted the samples just before the press.
                let tracks = clip_tracks(&dir.sources, pressed, Duration::from_secs(secs as u64), delay);
                match build_clip(dir.dir.path(), &settings, secs, &tracks, &app, &monitor, &library, pressed, delay) {
                    Ok(id) => {
                        if settings.popup_on_clip {
                            let clip = library.lock().clip(id);
                            let detail = clip.map(|c| format!("{} · {:.0} s", c.app, c.duration)).unwrap_or_default();
                            popup::show(&monitor, "Clip saved", &detail, true, settings.popup);
                        }
                        let _ = events.send(AppEvent::ClipSaved(id));
                        drop(settle);
                        if settings.auto_cleanup {
                            let cleanup = library.lock().cleanup(settings.max_library_gb);
                            if cleanup.over_limit > 0 {
                                let _ = events.send(AppEvent::OverLimit(cleanup.over_limit));
                            }
                            if cleanup.removed > 0 {
                                let _ = events.send(AppEvent::LibraryChanged);
                            }
                        }
                    }
                    Err(e) => {
                        if settings.popup_on_clip {
                            popup::show(&monitor, "No clip saved", &e.to_string(), false, settings.popup);
                        }
                        let _ = events.send(AppEvent::ClipFailed(e.to_string()));
                        drop(settle);
                    }
                }
            });
        }
    }
}

/// The audio tracks a clip gets: (index in the buffer, name). Every buffer
/// has a track per source; app tracks only make it into a clip if the app
/// made a sound during it. Apps inside System are named "System · Chrome",
/// and System itself "System · Other" next to them. With per-app audio
/// (`late`), all but the microphone were recorded late.
fn clip_tracks(sources: &[Arc<Source>], pressed: SystemTime, window: Duration, delay: Duration) -> Vec<ffmpeg::ClipTrack> {
    let late = !delay.is_zero();
    // Leave room for the final audio packet and the mixer's polling interval.
    let slop = Duration::from_millis(50);
    let heard = |s: &Source| s.heard_between(pressed + delay + slop, window + slop * 2);
    let split = sources.iter().any(|s| s.kind == SourceKind::SystemApp && heard(s));
    sources
        .iter()
        .enumerate()
        .filter(|(_, s)| !matches!(s.kind, SourceKind::App | SourceKind::SystemApp) || heard(s))
        .map(|(i, s)| {
            let name = match s.kind {
                SourceKind::System if split => format!("{SYSTEM_PREFIX}Other"),
                SourceKind::System => "System".to_string(),
                SourceKind::SystemApp => format!("{SYSTEM_PREFIX}{}", s.label()),
                SourceKind::App => s.label(),
                SourceKind::Mic => "Microphone".to_string(),
            };
            ffmpeg::ClipTrack { index: i, name, late: late && s.kind != SourceKind::Mic }
        })
        .collect()
}

/// Start of the names of tracks grouped under System.
pub const SYSTEM_PREFIX: &str = "System · ";

fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c })
        .collect();
    let s = s.trim().trim_end_matches('.').to_string();
    if s.is_empty() { "Unknown".into() } else { s }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_clip(
    dir: &Path,
    settings: &Settings,
    secs: u32,
    tracks: &[ffmpeg::ClipTrack],
    app: &str,
    monitor: &Monitor,
    library: &Arc<Mutex<Library>>,
    pressed: SystemTime,
    delay: Duration,
) -> Result<i64> {
    let mut segs: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(std::path::absolute(dir)?)?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().map(|x| x == "ts").unwrap_or(false))
        .filter_map(|e| {
            // Not `e.metadata()`: the directory entry is stale for the segment
            // ffmpeg is still writing (size 0, old write time).
            let md = std::fs::metadata(e.path()).ok()?;
            (md.len() > 0).then(|| (md.modified().ok().unwrap_or(SystemTime::UNIX_EPOCH), e.path()))
        })
        .collect();
    if segs.is_empty() {
        bail!("The replay buffer is empty. Recording may have just started.");
    }
    segs.sort_by_key(|(t, _)| *t);

    // End the clip where the key was pressed rather than at the end of the
    // buffer (~0.6 s later), which would also catch the clip sound. The
    // recorder flushes every packet, so the newest segment's write time is
    // "now" in its content; everything recorded after the press is trimmed
    // from the end, dropping whole segments that started after it. (The
    // per-app tracks run `delay` late; the join lines them up.)
    let newest = &segs.last().unwrap().1;
    let first_probe = ffmpeg::probe(newest);
    let tail = std::fs::metadata(newest)?.modified()?.duration_since(pressed).unwrap_or_default();
    // The last audio samples can be in a different segment from the last frame.
    let cutoff = |mut excess: f64| {
        let mut end = segs.len();
        let mut probe = first_probe.clone();
        while excess > 0.0 {
            let Some(p) = probe.take().or_else(|| ffmpeg::probe(&segs[end - 1].1)) else { break };
            let keep = p.duration - excess;
            if keep > 0.001 || end == 1 {
                return (end, Some(p.start + keep.max(0.001)));
            }
            excess -= p.duration;
            end -= 1;
        }
        (end, None)
    };
    let (end, outpoint) = cutoff(tail.as_secs_f64());
    let (late_end, late_outpoint) = if delay.is_zero() {
        (end, outpoint)
    } else {
        match cutoff(tail.saturating_sub(delay).as_secs_f64()) {
            (n, _) if n < end => (end, None),
            result => result,
        }
    };
    let start = end.saturating_sub((secs.div_ceil(SEGMENT_SECS) + 1) as usize);
    let take: Vec<PathBuf> = segs[start..late_end].iter().map(|(_, p)| p.clone()).collect();
    let app_dir = std::path::absolute(settings.clips_dir.join(sanitize(app)))?;
    std::fs::create_dir_all(&app_dir)?;
    let work = tempfile::Builder::new().prefix(".raven-save-").tempdir_in(&app_dir)?;
    let joined = work.path().join("joined.mp4");
    ffmpeg::concat_segments(&take, &joined, tracks, end - start, outpoint, late_outpoint, delay)?;
    let (ready, duration) = ffmpeg::limit_replay(&joined, secs)?;
    let base = format!("{} {}", sanitize(app), chrono::DateTime::<chrono::Local>::from(pressed).format("%Y-%m-%d %H-%M-%S"));
    let out = paths::publish(&ready, &app_dir, &base)
        .map_err(|e| anyhow::anyhow!("Couldn't publish recording in {}: {e}", app_dir.display()))?;
    paths::log(format!("clip {}: {} segments, outpoint {:?}", out.display(), end - start, outpoint));
    library.lock().add_probed_clip(&out, app, &monitor.friendly_name, duration)
}

#[allow(clippy::too_many_arguments)]
fn spawn_recorder_thread(
    monitor: Monitor,
    buffer: Arc<Mutex<Option<Arc<ReplayBuffer>>>>,
    settings: Settings,
    encoder: Encoder,
    sources: Vec<Arc<Source>>,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<RecStatus>>,
    events: Sender<AppEvent>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name(format!("raven-rec-{}", monitor.output))
        .spawn(move || {
            let mut failures = 0u32;
            // Set once the GPU encoder has refused this screen's frames.
            let mut on_cpu = false;
            let mut try_mf = false;
            let mut allow_gpu_scale = true;
            // RAVEN_GRAPHICS_CAPTURE=1 forces Graphics Capture, for testing it
            // on PCs where Desktop Duplication works.
            let forced = std::env::var_os("RAVEN_GRAPHICS_CAPTURE").is_some_and(|v| v == "1");
            let mut capture = if forced || NEEDS_GRAPHICS_CAPTURE.lock().contains(&monitor.device_name) {
                ffmpeg::Capture::Graphics
            } else {
                ffmpeg::Capture::Duplication
            };
            while !stop.load(Ordering::SeqCst) {
                let root = paths::buffer_dir(&settings.clips_dir);
                let mut replay = match ReplayBuffer::new(&root) {
                    Ok(buffer) => buffer,
                    Err(e) => {
                        *status.lock() = RecStatus::Error(format!("Couldn't create the replay buffer: {e}"));
                        let _ = events.send(AppEvent::StatusChanged);
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                };
                let tag = monitor.device_name.trim_start_matches(r"\\.\").to_string();
                let feeds: Vec<(PipeFeed, Arc<Source>)> = sources
                    .iter()
                    .filter_map(|s| PipeFeed::start(s.clone(), &format!("{tag}-{:?}", s.kind)).ok().map(|f| (f, s.clone())))
                    .collect();

                let mut cmd = ffmpeg::ffmpeg();
                cmd.args(["-loglevel", "error"]);
                // Everything is recorded as it arrives (the per-app tracks
                // `delay` late); clips line it up when they're saved.
                for (feed, src) in &feeds {
                    cmd.args(feed.input_args(src));
                }
                // Worked out on every start: the GPU choice for ffmpeg can change.
                let gpu = monitors::gpu_for_ffmpeg(&monitor, shell::gpu_preference(&paths::ffmpeg()));
                let used = if on_cpu {
                    Encoder::X264
                } else if try_mf && gpu.adapter == 0 {
                    Encoder::MediaFoundation
                } else {
                    encoder_for_gpu(encoder, gpu)
                };
                paths::log(format!(
                    "[{tag}] on GPU {} (vendor {:#06x}) output {}, encoding with {}",
                    gpu.adapter, gpu.vendor, gpu.output, used.label()
                ));
                let (video, scaled_on_gpu) = ffmpeg::capture_video_args(
                    &settings, used, &monitor, gpu, capture, allow_gpu_scale,
                );
                cmd.args(video);
                cmd.args(["-map", "[v]"]);
                for (i, (_, src)) in feeds.iter().enumerate() {
                    cmd.args(["-map", &format!("{i}:a")]);
                    if src.channels > 2 {
                        cmd.args([&format!("-ac:a:{i}"), "2"]);
                    }
                }
                if !feeds.is_empty() {
                    cmd.args(["-c:a", "aac", "-b:a", "160k"]);
                }
                let wrap = settings.clip_secs.div_ceil(SEGMENT_SECS) + 5;
                cmd.args([
                    // Write each packet straight away, so a segment's write
                    // time tells build_clip how far it has got.
                    "-segment_format_options", ffmpeg::SEGMENT_OPTIONS,
                    "-segment_list_size", &(wrap - 1).to_string(),
                    "-f", "segment",
                    "-segment_time", &SEGMENT_SECS.to_string(),
                    "-segment_format", "mpegts",
                    "-segment_wrap", &wrap.to_string(),
                    "-reset_timestamps", "1",
                ]);
                cmd.arg("-segment_list").arg(replay.dir.path().join(ffmpeg::SEGMENT_TIMES));
                cmd.arg(replay.dir.path().join("seg_%03d.ts"));
                cmd.stdout(Stdio::null()).stderr(Stdio::piped());
                paths::log(format!("[{tag}] starting: {:?}", cmd));

                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        *status.lock() = RecStatus::Error(format!("Couldn't start ffmpeg: {e}"));
                        let _ = events.send(AppEvent::StatusChanged);
                        std::thread::sleep(Duration::from_secs(5));
                        continue;
                    }
                };
                ffmpeg::adopt(&child);
                ffmpeg::boost_priority(&child, &tag);
                let last_err = Arc::new(Mutex::new(String::new()));
                let duplication_refused = Arc::new(AtomicBool::new(false));
                let no_such_output = Arc::new(AtomicBool::new(false));
                let encoder_refused = Arc::new(AtomicBool::new(false));
                let mut stderr_done = if let Some(stderr) = child.stderr.take() {
                    let last_err = last_err.clone();
                    let refused = duplication_refused.clone();
                    let no_output = no_such_output.clone();
                    let no_encoder = encoder_refused.clone();
                    let tag2 = tag.clone();
                    Some(std::thread::spawn(move || {
                        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                            if !line.trim().is_empty() {
                                if line.contains(ffmpeg::DUPLICATION_UNSUPPORTED) {
                                    refused.store(true, Ordering::SeqCst);
                                }
                                if line.contains(ffmpeg::NO_SUCH_OUTPUT) {
                                    no_output.store(true, Ordering::SeqCst);
                                }
                                if ffmpeg::ENCODER_REFUSED.iter().any(|m| line.contains(m)) {
                                    no_encoder.store(true, Ordering::SeqCst);
                                }
                                paths::log(format!("[ffmpeg {}] {line}", tag2));
                                // Keep the first line that says what went wrong:
                                // ffmpeg ends with generic ones ("Nothing was written…").
                                note_error(&mut last_err.lock(), line);
                            }
                        }
                    }))
                } else {
                    None
                };
                // Track indexes must match the pipes that actually opened.
                replay.sources = feeds.iter().map(|(_, source)| source.clone()).collect();
                let index = replay.dir.path().join(ffmpeg::SEGMENT_TIMES);
                *buffer.lock() = Some(Arc::new(replay));
                let mut health = BufferHealth::default();
                let mut next_check = Instant::now() + Duration::from_secs(1);
                let started = std::time::Instant::now();
                let mut retry_now = false;
                loop {
                    if stop.load(Ordering::SeqCst) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                    if let Ok(Some(code)) = child.try_wait() {
                        // Let the reader finish, so the last lines are in.
                        if let Some(t) = stderr_done.take() {
                            let _ = t.join();
                        }
                        if capture == ffmpeg::Capture::Duplication
                            && duplication_refused.load(Ordering::SeqCst)
                            && monitor.hmonitor != 0
                        {
                            // First try what other clippers do: run ffmpeg on the
                            // power-saving GPU, the one a laptop's screen is
                            // wired to. Retry if this ffmpeg started before
                            // that choice was made (for any screen).
                            if power_saving_set_at().is_some_and(|at| started < at) {
                                paths::log(format!(
                                    "[{tag}] Desktop Duplication refused this screen; trying again with ffmpeg on the power-saving GPU"
                                ));
                                retry_now = true;
                                break;
                            }
                            paths::log(format!(
                                "[{tag}] Desktop Duplication isn't supported on this screen; switching to Windows Graphics Capture"
                            ));
                            capture = ffmpeg::Capture::Graphics;
                            NEEDS_GRAPHICS_CAPTURE.lock().push(monitor.device_name.clone());
                            retry_now = true;
                            break;
                        }
                        // The screen isn't where Raven thought: Graphics Capture
                        // finds it by its handle instead. (Not remembered for
                        // later: an unplugged screen says the same.)
                        if capture == ffmpeg::Capture::Duplication
                            && no_such_output.load(Ordering::SeqCst)
                            && monitor.hmonitor != 0
                        {
                            paths::log(format!("[{tag}] that GPU doesn't have this screen; switching to Windows Graphics Capture"));
                            capture = ffmpeg::Capture::Graphics;
                            retry_now = true;
                            break;
                        }
                        let rejected = encoder_refused.load(Ordering::SeqCst);
                        if rejected && used == Encoder::Nvenc && gpu.adapter == 0 && !try_mf {
                            paths::log(format!("[{tag}] NVENC unavailable, trying Media Foundation"));
                            try_mf = true;
                            retry_now = true;
                            break;
                        }
                        if scaled_on_gpu && health.last.is_none() {
                            paths::log(format!("[{tag}] GPU resize failed to start, retrying with software scaling"));
                            allow_gpu_scale = false;
                            retry_now = true;
                            break;
                        }
                        if used != Encoder::X264 && rejected {
                            paths::log(format!("[{tag}] {} can't encode this screen; using x264 (CPU) for it", used.label()));
                            on_cpu = true;
                            retry_now = true;
                            break;
                        }
                        let msg = last_err.lock().clone();
                        let msg = if msg.is_empty() { format!("ffmpeg exited ({code})") } else { msg };
                        paths::log(format!("[{tag}] ffmpeg exited ({code}): {msg}"));
                        *status.lock() = RecStatus::Error(msg);
                        let _ = events.send(AppEvent::StatusChanged);
                        break;
                    }
                    if Instant::now() >= next_check {
                        next_check = Instant::now() + Duration::from_secs(1);
                        match health.poll(&index) {
                            Progress::FirstSegment => {
                                *status.lock() = RecStatus::Recording;
                                let _ = events.send(AppEvent::StatusChanged);
                            }
                            Progress::Stalled => {
                                if scaled_on_gpu {
                                    allow_gpu_scale = false;
                                    paths::log(format!("[{tag}] retrying stalled capture with software scaling"));
                                }
                                let message = format!("No new replay segments for {}s. Retrying…", health.missed);
                                paths::log(format!("[{tag}] {message}"));
                                *status.lock() = RecStatus::Error(message);
                                let _ = events.send(AppEvent::StatusChanged);
                                let _ = child.kill();
                                let _ = child.wait();
                                break;
                            }
                            Progress::Waiting => {}
                        }
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
                buffer.lock().take();
                drop(feeds);
                if retry_now {
                    *status.lock() = RecStatus::Starting;
                    let _ = events.send(AppEvent::StatusChanged);
                    continue;
                }
                // Back off if it keeps failing quickly (e.g. monitor unplugged).
                if started.elapsed() < Duration::from_secs(10) {
                    failures += 1;
                } else {
                    failures = 0;
                }
                let wait = Duration::from_secs((2u64 << failures.min(4)).min(30));
                let until = std::time::Instant::now() + wait;
                while std::time::Instant::now() < until && !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        })
        .expect("spawn recorder thread")
}

#[cfg(test)]
mod tests {
    #[test]
    fn health_allows_startup_then_requires_new_segments() {
        use super::*;
        let mut check = BufferHealth::default();
        let stamp = SystemTime::UNIX_EPOCH;
        for _ in 0..29 { assert_eq!(check.observe(None), Progress::Waiting); }
        assert_eq!(check.observe(None), Progress::Stalled);
        let mut check = BufferHealth::default();
        assert_eq!(check.observe(Some(stamp)), Progress::FirstSegment);
        for _ in 0..14 { assert_eq!(check.observe(Some(stamp)), Progress::Waiting); }
        // An index replacement can briefly make the file unavailable.
        let next = stamp + Duration::from_secs(2);
        assert_eq!(check.observe(Some(next)), Progress::Waiting);
        assert_eq!(check.observe(None), Progress::Waiting);
        for _ in 0..13 { assert_eq!(check.observe(Some(next)), Progress::Waiting); }
        assert_eq!(check.observe(Some(next)), Progress::Stalled);
    }

    #[test]
    fn missing_index_does_not_restart_a_progressing_buffer() {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join(ffmpeg::SEGMENT_TIMES);
        let mut health = BufferHealth::default();
        for i in 0..24 {
            let path = dir.path().join(format!("seg_{i:03}.ts"));
            let file = std::fs::File::create(path).unwrap();
            file.set_len(188).unwrap();
            file.set_modified(SystemTime::now() + Duration::from_secs(i * 2)).unwrap();
            drop(file);
            assert_ne!(health.poll(&index), Progress::Stalled);
        }
        assert!(health.last.is_some());
        for _ in 0..20 { health.poll(&index); }
        assert_eq!(health.poll(&index), Progress::Stalled);
    }

    #[test]
    fn restart_protects_pending_saves_and_reclaims_only_abandoned_segments() {
        use super::*;
        let root = tempfile::tempdir().unwrap();
        let active = Arc::new(ReplayBuffer::new(root.path()).unwrap());
        let pending = active.clone();
        let segment = active.dir.path().join("seg_000.ts");
        std::fs::write(&segment, b"old recording").unwrap();
        drop(active);
        let next = ReplayBuffer::new(root.path()).unwrap();
        assert_ne!(next.dir.path(), pending.dir.path());
        let stale = root.path().join("raven-interrupted");
        std::fs::create_dir(&stale).unwrap();
        std::fs::write(stale.join(BUFFER_MARKER), b"").unwrap();
        std::fs::write(stale.join("seg_001.ts"), b"interrupted").unwrap();
        std::fs::write(stale.join("personal.ts"), b"unrelated").unwrap();
        reclaim_buffers(root.path());
        assert!(!stale.join("seg_001.ts").exists());
        assert!(stale.join("personal.ts").exists());
        assert_eq!(std::fs::read(&segment).unwrap(), b"old recording");
        drop(pending);
        assert!(!segment.exists());
    }

    #[test]
    fn app_activity_is_measured_on_the_delayed_timeline() {
        use super::*;
        let source = Source::new_fed(SourceKind::App, 48000, 2);
        let delay = Duration::from_millis(400);
        let window = Duration::from_secs(5);
        let press = SystemTime::now() - Duration::from_millis(350);
        assert!(clip_tracks(std::slice::from_ref(&source), press, window, delay).is_empty());
        source.push(&[0.5, 0.5]);
        assert_eq!(clip_tracks(std::slice::from_ref(&source), press, window, delay).len(), 1);
        assert!(clip_tracks(&[source], press - Duration::from_secs(2), window, delay).is_empty());
    }

    /// What worked and failed on the laptop from GitHub issue 1.
    #[test]
    fn picks_an_encoder_for_the_gpu() {
        use super::{CaptureGpu, Encoder::*, encoder_for_gpu};
        let gpu = |adapter, vendor| CaptureGpu { adapter, output: 0, vendor };
        let (built_in, external) = (gpu(0, 0x1002), gpu(1, 0x10DE));
        for chosen in [Nvenc, MediaFoundation] {
            assert_eq!(encoder_for_gpu(chosen, built_in), MediaFoundation);
            assert_eq!(encoder_for_gpu(chosen, external), Nvenc);
        }
        // One GPU: whatever was chosen.
        for chosen in [Nvenc, MediaFoundation, X264] {
            assert_eq!(encoder_for_gpu(chosen, gpu(0, 0x10DE)), chosen);
        }
        assert_eq!(encoder_for_gpu(X264, external), X264);
    }

    /// Pausing used to wait forever on a lock it was holding itself.
    #[test]
    fn pausing_returns() {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (events, _keep) = crossbeam_channel::unbounded();
            let library = std::sync::Arc::new(parking_lot::Mutex::new(crate::library::Library::in_memory()));
            let capture = super::Capture::new(library, events);
            capture.set_paused(true);
            let _ = done.send(capture.is_paused());
        });
        assert_eq!(finished.recv_timeout(std::time::Duration::from_secs(5)), Ok(true));
    }

    /// From a real log: the screen shows the cause, not the last line.
    #[test]
    fn picks_the_real_error() {
        let lines = [
            "[Parsed_ddagrab_0 @ 0000024a175bb1c0] Desktop duplication access denied",
            "[Parsed_ddagrab_0 @ 0000024a175bb1c0] Failed to configure output pad on Parsed_ddagrab_0",
            "[fc#0 @ 0000024a5ba31800] Task finished with error: Operation not permitted",
            "[vost#0:0/h264_mf @ 0000024a175dcb00] [enc:h264_mf @ 0000024a151f80c0] Could not open encoder before EOF",
            "[out#0/segment @ 0000024a5ba11480] Nothing was written into output file, because at least one of its streams received no packets.",
        ];
        let mut err = String::new();
        for line in lines {
            super::note_error(&mut err, line.to_string());
        }
        assert!(err.ends_with("Desktop duplication access denied"), "{err}");
        assert!(super::is_generic_error(lines[4]));
    }
}
