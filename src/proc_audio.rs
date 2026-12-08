//! Per-process audio capture (WASAPI process loopback, Windows 10 2004+):
//! record one process tree, or everything except one. `app_audio` builds the
//! per-app tracks on top of this.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HANDLE, S_OK, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemAlloc, CoUninitialize,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{HRESULT, IUnknown, Interface, Ref, implement};

pub const RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;

/// One packet from a capture: Windows' timestamp (QPC, 100 ns units; it
/// ticks exactly 10 ms per packet, and jumps where the capture skipped),
/// `AUDCLNT_BUFFERFLAGS_*`, and interleaved stereo samples.
pub struct Packet {
    pub qpc: u64,
    pub flags: u32,
    pub samples: Vec<f32>,
}

/// Set on a packet after a glitch: something was lost before it.
pub const DISCONTINUITY: u32 = AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32;

/// One running process-loopback capture, stopped on drop.
pub struct Client {
    stop: Arc<AtomicBool>,
    ready: crossbeam_channel::Receiver<bool>,
}

impl Client {
    /// Capture `pid`'s process tree (`include`) or everything but it, handing
    /// each packet to `sink` (on the capture's own thread) until it returns
    /// false or the client is dropped.
    pub fn start(pid: u32, include: bool, sink: impl FnMut(Packet) -> bool + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, ready) = crossbeam_channel::bounded(1);
        let stop2 = stop.clone();
        let mut sink = sink;
        let spawned = std::thread::Builder::new().name(format!("raven-procloop-{pid}")).spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            if let Err(e) = run(pid, include, &stop2, &tx, &mut sink) {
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
    pub fn wait_ready(&self) -> bool {
        self.ready.recv_timeout(Duration::from_secs(5)).unwrap_or(false)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn run(
    pid: u32,
    include: bool,
    stop: &AtomicBool,
    ready: &crossbeam_channel::Sender<bool>,
    sink: &mut dyn FnMut(Packet) -> bool,
) -> windows::core::Result<()> {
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

        'outer: while !stop.load(Ordering::SeqCst) {
            if WaitForSingleObject(event.0, 200) != WAIT_OBJECT_0 {
                continue;
            }
            while capture.GetNextPacketSize()? > 0 {
                let mut data: *mut u8 = std::ptr::null_mut();
                let (mut frames, mut flags, mut qpc) = (0u32, 0u32, 0u64);
                capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc as *mut u64))?;
                let n = frames as usize * CHANNELS as usize;
                let samples = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    vec![0.0; n]
                } else {
                    std::slice::from_raw_parts(data as *const f32, n).to_vec()
                };
                capture.ReleaseBuffer(frames)?;
                if !sink(Packet { qpc, flags, samples }) {
                    break 'outer;
                }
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
struct Activated(crossbeam_channel::Sender<()>);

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
    // a COM-allocated blob and never free the PROPVARIANT (24 bytes per
    // capture started).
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

/// A running process: its parent and lowercase exe name ("chrome.exe").
#[derive(Clone)]
pub struct Proc {
    pub parent: u32,
    pub exe: String,
}

/// Every running process by pid.
pub fn processes() -> HashMap<u32, Proc> {
    let mut out = HashMap::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            let exe = String::from_utf16_lossy(&e.szExeFile[..len]).to_ascii_lowercase();
            out.insert(e.th32ProcessID, Proc { parent: e.th32ParentProcessID, exe });
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// `pid`'s parent, grandparent, ... (nearest first, as far as they still run).
pub fn ancestors(procs: &HashMap<u32, Proc>, mut pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    while let Some(p) = procs.get(&pid) {
        if p.parent == 0 || p.parent == pid || out.contains(&p.parent) || out.len() > 64 || !procs.contains_key(&p.parent) {
            break;
        }
        out.push(p.parent);
        pid = p.parent;
    }
    out
}

/// The top process of `pid`'s app: walks up while the parent runs the same
/// exe (Chrome's audio comes from a child of the main chrome.exe).
pub fn app_root(procs: &HashMap<u32, Proc>, pid: u32) -> u32 {
    let Some(exe) = procs.get(&pid).map(|p| p.exe.clone()) else { return pid };
    let mut root = pid;
    for a in ancestors(procs, pid) {
        if procs.get(&a).is_some_and(|p| p.exe == exe) {
            root = a;
        } else {
            break;
        }
    }
    root
}

/// Lists the processes with an audio session on the default output device.
pub struct Sessions {
    manager: Option<IAudioSessionManager2>,
}

impl Sessions {
    pub fn new() -> Self {
        Self { manager: None }
    }

    /// Forget the device, so the next call picks up a new default output.
    pub fn refresh(&mut self) {
        self.manager = None;
    }

    /// Process ids with an audio session (the System Sounds session, which
    /// belongs to no one process, is left out). Must run on a COM thread.
    pub fn pids(&mut self) -> Vec<u32> {
        let result = (|| -> windows::core::Result<Vec<u32>> {
            if self.manager.is_none() {
                unsafe {
                    let device = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)?
                        .GetDefaultAudioEndpoint(eRender, eConsole)?;
                    self.manager = Some(device.Activate(CLSCTX_ALL, None)?);
                }
            }
            let Some(manager) = self.manager.as_ref() else { return Ok(Vec::new()) };
            let mut out = Vec::new();
            unsafe {
                let list = manager.GetSessionEnumerator()?;
                for i in 0..list.GetCount()? {
                    let control: IAudioSessionControl2 = list.GetSession(i)?.cast()?;
                    if control.IsSystemSoundsSession() == S_OK {
                        continue;
                    }
                    if let Ok(pid) = control.GetProcessId() {
                        if pid != 0 && !out.contains(&pid) {
                            out.push(pid);
                        }
                    }
                }
            }
            Ok(out)
        })();
        result.unwrap_or_else(|_| {
            self.manager = None;
            Vec::new()
        })
    }
}
