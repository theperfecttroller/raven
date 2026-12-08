//! Import clips from Medal (medal.tv's desktop recorder).
//!
//! Medal keeps its library in `%APPDATA%\Medal\medal-<user id>.db` (SQLite).
//! Each row of `contents` has the video's path and a `metadata` blob in
//! Medal's own binary format (see `decode`): title, game, favorite, and the
//! albums ("collections") the clip is in. The import reads a copy of that
//! database, never Medal's own file, and leaves the videos where they are:
//! Raven only links to them (`Clip::linked`).

use anyhow::{Context as _, Result, bail};
use crossbeam_channel::Sender;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::events::AppEvent;
use crate::ffmpeg;
use crate::library::{Library, NewLinkedClip};
use crate::paths;

/// One Medal clip that can be imported.
#[derive(Debug, Clone)]
pub struct MedalClip {
    pub path: PathBuf,
    pub title: String,
    pub created_at: i64,
    pub duration: f64,
    pub size: u64,
    /// Game or app, already matched to the name Raven uses for it.
    pub game: String,
    /// Names of the Medal albums it's in.
    pub albums: Vec<String>,
    pub favorite: bool,
    /// Medal's own thumbnail, if it has one.
    pub thumb: Option<PathBuf>,
}

impl MedalClip {
    /// Whether an import brings this clip over: every clip with `all`,
    /// otherwise only those in a ticked album, and favorites.
    pub fn wanted(&self, all: bool, ticked: impl Fn(&str) -> bool) -> bool {
        all || self.favorite || self.albums.iter().any(|a| ticked(a))
    }
}

/// What a scan of Medal's library found.
#[derive(Debug, Default)]
pub struct Scan {
    /// Clips that can be imported (not in Raven yet).
    pub clips: Vec<MedalClip>,
    /// Every Medal album with how many of `clips` are in it, biggest first.
    pub albums: Vec<(String, usize)>,
    /// Size of `clips`.
    pub size: u64,
    /// Already in Raven (imported before).
    pub already: usize,
    /// Originals left out because a trimmed edit of them is imported.
    pub skipped_originals: usize,
    /// Listed by Medal but not on this PC (cloud-only or deleted).
    pub missing: usize,
    /// How many different games and apps `clips` go under.
    pub games: usize,
}

#[derive(Debug, Clone)]
pub enum Status {
    Idle,
    Scanning,
    Found(Arc<Scan>),
    /// Adding to the library, then making thumbnails.
    Importing { done: usize, total: usize },
    Done { imported: usize },
    Failed(String),
}

static STATUS: Mutex<Status> = Mutex::new(Status::Idle);
static EVENTS: std::sync::OnceLock<Sender<AppEvent>> = std::sync::OnceLock::new();

/// Where status changes are announced; call once at startup.
pub fn init(events: Sender<AppEvent>) {
    let _ = EVENTS.set(events);
}

fn send(ev: AppEvent) {
    if let Some(tx) = EVENTS.get() {
        let _ = tx.send(ev);
    }
}

pub fn status() -> Status {
    STATUS.lock().clone()
}

fn set_status(s: Status) {
    *STATUS.lock() = s;
    send(AppEvent::MedalChanged);
}

/// Forget a finished or cancelled scan.
pub fn reset() {
    if !matches!(status(), Status::Scanning | Status::Importing { .. }) {
        set_status(Status::Idle);
    }
}

/// Read Medal's library in the background; `status()` becomes `Found` or `Failed`.
pub fn start_scan(library: Arc<Mutex<Library>>) {
    if matches!(status(), Status::Scanning | Status::Importing { .. }) {
        return;
    }
    set_status(Status::Scanning);
    std::thread::spawn(move || {
        let (known, names) = {
            let lib = library.lock();
            (lib.known_paths(), lib.game_name_map())
        };
        let s = match scan(&known, &names) {
            Ok(scan) => Status::Found(Arc::new(scan)),
            Err(e) => {
                paths::log(format!("Medal import: {e:#}"));
                Status::Failed(format!("{e:#}"))
            }
        };
        set_status(s);
    });
}

/// Import a scan's clips. `albums` maps a Medal album name to the Raven album
/// its clips go in (albums left out aren't brought over). Without `all`, only
/// clips in one of those albums (and favorites) come over.
pub fn start_import(
    scan: Arc<Scan>,
    albums: HashMap<String, i64>,
    all: bool,
    library: Arc<Mutex<Library>>,
) {
    if matches!(status(), Status::Scanning | Status::Importing { .. }) {
        return;
    }
    let total = scan.clips.iter().filter(|c| c.wanted(all, |a| albums.contains_key(a))).count();
    set_status(Status::Importing { done: 0, total });
    std::thread::spawn(move || {
        let added = match library.lock().add_linked(&library_rows(&scan, &albums, all)) {
            Ok(a) => a,
            Err(e) => {
                paths::log(format!("Medal import: {e:#}"));
                set_status(Status::Failed(format!("Couldn't add the clips: {e:#}")));
                return;
            }
        };
        paths::log(format!("Medal import: added {} clips", added.len()));
        send(AppEvent::LibraryChanged);

        // Thumbnails: from Medal's own picture when there is one (quick),
        // otherwise from the video. A few at a time.
        let medal_thumbs: HashMap<&Path, &Path> =
            scan.clips.iter().filter_map(|c| Some((c.path.as_path(), c.thumb.as_deref()?))).collect();
        let durations: HashMap<&Path, f64> = scan.clips.iter().map(|c| (c.path.as_path(), c.duration)).collect();
        let _ = std::fs::create_dir_all(paths::thumbs_dir());
        let next = AtomicUsize::new(0);
        let done = AtomicUsize::new(0);
        let n = added.len();
        set_status(Status::Importing { done: 0, total: n });
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some((_, video, thumb)) = added.get(i) else { break };
                        let from_picture = medal_thumbs
                            .get(video.as_path())
                            .is_some_and(|p| ffmpeg::make_thumbnail(p, thumb, 0.0).is_ok());
                        if !from_picture {
                            let d = durations.get(video.as_path()).copied().unwrap_or(0.0);
                            let _ = ffmpeg::make_thumbnail(video, thumb, (d * 0.5).min(3.0));
                        }
                        let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                        if d % 20 == 0 || d == n {
                            set_status(Status::Importing { done: d, total: n });
                        }
                    }
                });
            }
        });
        set_status(Status::Done { imported: n });
        send(AppEvent::LibraryChanged);
    });
}

/// The library rows for a scan's clips; `albums` maps Medal album names to
/// Raven album ids.
fn library_rows(scan: &Scan, albums: &HashMap<String, i64>, all: bool) -> Vec<NewLinkedClip> {
    scan.clips
        .iter()
        .filter(|c| c.wanted(all, |a| albums.contains_key(a)))
        .map(|c| NewLinkedClip {
            path: c.path.clone(),
            title: c.title.clone(),
            created_at: c.created_at,
            duration: c.duration,
            size: c.size,
            app: c.game.clone(),
            source: "Medal".into(),
            favorite: c.favorite,
            albums: c.albums.iter().filter_map(|a| albums.get(a).copied()).collect(),
        })
        .collect()
}

/// Medal's library files: one per Medal account used on this PC, plus
/// `medal-guest.db` for clips made while signed out.
fn find_databases() -> Vec<PathBuf> {
    let Some(dir) = dirs::data_dir().map(|d| d.join("Medal")) else { return Vec::new() };
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_lowercase();
            name.starts_with("medal-") && name.ends_with(".db")
        })
        .map(|e| e.path())
        .collect()
}

/// Every clip row in Medal's libraries, each file once. Reads copies: Medal
/// may have the files open, and they must not be changed.
fn read_all_rows() -> Result<Vec<Row>> {
    let dbs = find_databases();
    if dbs.is_empty() {
        bail!("Medal's library wasn't found (no medal-*.db in %APPDATA%\\Medal). Is Medal installed for this Windows user?");
    }
    let tmp = std::env::temp_dir().join(format!("raven-medal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)?;
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut failed = None;
    for (i, db) in dbs.iter().enumerate() {
        let copy = tmp.join(format!("medal-{i}.db"));
        let read = std::fs::copy(db, &copy)
            .with_context(|| format!("couldn't copy {}", db.display()))
            .and_then(|_| {
                for ext in ["db-wal", "db-shm"] {
                    let side = db.with_extension(ext);
                    if side.exists() {
                        let _ = std::fs::copy(&side, copy.with_extension(ext));
                    }
                }
                read_rows(&copy)
            });
        match read {
            Ok(r) => rows.extend(r.into_iter().filter(|r| seen.insert(r.video_path.to_lowercase()))),
            Err(e) => {
                paths::log(format!("Medal import: {}: {e:#}", db.display()));
                failed = Some(e);
            }
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
    match failed {
        Some(e) if rows.is_empty() => Err(e),
        _ => Ok(rows),
    }
}

/// Medal's category for clips that aren't of a game.
const NOT_GAMES: [&str; 3] = ["requested", "screen recording", "screen capture"];
/// Folders Medal puts clips of any game in.
const NOT_GAME_FOLDERS: [&str; 7] = ["edits", "exports", "render", "imported", "clips", "screen recording", "medal"];

fn scan(known: &HashSet<String>, raven_names: &[(String, String)]) -> Result<Scan> {
    let rows = read_all_rows()?;

    let mut unreadable = 0;
    let mut items = Vec::new();
    for row in rows {
        match decode(&row.metadata) {
            Ok(meta) => items.push((row, meta)),
            Err(_) => unreadable += 1,
        }
    }
    if items.is_empty() && unreadable > 0 {
        bail!("Raven can't read this version of Medal's library ({unreadable} clips in a format it doesn't know).");
    }
    if unreadable > 0 {
        paths::log(format!("Medal import: {unreadable} clips had metadata Raven couldn't read; skipped"));
    }

    // Medal files clips of a game it doesn't know as "Screen Recording", but
    // still notes the program (e.g. cs2). Learn which game each program is
    // from the clips it did recognize.
    let mut by_process: HashMap<String, HashMap<String, usize>> = HashMap::new();
    for (_, m) in &items {
        if let (Some(cat), Some(proc)) = (category(m), process(m)) {
            *by_process.entry(proc.to_lowercase()).or_default().entry(cat.to_string()).or_default() += 1;
        }
    }
    let learned: HashMap<String, String> = by_process
        .into_iter()
        .filter_map(|(p, cats)| Some((p, cats.into_iter().max_by_key(|(_, n)| *n)?.0)))
        .collect();

    // Names Raven already uses, so "Counter-Strike 2" joins "Counter Strike 2"
    // and a game the user renamed in Raven ("cs2") gets their name.
    let mut names: HashMap<String, String> = HashMap::new();
    for (seen, name) in raven_names {
        let e = names.entry(squash(seen)).or_insert_with(|| name.clone());
        // A rename wins over a clip that still has the old name.
        if squash(seen) != squash(name) {
            *e = name.clone();
        }
    }

    let mut scan = Scan::default();
    let mut clips = Vec::new();
    for (row, m) in &items {
        let path = PathBuf::from(&row.video_path);
        let Ok(meta) = std::fs::metadata(&path) else {
            scan.missing += 1;
            continue;
        };
        if known.contains(&row.video_path.to_lowercase()) {
            scan.already += 1;
            continue;
        }
        let game = game_name(m, &path, &learned);
        let game = names.entry(squash(&game)).or_insert(game).clone();
        let created_at = match row.created_at {
            t if t > 100_000_000_000 => t / 1000, // milliseconds
            t if t > 0 => t,
            _ => meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        };
        let title = m
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let when = chrono::DateTime::from_timestamp(created_at, 0)
                    .unwrap_or_default()
                    .with_timezone(&chrono::Local);
                format!("{game} {}", when.format("%Y-%m-%d %H-%M-%S"))
            });
        let albums: Vec<String> = m
            .get("collections")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|c| c.get("name")?.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        clips.push(MedalClip {
            path,
            title,
            created_at,
            duration: m.get("clipDuration").and_then(Value::as_f64).unwrap_or(0.0),
            size: meta.len(),
            game,
            albums,
            favorite: m.get("isFavorited").and_then(Value::as_bool).unwrap_or(false),
            thumb: row.thumbnail_path.as_ref().map(PathBuf::from).filter(|p| p.exists()),
        });
    }

    // A trimmed edit ("<original>-tr-edit.mp4") replaces its original, unless
    // the original is in an album or a favorite. (All of Medal's clips count
    // here, so an original stays out after its edit was imported.)
    let edited: HashSet<String> = items
        .iter()
        .filter_map(|(row, _)| {
            let stem = Path::new(&row.video_path).file_stem()?.to_string_lossy().to_lowercase();
            let orig = original_stem(&stem);
            (orig != stem).then_some(orig)
        })
        .collect();
    clips.retain(|c| {
        let stem = c.path.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
        let replaced = edited.contains(&stem) && c.albums.is_empty() && !c.favorite;
        if replaced {
            scan.skipped_originals += 1;
        }
        !replaced
    });

    let mut albums: HashMap<String, usize> = HashMap::new();
    for c in &clips {
        for a in &c.albums {
            *albums.entry(a.clone()).or_default() += 1;
        }
    }
    let mut albums: Vec<(String, usize)> = albums.into_iter().collect();
    albums.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
    scan.albums = albums;
    scan.size = clips.iter().map(|c| c.size).sum();
    scan.games = clips.iter().map(|c| c.game.as_str()).collect::<HashSet<_>>().len();
    clips.sort_by_key(|c| std::cmp::Reverse(c.created_at));
    scan.clips = clips;
    Ok(scan)
}

struct Row {
    created_at: i64,
    video_path: String,
    thumbnail_path: Option<String>,
    metadata: Vec<u8>,
}

fn read_rows(db: &Path) -> Result<Vec<Row>> {
    let conn = rusqlite::Connection::open(db)?;
    let mut st = conn
        .prepare("SELECT created_at, video_path, thumbnail_path, metadata FROM contents WHERE video_path IS NOT NULL AND video_path <> ''")
        .context("Medal's library doesn't look like Raven expects (no contents table)")?;
    let rows = st
        .query_map([], |r| {
            Ok(Row {
                // Usually whole seconds, sometimes stored as a decimal.
                created_at: match r.get::<_, rusqlite::types::Value>(0)? {
                    rusqlite::types::Value::Integer(i) => i,
                    rusqlite::types::Value::Real(f) => f as i64,
                    rusqlite::types::Value::Text(t) => t.trim().parse::<f64>().map(|f| f as i64).unwrap_or(0),
                    _ => 0,
                },
                video_path: r.get(1)?,
                thumbnail_path: r.get(2)?,
                metadata: r.get::<_, Option<Vec<u8>>>(3)?.unwrap_or_default(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Medal's game for a clip, if it's a real game.
fn category(m: &Value) -> Option<&str> {
    let c = m.get("remoteContent")?.get("category")?.get("categoryName")?.as_str()?.trim();
    (!c.is_empty() && !NOT_GAMES.contains(&c.to_lowercase().as_str())).then_some(c)
}

/// The program Medal recorded, e.g. "cs2" or "Discord".
fn process(m: &Value) -> Option<&str> {
    let p = m.get("recorder")?.get("processName")?.as_str()?.trim();
    (!p.is_empty()).then_some(p)
}

/// Apps whose window title is about what's open in them (a page, a chat),
/// not the app itself.
fn known_app(process: &str) -> Option<&'static str> {
    Some(match process.to_lowercase().as_str() {
        "steamwebhelper" | "steam" => "Steam",
        "explorer" => "Windows Explorer",
        "chrome" => "Google Chrome",
        "firefox" => "Firefox",
        "msedge" => "Microsoft Edge",
        "opera" => "Opera",
        "brave" => "Brave",
        "zen" => "Zen Browser",
        "arc" => "Arc",
        "discord" => "Discord",
        "spotify" => "Spotify",
        "medal" => "Medal",
        "winword" => "Microsoft Word",
        "excel" => "Microsoft Excel",
        "powerpnt" => "Microsoft PowerPoint",
        "obs64" => "OBS Studio",
        "code" => "Visual Studio Code",
        _ => return None,
    })
}

/// A game's name from its window title: "ELDEN RING™" -> "ELDEN RING",
/// "Left 4 Dead 2 - Direct3D 9" -> "Left 4 Dead 2", "Eden | v0.2.1 | ..." ->
/// "Eden", "Document1 - Word" -> "Word".
fn name_from_title(title: &str) -> Option<String> {
    let mut t = title.replace(['™', '®'], "");
    t = t.trim().to_string();
    // Renderer and frame-rate notes some games add.
    while let Some(i) = t.rfind(" - ") {
        let tail = t[i + 3..].trim().to_lowercase();
        let note = tail.starts_with("direct3d")
            || tail.starts_with("dx1")
            || tail.starts_with("opengl")
            || tail.starts_with("vulkan")
            || tail.ends_with(" fps");
        if !note {
            break;
        }
        t.truncate(i);
    }
    if let Some((first, _)) = t.split_once(" | ") {
        t = first.to_string();
    }
    // "<what's open> - <app>": the app is the last part.
    if let Some(i) = t.rfind(" — ").map(|i| i + " — ".len()).or_else(|| t.rfind(" - ").map(|i| i + 3)) {
        t = t[i..].to_string();
    }
    let t = t.trim();
    (!t.is_empty() && t.chars().count() <= 48).then(|| t.to_string())
}

/// The game or app a clip goes under: Medal's game, else the game Medal
/// recognized that program as elsewhere, else the app's name (from a list of
/// common apps, or its window title), else the program or folder.
fn game_name(m: &Value, path: &Path, learned: &HashMap<String, String>) -> String {
    if let Some(c) = category(m) {
        return c.to_string();
    }
    let proc = process(m);
    if let Some(g) = proc.and_then(|p| learned.get(&p.to_lowercase())) {
        return g.clone();
    }
    let recorder = m.get("recorder");
    let attributed = recorder.and_then(|r| r.get("attributedCategoryName")).and_then(Value::as_str).map(str::trim);
    if let Some(a) = attributed.filter(|a| !a.is_empty() && !NOT_GAMES.contains(&a.to_lowercase().as_str())) {
        return a.to_string();
    }
    if let Some(p) = proc {
        if let Some(app) = known_app(p) {
            return app.to_string();
        }
        let title = recorder.and_then(|r| r.get("activeWindowTitle")).and_then(Value::as_str).unwrap_or("");
        return name_from_title(title).unwrap_or_else(|| p.to_string());
    }
    let folder = path.parent().and_then(|d| d.file_name()).map(|f| f.to_string_lossy().trim().to_string()).unwrap_or_default();
    if !folder.is_empty() && !NOT_GAME_FOLDERS.contains(&folder.to_lowercase().as_str()) {
        // A window title used as the folder name ("Home - Roblox  Mozilla
        // Firefox"): the app is the last part.
        return folder.rsplit("  ").next().unwrap_or(&folder).trim().to_string();
    }
    "Screen Recording".into()
}

/// "MedalTVRoblox20250101-tr-edit-tr-edit" -> "MedalTVRoblox20250101".
fn original_stem(stem: &str) -> String {
    let mut s = stem;
    loop {
        let t = s.strip_suffix("-edit").map(|t| t.strip_suffix("-tr").unwrap_or(t));
        match t {
            Some(t) if !t.is_empty() => s = t,
            _ => return s.to_string(),
        }
    }
}

/// Lowercase letters and digits only, to match names that differ in spacing
/// or punctuation ("Counter-Strike 2" / "Counter Strike 2").
fn squash(name: &str) -> String {
    name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

// ---------- Medal's metadata format ----------
//
// Each value starts with a tag byte. The low four bits are the type, the high
// four the length: 0-11 is the length itself, 12/13/14 mean a 1/2/4-byte
// big-endian length follows. Types: 0 null, 1 true, 2 false, 3 integer and
// 5 decimal (both written out as text), 7 and 10 text, 8 text with JSON
// escapes, 11 list, 12 object (key, value, key, value...). Lengths of lists
// and objects are in bytes.

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
    List(Vec<Value>),
    Object(Vec<(String, Value)>),
}

impl Value {
    fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Object(v) => v.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Value::Text(s) => Some(s),
            _ => None,
        }
    }
    fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Number(n) => Some(*n),
            _ => None,
        }
    }
    fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }
    fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::List(v) => Some(v),
            _ => None,
        }
    }
}

pub fn decode(buf: &[u8]) -> Result<Value> {
    let mut d = Decoder { buf, pos: 0 };
    let v = d.value(0)?;
    Ok(v)
}

struct Decoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl Decoder<'_> {
    fn bytes(&mut self, n: usize) -> Result<&[u8]> {
        let end = self.pos.checked_add(n).filter(|e| *e <= self.buf.len()).context("Medal metadata ends early")?;
        let b = &self.buf[self.pos..end];
        self.pos = end;
        Ok(b)
    }

    fn len(&mut self, hi: u8) -> Result<usize> {
        Ok(match hi {
            0..=11 => hi as usize,
            12 => self.bytes(1)?[0] as usize,
            13 => u16::from_be_bytes(self.bytes(2)?.try_into()?) as usize,
            14 => u32::from_be_bytes(self.bytes(4)?.try_into()?) as usize,
            _ => bail!("unknown length in Medal metadata"),
        })
    }

    fn text(&mut self, hi: u8) -> Result<String> {
        let n = self.len(hi)?;
        Ok(String::from_utf8_lossy(self.bytes(n)?).into_owned())
    }

    fn value(&mut self, depth: usize) -> Result<Value> {
        if depth > 64 {
            bail!("Medal metadata nested too deep");
        }
        let tag = self.bytes(1)?[0];
        let (ty, hi) = (tag & 15, tag >> 4);
        Ok(match ty {
            0 => Value::Null,
            1 => Value::Bool(true),
            2 => Value::Bool(false),
            3 | 5 => {
                let t = self.text(hi)?;
                Value::Number(t.trim().parse().unwrap_or(0.0))
            }
            7 | 10 => Value::Text(self.text(hi)?),
            8 => {
                let t = self.text(hi)?;
                Value::Text(serde_json::from_str(&format!("\"{t}\"")).unwrap_or(t))
            }
            11 | 12 => {
                let n = self.len(hi)?;
                let end = self.pos.checked_add(n).filter(|e| *e <= self.buf.len()).context("Medal metadata ends early")?;
                let mut items = Vec::new();
                while self.pos < end {
                    items.push(self.value(depth + 1)?);
                }
                if self.pos != end {
                    bail!("Medal metadata is out of step");
                }
                if ty == 11 {
                    Value::List(items)
                } else {
                    let mut fields = Vec::with_capacity(items.len() / 2);
                    let mut it = items.into_iter();
                    while let (Some(k), Some(v)) = (it.next(), it.next()) {
                        let Value::Text(k) = k else { bail!("Medal metadata has a key that isn't text") };
                        fields.push((k, v));
                    }
                    Value::Object(fields)
                }
            }
            _ => bail!("unknown value type {ty} in Medal metadata"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str, ty: u8) -> Vec<u8> {
        let n = s.len();
        let mut v = if n < 12 { vec![((n as u8) << 4) | ty] } else { vec![0xC0 | ty, n as u8] };
        v.extend_from_slice(s.as_bytes());
        v
    }

    fn container(ty: u8, items: &[Vec<u8>]) -> Vec<u8> {
        let body = items.concat();
        let mut v = if body.len() < 12 { vec![((body.len() as u8) << 4) | ty] } else { vec![0xC0 | ty, body.len() as u8] };
        v.extend(body);
        v
    }

    #[test]
    fn decodes_medal_metadata() {
        let album = container(12, &[text("name", 7), text("good clips", 7)]);
        let b = container(
            12,
            &[
                text("title", 7),
                text("monkey bank", 7),
                text("n", 7),
                text("12", 3),
                text("ok", 7),
                vec![0x01],
                text("tags", 7),
                vec![0x0B],
                text("collections", 7),
                container(11, &[album]),
                text("path", 7),
                text(r"D:\\x", 8),
                text("volumeId", 10),
                text("win32:4aeb", 10),
            ],
        );
        let v = decode(&b).unwrap();
        assert_eq!(v.get("title").and_then(Value::as_str), Some("monkey bank"));
        assert_eq!(v.get("n").and_then(Value::as_f64), Some(12.0));
        assert_eq!(v.get("ok").and_then(Value::as_bool), Some(true));
        assert_eq!(v.get("tags").and_then(Value::as_array).map(|a| a.len()), Some(0));
        let c = v.get("collections").and_then(Value::as_array).unwrap();
        assert_eq!(c[0].get("name").and_then(Value::as_str), Some("good clips"));
        assert_eq!(v.get("path").and_then(Value::as_str), Some(r"D:\x"));
        assert_eq!(v.get("volumeId").and_then(Value::as_str), Some("win32:4aeb"));
    }

    #[test]
    fn edits_point_to_originals() {
        assert_eq!(original_stem("medaltvroblox2025-tr-edit"), "medaltvroblox2025");
        assert_eq!(original_stem("medaltvroblox2025-tr-edit-tr-edit"), "medaltvroblox2025");
        assert_eq!(original_stem("medaltvroblox2025"), "medaltvroblox2025");
    }

    /// Imports this PC's real Medal library into a scratch Raven library.
    /// Medal's own file is only copied, never opened. Run with
    /// `RAVEN_DATA_DIR=<scratch folder> cargo test --release medal_real -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn medal_real() {
        assert!(std::env::var_os("RAVEN_DATA_DIR").is_some(), "set RAVEN_DATA_DIR to a scratch folder");
        let mut lib = Library::open().unwrap();
        let s = scan(&lib.known_paths(), &lib.game_name_map()).unwrap();
        println!(
            "importable {} ({} GB), already {}, originals skipped {}, missing {}, games {}",
            s.clips.len(),
            s.size / 1_000_000_000,
            s.already,
            s.skipped_originals,
            s.missing,
            s.games
        );
        println!("albums: {:?}", s.albums);
        let mut games: HashMap<&str, usize> = HashMap::new();
        for c in &s.clips {
            *games.entry(c.game.as_str()).or_default() += 1;
        }
        let mut games: Vec<_> = games.into_iter().collect();
        games.sort_by(|a, b| b.1.cmp(&a.1));
        println!("games: {games:?}");
        for c in s.clips.iter().take(5) {
            println!("  {:?} | {} | {} | {:.1}s | {:?} | fav {}", c.path, c.title, c.game, c.duration, c.albums, c.favorite);
        }
        let albums: HashMap<String, i64> =
            s.albums.iter().map(|(n, _)| (n.clone(), lib.create_album(n).unwrap())).collect();
        let in_albums = library_rows(&s, &albums, false).len();
        println!("album-only import would bring {in_albums} clips");
        assert_eq!(in_albums, s.clips.iter().filter(|c| !c.albums.is_empty() || c.favorite).count());
        let added = lib.add_linked(&library_rows(&s, &albums, true)).unwrap();
        assert_eq!(added.len(), s.clips.len());
        let (_, thumb_video, thumb) = &added[0];
        std::fs::create_dir_all(paths::thumbs_dir()).unwrap();
        let src = s.clips.iter().find(|c| &c.path == thumb_video).and_then(|c| c.thumb.clone());
        let t = std::time::Instant::now();
        ffmpeg::make_thumbnail(src.as_deref().unwrap_or(thumb_video), thumb, 0.0).unwrap();
        println!("thumbnail {} bytes in {:?}", std::fs::metadata(thumb).unwrap().len(), t.elapsed());
        let again = scan(&lib.known_paths(), &lib.game_name_map()).unwrap();
        assert_eq!(again.clips.len(), 0, "a second import adds nothing");
        assert_eq!(again.already, s.clips.len() + s.already);
        assert_eq!(again.skipped_originals, s.skipped_originals);
        let linked = lib.clips().iter().filter(|c| c.linked).count();
        println!("library now has {linked} linked clips; sizes {:?}", lib.total_size());
    }

    #[test]
    fn names_from_window_titles() {
        assert_eq!(name_from_title("ELDEN RING™").as_deref(), Some("ELDEN RING"));
        assert_eq!(name_from_title("Left 4 Dead 2 - Direct3D 9").as_deref(), Some("Left 4 Dead 2"));
        assert_eq!(name_from_title("BLACK SOULS - 60 FPS").as_deref(), Some("BLACK SOULS"));
        assert_eq!(name_from_title("Eden | v0.2.1 | Clang 22.1.4 | Mario Kart 8").as_deref(), Some("Eden"));
        assert_eq!(name_from_title("Document1 - Word").as_deref(), Some("Word"));
        assert_eq!(name_from_title("Home - Roblox — Zen Browser").as_deref(), Some("Zen Browser"));
        assert_eq!(name_from_title("Fortnite  ").as_deref(), Some("Fortnite"));
        assert_eq!(name_from_title("  "), None);
    }

    #[test]
    fn matches_names_loosely() {
        assert_eq!(squash("Counter-Strike 2"), squash("Counter Strike 2"));
        assert_eq!(squash("Garry's Mod"), squash("Garrys Mod"));
    }
}
