# Working on Raven

Raven is a Windows replay recorder and clip library written in Rust. The optional
Cloudflare Worker hosts shared clips and a second update channel. The public
repository is [theperfecttroller/raven](https://github.com/theperfecttroller/raven).

## Keep this guide current

- Read this file at the start of work. Before finishing any change, check
  whether it affects the architecture, data ownership, recording behavior,
  build, tests, deployment, or standing project preferences documented here.
  Update the affected sections in the same change. Remove obsolete advice.
- Keep durable decisions and the reasons for them here. Put user-facing release
  history in [CHANGELOG.md](CHANGELOG.md), setup instructions in [README.md](README.md),
  and the current version in [Cargo.toml](Cargo.toml). Check the actual code and
  scripts when these disagree. Avoid copying transient test counts or job IDs.
- Prioritize stability and preservation of recordings. Reproduce bugs with
  disposable data, add focused regressions, then verify the affected workflows.
  Report what actually ran, what was skipped and any remaining risks. Test fixes
  before a requested version bump and repeat checks on the versioned build.
- Check `git status --short --branch` and the intended remote before making
  changes. Preserve unrelated work. Keep version bumps, commits, pushes,
  releases and production deployments within the user's request.
- This file is public-facing. Keep personal notes, recordings, credentials,
  deployment IDs and local configuration out of it and out of commits.
  `NOTES.md`, `site/`, `.claude/`, `bin/`, `target/` and
  `upload-worker/wrangler.local.jsonc` are local or generated.

## Writing for Raven

- Keep the README, new changelog entries and release notes short. Follow the
  tone of the Pocket README. Use lowercase headings and conversational wording,
  contractions, direct instructions and occasional short asides in parentheses.
  Keep actual filenames, keys, commands and UI labels recognizable. Put host
  setup in [upload-worker/README.md](upload-worker/README.md).
- Keep the changelog parser's version headings and bullets. Say what changed
  for the person using Raven, one short line per change. For example,
  `- fixed clips cutting off the last bit of audio`. Leave older entries alone
  unless asked to revise them.
- When committing, use a short subject about the actual change, e.g.
  `shortened the readme and moved server setup to upload-worker`. Skip
  commentary about authorship, style matching or the request itself.

## Where to start

All Rust paths below are under `src/`. This is a single Rust 2024 application.

| Area | Entry points and responsibilities |
| --- | --- |
| Startup and UI | `main.rs` handles single instance, update recovery and service startup. `events.rs` carries background events into the GPUI Kit UI in `ui.rs`. See `widgets.rs`, `tray.rs`, `popup.rs` and `icon_art.rs` for controls and Windows presentation. |
| Recording | `hotkey.rs` dispatches shortcuts. `recorder.rs` manages per-monitor capture, restarts and saves. `monitors.rs` maps screens to GPUs. `foreground.rs` identifies the app. `ffmpeg.rs` builds media commands, probes and exports. |
| Sound | `audio.rs` handles devices, audio sources and feeds. `proc_audio.rs` captures process audio. `app_audio.rs` mixes and separates app tracks. |
| Library | `library.rs` owns SQLite schema upgrades, clip metadata, trash, cleanup and share history. `medal.rs` imports links. `config.rs`, `paths.rs`, `disk.rs` and `shell.rs` handle settings, storage, Windows integration and uninstall. |
| Playback and editing | `clip_view.rs` coordinates the editor and sharing. `player.rs` owns playback, still frames and the scrub cache. |
| Sharing and updates | `upload.rs` runs background transfers. `upload-worker/src/index.js` implements the host. `update.rs` handles release discovery, staging and rollback. `changelog.rs` parses the embedded changelog. |

## Behavior to preserve

### Capture, sound and playback

- Keep expensive probing and media work off the UI thread. Release shared
  locks before re-entering capture methods or waiting for workers. In particular,
  `set_paused` calls `apply`, which takes the capture lock itself.
- Each recorder run has its own marked buffer. A pending save holds that run
  across restarts. Use private work directories, absolute quoted concat paths
  and no-overwrite publication. Two screens can save the same app in the same
  second. Preserve both files and their monitor labels.
- The buffer uses two-second MPEG-TS segments. Use the hotkey time, actual
  segment cut times and partial final segment to choose the replay interval.
  Keep the last delayed audio packets even when they fall in the next segment.
  Per-app mixing delays system and app audio by 400 ms. Microphone and video
  stay on the original timeline. Keep the delay and frame constants in sync.
  Select audible tracks after the delay using the saved interval.
- Each screen reports Recording after its first completed segment. Check the
  rolling index once a second, falling back to closed segments after missed
  updates. Restart only that screen after 30 missed startup polls or 15 during
  capture. Preserve pending saves and limit failure popups to one per screen
  per minute. A still desktop can be healthy.
- Preserve Desktop Duplication and multi-GPU fallback to Windows Graphics
  Capture. Native resolution avoids costly CPU scaling. Check the bundled
  FFmpeg for `gfxcapture` with `dup_frames` when changing capture support.
- Verify trim frame counts, time bases, track labels and decoded audio length.
  A correct container duration can hide missing audio. Keep quick-trim fallback,
  the 96 MiB decoded scrub cache budget and preview recovery after failed edits.
- Cancel hotkey assignment on navigation, focus loss, hiding and clearing.
  Ignore events queued for a previous assignment.
- Trim and Audio share one save action. Switching tabs preserves both edits.
  Reset only the active tab. Keep Replace original unavailable for Medal links.
- Keep Settings navigation visible while scrolling. Screen controls live under
  Recording, Medal import under Storage and popup preferences under App.
  Use shared heading styles and control widths. Keep related buttons together,
  with previews beside their controls and destructive actions clearly marked.
  Check layout at the minimum window size as well as the default size.
- The clip popup is a separate Windows overlay. Reuse the tray logo from
  `icon_art.rs`, match the dark app theme and check both outcomes at different
  display scales. Keep it click-through, non-activating and excluded from capture.
  Preview, clip results and recording alerts share position, size and duration.
  Changing these preferences must leave the replay buffer running.

### Files and metadata

- Settings, SQLite, thumbnails and logs normally live in `%APPDATA%\Raven`.
  The clips root defaults to `Videos\Raven`. Users can change it or disconnect
  drives. Preserve offline entries and their metadata until explicitly removed.
- Treat the clips root, `.buffer`, `.trash` and installation directory as
  potentially shared. Remove only known owned artifacts. Never sweep by a
  filename substring or recursively delete a shared directory. A failed restore
  must preserve the original path and allow retry.
- Medal originals stay in place. Trashing a link is logical, editing creates a
  copy and cleanup or uninstall must leave the source alone. Account for old
  versions that physically moved linked files into trash.
- Automatic cleanup considers owned files, trash first. Protect fresh saves for
  one minute, active uploads, and favorites or album members outside trash.
  Warn when the limit still cannot be met.
- Verify an export before replacement, preserve a recoverable original until
  the database change commits and handle recycle cancellation. Test migrations
  with older databases and preserve compatibility with update rollback.

### Sharing

- Clip IDs must survive deletion without reuse. Attach upload results to the
  matching clip revision. Previous URLs can still show unedited footage. Keep
  their deletion controls available and refresh state after background jobs.
- The Worker uses R2 for clips, releases and conditional lifetime records under
  `lifetime/`. KV stores upload keys and legacy lifetime settings. Coordinate
  keep and delete operations with scheduled cleanup. An accepted keep must
  survive a stale sweep. Never add a blanket expiry rule to `clips/`.

## Build and test on Windows

Use PowerShell in the repository root, stable Rust 1.100+ with MSVC, and Node.js
for Worker tests. `build.ps1` uses the local D: toolchain when present. For
direct Cargo commands, mirror it in the current shell.

```powershell
if (Test-Path 'D:\.rustup') { $env:RUSTUP_HOME = 'D:\.rustup' }
if (Test-Path 'D:\.cargo') { $env:CARGO_HOME = 'D:\.cargo' }
rustup run stable rustc --version
rustup run stable cargo build --release --locked
```

The executable is `target\release\raven.exe`. Check for an active Raven
session before rebuilding or packaging. Avoid interrupting a recording.
FFmpeg can be beside the executable, in its `bin` folder, in the repository's
`bin` folder or on PATH. Packaging specifically needs `bin\ffmpeg.exe`.

Run these checks in a dedicated shell with a disposable data directory and
FFmpeg with x264 available. The local commands exclude one test that modifies
a Windows GPU registry value. CI runs the full default suites.

```powershell
$env:RAVEN_DATA_DIR = (New-Item -ItemType Directory -Path (Join-Path $env:TEMP ("raven-tests-" + [guid]::NewGuid()))).FullName
$env:RAVEN_REQUIRE_FFMPEG = '1'
rustup run stable cargo test --locked -- --skip gpu_preference_round_trip
rustup run stable cargo test --release --locked -- --skip gpu_preference_round_trip
node --check upload-worker/src/index.js
node --test upload-worker/test/lifetime.test.mjs
git diff --check
```

- Check each exit code. Debug catches arithmetic overflow. Release exercises
  optimized code. `src/regression.rs` covers synthetic media and library flows.
  The Worker suite simulates storage and races without touching live clips.
- Inspect ignored tests before selecting them. Some access a real Medal
  library, seed data, show popups or play sound. `mixer_cost` uses synthetic
  audio. `trims_a_real_clip` needs `RAVEN_TEST_CLIP` and a fresh `RAVEN_TEST_OUT`.
- `RAVEN_DATA_DIR` isolates application data. Also choose a disposable clips
  folder for live trials. Launching Raven can start capture and global hotkeys.
  Keep update overrides such as `RAVEN_FAKE_VERSION` and `RAVEN_UPDATE_FAST`
  confined to disposable installs.
- Run `./profile.ps1 -Samples 31 -IntervalSeconds 2` in PowerShell to sample
  a running Raven and its FFmpeg children without changing capture. Select
  `-RavenId` if needed. CPU is normalized across logical processors. Writes
  include pipes. GPU encode utilization depends on available Windows counters.
  Record the workload and build when comparing results. Keep samples local.
- Windows sandbox restrictions can block file renames and linker writes. Check
  the failing path and retest with appropriate permissions on disposable data.
  Hosted runners may lack D3D11. Keep the device probe and CPU priority test.
  For capture changes, distinguish synthetic checks from live multi-monitor,
  audio-device and GPU testing.

## Release checklist

1. Follow [package.ps1](package.ps1) and [the build workflow](.github/workflows/build.yml).
   Update the package version in `Cargo.toml` and `Cargo.lock`. Add a
   `## X.Y.Z` heading with one `- ` entry per user-visible change in
   `CHANGELOG.md`. Raven displays these entries in the app.
2. Verify the intended commit, clean tree, public remote, unused tag and
   successful Windows debug and release jobs. Do not publish from a stale
   branch. Confirm the archive matches the source being released.
3. `.\package.ps1` builds a local ZIP. It can force-close a running build
   and replace existing staging output. Check those paths first. Preserve the
   executable, bundled FFmpeg, README, GPL text and exact FFmpeg build notice.
4. For an authorized stable release, `.\package.ps1 -Publish` uses GitHub CLI
   and Wrangler. It uploads the ZIP to R2, creates GitHub release `vX.Y.Z`
   with `Raven-vX.Y.Z.zip`, then switches `releases/latest.json`. The script
   removes the previous hosted ZIP. `-Publish -Beta` creates a GitHub
   prerelease and leaves the stable updater unchanged.
5. Worker deployment is separate. For an authorized host rollout, run
   `npm ci` in `upload-worker` if dependencies need installation. Check the
   intended account, bindings and routes, then use
   `npx wrangler deploy --dry-run -c wrangler.local.jsonc` before deploying
   with the same config. Keep the previous deployment available for recovery.
6. Verify the published tag commit, GitHub latest status, asset name, byte
   size and SHA-256 against the local ZIP and live R2 manifest. A configured
   clip host takes precedence over GitHub. Verify both channels. Source builds
   must never install staged releases. Preserve trial records and backups
   until installation or rollback succeeds.
