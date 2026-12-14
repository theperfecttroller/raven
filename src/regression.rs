//! End-to-end checks with a disposable library and synthetic media.
use crate::config::Settings;
use crate::ffmpeg::{self, ClipTrack};
use crate::library::{Library, NewLinkedClip, Upload};
use crate::monitors::Monitor;
use crate::recorder::build_clip;
use parking_lot::Mutex;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

fn media_available() -> bool {
    let ok = ffmpeg::available();
    assert!(ok || std::env::var_os("RAVEN_REQUIRE_FFMPEG").is_none(), "Install FFmpeg for media tests");
    ok
}

fn link() -> Upload {
    Upload { url: "https://example.invalid/one".into(), id: "mock".into(), delete_token: String::new(), expires_at: Upload::KEPT }
}

fn linked(lib: &mut Library, root: &Path) -> (PathBuf, i64) {
    let path = root.join("original.mp4");
    fs::write(&path, b"external").unwrap();
    let rows = lib.add_linked(&[NewLinkedClip {
        path: path.clone(), title: "Original".into(), created_at: 1, duration: 2.0, size: 8,
        app: "Desktop".into(), source: "Medal".into(), favorite: false, albums: Vec::new(),
    }]).unwrap();
    (path, rows[0].0)
}

#[test]
fn linked_trash_and_purge_leave_the_original_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lib = Library::in_memory();
    let (path, id) = linked(&mut lib, tmp.path());
    let trash = tmp.path().join(".trash");
    lib.trash_clips(&[id], &trash).unwrap();
    assert!(path.exists());
    assert_eq!(lib.total_size(), (0, 8));
    assert_eq!(lib.cleanup(0.0).removed, 0);
    assert!(!lib.uninstall_files(true).unwrap().contains(&path));
    assert_eq!(lib.purge_clips(&[id]).unwrap(), 1);
    assert_eq!(fs::read(&path).unwrap(), b"external");
    let (_, next) = linked(&mut lib, tmp.path());
    assert!(next > id);
    assert!(lib.finish_upload(id, 0, &link()).is_err());
    assert!(lib.clip(next).unwrap().upload.is_none());
}

fn segments(dir: &Path, seconds: u32, color: &str) {
    fs::create_dir_all(dir).unwrap();
    let status = ffmpeg::ffmpeg()
        .args(["-v", "error", "-f", "lavfi", "-i", &format!("color={color}:size=160x90:rate=30:duration={seconds}")])
        .args(["-f", "lavfi", "-i", &format!("sine=frequency=900:sample_rate=48000:duration={seconds}")])
        .args(["-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-bf", "0", "-g", "30", "-c:a", "aac"])
        .args(["-f", "segment", "-segment_time", "2", "-segment_format", "mpegts", "-reset_timestamps", "1"])
        .args(["-segment_format_options", ffmpeg::SEGMENT_OPTIONS, "-segment_list_size", "20"])
        .arg("-segment_list").arg(dir.join(ffmpeg::SEGMENT_TIMES))
        .arg(dir.join("seg_%03d.ts")).status().unwrap();
    assert!(status.success());
}

fn screen(n: u32) -> Monitor {
    Monitor {
        adapter: 0, adapter_luid: 0, adapter_vendor: 0, output: n, wired_luid: 0, wired_output: n,
        device_name: format!("screen{n}"), friendly_name: format!("screen{n}"), rect: Default::default(),
        primary: n == 0, hmonitor: 0,
    }
}

#[test]
fn graphics_scaling_keeps_the_full_frame_and_can_fall_back() {
    use crate::config::Resolution;
    use crate::monitors::CaptureGpu;
    use ffmpeg::{Capture, Encoder};
    let gpu = CaptureGpu { adapter: 0, output: 0, vendor: 0 };
    let mut monitor = screen(0);
    monitor.rect.right = 1920;
    monitor.rect.bottom = 1080;
    let graph = |resolution, encoder, capture, allow| {
        let settings = Settings { resolution, ..Default::default() };
        let (args, scaled) = ffmpeg::capture_video_args(&settings, encoder, &monitor, gpu, capture, allow);
        let filter = args.windows(2).find(|pair| pair[0] == "-filter_complex").unwrap()[1].clone();
        assert_eq!(scaled, filter.contains("resize_mode=scale"));
        filter
    };
    for encoder in [Encoder::Nvenc, Encoder::MediaFoundation] {
        let g = graph(Resolution::P720, encoder, Capture::Graphics, true);
        assert!(g.contains("width=1280:height=720:resize_mode=scale:scale_mode=bicubic,fps="));
        assert!(!g.contains("hwdownload"));
        let fallback = graph(Resolution::P720, encoder, Capture::Graphics, false);
        assert!(fallback.contains("hwdownload,format=bgra,scale=-2:720"));
        assert!(graph(Resolution::P720, encoder, Capture::Duplication, true).contains("hwdownload"));
        for size in [Resolution::Native, Resolution::P1080, Resolution::P1440] {
            let g = graph(size, encoder, Capture::Graphics, true);
            assert!(!g.contains("hwdownload") && !g.contains("resize_mode"));
        }
    }
    assert!(graph(Resolution::P720, Encoder::X264, Capture::Graphics, true).contains("hwdownload"));
}

#[test]
fn simultaneous_screens_keep_separate_files_and_correct_duration() {
    if !media_available() { return; }
    let root = tempfile::Builder::new().prefix("Raven's clips ").tempdir_in(".").unwrap();
    let relative = PathBuf::from(root.path().file_name().unwrap());
    let settings = Settings { clips_dir: relative.clone(), ..Default::default() };
    let lib = Arc::new(Mutex::new(Library::in_memory()));
    let dirs = [relative.join("red"), relative.join("blue")];
    segments(&dirs[0], 10, "red");
    segments(&dirs[1], 10, "blue");
    let barrier = std::sync::Barrier::new(2);
    let pressed = SystemTime::now();
    let save = |n: usize| {
        let tracks = [ClipTrack { index: 0, name: "System".into(), late: false }];
        barrier.wait();
        build_clip(&dirs[n], &settings, 5, &tracks, "Desktop", &screen(n as u32), &lib, pressed, Duration::ZERO).unwrap()
    };
    let ids = std::thread::scope(|s| {
        let a = s.spawn(|| save(0));
        let b = s.spawn(|| save(1));
        [a.join().unwrap(), b.join().unwrap()]
    });
    let lib = lib.lock();
    assert_eq!(lib.clips().len(), 2);
    for (n, id) in ids.into_iter().enumerate() {
        let c = lib.clip(id).unwrap();
        assert!(c.path.is_absolute());
        assert_eq!(c.monitor, screen(n as u32).friendly_name);
        assert!((c.duration - 5.0).abs() < 0.15, "got {} s", c.duration);
        let actual = ffmpeg::probe(&c.path).unwrap();
        assert_eq!(actual.tracks, ["System"]);
        assert_eq!(c.duration, actual.duration);
        let out = ffmpeg::ffmpeg().args(["-v", "error", "-i"]).arg(&c.path)
            .args(["-frames:v", "1", "-pix_fmt", "rgb24", "-f", "rawvideo", "-"]).output().unwrap();
        assert!(out.status.success() && out.stdout.len() >= 3);
        assert!(out.stdout[n * 2] > 200, "wrong screen content");
    }
}

#[test]
#[ignore = "synthetic save benchmark"]
fn save_cost() {
    if !media_available() { return; }
    let root = tempfile::tempdir().unwrap();
    let settings = Settings { clips_dir: root.path().to_owned(), ..Default::default() };
    let lib = Arc::new(Mutex::new(Library::in_memory()));
    let dir = root.path().join("segments");
    segments(&dir, 35, "blue");
    let pressed = fs::metadata(dir.join("seg_017.ts")).unwrap().modified().unwrap() - Duration::from_millis(600);
    let tracks = [ClipTrack { index: 0, name: "System".into(), late: true }];
    for count in [1, 2, 1, 2, 1, 2] {
        let save = |i| build_clip(&dir, &settings, 30, &tracks, "Desktop", &screen(i), &lib, pressed,
            Duration::from_millis(400)).unwrap();
        let start = std::time::Instant::now();
        std::thread::scope(|s| {
            for i in 0..count { let save = &save; s.spawn(move || save(i)); }
        });
        println!("{count} screen save: {:?}", start.elapsed());
    }
}

#[test]
fn replay_lengths_survive_a_partial_final_segment() {
    if !media_available() { return; }
    let root = tempfile::tempdir().unwrap();
    let settings = Settings { clips_dir: root.path().to_owned(), ..Default::default() };
    let lib = Arc::new(Mutex::new(Library::in_memory()));
    let dir = root.path().join("segments");
    segments(&dir, 35, "blue");
    let last_write = fs::metadata(dir.join("seg_017.ts")).unwrap().modified().unwrap();
    let tracks = [ClipTrack { index: 0, name: "System".into(), late: true }];
    for (secs, tail_ms) in [(15, 600), (30, 1100)] {
        let pressed = last_write - Duration::from_millis(tail_ms);
        let id = build_clip(&dir, &settings, secs, &tracks, "Desktop", &screen(0), &lib, pressed,
            Duration::from_millis(400)).unwrap();
        let clip = lib.lock().clip(id).unwrap();
        assert!((clip.duration - secs as f64).abs() < 0.15, "got {} s for {secs}", clip.duration);
        let pcm = ffmpeg::ffmpeg().args(["-v", "error", "-i"]).arg(&clip.path)
            .args(["-map", "0:a:0", "-ac", "1", "-ar", "48000", "-f", "s16le", "-"]).output().unwrap();
        let audio = pcm.stdout.len() as f64 / 96000.0;
        assert!(pcm.status.success() && (audio - secs as f64).abs() < 0.15, "audio {audio} s for {secs}");
    }
}

#[test]
fn replay_segments_open_independently_and_short_saves_keep_their_length() {
    if !media_available() { return; }
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("segments");
    segments(&dir, 7, "blue");
    for i in 0..4 {
        let segment = dir.join(format!("seg_{i:03}.ts"));
        let probe = ffmpeg::probe(&segment).unwrap();
        assert_eq!((probe.width, probe.height), (160, 90));
        assert_eq!(probe.tracks.len(), 1);
        let status = ffmpeg::ffmpeg().args(["-v", "error", "-xerror", "-i"]).arg(segment)
            .args(["-map", "0", "-f", "null", "-"]).status().unwrap();
        assert!(status.success());
    }
    let settings = Settings { clips_dir: root.path().to_owned(), ..Default::default() };
    let lib = Arc::new(Mutex::new(Library::in_memory()));
    let id = build_clip(&dir, &settings, 30, &[], "Desktop", &screen(0), &lib,
        SystemTime::now(), Duration::ZERO).unwrap();
    let clip = lib.lock().clip(id).unwrap();
    assert_eq!(clip.duration, ffmpeg::probe(&clip.path).unwrap().duration);
    assert!((clip.duration - 7.).abs() < 0.15);
}

#[test]
fn delayed_audio_reaches_across_segment_boundary() {
    if !media_available() { return; }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    segments(root, 6, "red");
    let parts: Vec<_> = (0..3).map(|i| root.join(format!("seg_{i:03}.ts"))).collect();
    let out = root.join("clip.mp4");
    let tracks = [ClipTrack { index: 0, name: "System".into(), late: true }];
    ffmpeg::concat_segments(&parts, &out, &tracks, 2, Some(3.3), Some(1.7), Duration::from_millis(400)).unwrap();
    let pcm = ffmpeg::ffmpeg().args(["-v", "error", "-i"]).arg(&out)
        .args(["-map", "0:a:0", "-ac", "1", "-ar", "48000", "-f", "s16le", "-"]).output().unwrap();
    let seconds = pcm.stdout.len() as f64 / 96000.0;
    assert!(pcm.status.success() && (3.85..4.1).contains(&seconds), "{seconds} s");
}

#[test]
fn editing_archives_both_existing_and_late_links() {
    if !media_available() { return; }
    let tmp = tempfile::tempdir().unwrap();
    segments(tmp.path(), 2, "blue");
    let path = tmp.path().join("seg_000.ts");
    let mut lib = Library::in_memory();
    let id = lib.add_clip(&path, "A", "B").unwrap();
    assert!(lib.finish_upload(id, 0, &link()).unwrap());
    lib.refresh_clip(id).unwrap();
    let old = link();
    let late = Upload { url: "https://example.invalid/late".into(), ..link() };
    assert!(!lib.finish_upload(id, 0, &late).unwrap());
    let c = lib.clip(id).unwrap();
    assert!(c.upload.is_none());
    assert_eq!(c.earlier_uploads.len(), 2);
    let new = Upload { url: "https://example.invalid/new".into(), ..link() };
    assert!(lib.finish_upload(id, c.revision, &new).unwrap());
    lib.update_upload(id, &old.url, None).unwrap();
    let c = lib.clip(id).unwrap();
    assert_eq!(c.upload, Some(new));
    assert_eq!(c.earlier_uploads, [late]);
}
