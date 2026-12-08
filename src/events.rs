//! Messages from background threads to the UI.

use crate::hotkey::HotkeyEvent;

#[derive(Debug, Clone)]
pub enum AppEvent {
    ClipSaved(i64),
    ClipFailed(String),
    /// Something changed the library outside the UI (cleanup, trim).
    LibraryChanged,
    StatusChanged,
    Hotkey(HotkeyEvent),
    ShowWindow,
    TogglePause,
    Quit,
    /// `update::status()` changed.
    UpdateChanged,
    /// A downloaded update should be installed now (the PC is idle).
    InstallUpdate,
    /// `medal::status()` changed.
    MedalChanged,
    /// The clips drive is nearly full (free bytes), or has room again (`None`).
    DiskLow(Option<u64>),
}
