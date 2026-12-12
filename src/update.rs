//! Updating Raven itself.
//!
//! New versions come from GitHub's releases for `GITHUB_REPO`. A clip host
//! (the Worker in `upload-worker/`) can hand them out too: `package.ps1
//! -Publish` puts each release zip there, and Raven asks it first when an
//! upload server and key are set up, falling back to GitHub if that server has
//! no releases (someone running their own host). Raven downloads and unpacks
//! a newer version into
//! `%APPDATA%\Raven\update\Raven-v<version>\`, and installs it by renaming the
//! running files aside (Windows allows that for running programs) and copying
//! the new ones in, then starting the new raven.exe and quitting.
//!
//! A downloaded update installs when the user presses Restart, when they've
//! been away from the PC for a while (if automatic updates are on), or the next
//! time Raven starts.

use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::Sender;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::Settings;
use crate::events::AppEvent;
use crate::{paths, upload};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// How often the background check runs.
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// A downloaded update installs by itself after this long without keyboard or
/// mouse input (the replay buffer is lost on restart, so not mid-game).
const IDLE_BEFORE_INSTALL: Duration = Duration::from_secs(15 * 60);
/// Written into a staged update's folder once it's complete and verified.
const READY_MARK: &str = ".raven-update-ready";
/// Suffix for files moved aside during an install; removed on the next start.
const OLD_SUFFIX: &str = ".raven-old";
/// Written next to raven.exe by `install`: what the update replaced, so a
/// new version that fails to start can be swapped back for the old one.
const TRIAL_MARK: &str = ".raven-update-trial";
/// A new version has proved itself once it has run this long (or quit normally).
const TRIAL_TIME: Duration = Duration::from_secs(60);
/// In the data folder: a version that failed to start and was undone. Background
/// checks don't install it again; "Check for updates" does.
const BAD_VERSION_FILE: &str = "update-failed-version.txt";

/// An installed update that hasn't proved itself yet (see `check_trial`).
#[derive(Debug, Serialize, Deserialize)]
struct Trial {
    /// Version before the update, and the one installed.
    from: String,
    to: String,
    /// How many times the new version has started.
    starts: u32,
    /// Each file the update wrote, and where the file it replaced was moved
    /// (`None` if the update added it).
    files: Vec<(PathBuf, Option<PathBuf>)>,
}

/// Where public releases live ("owner/repo"). A fork can build with
/// `RAVEN_GITHUB_REPO=owner/repo` to update from its own releases.
pub const GITHUB_REPO: &str = match option_env!("RAVEN_GITHUB_REPO") {
    Some(repo) => repo,
    None => "theperfecttroller/raven",
};

#[derive(Debug, Clone, Deserialize)]
struct Release {
    version: String,
    size: u64,
    sha256: String,
    url: String,
}

/// The parts of GitHub's "latest release" answer the updater uses.
#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    size: u64,
    /// "sha256:<hex>" (GitHub adds it to every uploaded file).
    digest: Option<String>,
    browser_download_url: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Idle,
    Checking,
    UpToDate,
    /// A newer version exists but this copy was built from source.
    Available(String),
    Downloading { version: String, got: u64, total: u64 },
    /// Downloaded and unpacked; installs on restart.
    Ready(String),
    Failed(String),
}

static STATUS: Mutex<Status> = Mutex::new(Status::Idle);
static BUSY: AtomicBool = AtomicBool::new(false);
static EVENTS: OnceLock<Sender<AppEvent>> = OnceLock::new();

pub fn status() -> Status {
    STATUS.lock().clone()
}

fn set(s: Status) {
    *STATUS.lock() = s;
    if let Some(tx) = EVENTS.get() {
        let _ = tx.send(AppEvent::UpdateChanged);
    }
}

/// This copy's version. `RAVEN_FAKE_VERSION` pretends to be another one, for
/// testing updates.
pub fn current_version() -> String {
    match std::env::var("RAVEN_FAKE_VERSION") {
        Ok(v) if !v.trim().is_empty() => v.trim().to_string(),
        _ => env!("CARGO_PKG_VERSION").to_string(),
    }
}

/// Running straight out of Cargo's target folder: updated with git and a
/// rebuild, never by replacing the exe.
pub fn is_source_build() -> bool {
    is_build_dir(&paths::exe_dir())
}

fn is_build_dir(dir: &Path) -> bool {
    let path = dir.to_string_lossy().to_lowercase();
    path.ends_with(r"\target\release") || path.ends_with(r"\target\debug")
        || path.contains(r"\target\debug\build\") || path.contains(r"\target\release\build\")
}

fn version_parts(v: &str) -> Vec<u64> {
    let core = v.trim().trim_start_matches('v').split(['-', '+']).next().unwrap_or("");
    core.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

/// `candidate` is a later version than `current` ("0.1.10" > "0.1.9").
pub fn is_newer(candidate: &str, current: &str) -> bool {
    let (a, b) = (version_parts(candidate), version_parts(current));
    let n = a.len().max(b.len());
    let get = |v: &Vec<u64>, i: usize| v.get(i).copied().unwrap_or(0);
    (0..n).map(|i| get(&a, i).cmp(&get(&b, i))).find(|o| o.is_ne()) == Some(std::cmp::Ordering::Greater)
}

fn update_dir() -> PathBuf {
    paths::data_dir().join("update")
}

fn staged_dir(version: &str) -> PathBuf {
    update_dir().join(format!("Raven-v{version}"))
}

/// The newest complete download that's newer than this copy.
pub fn staged() -> Option<(String, PathBuf)> {
    if is_source_build() || trial_path().exists() {
        return None;
    }
    let current = current_version();
    let mut best: Option<(String, PathBuf)> = None;
    for e in std::fs::read_dir(update_dir()).ok()?.flatten() {
        let dir = e.path();
        let Ok(version) = std::fs::read_to_string(dir.join(READY_MARK)) else { continue };
        let version = version.trim().to_string();
        if is_newer(&version, &current) && best.as_ref().is_none_or(|(b, _)| is_newer(&version, b)) {
            best = Some((version, dir));
        }
    }
    best
}

/// Start the background checks (and automatic installs). Call once.
pub fn start(events: Sender<AppEvent>) {
    let _ = EVENTS.set(events.clone());
    if let Some((v, _)) = staged() {
        // Downloaded earlier but couldn't install at start (see main).
        set(Status::Ready(v));
    } else if let Some(bad) = bad_version() {
        set(Status::Failed(failed_message(&bad)));
    }
    if on_trial() {
        // Running a minute proves a fresh update works.
        std::thread::spawn(|| {
            std::thread::sleep(TRIAL_TIME);
            trial_passed();
        });
    }
    // RAVEN_UPDATE_FAST=1 (testing): check after 5 s and install without
    // waiting for the PC to be idle.
    let fast = std::env::var_os("RAVEN_UPDATE_FAST").is_some_and(|v| v == "1");
    let (first_wait, idle_needed, tick) = if fast {
        (Duration::from_secs(5), Duration::ZERO, Duration::from_secs(5))
    } else {
        (Duration::from_secs(60), IDLE_BEFORE_INSTALL, Duration::from_secs(60))
    };
    std::thread::Builder::new()
        .name("raven-update".into())
        .spawn(move || {
            // Let recording get going first.
            std::thread::sleep(first_wait);
            let mut last_check: Option<Instant> = None;
            let mut asked_to_install = false;
            loop {
                let settings = Settings::load();
                if settings.auto_update && last_check.is_none_or(|t| t.elapsed() >= CHECK_EVERY) {
                    last_check = Some(Instant::now());
                    check_now(false);
                }
                let ready = matches!(status(), Status::Ready(_));
                if !ready {
                    asked_to_install = false;
                } else if settings.auto_update
                    && !asked_to_install
                    && idle_time() >= idle_needed
                    && !upload::any_running()
                {
                    paths::log("update: installing while the PC is idle");
                    asked_to_install = true;
                    let _ = events.send(AppEvent::InstallUpdate);
                }
                std::thread::sleep(tick);
            }
        })
        .expect("spawn update thread");
}

/// Check for a newer version and download it. `manual` (the Settings button)
/// shows failures; background checks just log them.
pub fn check_now(manual: bool) {
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let before = status();
        if manual || !matches!(before, Status::Ready(_)) {
            set(Status::Checking);
        }
        let result = check_and_download(manual);
        BUSY.store(false, Ordering::SeqCst);
        match result {
            Ok(s) => set(s),
            Err(e) => {
                paths::log(format!("update check failed: {e:#}"));
                if manual {
                    set(Status::Failed(e.to_string()));
                } else {
                    set(if matches!(before, Status::Ready(_)) { before } else { Status::Idle });
                }
            }
        }
    });
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_recv_body(Some(Duration::from_secs(30 * 60)))
        .build()
        .into()
}

/// Where an update comes from: a clip host (with the key to ask it), or GitHub.
enum Source {
    Server { server: String, auth: String },
    Github,
}

/// The newest release: from the upload server if one is set up and has
/// releases, otherwise from GitHub.
fn latest(agent: &ureq::Agent) -> Result<(Release, Source)> {
    let settings = Settings::load();
    let key = settings.upload_key.trim();
    if let (Ok(server), false) = (upload::normalize_server(&settings.upload_server), key.is_empty()) {
        let auth = format!("Bearer {key}");
        let asked = agent.get(format!("{server}/api/releases/latest")).header("Authorization", &auth).call();
        match upload::reply::<Release>(asked) {
            Ok(release) => return Ok((release, Source::Server { server, auth })),
            Err(e) => paths::log(format!("update: the upload server has no release for us ({e:#}); asking GitHub")),
        }
    }
    Ok((latest_on_github(agent)?, Source::Github))
}

fn latest_on_github(agent: &ureq::Agent) -> Result<Release> {
    let mut resp = agent
        .get(format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest"))
        .header("User-Agent", "Raven-updater")
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| anyhow!("Couldn't reach GitHub ({e})."))?;
    let status = resp.status();
    if status == 404 {
        bail!("No Raven releases were found on GitHub ({GITHUB_REPO}).");
    }
    if !status.is_success() {
        bail!("GitHub answered {status}. Try again later.");
    }
    let gh: GithubRelease =
        resp.body_mut().read_json().map_err(|e| anyhow!("GitHub sent something unexpected ({e})."))?;
    github_release(gh)
}

/// Turn GitHub's answer into a release: the version from the tag, and the
/// `Raven-v<version>.zip` file with its size and SHA-256.
fn github_release(gh: GithubRelease) -> Result<Release> {
    let version = gh.tag_name.trim_start_matches('v').to_string();
    let name = format!("Raven-v{version}.zip");
    let asset = gh
        .assets
        .into_iter()
        .find(|a| a.name == name)
        .ok_or_else(|| anyhow!("The newest release on GitHub ({version}) has no {name} to download."))?;
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .ok_or_else(|| anyhow!("GitHub didn't say what {name} should look like, so it can't be checked."))?
        .to_string();
    Ok(Release { version, size: asset.size, sha256, url: asset.browser_download_url })
}

fn check_and_download(manual: bool) -> Result<Status> {
    let agent = agent();
    let (release, source) = latest(&agent)?;
    let current = current_version();
    let from = if matches!(source, Source::Github) { "GitHub" } else { "the server" };
    paths::log(format!("update: this is {current}, {from} has {}", release.version));
    if !is_newer(&release.version, &current) {
        return Ok(Status::UpToDate);
    }
    if is_source_build() {
        return Ok(Status::Available(release.version));
    }
    // Undone once already: only install it again when asked to.
    if bad_version().as_deref() == Some(release.version.as_str()) {
        if !manual {
            return Ok(Status::Failed(failed_message(&release.version)));
        }
        let _ = std::fs::remove_file(paths::data_dir().join(BAD_VERSION_FILE));
    }
    if staged().is_some_and(|(v, _)| v == release.version) {
        return Ok(Status::Ready(release.version));
    }
    download(&agent, &source, &release)?;
    paths::log(format!("update: Raven {} is downloaded and ready", release.version));
    Ok(Status::Ready(release.version))
}

fn download(agent: &ureq::Agent, source: &Source, release: &Release) -> Result<()> {
    let version = &release.version;
    if version.is_empty() || !version.chars().all(|c| c.is_ascii_alphanumeric() || ".-".contains(c)) {
        bail!("The update server sent a strange version number.");
    }
    let dir = update_dir();
    // Only one download is kept: clear out older ones.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let zip = dir.join(format!("Raven-v{version}.zip"));

    // A clip host sends a path ("/api/releases/files/...") to fetch from
    // itself, with the key; GitHub sends a full address that needs nothing.
    let request = match source {
        Source::Server { server, auth } => {
            let url = if release.url.starts_with('/') { format!("{server}{}", release.url) } else { release.url.clone() };
            agent.get(&url).header("Authorization", auth)
        }
        Source::Github => agent.get(&release.url).header("User-Agent", "Raven-updater"),
    };
    let resp = request.call().map_err(|e| anyhow!("Couldn't download the update ({e})."))?;
    if !resp.status().is_success() {
        bail!("Couldn't download the update (the server answered {}).", resp.status());
    }
    let mut body = resp.into_body().into_reader();
    let mut file = std::fs::File::create(&zip).context("couldn't save the update")?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut got = 0u64;
    let mut last_report = Instant::now();
    set(Status::Downloading { version: version.clone(), got: 0, total: release.size });
    loop {
        let n = body.read(&mut buf).map_err(|e| anyhow!("The download stopped ({e})."))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).context("couldn't save the update")?;
        hasher.update(&buf[..n]);
        got += n as u64;
        if last_report.elapsed() >= Duration::from_millis(250) {
            last_report = Instant::now();
            set(Status::Downloading { version: version.clone(), got, total: release.size });
        }
    }
    file.flush()?;
    drop(file);
    let hash: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if got != release.size || hash != release.sha256.to_lowercase() {
        let _ = std::fs::remove_file(&zip);
        bail!("The update didn't download correctly. Try again.");
    }

    // Unpack with Windows' own tar (it reads zip files).
    let staging = staged_dir(version);
    std::fs::create_dir_all(&staging)?;
    let tar = std::env::var_os("SystemRoot")
        .map(|r| PathBuf::from(r).join("System32").join("tar.exe"))
        .unwrap_or_else(|| PathBuf::from("tar.exe"));
    let ok = std::process::Command::new(tar)
        .arg("-xf")
        .arg(&zip)
        .arg("-C")
        .arg(&staging)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let _ = std::fs::remove_file(&zip);
    if !ok || !staging.join("raven.exe").is_file() {
        let _ = std::fs::remove_dir_all(&staging);
        bail!("Couldn't unpack the update.");
    }
    std::fs::write(staging.join(READY_MARK), version)?;
    Ok(())
}

/// Every file under `dir`, as paths relative to it.
fn files_in(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for entry in std::fs::read_dir(dir.join(&rel))? {
            let entry = entry?;
            let r = rel.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                stack.push(r);
            } else {
                out.push(r);
            }
        }
    }
    Ok(out)
}

/// Move `path` aside so a new file can take its place (works on running exes).
fn move_aside(path: &Path) -> Result<PathBuf> {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
    for n in 0..20 {
        let aside = path.with_file_name(if n == 0 { format!("{name}{OLD_SUFFIX}") } else { format!("{name}{OLD_SUFFIX}{n}") });
        match paths::move_new(path, &aside) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("couldn't replace {}", path.display())),
        }
        return Ok(aside);
    }
    bail!("couldn't replace {}", path.display())
}

/// Copy a staged update over this copy of Raven. On failure everything is put
/// back the way it was. The staged files are removed once installed, so a
/// broken update can't install itself over and over.
pub fn install(staged: &Path) -> Result<()> {
    anyhow::ensure!(!is_source_build(), "Source builds must be updated by rebuilding");
    anyhow::ensure!(!trial_path().exists(), "Previous update is still being verified");
    anyhow::ensure!(staged.join("raven.exe").is_file(), "Missing staged Raven executable");
    let target = paths::exe_dir();
    let to = std::fs::read_to_string(staged.join(READY_MARK))?.trim().to_string();
    let files: Vec<_> = files_in(staged)?.into_iter()
        .filter(|rel| rel.as_os_str() != READY_MARK)
        .map(|rel| (target.join(&rel), Some(staged.join(rel))))
        .collect();
    if let Err(e) = replace_files(&files, |done| {
        write_trial(&Trial { from: current_version(), to, starts: 0, files: done.to_vec() })
    }) {
        let msg = format!(
            "Couldn't install the update: {e:#}. If Raven is in a protected folder such as Program Files, \
             move it somewhere like Documents."
        );
        paths::log(&msg);
        set(Status::Failed(msg.clone()));
        bail!(msg);
    }
    let _ = std::fs::remove_dir_all(update_dir());
    paths::log(format!("update: installed into {}", target.display()));
    Ok(())
}

fn trial_path() -> PathBuf {
    paths::exe_dir().join(TRIAL_MARK)
}

fn read_trial() -> Option<Trial> {
    serde_json::from_str(&std::fs::read_to_string(trial_path()).ok()?).ok()
}

fn write_trial(trial: &Trial) -> Result<()> {
    let tmp = tempfile::NamedTempFile::new_in(paths::exe_dir())?;
    std::fs::write(tmp.path(), serde_json::to_string_pretty(trial)?)?;
    tmp.persist(trial_path())?;
    crate::shell::hide(&trial_path());
    Ok(())
}

type Replacement = (PathBuf, Option<PathBuf>);

fn discard_backups(files: &[Replacement]) {
    for (_, aside) in files {
        if let Some(path) = aside {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Stage every copy on its destination drive before touching any installed
/// file. Undo a failed install or rollback with renames, even on a full disk.
fn replace_files(files: &[Replacement], commit: impl FnOnce(&[Replacement]) -> Result<()>) -> Result<()> {
    let mut prepared = Vec::new();
    for (dest, source) in files {
        let copy = if let Some(source) = source {
            let dir = dest.parent().context("missing update folder")?;
            std::fs::create_dir_all(dir)?;
            let tmp = tempfile::NamedTempFile::new_in(dir)?.into_temp_path();
            std::fs::copy(source, &tmp).with_context(|| format!("reading {}", source.display()))?;
            Some(tmp)
        } else { None };
        prepared.push((dest, copy));
    }
    let mut displaced = Vec::new();
    let result = (|| -> Result<()> {
        for (dest, copy) in prepared {
            let aside = if dest.try_exists()? { Some(move_aside(dest)?) } else { None };
            displaced.push((dest.clone(), aside));
            if let Some(tmp) = copy {
                tmp.persist_noclobber(dest)?;
            }
        }
        commit(&displaced)
    })();
    if let Err(e) = result {
        let mut failures = Vec::new();
        for (dest, aside) in displaced.into_iter().rev() {
            let undo = if let Some(current) = aside {
                std::fs::rename(current, &dest)
            } else {
                match std::fs::remove_file(&dest) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    result => result,
                }
            };
            if let Err(err) = undo {
                failures.push(format!("{} ({err})", dest.display()));
            }
        }
        if !failures.is_empty() {
            bail!("{e:#}. Couldn't reinstate {}. Backups retained.", failures.join(", "));
        }
        return Err(e);
    }
    Ok(())
}

fn restore_files(files: &[Replacement]) -> Result<()> {
    replace_files(files, |displaced| {
        discard_backups(displaced);
        Ok(())
    })
}

static RECOVERY_FAILED: AtomicBool = AtomicBool::new(false);

/// Call first thing at startup. If this copy is a fresh update that already
/// started once without proving itself (it crashed, or was killed, within a
/// minute), put the previous version back and start that instead: returns
/// `true`, and this copy should exit. Otherwise counts this start (and, if an
/// update is on trial, `trial_passed` must be called once it has run a while).
pub fn check_trial(hidden: bool) -> bool {
    if is_source_build() {
        return false;
    }
    let Some(mut trial) = read_trial() else { return false };
    if trial.to != current_version() {
        // Not the version the trial is about (files replaced by hand?).
        let _ = std::fs::remove_file(trial_path());
        return false;
    }
    if trial.starts == 0 {
        trial.starts = 1;
        let _ = write_trial(&trial);
        return false;
    }
    paths::log(format!(
        "update: Raven {} didn't run properly after the update; going back to Raven {}",
        trial.to, trial.from
    ));
    if let Err(e) = restore_files(&trial.files) {
        RECOVERY_FAILED.store(true, Ordering::SeqCst);
        paths::log(format!("update: rollback incomplete, retained recovery files: {e:#}"));
        return false;
    }
    let _ = std::fs::remove_file(trial_path());
    discard_backups(&trial.files);
    let _ = std::fs::write(paths::data_dir().join(BAD_VERSION_FILE), &trial.to);
    if let Err(e) = relaunch(hidden) {
        paths::log(format!("update: couldn't start Raven {}: {e:#}", trial.from));
        return false;
    }
    true
}

/// Is an update on trial (see `check_trial`)?
pub fn on_trial() -> bool {
    !is_source_build() && !RECOVERY_FAILED.load(Ordering::SeqCst)
        && read_trial().is_some_and(|t| t.to == current_version())
}

/// The new version works: forget how to undo the update and delete the old
/// files. Does nothing in an older copy that is quitting for an update.
pub fn trial_passed() {
    if on_trial() {
        let Some(trial) = read_trial() else { return };
        if trial.to != current_version() || std::fs::remove_file(trial_path()).is_err() {
            return;
        }
        discard_backups(&trial.files);
        paths::log(format!("update: Raven {} works; removing the previous version", current_version()));
        clean_up();
    }
}

/// A version that failed to start here and was undone, if it's still newer.
fn bad_version() -> Option<String> {
    let v = std::fs::read_to_string(paths::data_dir().join(BAD_VERSION_FILE)).ok()?.trim().to_string();
    is_newer(&v, &current_version()).then_some(v)
}

fn failed_message(bad: &str) -> String {
    format!(
        "Raven {bad} didn't start properly on this PC, so Raven went back to {}. Press Check for updates \
         to try it again.",
        current_version()
    )
}

/// Start the freshly installed raven.exe (it waits for this one to exit).
pub fn relaunch(hidden: bool) -> Result<()> {
    let mut cmd = std::process::Command::new(paths::exe_dir().join("raven.exe"));
    cmd.arg("--updated");
    if hidden {
        cmd.arg("--minimized");
    }
    cmd.env_remove("RAVEN_FAKE_VERSION");
    cmd.spawn().context("couldn't start the new version")?;
    Ok(())
}

/// Clear downloads that are no longer newer than this copy.
pub fn clean_up() {
    if is_source_build() || trial_path().exists() {
        return;
    }
    // Only trial_passed and rollback remove individually recorded backups.
    if staged().is_none() {
        let _ = std::fs::remove_dir_all(update_dir());
    }
}

/// Time since the last keyboard or mouse input.
fn idle_time() -> Duration {
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        if !GetLastInputInfo(&mut info).as_bool() {
            return Duration::ZERO;
        }
        Duration::from_millis(GetTickCount().wrapping_sub(info.dwTime) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_builds_and_rollback_are_isolated() {
        assert!(is_build_dir(Path::new(r"D:\Raven\target\release")));
        assert!(!is_build_dir(Path::new(r"D:\Raven\release")));
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("raven.exe");
        let sentinel = tmp.path().join("raven.exe.raven-old");
        std::fs::write(&dest, b"before").unwrap();
        std::fs::write(&sentinel, b"unrelated").unwrap();
        let backup = move_aside(&dest).unwrap();
        std::fs::write(&dest, b"after").unwrap();
        let files = [(dest.clone(), Some(backup.clone()))];
        let missing = (tmp.path().join("another"), Some(tmp.path().join("missing")));
        assert!(restore_files(&[missing, files[0].clone()]).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"after");
        assert!(backup.exists());
        let added = tmp.path().join("new.txt");
        let install = [files[0].clone(), (added.clone(), Some(backup.clone()))];
        assert!(replace_files(&install, |_| anyhow::bail!("trial record failed")).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"after");
        assert!(!added.exists());
        restore_files(&files).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"before");
        discard_backups(&files);
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"unrelated");
    }

    #[test]
    fn versions() {
        assert!(is_newer("0.1.3", "0.1.2"));
        assert!(is_newer("0.1.10", "0.1.9"));
        assert!(is_newer("1.0", "0.9.9"));
        assert!(is_newer("v0.2.0", "0.1.99"));
        assert!(!is_newer("0.1.2", "0.1.2"));
        assert!(!is_newer("0.1.2", "0.1.10"));
        assert!(!is_newer("0.1", "0.1.0"));
    }

    /// GitHub's answer (trimmed from a real one): the zip is found by name and
    /// its digest becomes the hash to check; a release without one is refused.
    #[test]
    fn reads_github_releases() {
        let json = r#"{"tag_name":"v0.9.1","body":"notes","assets":[
            {"name":"other.txt","size":1,"digest":"sha256:00","browser_download_url":"https://x/other.txt"},
            {"name":"Raven-v0.9.1.zip","size":53968461,"digest":"sha256:09dc77b6","browser_download_url":"https://github.com/o/r/releases/download/v0.9.1/Raven-v0.9.1.zip"}]}"#;
        let r = super::github_release(serde_json::from_str(json).unwrap()).unwrap();
        assert_eq!(r.version, "0.9.1");
        assert_eq!(r.size, 53968461);
        assert_eq!(r.sha256, "09dc77b6");
        assert!(r.url.ends_with("/Raven-v0.9.1.zip"));

        let no_digest = r#"{"tag_name":"v1.0.0","assets":[{"name":"Raven-v1.0.0.zip","size":5,"browser_download_url":"https://x"}]}"#;
        assert!(super::github_release(serde_json::from_str(no_digest).unwrap()).is_err());
        let no_zip = r#"{"tag_name":"v1.0.0","assets":[]}"#;
        assert!(super::github_release(serde_json::from_str(no_zip).unwrap()).is_err());
    }
}
