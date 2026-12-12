//! Audio capture (WASAPI loopback + microphone) fed to ffmpeg over named pipes.
//!
//! Each recorder gets its own named pipe per audio source. A pacer thread writes
//! exactly real-time worth of samples to the pipe every 10 ms, padding with
//! silence when the device delivers nothing (WASAPI loopback goes quiet when
//! nothing is playing). That keeps ffmpeg's audio clock steady and in sync with
//! the video.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::os::windows::io::FromRawHandle;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, GetLastError};
use windows::Win32::Storage::FileSystem::PIPE_ACCESS_OUTBOUND;
use windows::Win32::System::Pipes::*;
use windows::core::HSTRING;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// What the speakers play (minus the apps on tracks of their own).
    System,
    /// An app on its own track, like Discord (see `app_audio`).
    App,
    /// One app inside System, grouped under it in the editor.
    SystemApp,
    Mic,
}

pub(crate) type Queue = Arc<Mutex<VecDeque<f32>>>;

/// A live capture device that fans out interleaved f32 samples to subscribers.
pub struct Source {
    pub kind: SourceKind,
    /// The app on this track (`App` and `SystemApp` sources).
    label: Mutex<String>,
    pub sample_rate: u32,
    pub channels: u16,
    subscribers: Mutex<Vec<Queue>>,
    stop: Arc<AtomicBool>,
    /// When this source last delivered something audible (ms since the Unix
    /// epoch; 0 = never).
    last_sound_ms: AtomicU64,
    // The mixer may already have pushed post-hotkey audio when a save
    // selects tracks. Preserve recent timestamps and one older observation.
    activity: Mutex<VecDeque<u64>>,
}

/// Below this a sample counts as silence (about -80 dB).
const AUDIBLE: f32 = 1e-4;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Source {
    /// A source whose samples are pushed in by someone else (`proc_audio`).
    pub(crate) fn new_fed(kind: SourceKind, sample_rate: u32, channels: u16) -> Arc<Self> {
        Arc::new(Self {
            kind,
            label: Mutex::new(String::new()),
            sample_rate,
            channels,
            subscribers: Mutex::new(Vec::new()),
            stop: Arc::new(AtomicBool::new(false)),
            last_sound_ms: AtomicU64::new(0),
            activity: Mutex::new(VecDeque::new()),
        })
    }

    pub fn label(&self) -> String {
        self.label.lock().clone()
    }

    pub fn set_label(&self, label: &str) {
        *self.label.lock() = label.to_string();
    }

    /// Whether this source delivered anything audible in the last `d`.
    pub fn heard_within(&self, d: Duration) -> bool {
        let last = self.last_sound_ms.load(Ordering::Relaxed);
        last != 0 && now_ms().saturating_sub(last) <= d.as_millis() as u64
    }

    pub(crate) fn heard_between(&self, end: std::time::SystemTime, window: Duration) -> bool {
        let end = end.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        let start = end.saturating_sub(window.as_millis() as u64);
        self.activity.lock().iter().rev().any(|ms| (start..=end).contains(ms))
    }

    pub(crate) fn push(&self, data: &[f32]) {
        if data.iter().any(|x| x.abs() > AUDIBLE) {
            let now = now_ms();
            self.last_sound_ms.store(now, Ordering::Relaxed);
            if matches!(self.kind, SourceKind::App | SourceKind::SystemApp) {
                let mut times = self.activity.lock();
                if times.back().is_some_and(|t| *t > now) {
                    times.clear();
                }
                while times.get(1).is_some_and(|t| now.saturating_sub(*t) > 5000) {
                    times.pop_front();
                }
                if times.back() != Some(&now) {
                    times.push_back(now);
                }
            }
        }
        let max = (self.sample_rate as usize) * self.channels as usize; // 1 s cap
        for q in self.subscribers.lock().iter() {
            let mut q = q.lock();
            q.extend(data.iter().copied());
            while q.len() > max {
                q.pop_front();
            }
        }
    }

    pub(crate) fn subscribe(&self) -> Queue {
        let q: Queue = Arc::new(Mutex::new(VecDeque::new()));
        self.subscribers.lock().push(q.clone());
        q
    }

    fn unsubscribe(&self, q: &Queue) {
        self.subscribers.lock().retain(|x| !Arc::ptr_eq(x, q));
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

pub fn input_device_names() -> Vec<String> {
    let host = cpal::default_host();
    host.input_devices()
        .map(|it| {
            it.filter_map(|d| d.description().ok().map(|n| n.name().to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// Open a capture source. The cpal stream lives on its own thread because
/// streams aren't `Send`.
pub fn open_source(kind: SourceKind, mic_name: Option<&str>) -> Option<Arc<Source>> {
    let (tx, rx) = crossbeam_channel::bounded::<Option<Arc<Source>>>(1);
    let mic_name = mic_name.map(|s| s.to_string());
    std::thread::Builder::new()
        .name(format!("raven-audio-{kind:?}"))
        .spawn(move || {
            let host = cpal::default_host();
            let device = match kind {
                SourceKind::System | SourceKind::App | SourceKind::SystemApp => host.default_output_device(),
                SourceKind::Mic => mic_name
                    .as_deref()
                    .and_then(|want| {
                        host.input_devices().ok()?.find(|d| {
                            d.description().map(|n| n.name() == want).unwrap_or(false)
                        })
                    })
                    .or_else(|| host.default_input_device()),
            };
            let Some(device) = device else {
                let _ = tx.send(None);
                return;
            };
            let supported = match kind {
                SourceKind::Mic => device.default_input_config(),
                _ => device.default_output_config(),
            };
            let Ok(supported) = supported else {
                let _ = tx.send(None);
                return;
            };
            let config = supported.config();
            let source = Arc::new(Source {
                kind,
                label: Mutex::new(String::new()),
                sample_rate: config.sample_rate,
                channels: config.channels,
                subscribers: Mutex::new(Vec::new()),
                stop: Arc::new(AtomicBool::new(false)),
                last_sound_ms: AtomicU64::new(0),
                activity: Mutex::new(VecDeque::new()),
            });
            let stop = source.stop.clone();
            let weak = Arc::downgrade(&source);
            // Loopback reports harmless under/overruns constantly; ignore those.
            let err = |e: cpal::Error| {
                let msg = e.to_string();
                if !msg.contains("underrun") && !msg.contains("overrun") {
                    crate::paths::log(format!("audio stream error: {msg}"));
                }
            };
            let stream = match supported.sample_format() {
                cpal::SampleFormat::I16 => device.build_input_stream::<i16, _, _>(
                    config,
                    move |data, _| {
                        if let Some(s) = weak.upgrade() {
                            let f: Vec<f32> = data.iter().map(|&x| x as f32 / 32768.0).collect();
                            s.push(&f);
                        }
                    },
                    err,
                    None,
                ),
                _ => device.build_input_stream::<f32, _, _>(
                    config,
                    move |data, _| {
                        if let Some(s) = weak.upgrade() {
                            s.push(data);
                        }
                    },
                    err,
                    None,
                ),
            };
            let Ok(stream) = stream else {
                let _ = tx.send(None);
                return;
            };
            if stream.play().is_err() {
                let _ = tx.send(None);
                return;
            }
            let _ = tx.send(Some(source));
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(200));
            }
            drop(stream);
        })
        .ok()?;
    rx.recv_timeout(Duration::from_secs(5)).ok().flatten()
}

/// One named pipe streaming a source into one ffmpeg process.
pub struct PipeFeed {
    pub path: String,
    stop: Arc<AtomicBool>,
}

impl PipeFeed {
    pub fn start(source: Arc<Source>, tag: &str) -> anyhow::Result<Self> {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = format!(r"\\.\pipe\raven-{}-{tag}-{n}", std::process::id());
        let handle = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(path.as_str()),
                PIPE_ACCESS_OUTBOUND,
                PIPE_TYPE_BYTE | PIPE_WAIT,
                1,
                1 << 20,
                0,
                0,
                None,
            )
        };
        if handle.is_invalid() {
            anyhow::bail!("CreateNamedPipe failed");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle_raw = handle.0 as usize;
        std::thread::Builder::new()
            .name(format!("raven-pipe-{tag}"))
            .spawn(move || {
                let handle = windows::Win32::Foundation::HANDLE(handle_raw as *mut _);
                // Blocks until ffmpeg opens the pipe.
                let connected = unsafe { ConnectNamedPipe(handle, None) };
                if connected.is_err() && unsafe { GetLastError() } != ERROR_PIPE_CONNECTED {
                    unsafe {
                        let _ = CloseHandle(handle);
                    }
                    return;
                }
                let mut file = unsafe { File::from_raw_handle(handle.0) };
                let queue = source.subscribe();
                let per_sec = source.sample_rate as f64 * source.channels as f64;
                let ch = source.channels as usize;
                let start = Instant::now();
                let mut written: u64 = 0;
                let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
                while !stop2.load(Ordering::SeqCst) {
                    let due = (start.elapsed().as_secs_f64() * per_sec) as u64;
                    let mut want = (due.saturating_sub(written)) as usize;
                    want -= want % ch;
                    if want > 0 {
                        buf.clear();
                        {
                            let mut q = queue.lock();
                            // If the device clock runs fast, drop backlog beyond 150 ms.
                            let keep = (per_sec * 0.15) as usize + want;
                            while q.len() > keep {
                                q.pop_front();
                            }
                            let take = q.len().min(want);
                            for s in q.drain(..take) {
                                buf.extend_from_slice(&s.to_le_bytes());
                            }
                        }
                        // Pad with silence.
                        buf.resize(want * 4, 0);
                        if file.write_all(&buf).is_err() {
                            break;
                        }
                        written += want as u64;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                source.unsubscribe(&queue);
            })?;
        Ok(Self { path, stop })
    }

    /// ffmpeg input arguments for reading this pipe.
    pub fn input_args(&self, source: &Source) -> Vec<String> {
        vec![
            "-f".into(),
            "f32le".into(),
            "-ar".into(),
            source.sample_rate.to_string(),
            "-ac".into(),
            source.channels.to_string(),
            "-i".into(),
            self.path.clone(),
        ]
    }
}

impl Drop for PipeFeed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // If ffmpeg never connected, the writer thread is still parked in
        // ConnectNamedPipe; connecting as a client wakes it up so it can exit.
        let _ = std::fs::OpenOptions::new().read(true).open(&self.path);
    }
}
