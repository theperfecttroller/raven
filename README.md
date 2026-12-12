# Raven

A lightweight replay clipper for Windows. Every screen keeps its own rolling
replay buffer. Press that screen's hotkey and the last few seconds are saved as
an MP4, filed under the game or app that was on that screen.

## Setup

**From a release:** download `Raven-v<version>.zip` from the repo's
Releases page, unzip it anywhere and run `raven.exe`. ffmpeg is included in
`bin\`.

**From source:**

1. Build Raven (see [Build](#build)).
2. Get ffmpeg: download a Windows build (for example the git "essentials"
   build from [gyan.dev](https://www.gyan.dev/ffmpeg/builds/)) and put `ffmpeg.exe`
   next to `raven.exe` or in a `bin` folder next to it (or in the project's
   `bin` folder for `cargo run`). Raven also falls back to ffmpeg on your
   `PATH`. `ffprobe.exe` isn't needed. Use a build from December 2026 or
   later: older ones (including the 9.1 release) stop recording a laptop's
   built-in screen while nothing on it moves (see Performance notes).
3. Run `raven.exe`.

Raven lives in the system tray. Closing the window keeps it recording (you can
change this in Settings). Launching it again just brings the window back.

## Default hotkeys

| Screen      | Hotkey             |
| ----------- | ------------------ |
| Screen 1    | F8                 |
| Screen 2    | F9                 |
| All screens | none (set one)     |
| Short clips | none (one per screen, saves the last 15 s by default) |

Change them in **Settings → Screens & hotkeys**. Hotkeys pass through to the
game, and mouse side buttons (Mouse 4/5) work too. Presses within one second
of the last clip on the same screen are ignored, so a double press doesn't
save two clips.

## Features

- Per-monitor replay buffers, each with its own hotkey and on/off switch, plus
  an optional hotkey that clips every screen at once and an optional second
  one per screen for shorter clips
- A "Clip saved" popup over the game that stays out of the recording
- Audio on **separate tracks**: Discord, Spotify, System and Microphone, each
  with its own volume in the player. System is split by app (game, browser,
  "Other" for Windows sounds) under one foldable System slider. Choose which
  apps get a track of their own in Settings → Audio. App tracks are only added
  when the app made a sound during the clip
- Library grouped by game/app (the list folds away), plus favorites, albums,
  tags, search and sort
- Rename games and apps (e.g. "cs2" → "Counter-Strike 2"); later clips of the
  same game use the new name
- Built-in player with seeking, fullscreen and per-track volume
- Trim: save a trimmed copy, or trim the original
- Trash: deleted clips can be restored
- Optional storage limit with a one-minute grace period for new recordings.
  Cleanup skips active uploads, favorites and album clips outside the trash.
- A sound plays the moment you clip (not recorded into the clip). Pick your
  own sound file in Settings → Audio → Clip sound
- **Share as a link (optional):** "Upload and copy link" on a clip's page
  uploads it to a Raven clip host that you or a friend runs, and copies a link
  that plays in the browser and embeds in Discord. Links expire after 7 days
  unless you press **Keep forever** on the clip's page (see [Uploads](#uploads)).
  After editing an original, its existing link still shows the earlier version.
  You can delete that upload or share the edit through a new link.
- **Import from Medal:** Settings → Import → "Find Medal clips" adds your
  Medal clips without moving or copying them. Each goes under its game, and
  you tick which Medal albums come along (matched to Raven albums by name).
  Clips that aren't in an album are left out unless you tick "Also import
  clips that aren't in an album".
  Removing a link leaves the Medal original in place. Save a copy to edit it.
- Warns (tray tooltip, sidebar and a notification) when the clips drive has
  less than 2 GB free, before recording starts failing
- Updates itself from this repo's releases, and shows what changed after each
  update ([CHANGELOG.md](CHANGELOG.md))
- Start with Windows and a tray icon
- **Uninstall Raven…** in Settings removes the autostart entry, Raven's data
  and the program files, and asks whether to keep your clips

## Files

| What                     | Where                                          |
| ------------------------ | ---------------------------------------------- |
| Clips (default)          | `Videos\Raven\<Game>\` (change in Settings)    |
| Replay buffer (rolling)  | `<clips folder>\.buffer\`                      |
| Trash                    | `<clips folder>\.trash\`                       |
| Settings, library, log   | `%APPDATA%\Raven\` (Settings → Advanced → "Open log folder") |
| ffmpeg / ffprobe         | next to `raven.exe`, or in `bin\` next to it   |

## Uploads

Uploading is optional: Raven records, clips and plays everything without it.
Uploads go to a small Cloudflare Worker in [`upload-worker/`](upload-worker/)
that stores clips in R2 and serves the share pages. There's no shared public
host: you run your own (it's free for normal use) or use a friend's. To use
someone's host, get its address and a personal upload key from them and enter
both in **Settings → Advanced → Uploads**.

### Running your own host

Needs a Cloudflare account with R2 turned on, and Node.js. The free tier
covers 10 GB of storage; downloads are free. You don't need your own domain:
the Worker's `workers.dev` address works.

```powershell
cd upload-worker
npm install
npx wrangler login
npx wrangler r2 bucket create raven-clips
npx wrangler r2 bucket lifecycle add raven-clips abort-unfinished clips/ --abort-multipart-days 1
npx wrangler kv namespace create raven-upload-keys
```

Copy `wrangler.jsonc` to `wrangler.local.jsonc` (git ignores it, so your
settings stay out of the repo) and put the namespace id it printed into
`kv_namespaces` there. To use a domain of yours on Cloudflare too, add a
`routes` entry (there's an example in the file). Then:

```powershell
npx wrangler deploy -c wrangler.local.jsonc   # prints the host's address (https://raven-clips.<you>.workers.dev)
.\keys.ps1 add <name>      # prints a key for that person
.\keys.ps1 list
.\keys.ps1 remove <name>
```

`keys.ps1` and `package.ps1` use `wrangler.local.jsonc` by themselves when it
exists. Make a key for yourself too, and enter the address and your key in
Raven under **Settings → Advanced → Uploads**.

`STORAGE_CAP_GB` in `wrangler.jsonc` (100 by default) stops uploads when the
bucket gets that big, in case a key leaks (kept clips count toward it).

Clips are deleted `LIFETIME_DAYS` (7) days after upload by the Worker's hourly
cleanup, not by a bucket rule, so that **Keep forever** on a clip's page in
Raven can exempt it. "Let it expire" undoes that and gives the link another 7
days. Only the uploader's Raven can do either (it proves it with the clip's
delete token). Don't add an expiry lifecycle rule for `clips/`: it would delete
kept clips too.

When upgrading to 0.11, redeploy the Worker to get the fix for **Keep
forever** during an hourly cleanup. The Worker reads existing KV settings
and stores new lifetime changes in the same R2 bucket under `lifetime/`.
Keep both bindings and leave these records in place.

## Performance notes

- At **Native** resolution, frames go straight from the GPU into the hardware
  encoder: about 5% of one CPU core per screen.
- Downscaling (1440p/1080p/720p) copies frames to the CPU and costs much more.
- **Auto** picks NVENC when the ffmpeg build and NVIDIA driver support it,
  then the Media Foundation GPU encoder, then x264 (CPU).
- Screens are captured with Desktop Duplication. On laptops with two GPUs,
  Windows refuses it for the built-in screen while ffmpeg runs on the NVIDIA
  GPU. Raven then sets its ffmpeg to **Power saving** in Windows' graphics
  settings (Settings → System → Display → Graphics, the same thing other
  clippers do) and tries again; uninstalling removes that setting.
- Only if that fails too does Raven switch the screen to Windows Graphics
  Capture (the log says so). Windows 10 draws a yellow border around a screen
  captured that way. It needs an ffmpeg build with `gfxcapture`'s
  `dup_frames` option (December 2026 or later), or recording stalls while the
  screen is still.

## Build

GPUI needs Rust 1.100 or newer.

```powershell
cargo build --release
```

or `.\build.ps1 -Release`, which uses a project-local toolchain on `D:\` if
one exists. The exe ends up in `target\release\raven.exe`. For `cargo run`,
Raven also looks for ffmpeg in the project's `bin` folder.

### Making a release

1. Bump `version` in `Cargo.toml` and add a `## <version>` section to
   [CHANGELOG.md](CHANGELOG.md) (a test fails without one; Raven shows it
   after updating). Commit and push.
2. Run `.\package.ps1 -Publish`. It builds Raven, makes
   `target\package\Raven-v<version>.zip` (raven.exe, `bin\ffmpeg.exe`, the
   ffmpeg license notice and a short README.txt) and creates GitHub release
   `v<version>` with it, which is where Raven's updater finds new versions.
   It also puts the zip and `latest.json` in the clip host's bucket
   (`releases/`) for people whose Raven asks that host. Without `-Publish` it
   only makes the zip.

### Updates

Settings → App has **Check for updates** and **Install updates automatically**
(on by default). Updates come from this repo's GitHub releases (the
`Raven-v<version>.zip` file, checked against the SHA-256 GitHub lists for it).
If an upload server and key are set, Raven asks that server first
(`GET /api/releases/latest`) and falls back to GitHub when it has no releases.
A fork can build with `RAVEN_GITHUB_REPO=owner/repo` to update from its own
releases. Automatic updates check every 6 hours, download in the background, and install when nobody has touched
the PC for 15 minutes, or the next time Raven starts. "Restart to update"
installs right away. Copies built from source (running from `target\`) only
say that a new version is out.

Installing renames the running files to `*.raven-old`, copies the new ones in
and starts the new raven.exe. If Raven sits in a folder it can't write to (such
as Program Files), the update fails and says so.

A bad update undoes itself: the old files stay until the new version has run
for a minute (or quit normally). If it crashes or is killed before that, the
next start puts the previous version back and runs it, and Settings says so.
Background checks then skip that version; **Check for updates** tries it again.
(This covers updates installed by 0.9 or later.)

Pushes to `main` are built and tested by GitHub Actions
(`.github/workflows/build.yml`), so a broken build shows up before publishing.

For testing: `RAVEN_FAKE_VERSION=0.1.0` makes Raven think it's that version,
and `RAVEN_UPDATE_FAST=1` checks after 5 seconds and installs without waiting
for the PC to be idle.

## License

Raven is released under the [MIT License](LICENSE).

ffmpeg (bundled in the release zip as `bin\ffmpeg.exe`, and run as a separate
program) is GPL-licensed, so the zip carries `licenses\GPL-3.0.txt` and a
notice with the exact ffmpeg version and where its source code is.
