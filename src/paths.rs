//! Well-known file locations.

use std::path::PathBuf;

/// %APPDATA%\Raven — settings and the library database. `RAVEN_DATA_DIR`
/// overrides it, so a test copy can't touch the real settings and library.
pub fn data_dir() -> PathBuf {
    let dir = match std::env::var_os("RAVEN_DATA_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("Raven"),
    };
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn settings_file() -> PathBuf {
    data_dir().join("settings.json")
}

pub fn database_file() -> PathBuf {
    data_dir().join("library.db")
}

pub fn log_file() -> PathBuf {
    data_dir().join("raven.log")
}

/// Append a timestamped line to %APPDATA%\Raven\raven.log (capped at ~1 MB).
pub fn log(msg: impl AsRef<str>) {
    use std::io::Write;
    let path = log_file();
    if std::fs::metadata(&path).map(|m| m.len() > 1 << 20).unwrap_or(false) {
        let _ = std::fs::rename(&path, path.with_extension("log.old"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{} {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), msg.as_ref());
    }
    #[cfg(debug_assertions)]
    eprintln!("{}", msg.as_ref());
}

/// Windows rename without replacement. Two concurrent publishers cannot
/// overwrite each other even if they chose the same name.
pub fn move_new(src: &std::path::Path, dest: &std::path::Path) -> std::io::Result<()> {
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVE_FILE_FLAGS};
    use windows::core::HSTRING;
    unsafe {
        // No REPLACE_EXISTING or COPY_ALLOWED. In particular, trash on
        // another drive must leave the original in place.
        MoveFileExW(&HSTRING::from(src.as_os_str()), &HSTRING::from(dest.as_os_str()), MOVE_FILE_FLAGS(0))
            .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xffff))
    }
}

pub fn publish(src: &std::path::Path, dir: &std::path::Path, stem: &str) -> std::io::Result<PathBuf> {
    for n in 1u64.. {
        let name = if n == 1 { format!("{stem}.mp4") } else { format!("{stem} ({n}).mp4") };
        let dest = dir.join(name);
        match move_new(src, &dest) {
            Ok(()) => return Ok(dest),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// Thumbnails live next to the database so they never clutter the clips folder.
pub fn thumbs_dir() -> PathBuf {
    let dir = data_dir().join("thumbs");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Rolling replay-buffer segments. Kept beside the clips folder so it lands on
/// the same drive the user picked for recordings.
pub fn buffer_dir(clips_dir: &std::path::Path) -> PathBuf {
    clips_dir.join(".buffer")
}

/// Raven's own trash: deleted clips wait here (hidden, on the clips drive so
/// moving them is instant) until they're restored or deleted for good.
pub fn trash_dir(clips_dir: &std::path::Path) -> PathBuf {
    clips_dir.join(".trash")
}

/// Folder holding the running executable. Worked out once at startup: an
/// update renames the running exe, after which Windows may report the new name.
pub fn exe_dir() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."))
    })
    .clone()
}

fn find_tool(name: &str) -> PathBuf {
    // Next to the exe, in a `bin` folder next to the exe, or (for `cargo run`)
    // in the project's `bin` folder.
    let exe = exe_dir();
    let candidates = [
        exe.join(name),
        exe.join("bin").join(name),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bin").join(name),
    ];
    for c in candidates {
        if c.exists() {
            return c;
        }
    }
    PathBuf::from(name) // fall back to PATH
}

pub fn ffmpeg() -> PathBuf {
    find_tool("ffmpeg.exe")
}
