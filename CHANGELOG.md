# Changelog

What changed in each version of Raven. Raven shows the new entries the first
time it starts after an update. Each version is a `## <version>` heading with
one `- ` line per change.

## 0.11.5

- clips save faster, especially if you clip two screens at once
- faster sorting and less memory use in large libraries
- added a recording status dot and a button to clear your search
- less disk usage while recording and less cpu usage with separate app audio
- windows graphics capture can now resize video on the gpu
- raven tries another encoder if your driver doesn't support NVENC

## 0.11.1

- split trim and audio into tabs. you can reset either one separately
- cleaned up the library and split settings into tabs
- changed the clip popup. pick a corner, size and duration in Settings > App
- raven warns you and retries if a screen stops recording

## 0.11.0

- **Save all screens** keeps each recording separate, even when two screens show the same app. Restarting recording while a save finishes keeps its replay buffer available.
- **More accurate replays.** Raven trims extra footage at the start and keeps delayed app audio through the end, including sounds that begin just before you press the hotkey.
- **New clips get a minute of protection** from automatic cleanup. Raven warns you if the library is still over its limit.
- Your favorites, albums and links stay in the library when a drive is disconnected. You can retry a failed restore after reconnecting it.
- **Medal originals stay in place.** Removing a linked clip only removes it from Raven. Save a copy to edit it.
- **Safer editing.** Raven checks the export and keeps a backup while replacing an original. If a save fails, you can continue seeking in the player.
- **Sharing after an edit.** The old link still shows the earlier version. You can delete that upload and share the edit with a new link. Reopening a clip shows the result of a background upload.
- Leaving Settings cancels hotkey assignment. Long clips with many keyframes use less memory while seeking.
- Fixed saves to relative folders and improved update recovery. Uninstall and cleanup leave unrelated files in shared folders alone.

## 0.10.8

- **Fixed: trimmed clips came out minutes long, in slow motion.** Since 0.10.3, trimming a clip could stretch its video to several times its length while the sound stayed normal. Trims come out right again, and Raven now checks the length of each one.
- If you have a stretched clip you saved with "Replace original", the original is in the Recycle Bin. Put it back and open it in Raven to trim it again.

## 0.10.7

- **A second hotkey for short clips:** give each screen another hotkey that saves less, for example the last 15 seconds instead of the full minute. Set the key and the length in Settings → Screens & hotkeys.
- **"Clip saved" popup:** a small popup in the corner of the screen you clipped, over your game, once the clip is saved (or if it couldn't be). It isn't recorded into your clips. Games in exclusive fullscreen hide it. Turn it off in Settings → App.
- **Fixed: "Pause recording" froze Raven.** Pausing from the tray or Settings works again.
- **Fixed: some settings only took effect after a restart**, such as turning the clip sound or auto-cleanup on or off.

## 0.10.6

- **Fixed: laptops with two graphics chips, properly this time.** 0.10.5 could record the external screen under the built-in screen's name, and nothing for the external one. Raven now looks up which chip each screen is really wired to, and gives each screen an encoder that works on that chip.
- If a chip still can't capture or encode a screen, Raven switches that screen to Windows Graphics Capture or to encoding on the CPU instead of showing an error.

## 0.10.5

- **Smoother clips in heavy games:** when a game kept the graphics card fully busy, a clip could stutter down to about one picture a second even though the game ran smoothly. Raven's recording now gets to use the graphics card ahead of other programs, so it keeps up.
- **Fixed: laptops with two graphics chips** (one for the built-in screen, an NVIDIA one for the external screen) could record nothing on one or both screens ("no packets"). Each screen now records on the graphics chip it's wired to, and a screen that NVENC can't encode uses Media Foundation instead.
- When a screen can't record, Settings shows the actual reason instead of ffmpeg's generic "Nothing was written into output file".

## 0.10.4

- **Albums fold away:** click "Albums" in the sidebar to hide the list, the same as Games & apps. The album you're looking at stays visible, and the + button still makes a new one.
- **See clips while they save:** after you press the clip hotkey, a placeholder card shows at the top of your clips until the clip is ready, then the clip takes its place.
- **Fixed:** "Show in Explorer" opened Documents instead of the clip's folder when the clip's path had a space in it (like most game names).

## 0.10.3

- **Much faster trims:** trimming a clip now takes a few seconds instead of longer than the clip itself. Raven re-encodes only the moment before the first keyframe and copies the rest untouched. Clips it can't do that with (like ones imported from Medal) are re-encoded on the CPU, which is still several times faster than before.
- Saving an edit shows how far along it is.
- **Small windows:** the clip page puts the details under the video when the window is narrow, instead of cutting them off, and the video box now matches the video's shape. Game and album pages keep their search and sort controls on screen, and long names get shortened with "…".

## 0.10.2

- **Clip sound on more PCs:** Raven now plays the clip sound through its own audio stream, the same way it records, instead of Windows' simple sound player. That player stayed silent on some PCs even though Windows said it had played.

## 0.10.1

- **Louder clip sound:** the built-in sound is louder and a little longer, so it's easier to hear with your volume turned down.
- **Clip sound volume:** Settings → App → "Clip sound volume" goes up to 300%, for when Windows is set low. Letting go of the slider plays the sound so you can check it.

## 0.10.0

- **Every app on its own track:** clips now keep each app's sound apart. Discord and Spotify get their own tracks, and the rest (your game, browser and so on) sit inside System, so you can turn the music down or mute a friend without touching the game.
- **System folds open:** in the clip editor, System has one slider for all of it. Unfold it to set each app's volume; "Other" holds Windows sounds and any app without a track of its own.
- **Choose which apps get their own track:** Settings → Audio → "Apps on their own track" lists apps playing sound right now. "Split System by app" turns the splitting off.

## 0.9.2

- **Raven is open source:** the code is on GitHub under the MIT license.
- **What's new:** after an update, Raven shows what changed (like this). Settings → App → "What's new" shows it again.
- **Updates from GitHub:** Raven now updates from its GitHub releases, so it no longer needs an upload server for that.
- **Advanced settings:** the encoder, uploads and the log folder moved to a foldable Advanced section at the bottom of Settings.
- **Run your own clip host:** Settings → Advanced → Uploads links to the guide for setting one up.
- If the settings file gets damaged, Raven now keeps a copy of it instead of quietly starting over.
- **No more yellow border on two-GPU laptops:** when Windows won't let Raven record the laptop's screen directly, Raven now sets its recorder to the power-saving GPU (like other clippers do) instead of switching to the capture method that shows a yellow border on Windows 10.

## 0.9.1

- When the clip sound plays, the log now says which speakers or headphones it went to and how loud they were set, to help track down a silent clip sound.

## 0.9.0

- **Import from Medal:** Settings → Import finds your Medal clips and adds them without moving or copying them. Pick which Medal albums come along; they're matched to Raven albums by name.
- The Games & apps list in the sidebar folds away, and big libraries scroll smoothly.
- **Safer updates:** if a new version fails to start, Raven puts the previous one back by itself.
- A warning when the clips drive is almost full, before recording starts failing.
- "Open log folder" in Settings.
- Shared clip pages are hidden from search engines.

## 0.1.4

- **Keep forever:** on a clip's page, keep its share link up for good instead of letting it expire after 7 days.

## 0.1.3

- **Updates:** Settings → App → "Check for updates", and updates that install themselves while you're away from the PC.

## 0.1.2

- Recording works on the built-in screen of laptops with two GPUs.

## 0.1.1

- **Share as a link:** upload a clip and get a link that plays in the browser and embeds in Discord.
- First release zip, with ffmpeg included.
