//! Windows shell helpers: Recycle Bin, Explorer, autostart, single instance.

use anyhow::{Result, bail};
use std::path::Path;

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{CreateEventW, CreateMutexW, OpenEventW, EVENT_MODIFY_STATE, SetEvent, WaitForSingleObject, INFINITE};
use windows::Win32::UI::Shell::{FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW, SHFileOperationW};
use windows::core::{HSTRING, PCWSTR, w};

/// Move a file to the Recycle Bin.
pub fn recycle(path: &Path) -> Result<()> {
    recycle_many(&[path])
}

/// Move several files to the Recycle Bin in one shell operation.
pub fn recycle_many(paths: &[&Path]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    // A NUL-separated list ending in a double NUL.
    let mut from: Vec<u16> = Vec::new();
    for p in paths {
        from.extend(p.as_os_str().to_string_lossy().encode_utf16());
        from.push(0);
    }
    from.push(0);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 {
        bail!("Couldn't move the file to the Recycle Bin (code {rc})");
    }
    Ok(())
}

/// Mark a file or folder hidden in Explorer.
pub fn hide(path: &Path) {
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, GetFileAttributesW, INVALID_FILE_ATTRIBUTES, SetFileAttributesW, FILE_FLAGS_AND_ATTRIBUTES};
    let p = HSTRING::from(path.as_os_str());
    unsafe {
        let attrs = GetFileAttributesW(&p);
        if attrs != INVALID_FILE_ATTRIBUTES && attrs & FILE_ATTRIBUTE_HIDDEN.0 == 0 {
            let _ = SetFileAttributesW(&p, FILE_FLAGS_AND_ATTRIBUTES(attrs | FILE_ATTRIBUTE_HIDDEN.0));
        }
    }
}

pub fn reveal_in_explorer(path: &Path) {
    let _ = std::process::Command::new("explorer.exe")
        .arg(format!("/select,{}", path.display()))
        .spawn();
}

pub fn open_folder(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
}

/// Open a web address in the default browser.
pub fn open_url(url: &str) {
    let _ = std::process::Command::new("rundll32.exe").args(["url.dll,FileProtocolHandler", url]).spawn();
}

pub fn open_default(path: &Path) {
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", ""])
        .arg(path)
        .spawn();
}

const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const VALUE: PCWSTR = w!("Raven");

/// Add or remove Raven from HKCU\...\Run.
pub fn set_autostart(enabled: bool) -> Result<()> {
    unsafe {
        let mut key = HKEY::default();
        RegCreateKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, None, REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut key, None)
            .ok()?;
        let result = if enabled {
            let exe = std::env::current_exe()?;
            let cmd = format!("\"{}\" --minimized", exe.display());
            let data: Vec<u16> = cmd.encode_utf16().chain([0]).collect();
            let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
            RegSetValueExW(key, VALUE, None, REG_SZ, Some(bytes)).ok()
        } else {
            let rc = RegDeleteValueW(key, VALUE);
            if rc.is_ok() || rc == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND { Ok(()) } else { rc.ok() }
        };
        let _ = RegCloseKey(key);
        result?;
    }
    Ok(())
}

/// Windows' per-app GPU choices (Settings → System → Display → Graphics):
/// value name = full exe path, data like "GpuPreference=1;" (1 = power saving,
/// 2 = high performance), sometimes with other "Name=value;" entries.
const GPU_PREFS_KEY: PCWSTR = w!(r"Software\Microsoft\DirectX\UserGpuPreferences");

fn gpu_preferences(exe: &Path) -> Option<String> {
    let name = HSTRING::from(exe.as_os_str());
    let mut buf = vec![0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            GPU_PREFS_KEY,
            &name,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if rc.is_err() {
        return None;
    }
    let len = (size as usize / 2).saturating_sub(1).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// `current` with its GpuPreference set to power saving, keeping any other entries.
fn with_power_saving(current: &str) -> String {
    let mut out: String = current
        .split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty() && !p.to_ascii_lowercase().starts_with("gpupreference="))
        .map(|p| format!("{p};"))
        .collect();
    out.push_str("GpuPreference=1;");
    out
}

/// Ask Windows to run `exe` on the power-saving GPU, as if chosen in Settings →
/// Display → Graphics. On laptops with two GPUs the screen is wired to that
/// one, and Desktop Duplication only works for programs running on it.
/// Returns whether anything changed (false: it was already set).
pub fn prefer_power_saving_gpu(exe: &Path) -> Result<bool> {
    if !exe.is_absolute() {
        bail!("ffmpeg is found through PATH, so its GPU can't be chosen");
    }
    let current = gpu_preferences(exe).unwrap_or_default();
    let wanted = with_power_saving(&current);
    if current.replace(' ', "").to_ascii_lowercase().contains("gpupreference=1;") {
        return Ok(false);
    }
    unsafe {
        let mut key = HKEY::default();
        RegCreateKeyExW(HKEY_CURRENT_USER, GPU_PREFS_KEY, None, None, REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut key, None)
            .ok()?;
        let data: Vec<u16> = wanted.encode_utf16().chain([0]).collect();
        let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
        let result = RegSetValueExW(key, &HSTRING::from(exe.as_os_str()), None, REG_SZ, Some(bytes)).ok();
        let _ = RegCloseKey(key);
        result?;
    }
    Ok(true)
}

/// Forget Windows' GPU choice for `exe` (on uninstall, when the file goes too).
pub fn forget_gpu_preference(exe: &Path) {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, GPU_PREFS_KEY, None, KEY_SET_VALUE, &mut key).is_ok() {
            let _ = RegDeleteValueW(key, &HSTRING::from(exe.as_os_str()));
            let _ = RegCloseKey(key);
        }
    }
}

/// Names of the one-Raven-at-a-time lock and the "show yourself" signal. A
/// copy with its own data folder (`RAVEN_DATA_DIR`, for testing) gets its own
/// names, so it can run next to the real Raven.
fn instance_name(what: &str) -> String {
    match std::env::var_os("RAVEN_DATA_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            dir.hash(&mut h);
            format!(r"Local\RavenClipper.{what}.{:x}", h.finish())
        }
        None => format!(r"Local\RavenClipper.{what}"),
    }
}

/// Returns `false` if another Raven is already running (and asks it to show
/// its window).
pub fn claim_single_instance(wait: std::time::Duration) -> bool {
    // After an update the new copy starts while the old one is still quitting,
    // so it waits up to `wait` for the old one to let go.
    let deadline = std::time::Instant::now() + wait;
    unsafe {
        loop {
            let mutex = CreateMutexW(None, true, &HSTRING::from(instance_name("Instance")));
            if GetLastError() != ERROR_ALREADY_EXISTS {
                // Leak the mutex handle on purpose: it must live as long as the process.
                std::mem::forget(mutex);
                return true;
            }
            if let Ok(h) = mutex {
                let _ = windows::Win32::Foundation::CloseHandle(h);
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if let Ok(ev) = OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(instance_name("Show"))) {
            let _ = SetEvent(ev);
        }
        false
    }
}

/// Call `f` whenever a second launch asks us to show the window.
pub fn on_show_request(f: impl Fn() + Send + 'static) {
    std::thread::spawn(move || unsafe {
        let Ok(ev) = CreateEventW(None, false, false, &HSTRING::from(instance_name("Show"))) else { return };
        let ev: HANDLE = ev;
        loop {
            WaitForSingleObject(ev, INFINITE);
            f();
        }
    });
}

/// The default clip sound, built into the exe (16-bit PCM WAV).
static DEFAULT_CLIP_SOUND: &[u8] = include_bytes!("../assets/clip-sound.wav");

/// The clip sound: the user's own (as WAV bytes) or the built-in one, at the
/// chosen volume.
struct ClipSound {
    custom: Option<Vec<u8>>,
    /// Percent; 100 plays the sound as it is.
    volume: u32,
    /// What's played: the sound with the volume applied.
    ready: Vec<u8>,
}

impl ClipSound {
    fn rebuild(&mut self) {
        let source = self.custom.as_deref().unwrap_or(DEFAULT_CLIP_SOUND);
        // Stop anything still playing from the old buffer before letting it
        // go (PlaySound reads it while it plays).
        unsafe {
            let _ = windows::Win32::Media::Audio::PlaySoundW(PCWSTR::null(), None, windows::Win32::Media::Audio::SND_FLAGS(0));
        }
        self.ready = with_volume(source, self.volume);
    }
}

static CLIP_SOUND: parking_lot::Mutex<ClipSound> =
    parking_lot::Mutex::new(ClipSound { custom: None, volume: 100, ready: Vec::new() });

/// Longest custom sound kept, in seconds (someone will pick a whole song).
const MAX_CLIP_SOUND_SECS: u32 = 10;

/// Loudest clip sound volume, in percent.
pub const MAX_CLIP_SOUND_VOLUME: u32 = 300;

/// Use `source` (any audio file ffmpeg can read) as the clip sound, or the
/// built-in one for `None`. The file is converted to WAV once and cached in
/// Raven's data folder; `reconvert` forces that (a newly picked file).
pub fn set_clip_sound(source: Option<&Path>, reconvert: bool) -> Result<()> {
    let bytes = match source {
        None => None,
        Some(src) => {
            let cached = crate::paths::data_dir().join("clip-sound.wav");
            if reconvert || !cached.exists() {
                let tmp = cached.with_extension("tmp.wav");
                let out = crate::ffmpeg::ffmpeg()
                    .args(["-loglevel", "error", "-y", "-i"])
                    .arg(src)
                    .args(["-vn", "-map_metadata", "-1", "-t", &MAX_CLIP_SOUND_SECS.to_string()])
                    .args(["-c:a", "pcm_s16le", "-ar", "44100", "-ac", "2"])
                    .arg(&tmp)
                    .output()?;
                if !out.status.success() {
                    let _ = std::fs::remove_file(&tmp);
                    bail!("Couldn't read that file as audio.");
                }
                std::fs::rename(&tmp, &cached)?;
            }
            Some(std::fs::read(&cached)?)
        }
    };
    let mut sound = CLIP_SOUND.lock();
    sound.custom = bytes;
    sound.rebuild();
    Ok(())
}

/// Play the clip sound at `percent` of its own loudness (up to
/// [`MAX_CLIP_SOUND_VOLUME`]), so it can be heard even with Windows turned down.
pub fn set_clip_sound_volume(percent: u32) {
    let mut sound = CLIP_SOUND.lock();
    let percent = percent.min(MAX_CLIP_SOUND_VOLUME);
    if sound.volume != percent || sound.ready.is_empty() {
        sound.volume = percent;
        sound.rebuild();
    }
}

/// `wav` (16-bit PCM) with its samples scaled to `percent`. Above 100% the
/// peaks are rounded off rather than clipped hard. Anything that isn't
/// 16-bit PCM comes back unchanged.
fn with_volume(wav: &[u8], percent: u32) -> Vec<u8> {
    let mut out = wav.to_vec();
    if percent == 100 {
        return out;
    }
    let Some(data) = pcm16_data(wav) else { return out };
    let gain = percent as f32 / 100.0;
    // Below the knee the gain is exact; above it, peaks bend smoothly
    // towards full scale.
    const KNEE: f32 = 0.7;
    for s in out[data].chunks_exact_mut(2) {
        let x = i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0 * gain;
        let a = x.abs();
        let y = if a <= KNEE { a } else { KNEE + (1.0 - KNEE) * ((a - KNEE) / (1.0 - KNEE)).tanh() };
        let v = (y.copysign(x) * 32767.0).round() as i16;
        s.copy_from_slice(&v.to_le_bytes());
    }
    out
}

/// Byte range of the samples in a 16-bit PCM WAV, or `None` for any other kind.
fn pcm16_data(wav: &[u8]) -> Option<std::ops::Range<usize>> {
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return None;
    }
    let mut at = 12;
    let mut pcm16 = false;
    while at + 8 <= wav.len() {
        let id = &wav[at..at + 4];
        let len = u32::from_le_bytes(wav[at + 4..at + 8].try_into().ok()?) as usize;
        let body = at + 8;
        let end = body.checked_add(len)?.min(wav.len());
        if id == b"fmt " && end - body >= 16 {
            let format = u16::from_le_bytes([wav[body], wav[body + 1]]);
            let bits = u16::from_le_bytes([wav[body + 14], wav[body + 15]]);
            pcm16 = format == 1 && bits == 16;
        } else if id == b"data" {
            return pcm16.then_some(body..body + (end - body) / 2 * 2);
        }
        at = body + len + (len & 1);
    }
    None
}

/// Play the clip sound without waiting for it to finish.
pub fn play_clip_sound() {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    let (played, volume) = {
        let mut sound = CLIP_SOUND.lock();
        if sound.ready.is_empty() {
            sound.rebuild();
        }
        // With SND_MEMORY the "name" is a pointer to the WAV bytes. They stay
        // put until the sound is changed, which stops playback first.
        let played =
            unsafe { PlaySoundW(PCWSTR(sound.ready.as_ptr().cast()), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT) };
        (played, sound.volume)
    };
    let failed = (!played.as_bool()).then(windows::core::Error::from_win32);
    // Where the sound went and how loud, in the log, so "I can't hear it"
    // can be answered from there. Off the calling thread: it asks Windows'
    // audio service, which can take a moment.
    std::thread::spawn(move || {
        let mut line = match &failed {
            Some(e) => format!("clip sound: Windows couldn't play it ({e})"),
            None => "clip sound: played".to_string(),
        };
        line.push_str(&format!(" at {volume}%; {}", sound_output_report()));
        // Only when something changed, not on every clip.
        static LAST: parking_lot::Mutex<String> = parking_lot::Mutex::new(String::new());
        let mut last = LAST.lock();
        if *last != line {
            crate::paths::log(&line);
            *last = line;
        }
    });
}

/// The default output device and the volumes that decide whether the clip
/// sound can be heard: the device's own, and Raven's in the Volume mixer.
fn sound_output_report() -> String {
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{
        IAudioSessionManager, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
    };
    use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};

    let percent = |v: f32| (v * 100.0).round() as i32;
    let name = {
        use cpal::traits::{DeviceTrait, HostTrait};
        cpal::default_host().default_output_device().and_then(|d| d.description().ok().map(|n| n.name().to_string()))
    };
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let device = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .and_then(|e| e.GetDefaultAudioEndpoint(eRender, eConsole));
        let device = match device {
            Ok(d) => d,
            Err(e) => return format!("no default output device ({e})"),
        };
        let mut out = format!("output \"{}\"", name.as_deref().unwrap_or("unknown"));
        match device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
            Ok(v) => {
                let level = v.GetMasterVolumeLevelScalar().map(percent).unwrap_or(-1);
                let muted = v.GetMute().map(|m| m.as_bool()).unwrap_or(false);
                out.push_str(&format!(", device volume {level}%{}", if muted { " (MUTED)" } else { "" }));
            }
            Err(e) => out.push_str(&format!(", device volume unknown ({e})")),
        }
        // Raven's own slider in Windows' Volume mixer (its default session).
        let session = device
            .Activate::<IAudioSessionManager>(CLSCTX_ALL, None)
            .and_then(|m| m.GetSimpleAudioVolume(None, false.into()));
        match session {
            Ok(v) => {
                let level = v.GetMasterVolume().map(percent).unwrap_or(-1);
                let muted = v.GetMute().map(|m| m.as_bool()).unwrap_or(false);
                out.push_str(&format!(", Raven in the Volume mixer {level}%{}", if muted { " (MUTED)" } else { "" }));
            }
            Err(e) => out.push_str(&format!(", Raven's mixer volume unknown ({e})")),
        }
        out
    }
}

/// Remove Raven from this PC. Call right before quitting.
///
/// Now: turns off autostart and, if `clip_files` is given, deletes those
/// clips (only files Raven saved, never anything else in the folder) and
/// any folders that leaves empty under `clips_dir`.
///
/// After Raven exits, a hidden PowerShell deletes Raven's data folder
/// (settings, library, thumbnails, log), the replay buffer and trash in
/// `clips_dir`, and `raven.exe` plus the ffmpeg files next to it. Folders are
/// only removed once empty, so nothing else in them is touched.
pub fn uninstall(clips_dir: &Path, clip_files: Option<&[std::path::PathBuf]>) -> Result<()> {
    let _ = set_autostart(false);
    // The clips folder itself goes only if the clips are being deleted and it
    // isn't one of Windows' own folders (someone may have picked Videos).
    let special = [dirs::home_dir(), dirs::video_dir(), dirs::desktop_dir(), dirs::document_dir(), dirs::download_dir(), dirs::picture_dir()];
    let remove_clips_dir = clip_files.is_some()
        && clips_dir.components().count() > 2
        && !special.iter().flatten().any(|s| s == clips_dir);
    if let Some(files) = clip_files {
        for f in files {
            let _ = std::fs::remove_file(f);
            // Remove the game folder (and so on up) once it's empty.
            let mut dir = f.parent();
            while let Some(d) = dir {
                let inside = d.starts_with(clips_dir) && (d != clips_dir || remove_clips_dir);
                if !inside || std::fs::remove_dir(d).is_err() {
                    break;
                }
                dir = d.parent();
            }
        }
    }

    let exe = std::env::current_exe()?;
    let exe_dir = crate::paths::exe_dir();
    let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', "''"));
    let mut files = vec![exe.clone()];
    for name in ["ffmpeg.exe", "ffprobe.exe"] {
        files.push(exe_dir.join(name));
        files.push(exe_dir.join("bin").join(name));
    }
    // The power-saving GPU choice Raven may have made for its ffmpeg.
    forget_gpu_preference(&exe_dir.join("ffmpeg.exe"));
    forget_gpu_preference(&exe_dir.join("bin").join("ffmpeg.exe"));
    let script = format!(
        "Wait-Process -Id {pid} -Timeout 30 -ErrorAction SilentlyContinue\n\
         Start-Sleep -Milliseconds 500\n\
         Remove-Item -LiteralPath {data} -Recurse -Force -ErrorAction SilentlyContinue\n\
         Remove-Item -LiteralPath {buffer} -Recurse -Force -ErrorAction SilentlyContinue\n\
         Remove-Item -LiteralPath {trash} -Recurse -Force -ErrorAction SilentlyContinue\n\
         foreach ($f in @({files})) {{ Remove-Item -LiteralPath $f -Force -ErrorAction SilentlyContinue }}\n\
         foreach ($d in @({dirs})) {{ if ((Test-Path -LiteralPath $d) -and -not (Get-ChildItem -LiteralPath $d -Force)) {{ Remove-Item -LiteralPath $d -Force }} }}\n",
        pid = std::process::id(),
        data = q(&crate::paths::data_dir()),
        buffer = q(&crate::paths::buffer_dir(clips_dir)),
        trash = q(&crate::paths::trash_dir(clips_dir)),
        files = files.iter().map(|f| q(f)).collect::<Vec<_>>().join(","),
        dirs = [
            Some(exe_dir.join("bin")),
            (exe_dir.components().count() > 2 && !special.iter().flatten().any(|s| *s == exe_dir)).then(|| exe_dir.clone()),
            remove_clips_dir.then(|| clips_dir.to_path_buf()),
        ]
            .iter()
            .flatten()
            .map(|d| q(d))
            .collect::<Vec<_>>()
            .join(","),
    );
    // Run it from a file in %TEMP%; it logs what it did and deletes itself.
    let tmp = std::env::temp_dir();
    let script_path = tmp.join(format!("raven-uninstall-{}.ps1", std::process::id()));
    let log = tmp.join("raven-uninstall.log");
    let script = format!(
        "Start-Transcript -LiteralPath {log} -Force | Out-Null\n{script}Stop-Transcript | Out-Null\nRemove-Item -LiteralPath $PSCommandPath -Force\n",
        log = q(&log),
    );
    // UTF-8 with BOM so Windows PowerShell reads non-ASCII paths correctly.
    std::fs::write(&script_path, [&[0xEF, 0xBB, 0xBF][..], script.as_bytes()].concat())?;
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File"])
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW)
        // Not the exe's folder, or that folder stays "in use" and can't be removed.
        .current_dir(&tmp)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    /// Works with or without an output device (CI has none); prints what it found.
    #[test]
    fn reports_sound_output() {
        let report = super::sound_output_report();
        println!("{report}");
        assert!(report.starts_with("output ") || report.starts_with("no default output device"));
    }

    #[test]
    fn power_saving_keeps_other_entries() {
        use super::with_power_saving;
        assert_eq!(with_power_saving(""), "GpuPreference=1;");
        assert_eq!(with_power_saving("GpuPreference=2;"), "GpuPreference=1;");
        assert_eq!(with_power_saving("SwapEffectUpgradeEnable=1;GpuPreference=2;"), "SwapEffectUpgradeEnable=1;GpuPreference=1;");
    }

    /// Writes, reads and removes a GPU choice for a made-up exe path (touches
    /// only that one registry value).
    #[test]
    fn gpu_preference_round_trip() {
        let exe = std::path::Path::new(r"C:\RavenTest\does-not-exist\ffmpeg.exe");
        super::forget_gpu_preference(exe);
        assert!(super::prefer_power_saving_gpu(exe).unwrap(), "first call sets it");
        assert_eq!(super::gpu_preferences(exe).as_deref(), Some("GpuPreference=1;"));
        assert!(!super::prefer_power_saving_gpu(exe).unwrap(), "second call finds it set");
        super::forget_gpu_preference(exe);
        assert_eq!(super::gpu_preferences(exe), None);
        assert!(super::prefer_power_saving_gpu(std::path::Path::new("ffmpeg.exe")).is_err());
    }

    fn samples(wav: &[u8]) -> Vec<i16> {
        let data = super::pcm16_data(wav).expect("16-bit PCM");
        wav[data].chunks_exact(2).map(|s| i16::from_le_bytes([s[0], s[1]])).collect()
    }

    #[test]
    fn clip_sound_volume() {
        use super::{DEFAULT_CLIP_SOUND, with_volume};
        let original = samples(DEFAULT_CLIP_SOUND);
        assert!(!original.is_empty());
        let peak = |s: &[i16]| s.iter().map(|v| (*v as i32).abs()).max().unwrap();

        assert_eq!(with_volume(DEFAULT_CLIP_SOUND, 100), DEFAULT_CLIP_SOUND);
        assert!(samples(&with_volume(DEFAULT_CLIP_SOUND, 0)).iter().all(|v| *v == 0));
        let half = with_volume(DEFAULT_CLIP_SOUND, 50);
        assert_eq!(half.len(), DEFAULT_CLIP_SOUND.len());
        assert_eq!(&half[..44], &DEFAULT_CLIP_SOUND[..44], "header untouched");
        for (h, o) in samples(&half).iter().zip(&original) {
            assert!((*h as i32 - *o as i32 / 2).abs() <= 1, "{h} vs {o}");
        }
        // Louder, but rounded off below full scale instead of clipping.
        let loud = samples(&with_volume(DEFAULT_CLIP_SOUND, 300));
        assert!(peak(&loud) > peak(&original));
        assert!(peak(&loud) < 32767);
        let energy = |s: &[i16]| s.iter().map(|v| (*v as f64).powi(2)).sum::<f64>();
        assert!(energy(&loud) > 2.0 * energy(&original));

        // Not a WAV it understands: played as it is.
        assert_eq!(with_volume(b"not a wav", 200), b"not a wav");
    }
}
