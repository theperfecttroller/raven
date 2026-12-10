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

struct MonitorRecorder {
    monitor: Monitor,
    dir: PathBuf,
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
    sources: Vec<Arc<Source>>,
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
                sources: Vec::new(),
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
            inner.sources.clear();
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
            inner.sources = sources.clone();
            inner.delay = delay;
            for m in &monitors {
                let enabled = settings.monitor(&m.device_name).map(|s| s.enabled).unwrap_or(true);
                if !enabled {
                    continue;
                }
                let dir = paths::buffer_dir(&settings.clips_dir)
                    .join(m.device_name.trim_start_matches(r"\\.\"));
                let rec = MonitorRecorder {
                    monitor: m.clone(),
                    dir: dir.clone(),
                    stop: Arc::new(AtomicBool::new(false)),
                    status: Arc::new(Mutex::new(RecStatus::Starting)),
                };
                spawn_recorder_thread(
                    m.clone(),
                    dir,
                    settings.clone(),
                    encoder,
                    sources.clone(),
                    rec.stop.clone(),
                    rec.status.clone(),
                    this.events.clone(),
                );
                inner.recorders.push(rec);
            }
            drop(inner);
            let _ = this.events.send(AppEvent::StatusChanged);
        });
    }

    pub fn stop_all(&self) {
        let mut inner = self.inner.lock();
        inner.recorders.clear();
        inner.sources.clear();
    }

    /// Save the last seconds of a screen (or of all of them) as a clip (async).
    pub fn save(&self, target: &ClipTarget) {
        let only = match target {
            ClipTarget::Screen(device) | ClipTarget::ShortScreen(device) => Some(device.as_str()),
            ClipTarget::AllScreens => None,
        };
        let pressed = SystemTime::now();
        let now = Instant::now();
        let (jobs, settings, secs, tracks, delay) = {
            let mut inner = self.inner.lock();
            let recs: Vec<(PathBuf, Monitor)> = inner
                .recorders
                .iter()
                .filter(|r| only.is_none_or(|d| r.monitor.device_name == d))
                .map(|r| (r.dir.clone(), r.monitor.clone()))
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
                    clipped.for_each(|m| popup::show(m, "No clip saved", msg, false));
                }
                return;
            }
            // Ignore a second press on the same screen within the cooldown.
            let recs: Vec<(PathBuf, Monitor)> = recs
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
            let window = Duration::from_secs(secs as u64 + 2) + inner.delay;
            let tracks = clip_tracks(&inner.sources, window, !inner.delay.is_zero());
            (recs, inner.settings.clone(), secs, tracks, inner.delay)
        };
        if settings.sound_on_clip {
            shell::play_clip_sound();
        }
        for (dir, monitor) in jobs {
            let app = foreground::app_on_monitor(&monitor.device_name);
            let library = self.library.clone();
            let events = self.events.clone();
            let settings = settings.clone();
            let tracks = tracks.clone();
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
                match build_clip(&dir, &settings, secs, &tracks, &app, &monitor, &library, pressed, delay) {
                    Ok(id) => {
                        if settings.popup_on_clip {
                            let clip = library.lock().clip(id);
                            let detail = clip.map(|c| format!("{} · {:.0} s", c.app, c.duration)).unwrap_or_default();
                            popup::show(&monitor, "Clip saved", &detail, true);
                        }
                        let _ = events.send(AppEvent::ClipSaved(id));
                        drop(settle);
                        if settings.auto_cleanup {
                            let removed = library.lock().cleanup(settings.max_library_gb);
                            if removed > 0 {
                                let _ = events.send(AppEvent::LibraryChanged);
                            }
                        }
                    }
                    Err(e) => {
                        if settings.popup_on_clip {
                            popup::show(&monitor, "No clip saved", &e.to_string(), false);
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
fn clip_tracks(sources: &[Arc<Source>], window: Duration, late: bool) -> Vec<ffmpeg::ClipTrack> {
    let heard = |s: &Source| s.heard_within(window);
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
fn build_clip(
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
    let mut segs: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(dir)?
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
    let mut outpoint = None;
    let newest = segs.last().map(|(_, p)| p.clone()).unwrap_or_default();
    // Probe before reading the write time, so the time covers all it saw.
    let first_probe = ffmpeg::probe(&newest);
    let written = std::fs::metadata(&newest).and_then(|m| m.modified());
    if let (Some(first_probe), Ok(written)) = (first_probe, written) {
        if let Ok(after) = written.duration_since(pressed) {
            let mut tail = after.as_secs_f64();
            let mut probe = Some(first_probe);
            while let Some((_, last)) = segs.last() {
                let Some(p) = probe.take().or_else(|| ffmpeg::probe(last)) else { break };
                let keep = p.duration - tail;
                if keep > 0.1 || segs.len() == 1 {
                    outpoint = (tail > 0.0).then_some(p.start + keep.max(0.1));
                    break;
                }
                tail -= p.duration;
                segs.pop(); // started after the press
            }
        }
    }

    let want = (secs.div_ceil(SEGMENT_SECS) + 1) as usize;
    let take: Vec<PathBuf> = segs.iter().rev().take(want).rev().map(|(_, p)| p.clone()).collect();

    let now = chrono::Local::now();
    let app_dir = settings.clips_dir.join(sanitize(app));
    std::fs::create_dir_all(&app_dir)?;
    let base = format!("{} {}", sanitize(app), now.format("%Y-%m-%d %H-%M-%S"));
    let mut out = app_dir.join(format!("{base}.mp4"));
    let mut n = 2;
    while out.exists() {
        out = app_dir.join(format!("{base} ({n}).mp4"));
        n += 1;
    }
    paths::log(format!(
        "clip {}: {} segments, outpoint {:?}, tracks {:?}",
        out.display(),
        take.len(),
        outpoint,
        tracks.iter().map(|t| t.name.as_str()).collect::<Vec<_>>()
    ));
    ffmpeg::concat_segments(&take, &out, tracks, outpoint, delay)?;
    library.lock().add_clip(&out, app, &monitor.friendly_name)
}

#[allow(clippy::too_many_arguments)]
fn spawn_recorder_thread(
    monitor: Monitor,
    dir: PathBuf,
    settings: Settings,
    encoder: Encoder,
    sources: Vec<Arc<Source>>,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<RecStatus>>,
    events: Sender<AppEvent>,
) {
    std::thread::Builder::new()
        .name(format!("raven-rec-{}", monitor.output))
        .spawn(move || {
            let mut failures = 0u32;
            // Set once the GPU encoder has refused this screen's frames.
            let mut on_cpu = false;
            // RAVEN_GRAPHICS_CAPTURE=1 forces Graphics Capture, for testing it
            // on PCs where Desktop Duplication works.
            let forced = std::env::var_os("RAVEN_GRAPHICS_CAPTURE").is_some_and(|v| v == "1");
            let mut capture = if forced || NEEDS_GRAPHICS_CAPTURE.lock().contains(&monitor.device_name) {
                ffmpeg::Capture::Graphics
            } else {
                ffmpeg::Capture::Duplication
            };
            while !stop.load(Ordering::SeqCst) {
                let _ = std::fs::create_dir_all(&dir);
                if let Ok(rd) = std::fs::read_dir(&dir) {
                    for e in rd.flatten() {
                        if e.path().extension().map(|x| x == "ts").unwrap_or(false) {
                            let _ = std::fs::remove_file(e.path());
                        }
                    }
                }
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
                let used = if on_cpu { Encoder::X264 } else { encoder_for_gpu(encoder, gpu) };
                paths::log(format!(
                    "[{tag}] on GPU {} (vendor {:#06x}) output {}, encoding with {}",
                    gpu.adapter, gpu.vendor, gpu.output, used.label()
                ));
                cmd.args(ffmpeg::capture_video_args(&settings, used, &monitor, gpu, capture));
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
                    "-segment_format_options", "flush_packets=1",
                    "-f", "segment",
                    "-segment_time", &SEGMENT_SECS.to_string(),
                    "-segment_format", "mpegts",
                    "-segment_wrap", &wrap.to_string(),
                    "-reset_timestamps", "1",
                ]);
                cmd.arg(dir.join("seg_%03d.ts"));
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
                *status.lock() = RecStatus::Recording;
                let _ = events.send(AppEvent::StatusChanged);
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
                        if used != Encoder::X264 && encoder_refused.load(Ordering::SeqCst) {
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
                    std::thread::sleep(Duration::from_millis(250));
                }
                drop(feeds);
                if retry_now {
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
        .expect("spawn recorder thread");
}

#[cfg(test)]
mod tests {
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
