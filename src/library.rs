//! Clip library stored in SQLite: clips, albums, tags, favorites.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::ffmpeg;
use crate::paths;

#[derive(Debug, Clone, PartialEq)]
pub struct Clip {
    pub id: i64,
    pub path: PathBuf,
    pub title: String,
    pub created_at: i64,
    pub duration: f64,
    pub size: u64,
    pub app: String,
    pub monitor: String,
    pub favorite: bool,
    pub thumb: Option<PathBuf>,
    pub tags: Vec<String>,
    pub albums: Vec<i64>,
    /// When the clip was moved to Raven's trash (None = in the library).
    pub trashed_at: Option<i64>,
    /// The share link, if the clip was uploaded (see `upload.rs`).
    pub upload: Option<Upload>,
    pub revision: i64,
    pub earlier_uploads: Vec<Upload>,
    /// The file belongs to another app (imported from Medal and left where it
    /// was): auto-cleanup and "delete my clips" on uninstall leave it alone.
    pub linked: bool,
}

impl Clip {
    pub fn created_local(&self) -> chrono::DateTime<chrono::Local> {
        chrono::DateTime::from_timestamp(self.created_at, 0)
            .unwrap_or_default()
            .with_timezone(&chrono::Local)
    }
    /// Protected from auto-cleanup.
    pub fn is_kept(&self) -> bool {
        self.favorite || !self.albums.is_empty()
    }
    /// A linked file never belongs to Raven, even in Trash.
    pub fn owned(&self) -> bool {
        !self.linked
    }
}

/// A clip to add with `Library::add_linked`.
pub struct NewLinkedClip {
    pub path: PathBuf,
    pub title: String,
    pub created_at: i64,
    pub duration: f64,
    pub size: u64,
    pub app: String,
    /// Shown where a Raven clip shows its screen (e.g. "Medal").
    pub source: String,
    pub favorite: bool,
    pub albums: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Album {
    pub id: i64,
    pub name: String,
}

/// A clip uploaded to a Raven clip host.
#[derive(Debug, Clone, PartialEq)]
pub struct Upload {
    /// Share page, e.g. https://raven-clips.example.workers.dev/videos/a8Kx2bQz
    pub url: String,
    /// The host's id for the clip (the last part of `url`).
    pub id: String,
    /// Lets this PC delete the upload early.
    pub delete_token: String,
    /// When the host deletes it (unix seconds); `Upload::KEPT` = never.
    pub expires_at: i64,
}

impl Upload {
    /// `expires_at` of an upload someone chose to keep.
    pub const KEPT: i64 = i64::MAX;

    pub fn expired(&self) -> bool {
        chrono::Utc::now().timestamp() >= self.expires_at
    }

    pub fn kept(&self) -> bool {
        self.expires_at == Self::KEPT
    }
}

pub struct Library {
    conn: Connection,
    #[cfg(test)]
    scratch: Option<tempfile::TempDir>,
    // Give a batch of simultaneous saves time to finish and be favorited.
    fresh: BTreeMap<i64, std::time::Instant>,
}

#[derive(Default)]
pub struct Cleanup {
    pub removed: usize,
    pub over_limit: u64,
}

const SCHEMA: &str = r#"
PRAGMA foreign_keys = ON;
CREATE TABLE IF NOT EXISTS clips (
    id         INTEGER PRIMARY KEY,
    path       TEXT NOT NULL UNIQUE,
    title      TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    duration   REAL NOT NULL DEFAULT 0,
    size       INTEGER NOT NULL DEFAULT 0,
    app        TEXT NOT NULL DEFAULT 'Unknown',
    monitor    TEXT NOT NULL DEFAULT '',
    favorite   INTEGER NOT NULL DEFAULT 0,
    thumb      TEXT
);
-- Keep a persistent high-water mark without rebuilding clips or its foreign keys.
CREATE TABLE IF NOT EXISTS clip_sequence (singleton INTEGER PRIMARY KEY CHECK(singleton=1), last_id INTEGER NOT NULL);
INSERT OR IGNORE INTO clip_sequence VALUES (1, 0);
UPDATE clip_sequence SET last_id = MAX(last_id, COALESCE((SELECT MAX(id) FROM clips), 0));
CREATE TRIGGER IF NOT EXISTS remember_clip_id AFTER INSERT ON clips BEGIN
    UPDATE clip_sequence SET last_id = MAX(last_id, NEW.id);
END;
CREATE TABLE IF NOT EXISTS earlier_uploads (
    clip_id INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    url TEXT NOT NULL, remote_id TEXT NOT NULL, token TEXT NOT NULL, expires INTEGER NOT NULL,
    PRIMARY KEY (clip_id, url)
);
CREATE TABLE IF NOT EXISTS albums (
    id         INTEGER PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE COLLATE NOCASE,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS album_clips (
    album_id INTEGER NOT NULL REFERENCES albums(id) ON DELETE CASCADE,
    clip_id  INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    PRIMARY KEY (album_id, clip_id)
);
CREATE TABLE IF NOT EXISTS tags (
    id   INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE COLLATE NOCASE
);
-- A game renamed in Raven: clips detected as `detected` get `name` instead.
CREATE TABLE IF NOT EXISTS game_names (
    detected TEXT PRIMARY KEY,
    name     TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS clip_tags (
    clip_id INTEGER NOT NULL REFERENCES clips(id) ON DELETE CASCADE,
    tag_id  INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (clip_id, tag_id)
);
"#;

impl Library {
    pub fn open() -> Result<Self> {
        Self::with(Connection::open(paths::database_file())?)
    }

    /// An empty library that is never written to disk.
    #[cfg(test)]
    pub fn in_memory() -> Self {
        let mut lib = Self::with(Connection::open_in_memory().expect("open database")).expect("create tables");
        lib.scratch = Some(tempfile::tempdir().expect("temporary thumbnails"));
        lib
    }

    fn thumbs(&self) -> PathBuf {
        #[cfg(test)]
        if let Some(tmp) = &self.scratch {
            return tmp.path().to_path_buf();
        }
        paths::thumbs_dir()
    }

    fn with(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)?;
        // Trash columns, added after the first release.
        let cols: Vec<String> = {
            let mut st = conn.prepare("PRAGMA table_info(clips)")?;
            st.query_map([], |r| r.get::<_, String>(1))?.flatten().collect()
        };
        if !cols.iter().any(|c| c == "trashed_at") {
            conn.execute_batch("ALTER TABLE clips ADD COLUMN trashed_at INTEGER; ALTER TABLE clips ADD COLUMN orig_path TEXT;")?;
        }
        if !cols.iter().any(|c| c == "upload_url") {
            conn.execute_batch(
                "ALTER TABLE clips ADD COLUMN upload_url TEXT; ALTER TABLE clips ADD COLUMN upload_id TEXT;
                 ALTER TABLE clips ADD COLUMN upload_token TEXT; ALTER TABLE clips ADD COLUMN upload_expires INTEGER;",
            )?;
        }
        if !cols.iter().any(|c| c == "linked") {
            conn.execute_batch("ALTER TABLE clips ADD COLUMN linked INTEGER NOT NULL DEFAULT 0;")?;
        }
        if !cols.iter().any(|c| c == "revision") {
            conn.execute_batch("ALTER TABLE clips ADD COLUMN revision INTEGER NOT NULL DEFAULT 0;")?;
        }
        Ok(Self {
            conn,
            fresh: BTreeMap::new(),
            #[cfg(test)]
            scratch: None,
        })
    }

    pub fn clips(&self) -> Vec<Clip> {
        let mut earlier: BTreeMap<i64, Vec<Upload>> = BTreeMap::new();
        if let Ok(mut st) = self.conn.prepare("SELECT clip_id, url, remote_id, token, expires FROM earlier_uploads WHERE expires > ?1") {
            let rows = st.query_map([chrono::Utc::now().timestamp()], |r| {
                Ok((r.get::<_, i64>(0)?, Upload { url: r.get(1)?, id: r.get(2)?, delete_token: r.get(3)?, expires_at: r.get(4)? }))
            });
            for (id, up) in rows.into_iter().flatten().flatten() {
                earlier.entry(id).or_default().push(up);
            }
        }
        let mut tags: BTreeMap<i64, Vec<String>> = BTreeMap::new();
        if let Ok(mut st) = self
            .conn
            .prepare("SELECT ct.clip_id, t.name FROM clip_tags ct JOIN tags t ON t.id = ct.tag_id ORDER BY t.name")
        {
            let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)));
            for (id, name) in rows.into_iter().flatten().flatten() {
                tags.entry(id).or_default().push(name);
            }
        }
        let mut albums: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        if let Ok(mut st) = self.conn.prepare("SELECT clip_id, album_id FROM album_clips") {
            let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)));
            for (cid, aid) in rows.into_iter().flatten().flatten() {
                albums.entry(cid).or_default().push(aid);
            }
        }
        let Ok(mut st) = self.conn.prepare(
            "SELECT id, path, title, created_at, duration, size, app, monitor, favorite, thumb, trashed_at,
                    upload_url, upload_id, upload_token, upload_expires, linked, revision
             FROM clips ORDER BY created_at DESC",
        ) else {
            return Vec::new();
        };
        st.query_map([], |r| {
            let id: i64 = r.get(0)?;
            Ok(Clip {
                id,
                path: PathBuf::from(r.get::<_, String>(1)?),
                title: r.get(2)?,
                created_at: r.get(3)?,
                duration: r.get(4)?,
                size: r.get::<_, i64>(5)? as u64,
                app: r.get(6)?,
                monitor: r.get(7)?,
                favorite: r.get::<_, i64>(8)? != 0,
                thumb: r.get::<_, Option<String>>(9)?.map(PathBuf::from),
                tags: tags.get(&id).cloned().unwrap_or_default(),
                albums: albums.get(&id).cloned().unwrap_or_default(),
                trashed_at: r.get(10)?,
                upload: match (r.get::<_, Option<String>>(11)?, r.get::<_, Option<String>>(12)?, r.get::<_, Option<String>>(13)?, r.get::<_, Option<i64>>(14)?) {
                    (Some(url), Some(id), Some(delete_token), Some(expires_at)) => Some(Upload { url, id, delete_token, expires_at }),
                    _ => None,
                },
                linked: r.get::<_, i64>(15)? != 0,
                revision: r.get(16)?,
                earlier_uploads: earlier.remove(&id).unwrap_or_default(),
            })
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    pub fn albums(&self) -> Vec<Album> {
        let Ok(mut st) = self.conn.prepare("SELECT id, name FROM albums ORDER BY name COLLATE NOCASE") else {
            return Vec::new();
        };
        st.query_map([], |r| Ok(Album { id: r.get(0)?, name: r.get(1)? }))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    /// Register a freshly written clip file: probe it, thumbnail it, insert it.
    pub fn add_clip(&mut self, path: &Path, app: &str, monitor: &str) -> Result<i64> {
        let duration = ffmpeg::probe(path).map(|p| p.duration).unwrap_or(0.0);
        self.add_probed_clip(path, app, monitor, duration)
    }

    /// Replays already have a verified duration before the final file rename.
    pub(crate) fn add_probed_clip(&mut self, path: &Path, app: &str, monitor: &str, duration: f64) -> Result<i64> {
        let app = self.game_name(app);
        let app = app.as_str();
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let title = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let created = chrono::Local::now().timestamp();
        self.conn.execute(
            "INSERT INTO clips (id, path, title, created_at, duration, size, app, monitor) VALUES ((SELECT last_id + 1 FROM clip_sequence), ?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![path.to_string_lossy(), title, created, duration, size as i64, app, monitor],
        )?;
        let id = self.conn.last_insert_rowid();
        self.fresh.retain(|_, t| t.elapsed().as_secs() < 60);
        self.fresh.insert(id, std::time::Instant::now());
        let thumb = self.thumbs().join(format!("{id}.jpg"));
        if ffmpeg::make_thumbnail(path, &thumb, (duration * 0.5).min(3.0)).is_ok() {
            self.conn
                .execute("UPDATE clips SET thumb = ?1 WHERE id = ?2", params![thumb.to_string_lossy(), id])?;
        }
        Ok(id)
    }

    /// Add clips whose files stay where another app keeps them (a Medal
    /// import), in one go. Files already in the library are skipped. Each new
    /// clip's thumbnail path is set to where it will be made
    /// (`thumbs/<id>.jpg`); returns `(id, file, thumbnail)` for those.
    pub fn add_linked(&mut self, clips: &[NewLinkedClip]) -> Result<Vec<(i64, PathBuf, PathBuf)>> {
        let thumbs = self.thumbs();
        let tx = self.conn.transaction()?;
        let mut added = Vec::new();
        for c in clips {
            let path = c.path.to_string_lossy();
            let exists: Option<i64> = tx
                .query_row("SELECT id FROM clips WHERE path = ?1 OR orig_path = ?1", params![path], |r| r.get(0))
                .optional()?;
            if exists.is_some() {
                continue;
            }
            tx.execute(
                "INSERT INTO clips (id, path, title, created_at, duration, size, app, monitor, favorite, linked)
                 VALUES ((SELECT last_id + 1 FROM clip_sequence), ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1)",
                params![path, c.title, c.created_at, c.duration, c.size as i64, c.app, c.source, c.favorite as i64],
            )?;
            let id = tx.last_insert_rowid();
            let thumb = thumbs.join(format!("{id}.jpg"));
            tx.execute("UPDATE clips SET thumb = ?1 WHERE id = ?2", params![thumb.to_string_lossy(), id])?;
            for album in &c.albums {
                tx.execute("INSERT OR IGNORE INTO album_clips (album_id, clip_id) VALUES (?1, ?2)", params![album, id])?;
            }
            added.push((id, c.path.clone(), thumb));
        }
        tx.commit()?;
        Ok(added)
    }

    /// Names a game/app may come in as, each with the name Raven files it
    /// under: every name on a clip as itself, and each renamed game's old
    /// name ("cs2" -> "Counter Strike 2").
    pub fn game_name_map(&self) -> Vec<(String, String)> {
        let Ok(mut st) = self
            .conn
            .prepare("SELECT app, app FROM clips UNION SELECT name, name FROM game_names UNION SELECT detected, name FROM game_names")
        else {
            return Vec::new();
        };
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    /// Paths of every clip in the library and trash (lowercase, for matching).
    pub fn known_paths(&self) -> HashSet<String> {
        let Ok(mut st) = self.conn.prepare("SELECT path FROM clips UNION SELECT orig_path FROM clips WHERE orig_path IS NOT NULL")
        else {
            return HashSet::new();
        };
        st.query_map([], |r| r.get::<_, String>(0))
            .map(|rows| rows.flatten().map(|p| p.to_lowercase()).collect())
            .unwrap_or_default()
    }

    /// Insert a clip derived from another (e.g. a trim), copying its metadata.
    pub fn add_derived(&mut self, source_id: i64, path: &Path) -> Result<i64> {
        let src = self.clip(source_id);
        let (app, monitor) = src.as_ref().map(|c| (c.app.clone(), c.monitor.clone())).unwrap_or_default();
        let id = self.add_clip(path, &app, &monitor)?;
        if let Some(src) = src {
            for t in &src.tags {
                self.add_tag(id, t)?;
            }
        }
        Ok(id)
    }

    /// Commit a new file revision. Keep its predecessor's link manageable,
    /// but never offer it as the share link for the edited content.
    pub fn refresh_clip(&mut self, id: i64) -> Result<()> {
        let c = self.clip(id).ok_or_else(|| anyhow::anyhow!("Clip no longer exists"))?;
        let duration = ffmpeg::probe(&c.path).filter(|p| p.duration > 0.0)
            .ok_or_else(|| anyhow::anyhow!("Couldn't read the replacement video"))?.duration;
        let size = std::fs::metadata(&c.path)?.len();
        let tx = self.conn.transaction()?;
        if let Some(up) = c.upload.filter(|u| !u.expired()) {
            Self::remember_earlier(&tx, id, &up)?;
        }
        tx.execute(
            "UPDATE clips SET revision = revision + 1, duration = ?1, size = ?2,
             upload_url = NULL, upload_id = NULL, upload_token = NULL, upload_expires = NULL WHERE id = ?3",
            params![duration, size as i64, id],
        )?;
        tx.commit()?;
        let thumb = self.thumbs().join(format!("{id}.jpg"));
        if ffmpeg::make_thumbnail(&c.path, &thumb, (duration * 0.5).min(3.0)).is_ok() {
            let _ = self.conn.execute("UPDATE clips SET thumb = ?1 WHERE id = ?2", params![thumb.to_string_lossy(), id]);
        }
        Ok(())
    }

    fn remember_earlier(db: &Connection, id: i64, up: &Upload) -> Result<()> {
        db.execute("INSERT OR REPLACE INTO earlier_uploads VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, up.url, up.id, up.delete_token, up.expires_at])?;
        Ok(())
    }

    pub fn clip(&self, id: i64) -> Option<Clip> {
        self.clips().into_iter().find(|c| c.id == id)
    }

    pub fn finish_upload(&self, id: i64, revision: i64, up: &Upload) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE clips SET upload_url = ?1, upload_id = ?2, upload_token = ?3, upload_expires = ?4
             WHERE id = ?5 AND revision = ?6",
            params![up.url, up.id, up.delete_token, up.expires_at, id, revision],
        )?;
        if changed == 0 {
            Self::remember_earlier(&self.conn, id, up)?;
        }
        Ok(changed == 1)
    }

    /// A keep/delete request can finish after an edit moved its link to history.
    pub fn update_upload(&self, id: i64, url: &str, expiry: Option<i64>) -> Result<()> {
        if let Some(expires) = expiry {
            self.conn.execute("UPDATE clips SET upload_expires=?3 WHERE id=?1 AND upload_url=?2", params![id, url, expires])?;
            self.conn.execute("UPDATE earlier_uploads SET expires=?3 WHERE clip_id=?1 AND url=?2", params![id, url, expires])?;
        } else {
            self.conn.execute("UPDATE clips SET upload_url=NULL, upload_id=NULL, upload_token=NULL, upload_expires=NULL
                WHERE id=?1 AND upload_url=?2", params![id, url])?;
            self.conn.execute("DELETE FROM earlier_uploads WHERE clip_id=?1 AND url=?2", params![id, url])?;
        }
        Ok(())
    }

    pub fn set_title(&self, id: i64, title: &str) -> Result<()> {
        self.conn.execute("UPDATE clips SET title = ?1 WHERE id = ?2", params![title, id])?;
        Ok(())
    }

    pub fn set_favorite(&self, id: i64, fav: bool) -> Result<()> {
        self.conn.execute("UPDATE clips SET favorite = ?1 WHERE id = ?2", params![fav as i64, id])?;
        Ok(())
    }

    /// The name to file a clip under: the user's name for this game if they
    /// renamed it, otherwise the detected name.
    pub fn game_name(&self, detected: &str) -> String {
        self.conn
            .query_row("SELECT name FROM game_names WHERE detected = ?1", params![detected], |r| r.get(0))
            .unwrap_or_else(|_| detected.to_string())
    }

    /// Rename a game: every clip filed under `old` (trashed ones too) moves to
    /// `new`, and future clips of that game get `new` as well. Renaming to an
    /// existing game merges the two. Files stay where they are.
    pub fn rename_game(&mut self, old: &str, new: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("UPDATE clips SET app = ?2 WHERE app = ?1", params![old, new])?;
        // Earlier renames that led to `old` now lead to `new`.
        tx.execute("UPDATE game_names SET name = ?2 WHERE name = ?1", params![old, new])?;
        tx.execute("INSERT OR REPLACE INTO game_names (detected, name) VALUES (?1, ?2)", params![old, new])?;
        tx.execute("DELETE FROM game_names WHERE detected = name", [])?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_app(&self, id: i64, app: &str) -> Result<()> {
        self.conn.execute("UPDATE clips SET app = ?1 WHERE id = ?2", params![app, id])?;
        Ok(())
    }

    pub fn add_tag(&self, clip: i64, tag: &str) -> Result<()> {
        let tag = tag.trim();
        if tag.is_empty() {
            return Ok(());
        }
        self.conn.execute("INSERT OR IGNORE INTO tags (name) VALUES (?1)", params![tag])?;
        let tid: i64 = self.conn.query_row("SELECT id FROM tags WHERE name = ?1", params![tag], |r| r.get(0))?;
        self.conn
            .execute("INSERT OR IGNORE INTO clip_tags (clip_id, tag_id) VALUES (?1, ?2)", params![clip, tid])?;
        Ok(())
    }

    pub fn remove_tag(&self, clip: i64, tag: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM clip_tags WHERE clip_id = ?1 AND tag_id = (SELECT id FROM tags WHERE name = ?2)",
            params![clip, tag],
        )?;
        Ok(())
    }

    pub fn create_album(&self, name: &str) -> Result<i64> {
        let name = name.trim();
        if let Some(id) = self
            .conn
            .query_row("SELECT id FROM albums WHERE name = ?1", params![name], |r| r.get(0))
            .optional()?
        {
            return Ok(id);
        }
        self.conn.execute(
            "INSERT INTO albums (name, created_at) VALUES (?1, ?2)",
            params![name, chrono::Local::now().timestamp()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn rename_album(&self, id: i64, name: &str) -> Result<()> {
        self.conn.execute("UPDATE albums SET name = ?1 WHERE id = ?2", params![name.trim(), id])?;
        Ok(())
    }

    pub fn delete_album(&self, id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM albums WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn set_in_album(&self, clip: i64, album: i64, inside: bool) -> Result<()> {
        if inside {
            self.conn.execute(
                "INSERT OR IGNORE INTO album_clips (album_id, clip_id) VALUES (?1, ?2)",
                params![album, clip],
            )?;
        } else {
            self.conn
                .execute("DELETE FROM album_clips WHERE album_id = ?1 AND clip_id = ?2", params![album, clip])?;
        }
        Ok(())
    }

    /// Trash owned clips on the same drive by moving them into `trash_dir`.
    /// Linked and cross-drive files stay in place.
    pub fn trash_clips(&self, ids: &[i64], trash_dir: &Path) -> Result<usize> {
        let clips: Vec<Clip> =
            self.clips().into_iter().filter(|c| ids.contains(&c.id) && c.trashed_at.is_none()).collect();
        let now = chrono::Local::now().timestamp();
        let mut moved = 0;
        let mut failed = None;
        for c in &clips {
            let mut dest = c.path.clone();
            // Trash is logical for Medal imports. Never move the source file.
            if !c.linked && c.path.try_exists()? {
                if std::fs::create_dir_all(trash_dir).is_ok() {
                    crate::shell::hide(trash_dir);
                }
                let target = unique_path(trash_dir, &c.path);
                match crate::paths::move_new(&c.path, &target) {
                    Ok(()) => dest = target,
                    // On another drive than the clips folder: leave the file where it is.
                    Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
                    Err(e) => {
                        failed = Some(e);
                        continue;
                    }
                }
            }
            if let Err(e) = self.conn.execute(
                "UPDATE clips SET trashed_at = ?1, orig_path = ?2, path = ?3 WHERE id = ?4",
                params![now, c.path.to_string_lossy(), dest.to_string_lossy(), c.id],
            ) {
                if dest != c.path {
                    crate::paths::move_new(&dest, &c.path)?;
                }
                return Err(e.into());
            }
            moved += 1;
        }
        match failed {
            Some(e) if moved == 0 => anyhow::bail!("Couldn't move the clip to the trash: {e}"),
            _ => Ok(moved),
        }
    }

    /// Put trashed clips back where they were. Returns how many came back.
    pub fn restore_clips(&self, ids: &[i64]) -> Result<usize> {
        let mut restored = 0;
        let mut failed = None;
        for id in ids {
            let row: Option<(String, Option<String>)> = self
                .conn
                .query_row(
                    "SELECT path, orig_path FROM clips WHERE id = ?1 AND trashed_at IS NOT NULL",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((path, orig)) = row else { continue };
            let path = PathBuf::from(path);
            let orig = orig.map(PathBuf::from).unwrap_or_else(|| path.clone());
            let mut target = path.clone();
            if !path.is_file() {
                failed = Some(std::io::Error::new(std::io::ErrorKind::NotFound, "File unavailable. Reconnect its drive and retry."));
                continue;
            }
            if path != orig {
                if let Some(dir) = orig.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let dest = if orig.exists() { unique_path(orig.parent().unwrap_or(Path::new(".")), &orig) } else { orig };
                match crate::paths::move_new(&path, &dest) {
                    Ok(()) => target = dest,
                    Err(e) => {
                        failed = Some(e);
                        continue;
                    }
                }
            }
            if let Err(e) = self.conn.execute(
                "UPDATE clips SET trashed_at = NULL, orig_path = NULL, path = ?1 WHERE id = ?2",
                params![target.to_string_lossy(), id],
            ) {
                if target != path {
                    crate::paths::move_new(&target, &path)?;
                }
                return Err(e.into());
            }
            restored += 1;
        }
        match failed {
            Some(e) if restored == 0 => anyhow::bail!("Couldn't restore the clip: {e}"),
            _ => Ok(restored),
        }
    }

    /// Delete clips for good: the file is removed outright (not sent to the
    /// Recycle Bin), with its thumbnail and row. Returns how many went.
    pub fn purge_clips(&self, ids: &[i64]) -> Result<usize> {
        let clips: Vec<Clip> = self.clips().into_iter().filter(|c| ids.contains(&c.id)).collect();
        let mut removed = 0;
        let mut failed = None;
        for c in &clips {
            if c.trashed_at.is_none() || crate::upload::running(c.id) {
                anyhow::bail!("Only trashed clips with no active upload can be removed.");
            }
            if c.linked {
                // Older versions actually moved some Medal files into .trash.
                let moved: bool = self.conn.query_row(
                    "SELECT orig_path IS NOT NULL AND orig_path <> path FROM clips WHERE id=?1", [c.id], |r| r.get(0))?;
                if moved {
                    anyhow::ensure!(self.restore_clips(&[c.id])? == 1, "Restore the Medal original first");
                }
            } else if c.path.try_exists()? {
                if let Err(e) = std::fs::remove_file(&c.path) {
                    failed = Some(e);
                    continue;
                }
            }
            if let Some(t) = &c.thumb {
                let _ = std::fs::remove_file(t);
            }
            self.conn.execute("DELETE FROM clips WHERE id = ?1", params![c.id])?;
            removed += 1;
        }
        match failed {
            Some(e) if removed == 0 => anyhow::bail!("Couldn't delete the clip: {e}"),
            _ => Ok(removed),
        }
    }

    /// Delete clips until the library fits in `max_gb`: the trash goes first
    /// (oldest deletion first), then the oldest clips. Favorites and clips in
    /// any album are never touched unless they're in the trash. Returns how
    /// many were deleted. Linked clips (in another app's folder) neither count
    /// nor get deleted.
    pub fn cleanup(&self, max_gb: f64) -> Cleanup {
        let limit = (max_gb * 1024.0 * 1024.0 * 1024.0) as u64;
        let clips: Vec<Clip> = self.clips().into_iter().filter(|c| c.owned() && c.path.is_file()).collect();
        let mut total: u64 = clips.iter().map(|c| c.size).sum();
        if total <= limit {
            return Cleanup::default();
        }
        let mut trashed: Vec<&Clip> = clips.iter().filter(|c| c.trashed_at.is_some()).collect();
        trashed.sort_by_key(|c| c.trashed_at);
        let mut oldest: Vec<&Clip> = clips.iter().filter(|c| c.trashed_at.is_none() && !c.is_kept()).collect();
        oldest.sort_by_key(|c| c.created_at);
        let candidates = trashed.into_iter().chain(oldest);
        let mut removed = 0;
        for c in candidates {
            if total <= limit {
                break;
            }
            if self.fresh.get(&c.id).is_some_and(|t| t.elapsed().as_secs() < 60)
                || (0..60).contains(&chrono::Utc::now().timestamp().saturating_sub(c.created_at))
                || crate::upload::running(c.id) || !c.path.is_file() {
                continue;
            }
            if std::fs::remove_file(&c.path).is_err() {
                continue;
            }
            if let Some(t) = &c.thumb {
                let _ = std::fs::remove_file(t);
            }
            let _ = self.conn.execute("DELETE FROM clips WHERE id = ?1", params![c.id]);
            total = total.saturating_sub(c.size);
            removed += 1;
        }
        Cleanup { removed, over_limit: total.saturating_sub(limit) }
    }

    /// Return only files owned by Raven. Restore any Medal originals moved
    /// by older versions before removing the library that knows their paths.
    pub fn uninstall_files(&self, delete_clips: bool) -> Result<Vec<PathBuf>> {
        let clips = self.clips();
        let mut files = Vec::new();
        for c in clips {
            if c.linked && c.trashed_at.is_some() {
                let moved: bool = self.conn.query_row(
                    "SELECT orig_path IS NOT NULL AND orig_path <> path FROM clips WHERE id=?1", [c.id], |r| r.get(0))?;
                if moved {
                    self.restore_clips(&[c.id])?;
                }
            }
            if c.owned() && (delete_clips || c.trashed_at.is_some()) {
                files.push(c.path);
            }
            if let Some(thumb) = c.thumb {
                files.push(thumb);
            }
        }
        Ok(files)
    }

    /// Size of the clips Raven looks after, and of linked ones (left in
    /// another app's folder).
    pub fn total_size(&self) -> (u64, u64) {
        self.conn
            .query_row(
                "SELECT COALESCE(SUM(CASE WHEN linked = 0 THEN size END), 0),
                        COALESCE(SUM(CASE WHEN linked <> 0 THEN size END), 0)
                 FROM clips",
                [],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
            )
            .unwrap_or((0, 0))
    }

    /// App names with clip counts, most clips first.
    pub fn app_groups(clips: &[Clip]) -> Vec<(String, usize)> {
        let mut m: BTreeMap<String, usize> = BTreeMap::new();
        for c in clips {
            *m.entry(c.app.clone()).or_default() += 1;
        }
        let mut v: Vec<_> = m.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v
    }

    pub fn tag_set(clips: &[Clip]) -> HashSet<String> {
        clips.iter().flat_map(|c| c.tags.iter().cloned()).collect()
    }
}

/// `dir` + `file`'s name, with " (2)", " (3)"… added if that's taken.
fn unique_path(dir: &Path, file: &Path) -> PathBuf {
    let name = file.file_name().map(|n| n.to_os_string()).unwrap_or_else(|| "clip.mp4".into());
    let first = dir.join(&name);
    if !first.exists() {
        return first;
    }
    let stem = file.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "clip".into());
    let ext = file.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(lib: &Library, path: &Path) -> i64 {
        std::fs::write(path, b"clip").unwrap();
        lib.conn.execute("INSERT INTO clips (path,title,created_at,size) VALUES (?1,'fixture',1,4)",
            [path.to_string_lossy()]).unwrap();
        lib.conn.last_insert_rowid()
    }

    #[test]
    fn upgrade_preserves_existing_shares_and_retires_ids_across_restarts() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("library.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE clips (
            id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
            created_at INTEGER NOT NULL, duration REAL, size INTEGER, app TEXT, monitor TEXT,
            favorite INTEGER, thumb TEXT, trashed_at INTEGER, orig_path TEXT, upload_url TEXT,
            upload_id TEXT, upload_token TEXT, upload_expires INTEGER, linked INTEGER NOT NULL DEFAULT 0
        );
        INSERT INTO clips VALUES (42, 'old.mp4', 'Existing', 1, 2, 4, 'Game', 'Screen', 1, NULL,
            NULL, NULL, 'https://example.invalid/old', 'old', 'token', 0, 0);").unwrap();
        let lib = Library::with(conn).unwrap();
        let old = lib.clip(42).unwrap();
        assert_eq!(old.revision, 0);
        assert!(old.favorite);
        assert_eq!(old.upload.unwrap().url, "https://example.invalid/old");
        lib.conn.execute("DELETE FROM clips WHERE id=42", []).unwrap();
        drop(lib);
        let lib = Library::with(Connection::open(&db).unwrap()).unwrap();
        let last: i64 = lib.conn.query_row("SELECT last_id FROM clip_sequence", [], |r| r.get(0)).unwrap();
        assert_eq!(last, 42);
    }

    #[test]
    fn disconnected_folder_preserves_metadata_after_reopen_and_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("library.db");
        let lib = Library::with(Connection::open(&db).unwrap()).unwrap();
        let path = tmp.path().join("offline.mp4");
        let id = row(&lib, &path);
        let album = lib.create_album("Highlights").unwrap();
        lib.set_in_album(id, album, true).unwrap();
        lib.set_favorite(id, true).unwrap();
        drop(lib);
        std::fs::rename(&path, path.with_extension("offline")).unwrap();
        let lib = Library::with(Connection::open(&db).unwrap()).unwrap();
        assert_eq!(lib.cleanup(0.0).removed, 0);
        let c = lib.clip(id).unwrap();
        assert!(c.favorite && c.albums == [album]);
    }

    #[test]
    fn cleanup_respects_fresh_batch_then_removes_old_clips() {
        let tmp = tempfile::tempdir().unwrap();
        let mut lib = Library::in_memory();
        let favorite = row(&lib, &tmp.path().join("favorite.mp4"));
        lib.set_favorite(favorite, true).unwrap();
        let a = row(&lib, &tmp.path().join("a.mp4"));
        let b = row(&lib, &tmp.path().join("b.mp4"));
        for id in [a, b] {
            lib.fresh.insert(id, std::time::Instant::now());
        }
        let cleanup = lib.cleanup(0.0);
        assert_eq!((cleanup.removed, cleanup.over_limit), (0, 12));
        lib.fresh.clear();
        assert_eq!(lib.cleanup(0.0).removed, 2);
        assert!(lib.clip(favorite).is_some());
    }

    #[test]
    fn restore_can_retry_when_trash_returns() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::in_memory();
        let path = tmp.path().join("saved.mp4");
        let id = row(&lib, &path);
        let trash = tmp.path().join(".trash");
        let offline = tmp.path().join("offline");
        lib.trash_clips(&[id], &trash).unwrap();
        std::fs::rename(&trash, &offline).unwrap();
        assert!(lib.restore_clips(&[id]).is_err());
        assert!(lib.clip(id).unwrap().trashed_at.is_some());
        std::fs::rename(&offline, &trash).unwrap();
        assert_eq!(lib.restore_clips(&[id]).unwrap(), 1);
        assert!(path.exists());
    }

    #[test]
    fn old_moved_medal_file_returns_before_uninstall() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::in_memory();
        let path = tmp.path().join("original.mp4");
        let id = row(&lib, &path);
        let trash = tmp.path().join(".trash");
        lib.trash_clips(&[id], &trash).unwrap();
        lib.conn.execute("UPDATE clips SET linked=1 WHERE id=?1", [id]).unwrap();
        let sentinel = trash.join("personal.txt");
        std::fs::write(&sentinel, "mine").unwrap();
        assert!(lib.uninstall_files(true).unwrap().is_empty());
        assert!(path.exists() && sentinel.exists());
    }

    /// Fills a test library (in `RAVEN_DATA_DIR`) with the clips in
    /// `RAVEN_SEED_CLIPS\<game>\*.mp4`, plus albums, tags and a long title,
    /// for looking at the UI. Only when asked.
    #[test]
    #[ignore]
    fn seed_test_library() {
        let data = std::env::var("RAVEN_DATA_DIR").expect("RAVEN_DATA_DIR");
        assert!(!data.is_empty() && !data.to_lowercase().contains("appdata"), "not the real library");
        let root = std::path::PathBuf::from(std::env::var("RAVEN_SEED_CLIPS").expect("RAVEN_SEED_CLIPS"));
        let mut lib = super::Library::open().unwrap();
        let mut ids = Vec::new();
        for game in std::fs::read_dir(&root).unwrap().flatten().filter(|e| e.path().is_dir()) {
            for clip in std::fs::read_dir(game.path()).unwrap().flatten() {
                if clip.path().extension().is_some_and(|e| e == "mp4") {
                    let app = game.file_name().to_string_lossy().to_string();
                    ids.push(lib.add_clip(&clip.path(), &app, r"\.\DISPLAY1").unwrap());
                }
            }
        }
        assert!(!ids.is_empty(), "no clips in {}", root.display());
        let good = lib.create_album("good clips").unwrap();
        lib.create_album("an album with a really quite long name for a sidebar").unwrap();
        lib.set_in_album(ids[0], good, true).unwrap();
        lib.set_title(ids[0], "A very long clip title that goes on and on to see how it fits everywhere it shows").unwrap();
        for t in ["clutch", "ace", "funny moment with friends", "1v5"] {
            lib.add_tag(ids[0], t).unwrap();
        }
        lib.set_favorite(ids[ids.len() - 1], true).unwrap();
        println!("added {} clips", ids.len());
    }
}
