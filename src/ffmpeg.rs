//! Thin helpers around the bundled ffmpeg executable.

use anyhow::{Context, Result, bail};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::*;

use crate::config::{EncoderChoice, Quality, Settings};
use crate::monitors::{CaptureGpu, Monitor};
use crate::paths;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A job object that kills every child ffmpeg when Raven exits, even on a crash.
struct Job(HANDLE);
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

fn job() -> &'static Option<Job> {
    static JOB: OnceLock<Option<Job>> = OnceLock::new();
    JOB.get_or_init(|| unsafe {
        let h = CreateJobObjectW(None, None).ok()?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            h,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .ok()?;
        Some(Job(h))
    })
}

pub fn command(exe: &Path) -> Command {
    let mut c = Command::new(exe);
    c.creation_flags(CREATE_NO_WINDOW);
    c.stdin(Stdio::null());
    c
}

pub fn ffmpeg() -> Command {
    let mut c = command(&paths::ffmpeg());
    c.args(["-hide_banner", "-nostdin", "-y"]);
    c
}

/// Attach a spawned child to the kill-on-close job.
pub fn adopt(child: &Child) {
    if let Some(job) = job() {
        unsafe {
            let _ = AssignProcessToJobObject(job.0, HANDLE(child.as_raw_handle()));
        }
    }
}

/// Put a recording ffmpeg ahead of other programs for the GPU and CPU, so a
/// game using the whole GPU can't starve the screen grab and encoder (the
/// clip then shows the same picture for a second at a time while the game
/// itself runs smoothly). The CPU part is immediate; the GPU part can only
/// be set once ffmpeg has opened the GPU, so a thread keeps trying for a
/// few seconds and logs the outcome under `tag`.
pub fn boost_priority(child: &Child, tag: &str) {
    use windows::Win32::System::Threading::{ABOVE_NORMAL_PRIORITY_CLASS, SetPriorityClass};
    let cpu = unsafe { SetPriorityClass(HANDLE(child.as_raw_handle()), ABOVE_NORMAL_PRIORITY_CLASS) }.is_ok();
    let pid = child.id();
    let tag = tag.to_string();
    std::thread::spawn(move || {
        let gpu = raise_gpu_priority(pid);
        paths::log(format!("[{tag}] {gpu}, CPU priority {}", if cpu { "above normal" } else { "normal" }));
    });
}

/// D3DKMT_SCHEDULINGPRIORITYCLASS values, best first. High works without
/// admin rights (realtime doesn't, and could slow the game itself).
const GPU_PRIORITIES: [(i32, &str); 2] = [(4, "high"), (3, "above normal")];

fn raise_gpu_priority(pid: u32) -> String {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION};
    use windows::core::{s, w};
    type SetGpuPriority = unsafe extern "system" fn(HANDLE, i32) -> i32;
    // Until the process has opened the GPU, Windows says STATUS_INVALID_PARAMETER.
    const NOT_ON_GPU_YET: i32 = 0xC000000Du32 as i32;

    let Some(set) = (unsafe {
        LoadLibraryW(w!("gdi32.dll"))
            .ok()
            .and_then(|gdi| GetProcAddress(gdi, s!("D3DKMTSetProcessSchedulingPriorityClass")))
            .map(|f| std::mem::transmute::<_, SetGpuPriority>(f))
    }) else {
        return "GPU priority unavailable".into();
    };
    let Ok(process) = (unsafe { OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return "GPU priority: couldn't open ffmpeg".into();
    };
    // Try for up to 10 s; capture normally starts within a second.
    let mut result = "GPU priority: ffmpeg never used the GPU".to_string();
    for _ in 0..40 {
        let mut refused = None;
        let mut waiting = false;
        for (level, name) in GPU_PRIORITIES {
            match unsafe { set(process, level) } {
                ok if ok >= 0 => {
                    refused = None;
                    result = format!("GPU priority {name}");
                    break;
                }
                NOT_ON_GPU_YET => {
                    waiting = true;
                    break;
                }
                status => refused = Some(status), // try the next level down
            }
        }
        if let Some(status) = refused {
            result = format!("GPU priority refused ({status:#010x})");
        }
        if !waiting {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    unsafe {
        let _ = CloseHandle(process);
    }
    result
}

pub fn available() -> bool {
    command(&paths::ffmpeg())
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Encoder that actually works on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoder {
    Nvenc,
    MediaFoundation,
    X264,
}

impl Encoder {
    pub fn label(self) -> &'static str {
        match self {
            Encoder::Nvenc => "NVENC",
            Encoder::MediaFoundation => "Media Foundation (GPU)",
            Encoder::X264 => "x264 (CPU)",
        }
    }

    /// Encoder arguments. `hw_frames` means the input is D3D11 textures straight
    /// from ddagrab (only NVENC takes those directly).
    pub fn args(self, quality: Quality, fps: u32) -> Vec<String> {
        let gop = fps.max(1).to_string(); // a keyframe every second keeps cuts tight
        let v: Vec<&str> = match self {
            Encoder::Nvenc => {
                let cq = match quality {
                    Quality::Low => "32",
                    Quality::Medium => "27",
                    Quality::High => "23",
                    Quality::Ultra => "19",
                };
                vec!["-c:v", "h264_nvenc", "-preset", "p4", "-rc", "vbr", "-cq", cq, "-b:v", "0", "-bf", "0"]
            }
            Encoder::MediaFoundation => {
                let q = match quality {
                    Quality::Low => "45",
                    Quality::Medium => "60",
                    Quality::High => "72",
                    Quality::Ultra => "85",
                };
                vec!["-c:v", "h264_mf", "-hw_encoding", "1", "-rate_control", "quality", "-quality", q]
            }
            Encoder::X264 => {
                let crf = match quality {
                    Quality::Low => "30",
                    Quality::Medium => "26",
                    Quality::High => "22",
                    Quality::Ultra => "18",
                };
                vec!["-c:v", "libx264", "-preset", "veryfast", "-crf", crf, "-bf", "0"]
            }
        };
        let mut out: Vec<String> = v.into_iter().map(String::from).collect();
        out.extend(["-g".into(), gop]);
        out
    }
}

fn probe_encoder(args: &[&str]) -> bool {
    let mut c = ffmpeg();
    c.args(["-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=s=1280x720:r=30", "-frames:v", "5", "-pix_fmt", "nv12"]);
    c.args(args);
    c.args(["-f", "null", "-"]);
    c.stdout(Stdio::null()).stderr(Stdio::null());
    c.status().map(|s| s.success()).unwrap_or(false)
}

/// Work out which encoder to use. Probing takes a second or two, so the result
/// for `Auto` is cached.
pub fn resolve_encoder(choice: EncoderChoice) -> Encoder {
    static AUTO: OnceLock<Encoder> = OnceLock::new();
    let nvenc = || probe_encoder(&["-c:v", "h264_nvenc"]);
    let mf = || probe_encoder(&["-c:v", "h264_mf", "-hw_encoding", "1"]);
    match choice {
        EncoderChoice::Nvenc => Encoder::Nvenc,
        EncoderChoice::MediaFoundation => Encoder::MediaFoundation,
        EncoderChoice::X264 => Encoder::X264,
        EncoderChoice::Auto => *AUTO.get_or_init(|| {
            if nvenc() {
                Encoder::Nvenc
            } else if mf() {
                Encoder::MediaFoundation
            } else {
                Encoder::X264
            }
        }),
    }
}

/// How a monitor's picture is captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capture {
    /// Desktop Duplication (`ddagrab`): the default, and the cheapest.
    Duplication,
    /// Windows Graphics Capture (`gfxcapture`). Used when Desktop Duplication
    /// refuses a screen, which happens on laptops with two GPUs: Windows won't
    /// duplicate the built-in screen (wired to the integrated GPU) for a
    /// process running on the NVIDIA one. Graphics Capture copies across GPUs.
    Graphics,
}

/// ffmpeg's message when Desktop Duplication refuses a screen.
pub const DUPLICATION_UNSUPPORTED: &str = "Selected output not supported";

/// ffmpeg's message when the GPU it was given doesn't have that screen.
pub const NO_SUCH_OUTPUT: &str = "Failed to enumerate DXGI output";

/// ffmpeg's messages when a GPU encoder can't work with the GPU the frames
/// are on (NVENC, then Media Foundation).
pub const ENCODER_REFUSED: [&str; 3] = [
    "OpenEncodeSessionEx failed", "Failed to set D3D manager",
    "Driver does not support the required nvenc API version",
];

/// Return whether Windows Graphics Capture is scaling in the capture pass
/// so the recorder can retry with the compatibility path on older drivers.
pub fn capture_video_args(
    settings: &Settings, encoder: Encoder, monitor: &Monitor, gpu: CaptureGpu,
    capture: Capture, allow_gpu_scale: bool,
) -> (Vec<String>, bool) {
    let fps = settings.fps;
    let mouse = if settings.draw_mouse { 1 } else { 0 };
    let height = i64::from(monitor.height());
    let target_h = settings.resolution.height().filter(|&h| i64::from(h) < height);
    let resize = target_h.filter(|_| {
        capture == Capture::Graphics && allow_gpu_scale && encoder != Encoder::X264 && monitor.width() > 0
    }).map(|h| {
        // Like scale=-2:H, round the proportional width to the nearest even pixel count.
        let w = ((i64::from(monitor.width()) * i64::from(h) + height) / (2 * height)).max(1) * 2;
        format!(":width={w}:height={h}:resize_mode=scale:scale_mode=bicubic")
    });
    let mut graph = match capture {
        Capture::Duplication => format!("ddagrab=output_idx={}:framerate={fps}:draw_mouse={mouse}", gpu.output),
        // Graphics Capture only delivers a frame when the screen changes; the
        // fps filter makes the rate constant like ddagrab's, so keyframes and
        // segments stay evenly spaced in time.
        Capture::Graphics => format!(
            "gfxcapture=hmonitor={}:max_framerate={fps}:capture_cursor={mouse}{},fps={fps}",
            monitor.hmonitor, resize.as_deref().unwrap_or("")
        ),
    };
    // Desktop Duplication still needs software scaling. scale_d3d11 fails
    // texture allocation on some drivers even when gfxcapture scaling works.
    let needs_cpu_frames = encoder == Encoder::X264 || (target_h.is_some() && resize.is_none());
    if needs_cpu_frames {
        graph.push_str(",hwdownload,format=bgra,scale=");
        if let Some(h) = target_h {
            graph.push_str(&format!("-2:{h}:flags=bicubic:"));
        }
        graph.push_str("out_color_matrix=bt709:out_range=limited,format=nv12");
    }
    graph.push_str("[v]");
    let mut a = vec![
        "-init_hw_device".to_string(),
        format!("d3d11va=dx:{}", gpu.adapter),
        "-filter_hw_device".into(),
        "dx".into(),
        "-filter_complex".into(),
        graph,
    ];
    a.extend(encoder.args(settings.quality, fps));
    // Every path produces BT.709 limited-range video, but the hardware
    // encoders mislabel it (Media Foundation tags it full-range RGB), which
    // makes players show washed-out blacks. Fix the labels in the bitstream.
    a.extend(["-bsf:v".into(), BT709_TAGS.into()]);
    (a, resize.is_some())
}

pub const BT709_TAGS: &str =
    "h264_metadata=video_full_range_flag=0:colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1";

/// What Raven needs to know about a media file.
#[derive(Debug, Clone, Default)]
pub struct Probe {
    pub duration: f64,
    /// First timestamp in the file (mpegts starts at 1.4 s).
    pub start: f64,
    pub width: u32,
    pub height: u32,
    /// One display name per audio stream, in order.
    pub tracks: Vec<String>,
}

/// Read duration, video size and audio track names with a single `ffmpeg -i`.
///
/// ffprobe.exe from the bundled build takes ~650 ms just to start on this
/// kind of setup, while ffmpeg.exe starts in ~50 ms, so Raven never uses
/// ffprobe. `ffmpeg -i <file>` with no output prints the stream info and
/// exits with an error, which is expected here.
pub fn probe(path: &Path) -> Option<Probe> {
    let out = command(&paths::ffmpeg())
        .args(["-hide_banner", "-nostdin", "-i"])
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    parse_probe(&String::from_utf8_lossy(&out.stderr))
}

fn parse_probe(text: &str) -> Option<Probe> {
    let mut p = Probe::default();
    let mut found_input = false;
    // Index into p.tracks of the audio stream whose metadata block we're in.
    let mut current_audio: Option<usize> = None;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("Input #") {
            found_input = true;
        } else if let Some(rest) = t.strip_prefix("Duration: ") {
            let hms = rest.split(',').next().unwrap_or("");
            let parts: Vec<f64> = hms.split(':').filter_map(|x| x.trim().parse().ok()).collect();
            if parts.len() == 3 {
                p.duration = parts[0] * 3600.0 + parts[1] * 60.0 + parts[2];
            }
            // "..., start: 1.400000, bitrate: ..."
            if let Some(s) = rest.split(", ").find_map(|x| x.strip_prefix("start: ")) {
                p.start = s.trim().parse().unwrap_or(0.0);
            }
        } else if t.starts_with("Stream #") {
            current_audio = None;
            if t.contains(": Video:") && p.width == 0 {
                // "... yuv420p(tv, bt709, progressive), 1920x1080 [SAR 1:1 ...], 60 fps"
                for part in t.split([',', ' ']) {
                    let mut it = part.split('x');
                    if let (Some(w), Some(h), None) = (it.next(), it.next(), it.next()) {
                        if let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>()) {
                            if w >= 16 && h >= 16 {
                                p.width = w;
                                p.height = h;
                                break;
                            }
                        }
                    }
                }
            } else if t.contains(": Audio:") {
                p.tracks.push(String::new());
                current_audio = Some(p.tracks.len() - 1);
            }
        } else if let Some(i) = current_audio {
            // Stream metadata lines look like "handler_name    : System".
            if let Some((key, value)) = t.split_once(':') {
                let (key, value) = (key.trim(), value.trim());
                let useful = !value.is_empty() && value != "SoundHandler";
                if (key == "title" || key == "handler_name") && useful && p.tracks[i].is_empty() {
                    p.tracks[i] = value.to_string();
                }
            }
        }
    }
    for (i, name) in p.tracks.iter_mut().enumerate() {
        if name.is_empty() {
            *name = format!("Track {}", i + 1);
        }
    }
    found_input.then_some(p)
}
pub fn make_thumbnail(clip: &Path, thumb: &Path, at_secs: f64) -> Result<()> {
    let mut cmd = ffmpeg();
    cmd.args(["-loglevel", "error", "-y"]);
    // No seek at 0: on a picture, "-ss 0" skips its only frame and ffmpeg
    // quietly writes nothing.
    if at_secs > 0.0 {
        cmd.args(["-ss", &format!("{at_secs:.2}")]);
    }
    let status = cmd
        .arg("-i")
        .arg(clip)
        .args(["-frames:v", "1", "-vf", "scale=480:-2", "-q:v", "4"])
        .arg(thumb)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !status.success() {
        bail!("thumbnail failed");
    }
    if !thumb.exists() {
        bail!("thumbnail failed: ffmpeg wrote nothing");
    }
    Ok(())
}

/// Stitch rolling `.ts` segments into one mp4 without re-encoding.
/// - `tracks`: which audio streams of the segments to keep (by index), with
///   the name each gets in the clip.
/// - `outpoint`: where to stop in the last segment, in that segment's own
///   timestamps; `None` keeps all of it.
/// One audio track of the replay buffer that goes into a clip.
#[derive(Clone, Debug)]
pub struct ClipTrack {
    /// Its audio track number in the buffer.
    pub index: usize,
    pub name: String,
    /// Recorded `late` behind the video (the per-app tracks).
    pub late: bool,
}

// Keep AAC packets close to their video frames. Large MPEG-TS payloads
// otherwise hold audio past the point where the concat demuxer stops reading.
// The muxer writes PAT/PMT at each segment start. Repeat twice a second
// within a segment instead of ten times. Keep packet flushing unchanged.
pub const SEGMENT_OPTIONS: &str = "flush_packets=1:pes_payload_size=0:pat_period=0.5";
pub const SEGMENT_TIMES: &str = "segments.csv";

/// The segment muxer knows the exact cut times. Using container durations
/// instead accumulates a small audio overlap at every join.
fn segment_lengths(dir: &Path) -> std::collections::HashMap<String, f64> {
    let csv = std::fs::read_to_string(dir.join(SEGMENT_TIMES)).unwrap_or_default();
    csv.lines().filter_map(|line| {
        let mut fields = line.split(',');
        let name = fields.next()?;
        let start: f64 = fields.next()?.parse().ok()?;
        let end: f64 = fields.next()?.parse().ok()?;
        (end.is_finite() && start.is_finite() && end > start).then(|| (name.to_owned(), end - start))
    }).collect()
}

/// Join replay-buffer segments into a clip, up to `outpoint` (seconds into
/// the last segment). Tracks marked late are moved `late_by` earlier to line
/// up with the video. (The buffer keeps them late rather than recording the
/// video late: ffmpeg pauses a live source that runs ahead of the others,
/// which made the screen capture drop frames.)
pub fn concat_segments(
    segments: &[PathBuf], out: &Path, tracks: &[ClipTrack], video_count: usize,
    outpoint: Option<f64>, late_outpoint: Option<f64>, late_by: Duration,
) -> Result<()> {
    let dir = segments.first().and_then(|s| s.parent()).context("No segments to join")?;
    let lengths = segment_lengths(dir);
    let list = |segments: &[PathBuf], outpoint: Option<f64>| {
        let mut list = String::new();
        for (i, s) in segments.iter().enumerate() {
            let p = s.to_string_lossy().replace('\\', "/").replace('\'', "'\\''");
            list.push_str(&format!("file '{p}'\n"));
            if i + 1 < segments.len() {
                if let Some(len) = s.file_name().and_then(|n| n.to_str()).and_then(|n| lengths.get(n)) {
                    list.push_str(&format!("duration {len:.6}\n"));
                }
            }
        }
        if let Some(t) = outpoint {
            list.push_str(&format!("outpoint {t:.3}\n"));
        }
        list
    };
    let shift = tracks.iter().any(|t| t.late) && !late_by.is_zero();
    let d = late_by.as_secs_f64();
    let list_path = out.with_extension("txt");
    let late_path = out.with_extension("late.txt");
    std::fs::write(&list_path, list(&segments[..video_count], outpoint))?;
    let mut c = ffmpeg();
    c.args(["-loglevel", "error"]);
    if shift {
        // The video and microphone go `d` later; the late tracks' list runs
        // `d` longer, to the same moment.
        std::fs::write(&late_path, list(segments, late_outpoint))?;
        c.args(["-itsoffset", &format!("{d:.3}")]);
    }
    c.args(["-f", "concat", "-safe", "0", "-i"]).arg(&list_path);
    if shift {
        c.args(["-f", "concat", "-safe", "0", "-i"]).arg(&late_path);
    }
    c.args(["-map", "0:v"]);
    for t in tracks {
        let input = if shift && t.late { 1 } else { 0 };
        c.args(["-map", &format!("{input}:a:{}", t.index)]);
    }
    c.args(["-c", "copy", "-movflags", "+faststart"]);
    if shift {
        // Drop the late tracks' lead-in before the first frame (a little of
        // it stays, so the first keyframe is surely kept).
        c.args(["-ss", &format!("{:.3}", (d - 0.05).max(0.0))]);
    }
    for (i, t) in tracks.iter().map(|t| &t.name).enumerate() {
        // MP4 keeps a track's name in handler_name; title is set too for MKV-aware tools.
        c.arg(format!("-metadata:s:a:{i}")).arg(format!("title={t}"));
        c.arg(format!("-metadata:s:a:{i}")).arg(format!("handler_name={t}"));
    }
    c.arg(out);
    let output = c.stdout(Stdio::null()).stderr(Stdio::piped()).output()?;
    let _ = std::fs::remove_file(&list_path);
    let _ = std::fs::remove_file(&late_path);
    if !output.status.success() {
        bail!("ffmpeg concat failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    Ok(())
}

/// Seek on the joined, indexed MP4. Input seeking keeps the prerequisite
/// keyframe in the edit list while starting playback at the requested time.
pub fn limit_replay(joined: &Path, secs: u32) -> Result<(PathBuf, f64)> {
    let info = probe(joined).filter(|p| p.duration > 0.0 && p.width > 0)
        .context("No video in replay buffer")?;
    let skip = info.duration - secs as f64;
    if skip <= 0.05 {
        return Ok((joined.to_owned(), info.duration));
    }
    let trimmed = joined.with_file_name("limited.mp4");
    let result = ffmpeg().args(["-v", "error", "-ss", &format!("{skip:.3}"), "-i"]).arg(joined)
        .args(["-map", "0", "-c", "copy", "-movflags", "+faststart"]).arg(&trimmed).output()?;
    if result.status.success() {
        if let Some(p) = probe(&trimmed).filter(|p| p.width > 0 && (p.duration - secs as f64).abs() < 0.15) {
            return Ok((trimmed, p.duration));
        }
    }
    paths::log("Could not trim replay lead-in. Preserving the longer recording.");
    Ok((joined.to_owned(), info.duration))
}

/// A copy of a clip for sharing on the web: browsers and Discord only play an
/// MP4's first audio track, so every track (System, Discord, Microphone) is
/// mixed into one. The video is copied, not re-encoded.
pub fn share_copy(input: &Path, out: &Path, audio_tracks: usize) -> Result<()> {
    let mut c = ffmpeg();
    c.args(["-loglevel", "error"]).arg("-i").arg(input).args(["-map", "0:v:0", "-c:v", "copy"]);
    match audio_tracks {
        0 => {}
        1 => {
            c.args(["-map", "0:a:0", "-c:a", "copy"]);
        }
        n => {
            let inputs: String = (0..n).map(|i| format!("[0:a:{i}]")).collect();
            // normalize=0 keeps every track at full volume; the limiter stops
            // loud moments where they overlap from clipping.
            let graph = format!("{inputs}amix=inputs={n}:duration=longest:normalize=0,alimiter=limit=0.97:level=false[a]");
            c.args(["-filter_complex", &graph, "-map", "[a]", "-c:a", "aac", "-b:a", "192k"]);
        }
    }
    c.args(["-map_metadata", "0", "-movflags", "+faststart"]).arg(out);
    let output = c.stdout(Stdio::null()).stderr(Stdio::piped()).output().context("run ffmpeg")?;
    if !output.status.success() {
        bail!("Couldn't prepare the clip for upload: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

/// One audio track as it should be saved.
pub struct TrackMix {
    pub name: String,
    /// 1.0 = unchanged, 0.0 = silent.
    pub volume: f32,
}

/// Save an edited copy of a clip.
/// - `range`: frame-accurate trim. Only the stretch before the first
///   keyframe in it is re-encoded when that piece can join the rest (see
///   [`quick_trim`]); otherwise the whole video is. `None` copies the video
///   untouched.
/// - `mix`: per-track volumes (re-encodes the audio, keeping every track
///   separate and named); `None` copies the audio untouched.
/// - `progress`: called with 0..1 as it goes.
pub fn export(
    input: &Path,
    out: &Path,
    range: Option<(f64, f64)>,
    mix: Option<&[TrackMix]>,
    encoder: Encoder,
    quality: Quality,
    progress: &dyn Fn(f32),
) -> Result<()> {
    let started = std::time::Instant::now();
    if let Some((start, end)) = range {
        match quick_trim(input, out, start, end, mix, encoder, quality, progress) {
            Ok(Ok(())) => {
                paths::log(format!(
                    "trim of {}: quick ({:.1} s)",
                    input.file_name().unwrap_or_default().to_string_lossy(),
                    started.elapsed().as_secs_f64()
                ));
                return Ok(());
            }
            Ok(Err(why)) | Err(why) => {
                paths::log(format!(
                    "trim of {}: can't do it quickly ({why:#}), re-encoding all of it",
                    input.file_name().unwrap_or_default().to_string_lossy()
                ));
                let _ = std::fs::remove_file(out);
            }
        }
    }
    let mut c = ffmpeg();
    c.args(["-loglevel", "error"]);
    if let Some((start, end)) = range {
        c.args(["-ss", &format!("{start:.3}"), "-to", &format!("{end:.3}")]);
    }
    c.arg("-i").arg(input).args(["-map", "0:v:0"]);
    if range.is_some() {
        // Media Foundation's encoder works one frame at a time when fed a
        // file (slower than real time here); x264 is several times faster.
        let encoder = if encoder == Encoder::MediaFoundation { Encoder::X264 } else { encoder };
        c.args(["-pix_fmt", "nv12"]).args(encoder.args(quality, 60)).args(["-bsf:v", BT709_TAGS]);
    } else {
        c.args(["-c:v", "copy"]);
    }
    audio_args(&mut c, mix, 0);
    c.args(["-map_metadata", "0", "-movflags", "+faststart"]).arg(out);
    let length = range.map(|(s, e)| e - s);
    run_with_progress(c, length, progress)?;
    if range.is_some() {
        paths::log(format!(
            "trim of {}: re-encoded ({:.1} s)",
            input.file_name().unwrap_or_default().to_string_lossy(),
            started.elapsed().as_secs_f64()
        ));
    }
    Ok(())
}

/// Map the audio tracks of input `input`: copied, or each at its volume
/// from `mix` (named as before).
fn audio_args(c: &mut Command, mix: Option<&[TrackMix]>, input: usize) {
    match mix {
        Some(tracks) if !tracks.is_empty() => {
            let graph: Vec<String> = tracks
                .iter()
                .enumerate()
                .map(|(i, t)| format!("[{input}:a:{i}]volume={:.3}[a{i}]", t.volume))
                .collect();
            c.args(["-filter_complex", &graph.join(";")]);
            for (i, t) in tracks.iter().enumerate() {
                c.args(["-map", &format!("[a{i}]")]);
                // Keep the track names players show (MP4 uses handler_name).
                c.arg(format!("-metadata:s:a:{i}")).arg(format!("title={}", t.name));
                c.arg(format!("-metadata:s:a:{i}")).arg(format!("handler_name={}", t.name));
            }
            c.args(["-c:a", "aac", "-b:a", "160k"]);
        }
        _ => {
            c.args(["-map", &format!("{input}:a?"), "-c:a", "copy"]);
        }
    }
}

/// Run ffmpeg, reporting how far it got through `length` seconds of output.
fn run_with_progress(mut c: Command, length: Option<f64>, progress: &dyn Fn(f32)) -> Result<()> {
    use std::io::{BufRead, Read};
    c.args(["-progress", "pipe:1", "-nostats"]).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().context("run ffmpeg")?;
    adopt(&child);
    let mut stderr = child.stderr.take().context("ffmpeg stderr")?;
    let errors = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    if let Some(stdout) = child.stdout.take() {
        for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
            if let (Some(us), Some(len)) = (line.strip_prefix("out_time_us="), length) {
                if let Ok(us) = us.trim().parse::<f64>() {
                    progress((us / 1e6 / len.max(0.1)).clamp(0.0, 1.0) as f32);
                }
            }
        }
    }
    let status = child.wait()?;
    let errors = errors.join().unwrap_or_default();
    if !status.success() {
        bail!("ffmpeg failed: {errors}");
    }
    Ok(())
}

/// The video frames of a file, as ffmpeg's `framecrc` lists them.
#[derive(Debug, Default, PartialEq)]
struct VideoFrames {
    /// Size and checksum of the codec setup (H.264 SPS/PPS); two pieces of
    /// video can only be joined when it's the same.
    setup: String,
    /// Ticks per second the file counts its video time in: 90000 for clips as
    /// recorded, 15360 for re-encoded ones.
    timescale: u32,
    /// Each frame's time in seconds from the start of the file (the timeline
    /// `-ss` uses), in file order.
    times: Vec<f64>,
    keys: Vec<bool>,
    /// Some frames are stored out of display order (B-frames).
    reordered: bool,
}

impl VideoFrames {
    fn scan(path: &Path) -> Result<Self> {
        let out = ffmpeg()
            .args(["-loglevel", "error", "-i"])
            .arg(path)
            .args(["-map", "0:v:0", "-c", "copy", "-f", "framecrc", "-"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .context("run ffmpeg")?;
        if !out.status.success() {
            bail!("ffmpeg couldn't list the frames: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Self::parse(&String::from_utf8_lossy(&out.stdout)).context("ffmpeg's frame list didn't make sense")
    }

    fn parse(text: &str) -> Option<Self> {
        let mut v = VideoFrames::default();
        let mut tb = None;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("#extradata 0:") {
                v.setup = rest.trim().to_string();
            } else if let Some(rest) = line.strip_prefix("#tb 0:") {
                let (n, d) = rest.trim().split_once('/')?;
                v.timescale = d.trim().parse().ok()?;
                tb = Some(n.trim().parse::<f64>().ok()? / d.trim().parse::<f64>().ok()?);
            } else if line.starts_with("0,") {
                let f: Vec<&str> = line.split(',').map(str::trim).collect();
                let (dts, pts) = (f.get(1)?.parse::<i64>().ok()?, f.get(2)?.parse::<i64>().ok()?);
                // Flags are only written when they aren't plain "keyframe".
                let key = match f.get(6).and_then(|x| x.strip_prefix("F=0x")) {
                    Some(hex) => i64::from_str_radix(hex, 16).ok()? & 1 == 1,
                    None => true,
                };
                v.reordered |= dts != pts;
                v.times.push(pts as f64 * tb?);
                v.keys.push(key);
            }
        }
        (!v.times.is_empty()).then_some(v)
    }

    /// How many frames show in `[from, to)`, give or take half a frame.
    #[cfg(test)]
    fn count_between(&self, from: f64, to: f64, half: f64) -> usize {
        self.times.iter().filter(|t| **t >= from - half && **t < to - half).count()
    }
}

/// Quote a path for an ffmpeg concat list.
fn concat_entry(path: &Path) -> String {
    format!("file '{}'\n", path.to_string_lossy().replace('\'', r"'\''"))
}

/// Trim by re-encoding only the frames before the first keyframe in the
/// range and copying everything from that keyframe on, which takes seconds
/// instead of re-encoding the whole clip. That only works when the
/// re-encoded piece comes out with the same codec setup as the clip (clips
/// Raven recorded with this PC's encoder), which is checked. `Ok(Err(why))`
/// when it can't be done this way.
#[allow(clippy::too_many_arguments)]
fn quick_trim(
    input: &Path,
    out: &Path,
    start: f64,
    end: f64,
    mix: Option<&[TrackMix]>,
    encoder: Encoder,
    quality: Quality,
    progress: &dyn Fn(f32),
) -> Result<Result<(), anyhow::Error>> {
    let src = VideoFrames::scan(input)?;
    if src.reordered {
        return Ok(Err(anyhow::anyhow!("the video has B-frames")));
    }
    let n = src.times.len();
    let frame = if n > 1 { (src.times[n - 1] - src.times[0]) / (n - 1) as f64 } else { 1.0 / 60.0 };
    let half = frame / 2.0;
    let Some(first) = src.times.iter().position(|t| *t >= start - half) else {
        return Ok(Err(anyhow::anyhow!("the range is past the end")));
    };
    let Some(key) = (first..n).find(|&i| src.keys[i] && src.times[i] < end - half) else {
        return Ok(Err(anyhow::anyhow!("no keyframe in the range")));
    };
    let key_at = src.times[key];
    let mut begin = key;

    // Pieces next to the output, removed however this ends.
    struct Pieces(Vec<PathBuf>);
    impl Drop for Pieces {
        fn drop(&mut self) {
            for p in &self.0 {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    let head = out.with_extension("head.mp4");
    let tail = out.with_extension("tail.mp4");
    let list = out.with_extension("list.txt");
    let _pieces = Pieces(vec![head.clone(), tail.clone(), list.clone()]);
    let run = |c: &mut Command| -> Result<()> {
        let o = c.stdout(Stdio::null()).stderr(Stdio::piped()).output().context("run ffmpeg")?;
        if !o.status.success() {
            bail!("ffmpeg failed: {}", String::from_utf8_lossy(&o.stderr).trim());
        }
        Ok(())
    };

    // Both pieces have to count time in the same units: joining doesn't
    // convert them, so the second one would play too slow or too fast.
    let timescale = src.timescale.to_string();
    let mut entries = String::new();
    if key > first {
        // The frames before the keyframe, re-encoded on their own.
        run(ffmpeg()
            .args(["-loglevel", "error", "-ss", &format!("{start:.6}"), "-i"])
            .arg(input)
            .args(["-t", &format!("{:.6}", key_at - start - half / 2.0)])
            .args(["-map", "0:v:0", "-an", "-fps_mode", "passthrough", "-pix_fmt", "nv12"])
            .args(encoder.args(quality, 60))
            .args(["-bsf:v", BT709_TAGS, "-video_track_timescale", &timescale])
            .arg(&head))?;
        let h = VideoFrames::scan(&head)?;
        if h.setup != src.setup {
            return Ok(Err(anyhow::anyhow!("the re-encoded start doesn't match the clip's codec setup")));
        }
        // ffmpeg keeps the frame on screen at `start`, which may be one more
        // than `first` guessed (more where the recording dropped frames).
        // Whatever it kept is where the video starts.
        let kept = h.times.len();
        if h.reordered || kept == 0 || kept > key || kept > key - first + 3 {
            return Ok(Err(anyhow::anyhow!("the re-encoded start has {kept} frames, expected about {}", key - first)));
        }
        begin = key - kept;
        entries.push_str(&concat_entry(&std::path::absolute(&head)?));
    }
    // The audio starts with the first frame, so they stay in sync.
    let video_start = src.times[begin];
    let wanted = (begin..n).filter(|&i| src.times[i] < end - half).count();
    progress(0.5);
    // Everything from the keyframe on, copied as it is.
    run(ffmpeg()
        .args(["-loglevel", "error", "-i"])
        .arg(input)
        .args(["-ss", &format!("{:.6}", key_at - half), "-to", &format!("{:.6}", end - half)])
        .args(["-map", "0:v:0", "-an", "-c", "copy", "-video_track_timescale", &timescale])
        .arg(&tail))?;
    entries.push_str(&concat_entry(&std::path::absolute(&tail)?));
    std::fs::write(&list, entries)?;
    progress(0.7);

    let mut c = ffmpeg();
    c.args(["-loglevel", "error", "-f", "concat", "-safe", "0", "-i"]).arg(&list);
    c.args(["-ss", &format!("{video_start:.6}"), "-to", &format!("{end:.6}"), "-i"]).arg(input);
    c.args(["-map", "0:v:0", "-c:v", "copy"]);
    audio_args(&mut c, mix, 1);
    c.args(["-map_metadata", "1", "-movflags", "+faststart"]).arg(out);
    run(&mut c)?;
    progress(0.9);

    let got = VideoFrames::scan(out)?;
    if got.reordered || got.times.len().abs_diff(wanted) > 1 {
        return Ok(Err(anyhow::anyhow!("the result has {} frames, not {wanted}", got.times.len())));
    }
    let length = |t: &[f64]| t[t.len() - 1] - t[0];
    let (got, wanted) = (length(&got.times), length(&src.times[begin..begin + wanted]));
    if (got - wanted).abs() > 0.1 {
        return Ok(Err(anyhow::anyhow!("the result is {got:.2} s long, not {wanted:.2}")));
    }
    Ok(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Check CPU priority everywhere FFmpeg runs. Hosted Windows runners may
    /// have no D3D11 device, in which case FFmpeg exits during device setup.
    #[test]
    fn boosts_a_recording() {
        if !available() {
            assert!(std::env::var_os("RAVEN_REQUIRE_FFMPEG").is_none(), "FFmpeg is required");
            return;
        }
        let device = ["-init_hw_device", "d3d11va=dx:0"];
        let probe = ffmpeg().args(["-v", "error"]).args(device)
            .args(["-f", "lavfi", "-i", "color=size=320x240", "-frames:v", "1", "-f", "null", "-"])
            .output().unwrap();
        let has_device = probe.status.success();
        let mut cmd = ffmpeg();
        if has_device {
            cmd.args(device);
        } else {
            eprintln!("D3D11 unavailable, checking CPU priority only: {}", String::from_utf8_lossy(&probe.stderr));
        }
        let mut child = cmd.args(["-v", "error", "-re", "-f", "lavfi"])
            .args(["-i", "testsrc=size=320x240:rate=30:duration=4", "-f", "null", "-"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn().unwrap();
        boost_priority(&child, "test");
        let class = unsafe { windows::Win32::System::Threading::GetPriorityClass(HANDLE(child.as_raw_handle())) };
        let gpu = has_device.then(|| raise_gpu_priority(child.id()));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(class, windows::Win32::System::Threading::ABOVE_NORMAL_PRIORITY_CLASS.0);
        if let Some(gpu) = gpu {
            println!("{gpu}");
            assert!(gpu == "GPU priority high" || gpu.contains("never used the GPU"), "{gpu}");
        }
    }

    #[test]
    fn reads_framecrc() {
        let text = "#extradata 0:       42, 0x3e7e0dd6\n#software: Lavf\n#tb 0: 1/15360\n#media_type 0: video\n\
                    0,        113,        113,      256,    73350, 0x83604c64\n\
                    0,        369,        369,      256,     2605, 0xe4f1b38f, F=0x0\n\
                    0,        625,        625,      256,     2605, 0xe4f1b38f, F=0x1\n";
        let v = VideoFrames::parse(text).unwrap();
        assert_eq!(v.setup, "42, 0x3e7e0dd6");
        assert_eq!(v.timescale, 15360);
        assert_eq!(v.keys, vec![true, false, true]);
        assert!((v.times[0] - 113.0 / 15360.0).abs() < 1e-9);
        assert!(!v.reordered);
        let b = VideoFrames::parse("#tb 0: 1/60\n0, 0, 1, 1, 10, 0x0\n0, 1, 0, 1, 10, 0x0, F=0x0\n").unwrap();
        assert!(b.reordered);
        assert!(VideoFrames::parse("#tb 0: 1/60\n").is_none());
    }

    #[test]
    fn quotes_concat_paths() {
        assert_eq!(concat_entry(Path::new(r"D:\Clips\Assassin's Creed\a.mp4")), "file 'D:\\Clips\\Assassin'\\''s Creed\\a.mp4'\n");
    }

    /// A 12 s test clip like Raven records: 60 fps, a keyframe every second,
    /// no B-frames, two named audio tracks. `None` when ffmpeg isn't here
    /// (GitHub's build machine).
    fn test_clip(dir: &Path, encoder: Encoder) -> Option<PathBuf> {
        // Fresh clips count time in 1/90000 s, like the recorder's segments.
        test_clip_in(dir, encoder, "90000")
    }

    fn test_clip_in(dir: &Path, encoder: Encoder, timescale: &str) -> Option<PathBuf> {
        let clip = dir.join("source.mp4");
        let made = ffmpeg()
            .args(["-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=60:duration=12"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=12", "-f", "lavfi", "-i", "sine=frequency=880:duration=12"])
            .args(["-map", "0:v", "-map", "1:a", "-map", "2:a", "-pix_fmt", "nv12"])
            .args(encoder.args(Quality::High, 60))
            .args(["-bsf:v", BT709_TAGS, "-c:a", "aac"])
            .args(["-metadata:s:a:0", "handler_name=System", "-metadata:s:a:1", "handler_name=Discord"])
            .args(["-video_track_timescale", timescale])
            .arg(&clip)
            .output()
            .ok()?;
        made.status.success().then_some(clip)
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("raven-trim-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn quick_trim_keeps_every_frame() {
        // A clip as recorded, and one that was re-encoded before.
        for timescale in ["90000", "15360"] {
            quick_trims(timescale);
        }
    }

    fn quick_trims(timescale: &str) {
        let dir = scratch(&format!("quick-{timescale}"));
        let Some(src) = test_clip_in(&dir, Encoder::X264, timescale) else {
            assert!(std::env::var_os("RAVEN_REQUIRE_FFMPEG").is_none() && !available(),
                "FFmpeg x264 fixture creation failed");
            println!("no ffmpeg with x264 here; skipped");
            return;
        };
        let frames = VideoFrames::scan(&src).unwrap();
        assert_eq!(probe(&src).unwrap().tracks, ["System", "Discord"]);
        let out = dir.join("out.mp4");
        // From mid-second to mid-second: 2.5..9.25 s is 405 frames.
        let mix = [TrackMix { name: "System".into(), volume: 0.5 }, TrackMix { name: "Discord".into(), volume: 1.0 }];
        for m in [None, Some(&mix[..])] {
            let r = quick_trim(&src, &out, 2.5, 9.25, m, Encoder::X264, Quality::High, &|_| {}).unwrap();
            assert!(r.is_ok(), "{r:?}");
            let got = VideoFrames::scan(&out).unwrap();
            let want = frames.count_between(2.5, 9.25, 1.0 / 120.0);
            assert_eq!(want, 405);
            assert!(got.times.len().abs_diff(want) <= 1, "{} frames", got.times.len());
            // Evenly spaced, starting at 0: the join doesn't stutter.
            for w in got.times.windows(2) {
                assert!((w[1] - w[0] - 1.0 / 60.0).abs() < 0.002, "gap {:.4} at {:.3}", w[1] - w[0], w[0]);
            }
            let info = probe(&out).unwrap();
            assert_eq!(info.tracks, ["System", "Discord"]);
            assert!((info.duration - 6.75).abs() < 0.1, "{}", info.duration);
            // Decodes without errors.
            let check = ffmpeg().args(["-v", "error", "-i"]).arg(&out).args(["-f", "null", "-"]).output().unwrap();
            assert!(check.stderr.is_empty(), "{}", String::from_utf8_lossy(&check.stderr));
        }
        // Starting exactly on a keyframe: nothing to re-encode.
        assert!(quick_trim(&src, &out, 3.0, 5.0, None, Encoder::X264, Quality::High, &|_| {}).unwrap().is_ok());
        assert!(VideoFrames::scan(&out).unwrap().times.len().abs_diff(120) <= 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A clip whose codec setup the encoder can't match is re-encoded whole,
    /// with the same result.
    #[test]
    fn falls_back_to_a_full_re_encode() {
        let dir = scratch("full");
        let Some(src) = test_clip(&dir, Encoder::X264) else {
            assert!(std::env::var_os("RAVEN_REQUIRE_FFMPEG").is_none() && !available(),
                "FFmpeg x264 fixture creation failed");
            println!("no ffmpeg with x264 here; skipped");
            return;
        };
        // Different quality → different x264 settings in the setup? Not
        // necessarily, so force a mismatch with a different profile instead.
        let other = dir.join("baseline.mp4");
        let made = ffmpeg()
            .args(["-loglevel", "error", "-i"])
            .arg(&src)
            .args(["-map", "0", "-c:v", "libx264", "-profile:v", "baseline", "-g", "60", "-c:a", "copy"])
            .arg(&other)
            .output()
            .unwrap();
        assert!(made.status.success());
        let out = dir.join("out.mp4");
        let r = quick_trim(&other, &out, 2.5, 9.25, None, Encoder::X264, Quality::High, &|_| {}).unwrap();
        assert!(r.is_err(), "the setups differ, so it can't be quick");
        let seen = std::cell::RefCell::new(Vec::new());
        export(&other, &out, Some((2.5, 9.25)), None, Encoder::X264, Quality::High, &|f| seen.borrow_mut().push(f)).unwrap();
        let seen = seen.into_inner();
        assert!(VideoFrames::scan(&out).unwrap().times.len().abs_diff(405) <= 1);
        assert!(seen.iter().any(|f| *f > 0.5), "progress was reported: {seen:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Trims a real clip (`RAVEN_TEST_CLIP`) with this PC's encoder into
    /// `RAVEN_TEST_OUT` and checks the frames. Only when asked.
    #[test]
    #[ignore]
    fn trims_a_real_clip() {
        let src = PathBuf::from(std::env::var("RAVEN_TEST_CLIP").expect("RAVEN_TEST_CLIP"));
        let out = PathBuf::from(std::env::var("RAVEN_TEST_OUT").expect("RAVEN_TEST_OUT"));
        let encoder = resolve_encoder(EncoderChoice::Auto);
        let frames = VideoFrames::scan(&src).unwrap();
        let at = |name: &str, or: f64| std::env::var(name).map_or(or, |v| v.parse().unwrap());
        let start = at("RAVEN_TEST_START", 10.3);
        let end = at("RAVEN_TEST_END", frames.times.last().unwrap() - 4.9);
        let t = std::time::Instant::now();
        export(&src, &out, Some((start, end)), None, encoder, Quality::High, &|p| println!("progress {p:.2}")).unwrap();
        println!("{encoder:?}: {:.1} s for {:.1} s of clip", t.elapsed().as_secs_f64(), end - start);
        let got = VideoFrames::scan(&out).unwrap();
        let want = frames.count_between(start, end, 1.0 / 120.0);
        println!("frames: {} (source has {want} in the range)", got.times.len());
        assert!(got.times.len().abs_diff(want) <= 3, "the frame on screen at the start may come along");
        let check = ffmpeg().args(["-v", "error", "-i"]).arg(&out).args(["-f", "null", "-"]).output().unwrap();
        assert!(check.stderr.is_empty(), "{}", String::from_utf8_lossy(&check.stderr));
        let info = probe(&out).unwrap();
        println!("tracks: {:?}, {:.2} s", info.tracks, info.duration);
        assert!((info.duration - (end - start)).abs() < 0.2, "{} s", info.duration);
    }
}
