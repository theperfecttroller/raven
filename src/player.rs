//! A small video player: ffmpeg decodes BGRA frames and PCM audio into pipes,
//! cpal plays the audio, and video frames are presented against the audio clock.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use crossbeam_channel::{Receiver, bounded};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use crate::ffmpeg;

pub const PREVIEW_FPS: f64 = 30.0;
const AUDIO_RATE: u32 = 48_000;

pub struct VideoFrame {
    pub pts: f64,
    pub width: u32,
    pub height: u32,
    /// BGRA pixels.
    pub data: Vec<u8>,
}

/// Shared playback clock. With audio, it advances as samples are played;
/// without, it follows wall time.
struct Clock {
    base: f64,
    samples_played: AtomicU64,
    started: Mutex<Option<Instant>>,
    /// When the audio output last consumed real samples.
    last_audio: Mutex<Option<Instant>>,
    has_audio: bool,
}

impl Clock {
    fn now(&self) -> f64 {
        let wall = || self.started.lock().map(|s| s.elapsed().as_secs_f64()).unwrap_or(0.0);
        if !self.has_audio {
            return self.base + wall();
        }
        let audio = self.samples_played.load(Ordering::Relaxed) as f64 / AUDIO_RATE as f64;
        match *self.last_audio.lock() {
            // Audio is flowing: it is the master clock. If it stalls (track
            // ended, device hiccup), keep time moving on the wall clock.
            Some(last) => {
                let gap = last.elapsed().as_secs_f64();
                self.base + audio + if gap > 0.15 { gap - 0.15 } else { 0.0 }
            }
            // Audio hasn't started yet; wait for it, but not forever.
            None => self.base + (wall() - 1.0).max(0.0),
        }
    }
}

/// One playback run from a start position. Seeking or pausing tears it down
/// and starts a new one; ffmpeg restarts are quick for short clips.
pub struct Session {
    clock: Arc<Clock>,
    frames: Receiver<VideoFrame>,
    pending: Option<VideoFrame>,
    children: Vec<Child>,
    stop: Arc<AtomicBool>,
    _audio: Option<AudioOut>,
    pub eof: Arc<AtomicBool>,
}

impl Session {
    /// `tracks` are the audio stream indices to mix with their volume (1.0 =
    /// unchanged); empty = silent.
    pub fn start(path: &Path, at: f64, size: (u32, u32), tracks: &[(usize, f32)]) -> anyhow::Result<Self> {
        let (w, h) = size;
        let stop = Arc::new(AtomicBool::new(false));
        let eof = Arc::new(AtomicBool::new(false));
        let mut children = Vec::new();

        let audio = if tracks.is_empty() {
            None
        } else {
            let mut c = ffmpeg::ffmpeg();
            c.args(["-loglevel", "error", "-ss", &format!("{at:.3}")]).arg("-i").arg(path);
            let filter = if let [(t, v)] = tracks {
                format!("[0:a:{t}]volume={v:.3}[a]")
            } else {
                // Each track at its own volume, then summed (no auto-normalising,
                // so the levels match what gets saved).
                let mut f = String::new();
                for (k, (t, v)) in tracks.iter().enumerate() {
                    f.push_str(&format!("[0:a:{t}]volume={v:.3}[t{k}];"));
                }
                let ins: String = (0..tracks.len()).map(|k| format!("[t{k}]")).collect();
                f.push_str(&format!("{ins}amix=inputs={}:normalize=0[a]", tracks.len()));
                f
            };
            c.args(["-filter_complex", &filter, "-map", "[a]", "-f", "f32le", "-ar", &AUDIO_RATE.to_string(), "-ac", "2", "-"]);
            c.stdout(Stdio::piped()).stderr(Stdio::null());
            match c.spawn() {
                Ok(mut child) => {
                    ffmpeg::adopt(&child);
                    let out = child.stdout.take();
                    children.push(child);
                    out.and_then(|o| AudioOut::start(o, stop.clone()))
                }
                Err(_) => None,
            }
        };

        let clock = Arc::new(Clock {
            base: at,
            samples_played: AtomicU64::new(0),
            started: Mutex::new(None),
            last_audio: Mutex::new(None),
            has_audio: audio.is_some(),
        });
        if let Some(a) = &audio {
            a.attach_clock(clock.clone());
        }

        let mut c = ffmpeg::ffmpeg();
        c.args(["-loglevel", "error", "-ss", &format!("{at:.3}")]).arg("-i").arg(path);
        c.args([
            "-map", "0:v:0",
            "-vf", &format!("fps={PREVIEW_FPS},scale={w}:{h}:flags=bilinear"),
            "-f", "rawvideo", "-pix_fmt", "bgra", "-",
        ]);
        c.stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = c.spawn()?;
        ffmpeg::adopt(&child);
        let mut stdout = child.stdout.take().expect("stdout");
        children.push(child);

        let (tx, rx) = bounded::<VideoFrame>(6);
        let stop2 = stop.clone();
        let eof2 = eof.clone();
        std::thread::spawn(move || {
            let len = (w * h * 4) as usize;
            let mut n: u64 = 0;
            loop {
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                let mut buf = vec![0u8; len];
                if stdout.read_exact(&mut buf).is_err() {
                    eof2.store(true, Ordering::SeqCst);
                    break;
                }
                let frame = VideoFrame { pts: at + n as f64 / PREVIEW_FPS, width: w, height: h, data: buf };
                n += 1;
                if tx.send(frame).is_err() {
                    break;
                }
            }
        });

        *clock.started.lock() = Some(Instant::now());
        Ok(Self { clock, frames: rx, pending: None, children, stop, _audio: audio, eof })
    }

    pub fn position(&self) -> f64 {
        self.clock.now()
    }

    /// Latest frame that is due at the current clock, if a new one is.
    pub fn poll_frame(&mut self) -> Option<VideoFrame> {
        let now = self.clock.now();
        let mut due = None;
        loop {
            let next = match self.pending.take() {
                Some(f) => f,
                None => match self.frames.try_recv() {
                    Ok(f) => f,
                    Err(_) => break,
                },
            };
            if next.pts <= now + 0.005 {
                due = Some(next);
            } else {
                self.pending = Some(next);
                break;
            }
        }
        due
    }

    pub fn finished(&self) -> bool {
        self.eof.load(Ordering::SeqCst) && self.pending.is_none() && self.frames.is_empty()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for c in &mut self.children {
            let _ = c.kill();
        }
    }
}

struct AudioOut {
    clock: Arc<Mutex<Option<Arc<Clock>>>>,
    _keep: std::thread::JoinHandle<()>,
    stop: Arc<AtomicBool>,
}

impl AudioOut {
    fn start(mut pcm: impl Read + Send + 'static, stop: Arc<AtomicBool>) -> Option<Self> {
        let queue: Arc<Mutex<VecDeque<f32>>> = Arc::new(Mutex::new(VecDeque::new()));
        let clock: Arc<Mutex<Option<Arc<Clock>>>> = Arc::new(Mutex::new(None));
        // Reader: ffmpeg stdout -> queue (bounded to ~1s so we don't run ahead).
        {
            let queue = queue.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    while queue.lock().len() > AUDIO_RATE as usize * 2 && !stop.load(Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    match pcm.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut q = queue.lock();
                            for c in buf[..n - n % 4].chunks_exact(4) {
                                q.push_back(f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
                            }
                        }
                    }
                }
            });
        }
        // Output: cpal stream on its own thread (streams aren't Send).
        let (ready_tx, ready_rx) = bounded::<bool>(1);
        let clock2 = clock.clone();
        let stop2 = stop.clone();
        let handle = std::thread::spawn(move || {
            let host = cpal::default_host();
            let Some(device) = host.default_output_device() else {
                let _ = ready_tx.send(false);
                return;
            };
            let Ok(def) = device.default_output_config() else {
                let _ = ready_tx.send(false);
                return;
            };
            let channels = def.channels() as usize;
            let device_rate = def.sample_rate();
            let config = cpal::StreamConfig {
                channels: def.channels(),
                sample_rate: device_rate,
                buffer_size: cpal::BufferSize::Default,
            };
            // Naive linear resampling if the device isn't at 48 kHz.
            let step = AUDIO_RATE as f64 / device_rate as f64;
            let mut frac = 0.0f64;
            let mut last = [0.0f32; 2];
            let stream = device.build_output_stream::<f32, _, _>(
                config,
                move |out: &mut [f32], _| {
                    let mut q = queue.lock();
                    let mut consumed_frames = 0u64;
                    for frame in out.chunks_mut(channels) {
                        frac += step;
                        while frac >= 1.0 {
                            if q.len() >= 2 {
                                last = [q.pop_front().unwrap(), q.pop_front().unwrap()];
                                consumed_frames += 1;
                            } else {
                                last = [0.0, 0.0];
                            }
                            frac -= 1.0;
                        }
                        for (i, s) in frame.iter_mut().enumerate() {
                            *s = if i < 2 { last[i] } else { 0.0 };
                        }
                    }
                    if consumed_frames > 0 {
                        if let Some(c) = clock2.lock().as_ref() {
                            c.samples_played.fetch_add(consumed_frames, Ordering::Relaxed);
                            *c.last_audio.lock() = Some(Instant::now());
                        }
                    }
                },
                |e| eprintln!("playback error: {e}"),
                None,
            );
            let Ok(stream) = stream else {
                let _ = ready_tx.send(false);
                return;
            };
            if stream.play().is_err() {
                let _ = ready_tx.send(false);
                return;
            }
            let _ = ready_tx.send(true);
            while !stop2.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        });
        if !ready_rx.recv().unwrap_or(false) {
            return None;
        }
        Some(Self { clock, _keep: handle, stop })
    }

    fn attach_clock(&self, clock: Arc<Clock>) {
        *self.clock.lock() = Some(clock);
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Low-resolution keyframes of the whole clip, decoded once in the background
/// so dragging the seek bar can show a picture instantly.
pub struct ScrubCache {
    frames: Mutex<Vec<VideoFrame>>,
    stop: Arc<AtomicBool>,
    child: Mutex<Option<Child>>,
}

// All cached frames have the same dimensions. Thin the whole timeline
// whenever it fills, then sample at half the previous rate.
fn cache_frame(frames: &mut Vec<VideoFrame>, stride: &mut usize, index: usize, limit: usize, frame: VideoFrame) {
    if !index.is_multiple_of(*stride) {
        return;
    }
    if frames.len() >= limit {
        let mut i = 0;
        frames.retain(|_| {
            i += 1;
            i % 2 == 1
        });
        *stride = stride.saturating_mul(2);
    }
    if index.is_multiple_of(*stride) && frames.len() < limit {
        frames.push(frame);
    }
}

#[test]
fn scrub_cache_thins_dense_keyframes_across_whole_timeline() {
    let mut frames = Vec::new();
    let mut stride = 1;
    for i in 0..1800 {
        cache_frame(&mut frames, &mut stride, i, 109, VideoFrame {
            pts: i as f64, width: 1, height: 1, data: vec![0; 4],
        });
        assert!(frames.len() <= 109);
    }
    assert_eq!(frames[0].pts, 0.0);
    assert!(frames.last().unwrap().pts >= 1750.0);
}

impl ScrubCache {
    /// Start decoding. `size` is the preview size; the cache is scaled down so
    /// it stays within a fixed memory budget however long the clip is.
    pub fn build(path: &Path, duration: f64, size: (u32, u32)) -> Arc<Self> {
        const BUDGET_BYTES: f64 = 96.0 * 1024.0 * 1024.0;
        let mut cache = Self { frames: Mutex::new(Vec::new()), stop: Arc::new(AtomicBool::new(false)), child: Mutex::new(None) };
        let (pw, ph) = (size.0 as f64, size.1 as f64);
        // Keyframes are usually about a second apart; allow some slack.
        let est_frames = duration.max(1.0) * 1.5 + 2.0;
        let max_px = (BUDGET_BYTES / 4.0 / est_frames).min(640.0 * 360.0);
        let s = (max_px / (pw * ph)).sqrt().min(1.0);
        let w = (((pw * s) as u32) & !1).max(16);
        let h = (((ph * s) as u32) & !1).max(16);

        let mut c = ffmpeg::ffmpeg();
        c.args(["-hide_banner", "-nostats", "-loglevel", "info", "-skip_frame", "nokey"]).arg("-i").arg(path);
        c.args([
            "-an", "-map", "0:v:0",
            "-vf", &format!("showinfo,scale={w}:{h}:flags=bilinear"),
            "-fps_mode", "passthrough",
            "-f", "rawvideo", "-pix_fmt", "bgra", "-",
        ]);
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        let Ok(mut child) = c.spawn() else { return Arc::new(cache) };
        ffmpeg::adopt(&child);
        let (Some(mut stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else { return Arc::new(cache) };
        cache.child = Mutex::new(Some(child));
        let cache = Arc::new(cache);

        // showinfo prints one "pts_time:" line per frame on stderr, in order.
        let (pts_tx, pts_rx) = crossbeam_channel::unbounded::<f64>();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Some(rest) = line.split("pts_time:").nth(1) {
                    let t = rest.split_whitespace().next().and_then(|v| v.parse::<f64>().ok());
                    if let Some(t) = t {
                        if pts_tx.send(t).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let weak = Arc::downgrade(&cache);
        let stop = cache.stop.clone();
        std::thread::spawn(move || {
            let len = (w * h * 4) as usize;
            let limit = BUDGET_BYTES as usize / len;
            let mut stride = 1;
            for index in 0.. {
                let mut buf = vec![0u8; len];
                if stop.load(Ordering::SeqCst) || stdout.read_exact(&mut buf).is_err() {
                    break;
                }
                let Ok(pts) = pts_rx.recv() else { break };
                let Some(cache) = weak.upgrade() else { break };
                cache_frame(&mut cache.frames.lock(), &mut stride, index, limit,
                    VideoFrame { pts, width: w, height: h, data: buf });
            }
            if let Some(cache) = weak.upgrade() {
                if let Some(mut child) = cache.child.lock().take() {
                    let _ = child.wait();
                }
            }
        });
        cache
    }

    /// A copy of the cached frame closest to `pos`.
    pub fn nearest(&self, pos: f64) -> Option<VideoFrame> {
        let frames = self.frames.lock();
        let f = frames.iter().min_by(|a, b| (a.pts - pos).abs().total_cmp(&(b.pts - pos).abs()))?;
        Some(VideoFrame { pts: f.pts, width: f.width, height: f.height, data: f.data.clone() })
    }
}

impl Drop for ScrubCache {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(mut child) = self.child.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Fetches exact still frames on a worker thread. Requests coalesce: only the
/// newest position is decoded next, and a decode in progress is never thrown
/// away, so a picture keeps arriving even while the seek bar is moving.
pub struct StillWorker {
    request: Arc<(Mutex<Option<f64>>, parking_lot::Condvar)>,
    frames: Receiver<VideoFrame>,
    stop: Arc<AtomicBool>,
    /// The ffmpeg currently decoding, so dropping the worker can end it.
    child: Arc<Mutex<Option<Child>>>,
}

impl StillWorker {
    pub fn new(path: &Path, size: (u32, u32)) -> Self {
        let request: Arc<(Mutex<Option<f64>>, parking_lot::Condvar)> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let child_slot: Arc<Mutex<Option<Child>>> = Arc::default();
        let (tx, rx) = crossbeam_channel::unbounded::<VideoFrame>();
        let (path, req, stop2, slot) = (path.to_path_buf(), request.clone(), stop.clone(), child_slot.clone());
        std::thread::spawn(move || {
            let (w, h) = size;
            loop {
                let pos = {
                    let mut slot = req.0.lock();
                    while slot.is_none() && !stop2.load(Ordering::SeqCst) {
                        req.1.wait(&mut slot);
                    }
                    if stop2.load(Ordering::SeqCst) {
                        break;
                    }
                    slot.take().unwrap()
                };
                let mut c = ffmpeg::ffmpeg();
                c.args(["-loglevel", "error", "-ss", &format!("{pos:.3}")]).arg("-i").arg(&path);
                c.args([
                    "-an", "-map", "0:v:0", "-frames:v", "1",
                    "-vf", &format!("scale={w}:{h}:flags=bilinear"),
                    "-f", "rawvideo", "-pix_fmt", "bgra", "-",
                ]);
                c.stdout(Stdio::piped()).stderr(Stdio::null());
                let Ok(mut child) = c.spawn() else { continue };
                ffmpeg::adopt(&child);
                let out = child.stdout.take();
                *slot.lock() = Some(child);
                if stop2.load(Ordering::SeqCst) {
                    break; // Drop ran between the spawn and storing the child
                }
                let mut buf = vec![0u8; (w * h * 4) as usize];
                let ok = out.map(|mut o| o.read_exact(&mut buf).is_ok()).unwrap_or(false);
                if let Some(mut child) = slot.lock().take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                if ok && tx.send(VideoFrame { pts: pos, width: w, height: h, data: buf }).is_err() {
                    break;
                }
            }
            if let Some(mut child) = slot.lock().take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        });
        Self { request, frames: rx, stop, child: child_slot }
    }

    /// Ask for the frame at `pos`, replacing any request not yet started.
    pub fn request(&self, pos: f64) {
        *self.request.0.lock() = Some(pos);
        self.request.1.notify_one();
    }

    /// The most recent finished frame, if any.
    pub fn poll(&self) -> Option<VideoFrame> {
        self.frames.try_iter().last()
    }
}

impl Drop for StillWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.request.1.notify_one();
        if let Some(mut child) = self.child.lock().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Static info needed to set up playback.
#[derive(Clone)]
pub struct MediaInfo {
    pub path: PathBuf,
    pub duration: f64,
    /// Decode size for the embedded player (fits 1280x720).
    pub size: (u32, u32),
    /// Decode size for fullscreen (native, capped to 1920x1080).
    pub full: (u32, u32),
    pub tracks: Vec<String>,
}

impl MediaInfo {
    /// Probe the file (one ffmpeg launch, ~70 ms). Call off the UI thread.
    pub fn probe(path: &Path) -> Self {
        let p = ffmpeg::probe(path).unwrap_or_default();
        let (w, h) = if p.width > 0 { (p.width, p.height) } else { (1920, 1080) };
        Self {
            path: path.to_path_buf(),
            duration: p.duration,
            size: fit((w, h), (1280, 720)),
            full: fit((w, h), (1920, 1080)),
            tracks: p.tracks,
        }
    }

    /// Placeholder until the probe finishes.
    pub fn placeholder(path: &Path, duration: f64) -> Self {
        Self { path: path.to_path_buf(), duration, size: (1280, 720), full: (1920, 1080), tracks: Vec::new() }
    }
}

/// Scale `size` down to fit inside `max` (never up), keeping even dimensions.
fn fit((w, h): (u32, u32), (mw, mh): (u32, u32)) -> (u32, u32) {
    let scale = (mw as f64 / w as f64).min(mh as f64 / h as f64).min(1.0);
    let fw = ((w as f64 * scale) as u32) & !1;
    let fh = ((h as f64 * scale) as u32) & !1;
    (fw.max(2), fh.max(2))
}