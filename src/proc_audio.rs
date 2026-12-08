//! Per-process audio capture (WASAPI process loopback, Windows 10 2004+).
//!
//! Splits what the speakers play into two sources:
//! - **Discord**: Discord's whole process tree (voice chat, its sounds).
//! - **System**: everything except Discord's tree, so voices aren't doubled.
//!   While Discord isn't running it excludes Raven's own tree instead, so the
//!   clip sound and the editor's playback stay out of clips.
//!
//! Both are fed at a fixed 48 kHz stereo float, so the ffmpeg recorders can
//! keep running while a watcher thread re-targets the capture whenever
//! Discord starts, quits or restarts.

use crossbeam_channel::Sender;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{BLOB, COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemAlloc, CoUninitialize};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{HRESULT, IUnknown, Interface, Ref, implement};

use crate::audio::{Source, SourceKind};

const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
/// How often the watcher looks for Discord starting or quitting.
const WATCH_EVERY: Duration = Duration::from_secs(2);

/// Open the split System + Discord sources. `None` if process loopback isn't
/// available (older Windows), so the caller can fall back to plain loopback.
pub fn open_split() -> Option<(Arc<Source>, Arc<Source>)> {
    // Prove process loopback works before committing to it.
    let probe = Client::start(Weak::new(), std::process::id(), false);
    if !probe.wait_ready() {
        crate::paths::log("process loopback unavailable; recording system audio as one track");
        return None;
    }
    drop(probe);

    let system = Source::new_fed(SourceKind::System, RATE, CHANNELS);
    let discord = Source::new_fed(SourceKind::Discord, RATE, CHANNELS);
    let (sys_w, dis_w) = (Arc::downgrade(&system), Arc::downgrade(&discord));
    std::thread::Builder::new()
        .name("raven-discord-watch".into())
        .spawn(move || watch(sys_w, dis_w))
        .ok()?;
    Some((system, discord))
}

/// Keep both captures pointed at the current Discord process tree until the
/// sources are dropped (recorders restarted or stopped).
fn watch(system: Weak<Source>, discord: Weak<Source>) {
    let own = std::process::id();
    let mut target: Option<Option<u32>> = None; // None = not started yet
    let mut clients: Vec<Client> = Vec::new();
    let mut next_check = Instant::now();
    while system.strong_count() > 0 && discord.strong_count() > 0 {
        if Instant::now() >= next_check {
            next_check = Instant::now() + WATCH_EVERY;
            let pid = discord_root_pid();
            if target != Some(pid) {
                clients.clear(); // stops the old captures
                crate::paths::log(match pid {
                    Some(p) => format!("Discord running (pid {p}); recording it on its own track"),
                    None => "Discord not running; Discord track idle".to_string(),
                });
                clients.push(Client::start(system.clone(), pid.unwrap_or(own), false));
                if let Some(p) = pid {
                    clients.push(Client::start(discord.clone(), p, true));
                }
                target = Some(pid);
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The top Discord process (the one whose parent isn't Discord), if running.
/// Stable, PTB and Canary all count.
fn discord_root_pid() -> Option<u32> {
    const NAMES: [&str; 3] = ["discord.exe", "discordptb.exe", "discordcanary.exe"];
    let mut procs: Vec<(u32, u32)> = Vec::new(); // (pid, parent) of Discord processes
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            let name = String::from_utf16_lossy(&e.szExeFile[..len]).to_ascii_lowercase();
            if NAMES.contains(&name.as_str()) {
                procs.push((e.th32ProcessID, e.th32ParentProcessID));
            }
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    procs.iter().find(|(_, parent)| !procs.iter().any(|(p, _)| p == parent)).map(|(pid, _)| *pid)
}

/// One running process-loopback capture, stopped on drop.
struct Client {
    stop: Arc<AtomicBool>,
    ready: crossbeam_channel::Receiver<bool>,
}

impl Client {
    /// Capture `pid`'s process tree (`include`) or everything but it, pushing
    /// into `sink`.
    fn start(sink: Weak<Source>, pid: u32, include: bool) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, ready) = crossbeam_channel::bounded(1);
        let stop2 = stop.clone();
        let spawned = std::thread::Builder::new().name(format!("raven-procloop-{pid}")).spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            if let Err(e) = run(&sink, pid, include, &stop2, &tx) {
                crate::paths::log(format!("process loopback ({}{pid}): {e}", if include { "" } else { "all but " }));
                let _ = tx.try_send(false);
            }
            unsafe { CoUninitialize() };
        });
        if spawned.is_err() {
            let (tx, rx) = crossbeam_channel::bounded(1);
            let _ = tx.send(false);
            return Self { stop, ready: rx };
        }
        Self { stop, ready }
    }

    /// Wait for the capture to start; false if it failed.
    fn wait_ready(&self) -> bool {
        self.ready.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn run(sink: &Weak<Source>, pid: u32, include: bool, stop: &AtomicBool, ready: &Sender<bool>) -> windows::core::Result<()> {
    let client = activate(pid, include)?;
    let block = CHANNELS as u32 * 4;
    let format = WAVEFORMATEX {
        wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
        nChannels: CHANNELS,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * block,
        nBlockAlign: block as u16,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            2_000_000, // 200 ms buffer
            0,
            &format,
            None,
        )?;
        let event = OwnedEvent(CreateEventW(None, false, false, None)?);
        client.SetEventHandle(event.0)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let _ = ready.try_send(true);

        let mut silence: Vec<f32> = Vec::new();
        while !stop.load(Ordering::SeqCst) {
            if WaitForSingleObject(event.0, 200) != WAIT_OBJECT_0 {
                continue;
            }
            let Some(source) = sink.upgrade() else { break };
            while capture.GetNextPacketSize()? > 0 {
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let n = frames as usize * CHANNELS as usize;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    silence.resize(n, 0.0);
                    source.push(&silence[..n]);
                } else {
                    source.push(std::slice::from_raw_parts(data as *const f32, n));
                }
                capture.ReleaseBuffer(frames)?;
            }
        }
        let _ = client.Stop();
    }
    Ok(())
}

struct OwnedEvent(HANDLE);

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Signals a channel when `ActivateAudioInterfaceAsync` finishes.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _op: Ref<'_, IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        let _ = self.0.try_send(());
        Ok(())
    }
}

/// An `IAudioClient` for process loopback of `pid`'s tree.
fn activate(pid: u32, include: bool) -> windows::core::Result<IAudioClient> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: if include {
                    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                } else {
                    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                },
            },
        },
    };
    // Windows releases the activation PROPVARIANT's blob itself once activation
    // is done, so freeing either one here corrupts the heap (tested). Hand over
    // a COM-allocated blob and never free the PROPVARIANT (24 bytes, and this
    // only runs when Discord starts or quits).
    let size = size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>();
    let pv: &'static mut PROPVARIANT = Box::leak(Box::default());
    unsafe {
        let blob = CoTaskMemAlloc(size) as *mut AUDIOCLIENT_ACTIVATION_PARAMS;
        if blob.is_null() {
            return Err(windows::core::Error::from(HRESULT(0x8007_000Eu32 as i32))); // E_OUTOFMEMORY
        }
        blob.write(params);
        let v = &mut *pv.Anonymous.Anonymous;
        v.vt = VT_BLOB;
        v.Anonymous.blob = BLOB { cbSize: size as u32, pBlobData: blob.cast() };
    }
    let (tx, rx) = crossbeam_channel::bounded(1);
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
    unsafe {
        let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&*pv), &handler)?;
        if rx.recv_timeout(Duration::from_secs(5)).is_err() {
            return Err(windows::core::Error::new(HRESULT(0x8000_000Au32 as i32), "audio activation timed out"));
        }
        let mut hr = HRESULT(0);
        let mut unk: Option<IUnknown> = None;
        op.GetActivateResult(&mut hr, &mut unk)?;
        hr.ok()?;
        unk.ok_or_else(|| windows::core::Error::from(HRESULT(0x8000_4005u32 as i32)))?.cast()
    }
}
