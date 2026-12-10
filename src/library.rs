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
    /// Raven looks after the file: it's Raven's own, or a linked one the user
    /// sent to Raven's trash.
    pub fn owned(&self) -> bool {
        !self.linked || self.trashed_at.is_some()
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
        Self::with(Connection::open_in_memory().expect("open database")).expect("create tables")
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
        Ok(Self { conn })
    }

    pub fn clips(&self) -> Vec<Clip> {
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
                    upload_url, upload_id, upload_token, upload_expires, linked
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
        let app = self.game_name(app);
        let app = app.as_str();
        let duration = ffmpeg::probe(path).map(|p| p.duration).unwrap_or(0.0);
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let title = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let created = chrono::Local::now().timestamp();
        self.conn.execute(
            "INSERT INTO clips (path, title, created_at, duration, size, app, monitor) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![path.to_string_lossy(), title, created, duration, size as i64, app, monitor],
        )?;
        let id = self.conn.last_insert_rowid();
        let thumb = paths::thumbs_dir().join(format!("{id}.jpg"));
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
        let thumbs = paths::thumbs_dir();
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
                "INSERT INTO clips (path, title, created_at, duration, size, app, monitor, favorite, linked)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1)",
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

    /// The file at this clip's path was replaced (trimmed in place).
    pub fn refresh_clip(&mut self, id: i64) -> Result<()> {
        let Some(c) = self.clip(id) else { return Ok(()) };
        let duration = ffmpeg::probe(&c.path).map(|p| p.duration).unwrap_or(0.0);
        let size = std::fs::metadata(&c.path).map(|m| m.len()).unwrap_or(0);
        self.conn.execute(
            "UPDATE clips SET duration = ?1, size = ?2 WHERE id = ?3",
            params![duration, size as i64, id],
        )?;
        let thumb = paths::thumbs_dir().join(format!("{id}.jpg"));
        let _ = ffmpeg::make_thumbnail(&c.path, &thumb, (duration * 0.5).min(3.0));
        Ok(())
    }

    pub fn clip(&self, id: i64) -> Option<Clip> {
        self.clips().into_iter().find(|c| c.id == id)
    }

    /// Remember (or forget, with `None`) a clip's share link.
    pub fn set_upload(&self, id: i64, upload: Option<&Upload>) -> Result<()> {
        self.conn.execute(
            "UPDATE clips SET upload_url = ?1, upload_id = ?2, upload_token = ?3, upload_expires = ?4 WHERE id = ?5",
            params![
                upload.map(|u| &u.url),
                upload.map(|u| &u.id),
                upload.map(|u| &u.delete_token),
                upload.map(|u| u.expires_at),
                id
            ],
        )?;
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

    /// Move clips to Raven's trash: each file goes into `trash_dir` (its
    /// original path is remembered for restoring). Returns how many moved.
    pub fn trash_clips(&self, ids: &[i64], trash_dir: &Path) -> Result<usize> {
        let clips: Vec<Clip> =
            self.clips().into_iter().filter(|c| ids.contains(&c.id) && c.trashed_at.is_none()).collect();
        let now = chrono::Local::now().timestamp();
        let mut moved = 0;
        let mut failed = None;
        for c in &clips {
            let mut dest = c.path.clone();
            if c.path.exists() {
                if std::fs::create_dir_all(trash_dir).is_ok() {
                    crate::shell::hide(trash_dir);
                }
                let target = unique_path(trash_dir, &c.path);
                match std::fs::rename(&c.path, &target) {
                    Ok(()) => dest = target,
                    // On another drive than the clips folder: leave the file where it is.
                    Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
                    Err(e) => {
                        failed = Some(e);
                        continue;
                    }
                }
            }
            self.conn.execute(
                "UPDATE clips SET trashed_at = ?1, orig_path = ?2, path = ?3 WHERE id = ?4",
                params![now, c.path.to_string_lossy(), dest.to_string_lossy(), c.id],
            )?;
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
            if path != orig && path.exists() {
                if let Some(dir) = orig.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let dest = if orig.exists() { unique_path(orig.parent().unwrap_or(Path::new(".")), &orig) } else { orig };
                match std::fs::rename(&path, &dest) {
                    Ok(()) => target = dest,
                    Err(e) => {
                        failed = Some(e);
                        continue;
                    }
                }
            }
            self.conn.execute(
                "UPDATE clips SET trashed_at = NULL, orig_path = NULL, path = ?1 WHERE id = ?2",
                params![target.to_string_lossy(), id],
            )?;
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
            if c.path.exists() {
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

    /// Drop rows whose file is gone, but only when the clips folder itself is
    /// reachable (so an unplugged drive doesn't wipe the library). A linked
    /// clip (left in another app's folder) goes only if its own folder is
    /// there but the file isn't.
    pub fn prune_missing(&self, clips_root: &Path) -> usize {
        let missing: Vec<i64> = self
            .clips()
            .into_iter()
            .filter(|c| !c.path.exists())
            .filter(|c| {
                if c.linked && c.trashed_at.is_none() {
                    c.path.parent().is_some_and(|d| d.exists())
                } else {
                    clips_root.exists()
                }
            })
            .map(|c| c.id)
            .collect();
        for id in &missing {
            let _ = self.conn.execute("DELETE FROM clips WHERE id = ?1", params![id]);
        }
        missing.len()
    }

    /// Delete clips until the library fits in `max_gb`: the trash goes first
    /// (oldest deletion first), then the oldest clips. Favorites and clips in
    /// any album are never touched unless they're in the trash. Returns how
    /// many were deleted. Linked clips (in another app's folder) neither count
    /// nor get deleted, unless the user trashed them.
    pub fn cleanup(&self, max_gb: f64) -> usize {
        let limit = (max_gb * 1024.0 * 1024.0 * 1024.0) as u64;
        let clips: Vec<Clip> = self.clips().into_iter().filter(Clip::owned).collect();
        let mut total: u64 = clips.iter().map(|c| c.size).sum();
        if total <= limit {
            return 0;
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
            // Cleanup deletes permanently: the point is to free disk space.
            if c.path.exists() && std::fs::remove_file(&c.path).is_err() {
                continue;
            }
            if let Some(t) = &c.thumb {
                let _ = std::fs::remove_file(t);
            }
            let _ = self.conn.execute("DELETE FROM clips WHERE id = ?1", params![c.id]);
            total = total.saturating_sub(c.size);
            removed += 1;
        }
        removed
    }

    /// Size of the clips Raven looks after, and of linked ones (left in
    /// another app's folder).
    pub fn total_size(&self) -> (u64, u64) {
        self.conn
            .query_row(
                "SELECT COALESCE(SUM(CASE WHEN linked = 0 OR trashed_at IS NOT NULL THEN size END), 0),
                        COALESCE(SUM(CASE WHEN linked <> 0 AND trashed_at IS NULL THEN size END), 0)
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
