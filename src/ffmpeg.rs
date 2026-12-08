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
use crate::monitors::Monitor;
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
                vec!["-c:v", "h264_nvenc", "-preset", "p4", "-rc", "vbr", "-cq", cq, "-b:v", "0"]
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
                vec!["-c:v", "libx264", "-preset", "veryfast", "-crf", crf]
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

/// Video filter + encoder args for the live capture of one monitor.
pub fn capture_video_args(settings: &Settings, encoder: Encoder, monitor: &Monitor, capture: Capture) -> Vec<String> {
    let fps = settings.fps;
    let mouse = if settings.draw_mouse { 1 } else { 0 };
    let mut graph = match capture {
        Capture::Duplication => format!("ddagrab=output_idx={}:framerate={fps}:draw_mouse={mouse}", monitor.output),
        // Graphics Capture only delivers a frame when the screen changes; the
        // fps filter makes the rate constant like ddagrab's, so keyframes and
        // segments stay evenly spaced in time.
        Capture::Graphics => format!(
            "gfxcapture=hmonitor={}:max_framerate={fps}:capture_cursor={mouse},fps={fps}",
            monitor.hmonitor
        ),
    };
    let adapter = monitor.adapter;
    let monitor_height = monitor.height();
    // At native resolution the GPU encoders take ddagrab's D3D11 textures
    // directly (colour conversion happens on the GPU), which costs ~5% of a
    // core instead of ~150%. Downscaling has to go through the CPU because
    // scale_d3d11 can't allocate its textures on many drivers; x264 always
    // needs CPU frames.
    let target_h = settings.resolution.height().filter(|h| (*h as i64) < monitor_height as i64);
    let needs_cpu_frames = encoder == Encoder::X264 || target_h.is_some();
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
        format!("d3d11va=dx:{adapter}"),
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
    a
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

/// Join replay-buffer segments into a clip, up to `outpoint` (seconds into
/// the last segment). Tracks marked late are moved `late_by` earlier to line
/// up with the video. (The buffer keeps them late rather than recording the
/// video late: ffmpeg pauses a live source that runs ahead of the others,
/// which made the screen capture drop frames.)
pub fn concat_segments(segments: &[PathBuf], out: &Path, tracks: &[ClipTrack], outpoint: Option<f64>, late_by: Duration) -> Result<()> {
    let list = |outpoint: Option<f64>| {
        let mut list = String::new();
        for s in segments {
            let p = s.to_string_lossy().replace('\\', "/").replace('\'', "'\\''");
            list.push_str(&format!("file '{p}'\n"));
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
    std::fs::write(&list_path, list(outpoint))?;
    let mut c = ffmpeg();
    c.args(["-loglevel", "error"]);
    if shift {
        // The video and microphone go `d` later; the late tracks' list runs
        // `d` longer, to the same moment.
        std::fs::write(&late_path, list(outpoint.map(|t| t + d)))?;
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
/// - `range`: frame-accurate trim (re-encodes the video); `None` copies the
///   video untouched.
/// - `mix`: per-track volumes (re-encodes the audio, keeping every track
///   separate and named); `None` copies the audio untouched.
pub fn export(
    input: &Path,
    out: &Path,
    range: Option<(f64, f64)>,
    mix: Option<&[TrackMix]>,
    encoder: Encoder,
    quality: Quality,
) -> Result<()> {
    let fps = 60;
    let mut c = ffmpeg();
    c.args(["-loglevel", "error"]);
    if let Some((start, end)) = range {
        c.args(["-ss", &format!("{start:.3}"), "-to", &format!("{end:.3}")]);
    }
    c.arg("-i").arg(input).args(["-map", "0:v:0"]);
    if range.is_some() {
        c.args(["-pix_fmt", "nv12"]).args(encoder.args(quality, fps)).args(["-bsf:v", BT709_TAGS]);
    } else {
        c.args(["-c:v", "copy"]);
    }
    match mix {
        Some(tracks) if !tracks.is_empty() => {
            let graph: Vec<String> =
                tracks.iter().enumerate().map(|(i, t)| format!("[0:a:{i}]volume={:.3}[a{i}]", t.volume)).collect();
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
            c.args(["-map", "0:a?", "-c:a", "copy"]);
        }
    }
    c.args(["-map_metadata", "0", "-movflags", "+faststart"]).arg(out);
    let output = c.stdout(Stdio::null()).stderr(Stdio::piped()).output().context("run ffmpeg")?;
    if !output.status.success() {
        bail!("ffmpeg failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    Ok(())
}
