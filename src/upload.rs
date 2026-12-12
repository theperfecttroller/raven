//! Uploading clips to a Raven clip host (the Worker in `upload-worker/`) and
//! getting a share link back.
//!
//! Uploads run on their own thread and keep going when the clip page is
//! closed; the page polls `state()` to show progress and picks up the result.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::json;

use crate::library::{Clip, Library, Upload};
use crate::{ffmpeg, paths};

#[derive(Debug, Clone)]
pub enum State {
    Running { sent: u64, total: u64 },
    Done(Upload),
    Failed(String),
    Cancelled,
}

struct Job {
    state: State,
    cancel: Arc<AtomicBool>,
}

/// Uploads by clip id. Finished ones stay until the clip page collects them.
static JOBS: Mutex<BTreeMap<i64, Job>> = Mutex::new(BTreeMap::new());

static EVENTS: std::sync::OnceLock<crossbeam_channel::Sender<crate::events::AppEvent>> = std::sync::OnceLock::new();

pub fn init(events: crossbeam_channel::Sender<crate::events::AppEvent>) {
    let _ = EVENTS.set(events);
}

pub fn running(id: i64) -> bool {
    matches!(state(id), Some(State::Running { .. }))
}

/// Parts sent at the same time.
const PARALLEL_PARTS: u64 = 4;

/// An upload is going on (updates wait for it).
pub fn any_running() -> bool {
    JOBS.lock().values().any(|j| matches!(j.state, State::Running { .. }))
}

pub fn state(clip_id: i64) -> Option<State> {
    JOBS.lock().get(&clip_id).map(|j| j.state.clone())
}

/// Remove and return a finished upload's result (None while it's running).
pub fn take_finished(clip_id: i64) -> Option<State> {
    let mut jobs = JOBS.lock();
    match jobs.get(&clip_id) {
        Some(j) if !matches!(j.state, State::Running { .. }) => jobs.remove(&clip_id).map(|j| j.state),
        _ => None,
    }
}

pub fn cancel(clip_id: i64) {
    if let Some(j) = JOBS.lock().get(&clip_id) {
        j.cancel.store(true, Ordering::Relaxed);
    }
}

/// Start uploading `clip` in the background.
pub fn start(clip: &Clip, server: &str, key: &str, library: Arc<Mutex<Library>>) -> Result<()> {
    let server = normalize_server(server)?;
    let key = key.trim().to_string();
    if key.is_empty() {
        bail!("Add your upload key in Settings → Advanced → Uploads first.");
    }
    let total = std::fs::metadata(&clip.path).map(|m| m.len()).map_err(|_| anyhow!("The clip file is missing."))?;
    let cancel = Arc::new(AtomicBool::new(false));
    let guard = library.lock();
    anyhow::ensure!(guard.clip(clip.id).is_some_and(|c| c.path == clip.path && c.revision == clip.revision && c.trashed_at.is_none()),
        "The clip changed. Reopen it and try again.");
    {
        let mut jobs = JOBS.lock();
        if matches!(jobs.get(&clip.id), Some(Job { state: State::Running { .. }, .. })) {
            bail!("This clip is already uploading.");
        }
        jobs.insert(clip.id, Job { state: State::Running { sent: 0, total }, cancel: cancel.clone() });
    }
    drop(guard);
    let id = clip.id;
    let clip = clip.clone();
    let spawned = std::thread::Builder::new().name(format!("upload-{}", clip.id)).spawn(move || {
        let result = run(&clip, &server, &key, &cancel);
        let state = match result {
            Ok(up) => match library.lock().finish_upload(clip.id, clip.revision, &up) {
                Ok(true) => State::Done(up),
                Ok(false) => State::Failed("The recording changed. The uploaded version is listed under earlier uploads.".into()),
                Err(e) => State::Failed(format!("Couldn't save the share link ({e}). Uploaded copy: {}", up.url)),
            },
            Err(_) if cancel.load(Ordering::Relaxed) => State::Cancelled,
            Err(e) => {
                paths::log(format!("upload {} failed: {e:#}", clip.id));
                State::Failed(e.to_string())
            }
        };
        if let Some(j) = JOBS.lock().get_mut(&clip.id) {
            j.state = state;
        }
        if let Some(tx) = EVENTS.get() {
            let _ = tx.send(crate::events::AppEvent::LibraryChanged);
        }
    });
    if let Err(e) = spawned {
        JOBS.lock().remove(&id);
        return Err(e.into());
    }
    Ok(())
}

/// Delete an upload from the host before it expires.
pub fn delete(upload: &Upload) -> Result<()> {
    let origin = origin(&upload.url);
    let resp = agent()
        .delete(format!("{origin}/api/clips/{}", upload.id))
        .header("X-Delete-Token", &upload.delete_token)
        .call();
    reply::<serde_json::Value>(resp).map(|_| ())
}

#[derive(Deserialize)]
struct KeepReply {
    /// Unix milliseconds, or null when kept.
    expires: Option<i64>,
}

/// Keep an upload for good (`keep`), or let it expire again; returns the new
/// `expires_at` (`Upload::KEPT` when kept).
pub fn set_kept(upload: &Upload, keep: bool) -> Result<i64> {
    let origin = origin(&upload.url);
    let url = format!("{origin}/api/clips/{}/keep", upload.id);
    let agent = agent();
    let resp = if keep {
        agent.post(&url).header("X-Delete-Token", &upload.delete_token).send_empty()
    } else {
        agent.delete(&url).header("X-Delete-Token", &upload.delete_token).call()
    };
    let r: KeepReply = reply(resp)?;
    Ok(match r.expires {
        Some(ms) => ms / 1000,
        None => Upload::KEPT,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Started {
    id: String,
    upload_id: String,
    part_size: u64,
    delete_token: String,
}

#[derive(Deserialize)]
struct Part {
    etag: String,
}

#[derive(Deserialize)]
struct Completed {
    url: String,
    /// Unix milliseconds.
    expires: i64,
}

fn run(clip: &Clip, server: &str, key: &str, cancel: &AtomicBool) -> Result<Upload> {
    let probe = ffmpeg::probe(&clip.path);
    let Some(info) = probe.as_ref() else {
        // Can't tell the tracks apart: send the file as it is.
        let total = std::fs::metadata(&clip.path)?.len();
        return send(clip, &clip.path, None, server, key, total, cancel);
    };
    // Browsers and Discord only play the first audio track, so upload a copy
    // with System, Discord and Microphone mixed together.
    let copy = std::env::temp_dir().join(format!("raven-upload-{}-{}.mp4", std::process::id(), clip.id));
    let result = (|| {
        ffmpeg::share_copy(&clip.path, &copy, info.tracks.len())?;
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let total = std::fs::metadata(&copy)?.len();
        if let Some(j) = JOBS.lock().get_mut(&clip.id) {
            j.state = State::Running { sent: 0, total };
        }
        send(clip, &copy, Some(info), server, key, total, cancel)
    })();
    let _ = std::fs::remove_file(&copy);
    result
}

/// Upload `path` (the clip, or its share copy) as `clip`.
fn send(clip: &Clip, path: &Path, probe: Option<&ffmpeg::Probe>, server: &str, key: &str, total: u64, cancel: &AtomicBool) -> Result<Upload> {
    let agent = agent();
    let auth = format!("Bearer {key}");
    let started: Started = reply(
        agent.post(format!("{server}/api/uploads")).header("Authorization", &auth).send_json(json!({
            "size": total,
            "title": clip.title,
            "game": clip.app,
            "width": probe.map(|p| p.width).unwrap_or(0),
            "height": probe.map(|p| p.height).unwrap_or(0),
            "duration": clip.duration,
        })),
    )?;
    let base = format!("{server}/api/uploads/{}", started.id);
    let abort = || {
        let _ = agent.delete(format!("{base}?uploadId={}", started.upload_id)).header("Authorization", &auth).call();
    };

    let result = (|| -> Result<Completed> {
        let part_size = started.part_size.clamp(5 << 20, 95 << 20);
        let count = total.div_ceil(part_size);
        // Several parts at once: one at a time leaves the connection idle
        // while each part is confirmed (about 30% slower in testing).
        let next = AtomicU64::new(1);
        let sent = AtomicU64::new(0);
        let done: Mutex<Vec<(u64, String)>> = Mutex::new(Vec::new());
        let failed: Mutex<Option<anyhow::Error>> = Mutex::new(None);
        std::thread::scope(|s| {
            for _ in 0..PARALLEL_PARTS.min(count) {
                s.spawn(|| {
                    let worker = || -> Result<()> {
                        let mut file = std::fs::File::open(path)?;
                        let mut buf = vec![0u8; part_size as usize];
                        loop {
                            if failed.lock().is_some() || cancel.load(Ordering::Relaxed) {
                                return Ok(());
                            }
                            let n = next.fetch_add(1, Ordering::Relaxed);
                            if n > count {
                                return Ok(());
                            }
                            let offset = (n - 1) * part_size;
                            let want = part_size.min(total - offset) as usize;
                            file.seek(SeekFrom::Start(offset))?;
                            let len = read_full(&mut file, &mut buf[..want])?;
                            if len != want {
                                bail!("The clip file changed while uploading.");
                            }
                            let etag = with_retries(cancel, || {
                                // Count bytes as they go out so the progress bar moves smoothly.
                                let mut body = Counting { data: &buf[..len], counted: 0, sent: &sent, clip_id: clip.id, total };
                                let r = reply::<Part>(
                                    agent
                                        .put(format!("{base}/parts/{n}?uploadId={}", started.upload_id))
                                        .header("Authorization", &auth)
                                        .header("Content-Length", len.to_string())
                                        .send(ureq::SendBody::from_reader(&mut body)),
                                );
                                if r.is_err() {
                                    sent.fetch_sub(body.counted, Ordering::Relaxed); // it'll be sent again
                                }
                                r
                            })?
                            .etag;
                            done.lock().push((n, etag));
                        }
                    };
                    if let Err(e) = worker() {
                        failed.lock().get_or_insert(e);
                    }
                });
            }
        });
        if let Some(e) = failed.into_inner() {
            return Err(e);
        }
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let mut done = done.into_inner();
        done.sort_by_key(|(n, _)| *n);
        let parts: Vec<_> = done.into_iter().map(|(n, etag)| json!({ "partNumber": n, "etag": etag })).collect();
        if let Some(thumb) = clip.thumb.as_deref().filter(|p| p.exists()) {
            if let Err(e) = put_thumb(&agent, &base, &auth, thumb) {
                paths::log(format!("upload {}: thumbnail failed: {e}", clip.id)); // the link still works
            }
        }
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        reply(
            agent
                .post(format!("{base}/complete?uploadId={}", started.upload_id))
                .header("Authorization", &auth)
                .send_json(json!({ "parts": parts })),
        )
    })();

    match result {
        Ok(done) => Ok(Upload {
            url: done.url,
            id: started.id,
            delete_token: started.delete_token,
            expires_at: done.expires / 1000,
        }),
        Err(e) => {
            abort();
            Err(e)
        }
    }
}

fn put_thumb(agent: &ureq::Agent, base: &str, auth: &str, thumb: &Path) -> Result<()> {
    let bytes = std::fs::read(thumb)?;
    reply::<serde_json::Value>(
        agent.put(format!("{base}/thumb")).header("Authorization", auth).header("Content-Type", "image/jpeg").send(&bytes[..]),
    )
    .map(|_| ())
}

/// Try a part up to 3 times: home connections drop now and then.
fn with_retries<T>(cancel: &AtomicBool, mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut last = None;
    for attempt in 0..3 {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        match f() {
            Ok(v) => return Ok(v),
            Err(e) if e.is::<Rejected>() => return Err(e), // the server said no; retrying won't help
            Err(e) => {
                last = Some(e);
                std::thread::sleep(Duration::from_secs(1 + attempt * 2));
            }
        }
    }
    Err(last.unwrap())
}

/// A part's bytes, adding to the upload's progress as ureq reads them.
struct Counting<'a> {
    data: &'a [u8],
    counted: u64,
    sent: &'a AtomicU64,
    clip_id: i64,
    total: u64,
}

impl Read for Counting<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = self.data.read(out)?;
        if n > 0 {
            self.counted += n as u64;
            let sent = self.sent.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
            if let Some(j) = JOBS.lock().get_mut(&self.clip_id) {
                j.state = State::Running { sent: sent.min(self.total), total: self.total };
            }
        }
        Ok(n)
    }
}

/// Fill `buf` from `r`; returns fewer bytes only at the end of the file.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// An error message from the clip host itself (wrong key, storage full, ...).
#[derive(Debug)]
struct Rejected(String);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Rejected {}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(15)))
        // A 10 MB part on a slow upload link can take a while.
        .timeout_send_body(Some(Duration::from_secs(300)))
        .timeout_recv_response(Some(Duration::from_secs(120)))
        .build()
        .into()
}

pub(crate) fn reply<T: DeserializeOwned>(resp: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<T> {
    let mut resp = resp.map_err(|e| anyhow!("Couldn't reach the upload server ({e})."))?;
    let status = resp.status();
    if !status.is_success() {
        let msg = resp
            .body_mut()
            .read_json::<serde_json::Value>()
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
            .unwrap_or_else(|| format!("The upload server answered {status}."));
        return Err(Rejected(msg).into());
    }
    resp.body_mut().read_json::<T>().map_err(|e| anyhow!("The upload server sent something unexpected ({e})."))
}

/// "https://host/videos/abc" -> "https://host": the host the link came from,
/// whatever its path looks like.
fn origin(url: &str) -> &str {
    let after_scheme = url.find("://").map(|i| i + 3).unwrap_or(0);
    match url[after_scheme..].find('/') {
        Some(i) => &url[..after_scheme + i],
        None => url,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn origin() {
        assert_eq!(super::origin("https://clips.example.com/videos/a8Kx2bQz"), "https://clips.example.com");
        assert_eq!(super::origin("https://x.workers.dev/v/a8Kx2bQz"), "https://x.workers.dev");
        assert_eq!(super::origin("https://x.workers.dev"), "https://x.workers.dev");
    }
}

/// "raven-clips.x.workers.dev/" -> "https://raven-clips.x.workers.dev"
pub fn normalize_server(server: &str) -> Result<String> {
    let s = server.trim().trim_end_matches('/');
    if s.is_empty() {
        bail!("Add your upload server in Settings → Advanced → Uploads first.");
    }
    Ok(if s.starts_with("http://") || s.starts_with("https://") { s.to_string() } else { format!("https://{s}") })
}

