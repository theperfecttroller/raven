//! User settings, persisted as JSON in %APPDATA%\Raven\settings.json.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::hotkey::{ClipTarget, Hotkey};
use crate::paths;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PopupCorner {
    TopLeft,
    #[default]
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PopupSettings {
    pub corner: PopupCorner,
    pub percent: u32,
    pub duration_ms: u32,
}

impl Default for PopupSettings {
    fn default() -> Self {
        Self { corner: PopupCorner::TopRight, percent: 100, duration_ms: 2400 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EncoderChoice {
    Auto,
    Nvenc,
    MediaFoundation,
    X264,
}

impl EncoderChoice {
    pub const ALL: [EncoderChoice; 4] = [Self::Auto, Self::Nvenc, Self::MediaFoundation, Self::X264];
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Nvenc => "NVENC",
            Self::MediaFoundation => "Media Foundation",
            Self::X264 => "x264 (CPU)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quality {
    Low,
    Medium,
    High,
    Ultra,
}

impl Quality {
    pub const ALL: [Quality; 4] = [Self::Low, Self::Medium, Self::High, Self::Ultra];
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::Ultra => "Ultra",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resolution {
    Native,
    P1440,
    P1080,
    P720,
}

impl Resolution {
    pub const ALL: [Resolution; 4] = [Self::Native, Self::P1440, Self::P1080, Self::P720];
    pub fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::P1440 => "1440p",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
        }
    }
    pub fn height(self) -> Option<u32> {
        match self {
            Self::Native => None,
            Self::P1440 => Some(1440),
            Self::P1080 => Some(1080),
            Self::P720 => Some(720),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MonitorSettings {
    /// DXGI device name, e.g. `\\.\DISPLAY1`.
    pub device_name: String,
    pub enabled: bool,
    pub hotkey: Option<Hotkey>,
    /// Saves a shorter clip (`Settings::short_clip_secs`) of this screen.
    #[serde(default)]
    pub short_hotkey: Option<Hotkey>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub clips_dir: PathBuf,
    /// Length of each saved clip, in seconds.
    pub clip_secs: u32,
    /// Length of the clips saved with a screen's `short_hotkey`.
    pub short_clip_secs: u32,
    pub fps: u32,
    pub quality: Quality,
    pub encoder: EncoderChoice,
    pub resolution: Resolution,
    pub draw_mouse: bool,
    pub record_system_audio: bool,
    /// Apps recorded on a track of their own instead of inside System, by exe
    /// name without ".exe" ("discord", "spotify").
    pub own_track_apps: Vec<String>,
    /// Give every other app in System a track too (grouped under System in
    /// the clip editor).
    pub split_system: bool,
    /// Before 0.10: `false` kept Discord inside System. Read once to carry
    /// that over to `own_track_apps`, never written.
    #[serde(skip_serializing)]
    pub separate_discord: Option<bool>,
    pub record_mic: bool,
    /// cpal device name; `None` uses the default microphone.
    pub mic_device: Option<String>,
    pub monitors: Vec<MonitorSettings>,
    /// Saves a clip of every screen at once.
    pub all_screens_hotkey: Option<Hotkey>,
    pub auto_cleanup: bool,
    pub max_library_gb: f64,
    pub start_with_windows: bool,
    pub start_minimized: bool,
    pub close_to_tray: bool,
    pub sound_on_clip: bool,
    /// Show a small "Clip saved" popup on the clipped screen.
    pub popup_on_clip: bool,
    pub popup: PopupSettings,
    /// The user's own clip sound (any audio file); `None` = built-in.
    pub clip_sound: Option<PathBuf>,
    /// Clip sound loudness in percent (up to 300, for PCs turned down low).
    pub clip_sound_volume: u32,
    /// Raven clip host to upload to (see upload-worker/), e.g.
    /// https://raven-clips.example.workers.dev. Empty = uploads are off.
    pub upload_server: String,
    /// Personal upload key from whoever runs the clip host.
    pub upload_key: String,
    /// Check for new Raven versions in the background and install them
    /// (from GitHub, or the upload server if it has them).
    pub auto_update: bool,
    /// The sidebar's "Games & apps" list is folded away.
    pub games_collapsed: bool,
    /// The sidebar's "Albums" list is folded away.
    pub albums_collapsed: bool,
    /// The newest version whose changes were shown (empty before the first
    /// version that tracks it). A newer running version shows its changelog.
    pub last_seen_version: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            clips_dir: dirs::video_dir()
                .unwrap_or_else(|| PathBuf::from("C:\\"))
                .join("Raven"),
            clip_secs: 30,
            short_clip_secs: 15,
            fps: 60,
            quality: Quality::High,
            encoder: EncoderChoice::Auto,
            resolution: Resolution::Native,
            draw_mouse: true,
            record_system_audio: true,
            own_track_apps: vec!["discord".into(), "spotify".into()],
            split_system: true,
            separate_discord: None,
            record_mic: true,
            mic_device: None,
            monitors: Vec::new(),
            all_screens_hotkey: None,
            auto_cleanup: false,
            max_library_gb: 50.0,
            start_with_windows: false,
            start_minimized: true,
            close_to_tray: true,
            sound_on_clip: true,
            popup_on_clip: true,
            popup: PopupSettings::default(),
            clip_sound: None,
            clip_sound_volume: 100,
            upload_server: String::new(),
            upload_key: String::new(),
            auto_update: true,
            games_collapsed: false,
            albums_collapsed: false,
            last_seen_version: String::new(),
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        let path = paths::settings_file();
        let Ok(text) = std::fs::read_to_string(&path) else { return Self::default() };
        // Tolerate a UTF-8 BOM (Notepad / PowerShell 5 add one).
        match serde_json::from_str::<Settings>(text.trim_start_matches('\u{feff}')) {
            Ok(mut settings) => {
                if settings.separate_discord.take() == Some(false) {
                    settings.own_track_apps.retain(|a| a != "discord");
                }
                if let Ok(dir) = std::path::absolute(&settings.clips_dir) {
                    settings.clips_dir = dir;
                }
                settings
            }
            Err(e) => {
                // Starting over would save the defaults on top of it: keep the
                // broken file so nothing is lost and it can be fixed by hand.
                let kept = path.with_extension("broken.json");
                let _ = std::fs::copy(&path, &kept);
                paths::log(format!("settings.json couldn't be read ({e}); starting with defaults, the old file is in {}", kept.display()));
                Self::default()
            }
        }
    }

    pub fn save(&self) {
        let path = paths::settings_file();
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

    /// Make sure every connected monitor has an entry, assigning default hotkeys
    /// (F8, F9, F10, ...) to monitors seen for the first time.
    pub fn sync_monitors(&mut self, monitors: &[crate::monitors::Monitor]) {
        for (i, m) in monitors.iter().enumerate() {
            if !self.monitors.iter().any(|s| s.device_name == m.device_name) {
                let used: Vec<Hotkey> = self.hotkeys().into_iter().map(|(h, _)| h).collect();
                let hotkey = (0..12u32)
                    .map(|k| Hotkey::key(0x77 + ((i as u32 + k) % 5))) // VK_F8..VK_F12
                    .find(|h| !used.contains(h));
                self.monitors.push(MonitorSettings {
                    device_name: m.device_name.clone(),
                    enabled: true,
                    hotkey,
                    short_hotkey: None,
                });
            }
        }
    }

    /// How far back a clip of `target` goes. The replay buffer only holds
    /// `clip_secs`, so a short clip can't be longer than that.
    pub fn secs_for(&self, target: &ClipTarget) -> u32 {
        match target {
            ClipTarget::ShortScreen(_) => self.short_clip_secs.min(self.clip_secs),
            ClipTarget::Screen(_) | ClipTarget::AllScreens => self.clip_secs,
        }
    }

    /// Every hotkey that's set, with what it saves (disabled screens too).
    pub fn hotkeys(&self) -> Vec<(Hotkey, ClipTarget)> {
        let mut out = Vec::new();
        for m in &self.monitors {
            out.extend(m.hotkey.map(|h| (h, ClipTarget::Screen(m.device_name.clone()))));
            out.extend(m.short_hotkey.map(|h| (h, ClipTarget::ShortScreen(m.device_name.clone()))));
        }
        out.extend(self.all_screens_hotkey.map(|h| (h, ClipTarget::AllScreens)));
        out
    }

    pub fn hotkey(&self, target: &ClipTarget) -> Option<Hotkey> {
        self.hotkeys().into_iter().find(|(_, t)| t == target).map(|(h, _)| h)
    }

    /// Set or remove (`None`) a hotkey. A hotkey does one thing only, so
    /// whatever else used the same one loses it.
    pub fn set_hotkey(&mut self, target: &ClipTarget, hotkey: Option<Hotkey>) {
        if hotkey.is_some() {
            let same = |h: &mut Option<Hotkey>| {
                if *h == hotkey {
                    *h = None;
                }
            };
            same(&mut self.all_screens_hotkey);
            for m in &mut self.monitors {
                same(&mut m.hotkey);
                same(&mut m.short_hotkey);
            }
        }
        let slot = match target {
            ClipTarget::AllScreens => Some(&mut self.all_screens_hotkey),
            ClipTarget::Screen(dev) => self.monitor_mut(dev).map(|m| &mut m.hotkey),
            ClipTarget::ShortScreen(dev) => self.monitor_mut(dev).map(|m| &mut m.short_hotkey),
        };
        if let Some(slot) = slot {
            *slot = hotkey;
        }
    }

    pub fn monitor(&self, device_name: &str) -> Option<&MonitorSettings> {
        self.monitors.iter().find(|m| m.device_name == device_name)
    }

    pub fn monitor_mut(&mut self, device_name: &str) -> Option<&mut MonitorSettings> {
        self.monitors.iter_mut().find(|m| m.device_name == device_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popup_settings_upgrade_and_round_trip() {
        let mut s: Settings = serde_json::from_str(r#"{"popup_on_clip":false}"#).unwrap();
        assert!(!s.popup_on_clip);
        assert_eq!(s.popup, PopupSettings::default());
        s.popup = PopupSettings { corner: PopupCorner::BottomLeft, percent: 125, duration_ms: 4000 };
        let copy: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(copy.popup, s.popup);
    }

    fn two_screens() -> Settings {
        // As 0.10.6 saved it: no short_hotkey yet.
        serde_json::from_str(
            r#"{ "clip_secs": 60, "monitors": [
                { "device_name": "A", "enabled": true, "hotkey": { "vk": 119, "ctrl": false, "alt": false, "shift": false, "win": false } },
                { "device_name": "B", "enabled": true, "hotkey": null } ] }"#,
        )
        .unwrap()
    }

    #[test]
    fn a_hotkey_does_one_thing() {
        let (f8, short_b) = (Hotkey::key(0x77), ClipTarget::ShortScreen("B".into()));
        let mut s = two_screens();
        assert_eq!(s.hotkeys(), [(f8, ClipTarget::Screen("A".into()))]);
        s.set_hotkey(&short_b, Some(f8));
        assert_eq!(s.hotkeys(), [(f8, short_b.clone())]);
        s.set_hotkey(&ClipTarget::AllScreens, Some(f8));
        assert_eq!(s.hotkeys(), [(f8, ClipTarget::AllScreens)]);
        // Removing one leaves the others alone.
        s.set_hotkey(&short_b, None);
        assert_eq!(s.hotkey(&ClipTarget::AllScreens), Some(f8));
    }

    #[test]
    fn short_clips_fit_the_buffer() {
        let (a, short_a) = (ClipTarget::Screen("A".into()), ClipTarget::ShortScreen("A".into()));
        let mut s = two_screens();
        assert_eq!((s.secs_for(&a), s.secs_for(&short_a)), (60, 15));
        (s.clip_secs, s.short_clip_secs) = (15, 30);
        assert_eq!((s.secs_for(&a), s.secs_for(&short_a)), (15, 15));
    }
}
