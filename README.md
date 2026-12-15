# raven

### info
clip the last 30 seconds on any of your monitors (windows)\
each monitor has its own hotkey and clips are sorted by game\
discord, spotify, your game and your mic have separate audio tracks (you can mute any of them after clipping)

### download
grab the latest `Raven-vx.x.x.zip` from [releases](https://github.com/theperfecttroller/raven/releases/latest), right click it and choose Extract All, then run `raven.exe` from the extracted folder

### using
1. press F8 to clip your first monitor, F9 for the second, etc
2. want shorter clips? set a second hotkey in Settings > Recording (15 seconds by default). you can also set one to clip all monitors at once
3. open a clip, use Trim or Audio, then save a copy or replace the original
4. change the clip popup in Settings > App

clips go in `Videos\Raven` by default\
already have clips in medal? Settings > Storage > Find Medal clips (leaves the originals where they are)\
closing the window keeps raven recording. to quit, right click the tray icon and choose Quit

### replacing a medal clip
(coming in the next update)

raven only saves the clips you edit. your originals stay in medal

- **Replace original** saves the edit in your raven clips folder and swaps it in for the link. same title, game, date, albums, tags and favorite status
- **Save copy** keeps both in raven (the medal link and your edit)

raven checks the edit before replacing the link. if the save fails, you still have the link\
replacing it again only changes the raven copy. scanning medal again skips the original while the edit is in your library or trash\
links you've already shared still play the old version. upload the edit for a new link

### uploads
if you have a server and upload key, put both in Settings > Advanced > Uploads, then click Upload and copy link on a clip\
editing a clip doesn't change a link you already sent. delete the old upload if you don't want it up anymore\
[setting up your own server](upload-worker/README.md)

### setup (building only)
you'll need rust 1.100+ (MSVC) and [ffmpeg](https://www.gyan.dev/ffmpeg/builds/) (git essentials with `gfxcapture` and `dup_frames`)\
put `ffmpeg.exe` in `bin\` then run
```powershell
.\build.ps1 -Release
.\target\release\raven.exe
```
building from source? pull and rebuild to update. the [release](https://github.com/theperfecttroller/raven/releases/latest) updates itself

[changelog](CHANGELOG.md) · [MIT](LICENSE) · [ffmpeg license](licenses/GPL-3.0.txt)
