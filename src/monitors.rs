//! Monitor enumeration through DXGI, matching ffmpeg's `ddagrab` indices.

use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{ERROR_SUCCESS, RECT};
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

#[derive(Debug, Clone, PartialEq)]
pub struct Monitor {
    /// DXGI adapter index as Raven sees it. ffmpeg may see things differently:
    /// use `gpu_for_ffmpeg` for its arguments.
    pub adapter: u32,
    /// That adapter's LUID, which is the same in every process.
    pub adapter_luid: i64,
    /// PCI vendor of that adapter (0x10DE NVIDIA, 0x8086 Intel, 0x1002 AMD).
    pub adapter_vendor: u32,
    /// Output index on that adapter, as Raven sees it.
    pub output: u32,
    /// LUID of the GPU the screen is really wired to (0 if unknown). On
    /// two-GPU laptops DXGI tells most programs that every screen is on the
    /// NVIDIA GPU, so `adapter` can't be trusted for this.
    pub wired_luid: i64,
    /// Which of that GPU's screens this is.
    pub wired_output: u32,
    /// `\\.\DISPLAYn`
    pub device_name: String,
    /// Human name such as "DELL U2720Q", falling back to "Display n".
    pub friendly_name: String,
    pub rect: RECT,
    pub primary: bool,
    /// The monitor's HMONITOR, for `gfxcapture=hmonitor=` (Windows Graphics
    /// Capture). Handles are system-wide, so ffmpeg can use Raven's.
    pub hmonitor: u64,
}

impl Monitor {
    pub fn width(&self) -> i32 {
        self.rect.right - self.rect.left
    }
    pub fn height(&self) -> i32 {
        self.rect.bottom - self.rect.top
    }
    pub fn label(&self) -> String {
        format!(
            "{} ({}x{}{})",
            self.friendly_name,
            self.width(),
            self.height(),
            if self.primary { ", primary" } else { "" }
        )
    }
}

fn wide_to_string(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end])
}

/// What Windows' display configuration says about an active screen.
struct Screen {
    /// `\\.\DISPLAYn`
    device_name: String,
    /// EDID name; empty for most laptops' own screens.
    friendly_name: String,
    /// The GPU it's wired to.
    luid: i64,
}

fn active_screens() -> Vec<Screen> {
    let mut out = Vec::new();
    unsafe {
        let mut npaths = 0u32;
        let mut nmodes = 0u32;
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut npaths, &mut nmodes) != ERROR_SUCCESS {
            return out;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); npaths as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nmodes as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut npaths,
            paths.as_mut_ptr(),
            &mut nmodes,
            modes.as_mut_ptr(),
            None,
        ) != ERROR_SUCCESS
        {
            return out;
        }
        for p in &paths[..npaths as usize] {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            source.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            source.header.adapterId = p.sourceInfo.adapterId;
            source.header.id = p.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0 {
                continue;
            }
            let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            target.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            target.header.size = std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            target.header.adapterId = p.targetInfo.adapterId;
            target.header.id = p.targetInfo.id;
            let named = DisplayConfigGetDeviceInfo(&mut target.header) == 0;
            out.push(Screen {
                device_name: wide_to_string(&source.viewGdiDeviceName),
                friendly_name: if named { wide_to_string(&target.monitorFriendlyDeviceName) } else { String::new() },
                luid: luid(p.sourceInfo.adapterId),
            });
        }
    }
    out
}

pub fn enumerate() -> Vec<Monitor> {
    let screens = active_screens();
    let mut out = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return out;
        };
        let mut a = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let (adapter_luid, adapter_vendor) = adapter.GetDesc1().map(|d| (luid(d.AdapterLuid), d.VendorId)).unwrap_or((0, 0));
            let mut o = 0u32;
            while let Ok(output) = adapter.EnumOutputs(o) {
                if let Ok(desc) = output.GetDesc() {
                    if desc.AttachedToDesktop.as_bool() {
                        let device_name = wide_to_string(&desc.DeviceName);
                        let friendly = screens
                            .iter()
                            .find(|s| s.device_name == device_name && !s.friendly_name.is_empty())
                            .map(|s| s.friendly_name.clone())
                            .unwrap_or_else(|| {
                                format!("Display {}", device_name.trim_start_matches(r"\\.\DISPLAY"))
                            });
                        let r = desc.DesktopCoordinates;
                        let wired_luid = screens.iter().find(|s| s.device_name == device_name).map_or(0, |s| s.luid);
                        // DXGI lists a GPU's screens in the same order either way.
                        let wired_output = out.iter().filter(|m: &&Monitor| m.wired_luid == wired_luid).count() as u32;
                        out.push(Monitor {
                            adapter: a,
                            adapter_luid,
                            adapter_vendor,
                            output: o,
                            wired_luid,
                            wired_output,
                            device_name,
                            friendly_name: friendly,
                            rect: r,
                            primary: r.left == 0 && r.top == 0,
                            hmonitor: desc.Monitor.0 as usize as u64,
                        });
                    }
                }
                let _ = output.cast::<IDXGIOutput>();
                o += 1;
            }
            a += 1;
        }
    }
    // Sort left-to-right so the UI matches the physical layout.
    out.sort_by_key(|m| (m.rect.left, m.rect.top));
    out
}

fn luid(l: windows::Win32::Foundation::LUID) -> i64 {
    ((l.HighPart as i64) << 32) | l.LowPart as i64
}

/// Where ffmpeg finds a screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureGpu {
    /// For `-init_hw_device d3d11va=x:N`.
    pub adapter: u32,
    /// For ddagrab's `output_idx`.
    pub output: u32,
    /// PCI vendor of the GPU.
    pub vendor: u32,
}

/// Where ffmpeg finds `monitor`, given Windows' GPU choice for ffmpeg.exe
/// (`shell::gpu_preference`).
pub fn gpu_for_ffmpeg(monitor: &Monitor, ffmpeg_preference: u32) -> CaptureGpu {
    let order = match ffmpeg_preference {
        1 => gpu_order(DXGI_GPU_PREFERENCE_MINIMUM_POWER),
        2 => gpu_order(DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE),
        _ => Vec::new(),
    };
    find_gpu(monitor, ffmpeg_preference, &order)
}

/// (LUID, vendor) of each GPU, in the order a program with that choice sees them.
fn gpu_order(preference: DXGI_GPU_PREFERENCE) -> Vec<(i64, u32)> {
    let mut out = Vec::new();
    unsafe {
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory6>() {
            while let Ok(adapter) = factory.EnumAdapterByGpuPreference::<IDXGIAdapter1>(out.len() as u32, preference) {
                out.push(adapter.GetDesc1().map(|d| (luid(d.AdapterLuid), d.VendorId)).unwrap_or((0, 0)));
            }
        }
    }
    out
}

/// Without a GPU choice ffmpeg sees what Raven sees. Set to power saving
/// (which Raven does on two-GPU laptops), it sees that GPU first, and each
/// screen on the GPU it's wired to instead of all of them on the NVIDIA one.
fn find_gpu(m: &Monitor, preference: u32, order: &[(i64, u32)]) -> CaptureGpu {
    let find = |luid: i64, output: u32| {
        let i = order.iter().position(|(l, _)| luid != 0 && *l == luid)?;
        Some(CaptureGpu { adapter: i as u32, output, vendor: order[i].1 })
    };
    let wired = if preference == 1 { find(m.wired_luid, m.wired_output) } else { None };
    wired
        .or_else(|| find(m.adapter_luid, m.output))
        .unwrap_or(CaptureGpu { adapter: m.adapter, output: m.output, vendor: m.adapter_vendor })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NVIDIA: (i64, u32) = (0xA, 0x10DE);
    const AMD: (i64, u32) = (0xB, 0x1002);

    /// A screen DXGI reports as output `output` of the NVIDIA GPU.
    fn screen(output: u32, wired: (i64, u32)) -> Monitor {
        Monitor {
            adapter: 0,
            adapter_luid: NVIDIA.0,
            adapter_vendor: NVIDIA.1,
            output,
            wired_luid: wired.0,
            wired_output: 0,
            device_name: String::new(),
            friendly_name: String::new(),
            rect: RECT::default(),
            primary: false,
            hmonitor: 0,
        }
    }

    /// The laptop from GitHub issue 1: both screens look like they're on the
    /// NVIDIA GPU, but the built-in one is wired to the other.
    #[test]
    fn finds_screens_on_a_two_gpu_laptop() {
        let (built_in, external) = (screen(0, AMD), screen(1, NVIDIA));
        let gpu = |adapter, output, vendor| CaptureGpu { adapter, output, vendor };
        // ffmpeg on the power-saving GPU.
        let order = [AMD, NVIDIA];
        assert_eq!(find_gpu(&built_in, 1, &order), gpu(0, 0, AMD.1));
        assert_eq!(find_gpu(&external, 1, &order), gpu(1, 0, NVIDIA.1));
        // No choice made: ffmpeg sees what Raven sees.
        assert_eq!(find_gpu(&built_in, 0, &[]), gpu(0, 0, NVIDIA.1));
        assert_eq!(find_gpu(&external, 0, &[]), gpu(0, 1, NVIDIA.1));
        // Wiring unknown: Raven's view is the best guess.
        assert_eq!(find_gpu(&screen(1, (0, 0)), 1, &order), gpu(1, 1, NVIDIA.1));
    }

    /// On this PC: nothing changes where every screen is on one GPU.
    #[test]
    fn finds_this_pcs_screens() {
        let screens = enumerate();
        for m in &screens {
            println!("{} adapter {} output {} luid {:#x}, wired {:#x} output {}", m.device_name, m.adapter, m.output, m.adapter_luid, m.wired_luid, m.wired_output);
            let plain = gpu_for_ffmpeg(m, 0);
            assert_eq!((plain.adapter, plain.output), (m.adapter, m.output));
            if screens.iter().all(|s| s.adapter == 0 && s.wired_luid == s.adapter_luid) {
                assert_eq!(gpu_for_ffmpeg(m, 1), plain);
                assert_eq!(gpu_for_ffmpeg(m, 2), plain);
            }
        }
    }
}
