//! Monitor enumeration through DXGI, matching ffmpeg's `ddagrab` indices.

use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{ERROR_SUCCESS, RECT};
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

#[derive(Debug, Clone, PartialEq)]
pub struct Monitor {
    /// DXGI adapter index (for `-init_hw_device d3d11va=x:N`).
    pub adapter: u32,
    /// Output index on that adapter (ddagrab `output_idx`).
    pub output: u32,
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

/// Map `\\.\DISPLAYn` to the monitor's EDID friendly name.
fn friendly_names() -> Vec<(String, String)> {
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
            if DisplayConfigGetDeviceInfo(&mut target.header) != 0 {
                continue;
            }
            let name = wide_to_string(&target.monitorFriendlyDeviceName);
            if !name.is_empty() {
                out.push((wide_to_string(&source.viewGdiDeviceName), name));
            }
        }
    }
    out
}

pub fn enumerate() -> Vec<Monitor> {
    let names = friendly_names();
    let mut out = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return out;
        };
        let mut a = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut o = 0u32;
            while let Ok(output) = adapter.EnumOutputs(o) {
                if let Ok(desc) = output.GetDesc() {
                    if desc.AttachedToDesktop.as_bool() {
                        let device_name = wide_to_string(&desc.DeviceName);
                        let friendly = names
                            .iter()
                            .find(|(d, _)| *d == device_name)
                            .map(|(_, n)| n.clone())
                            .unwrap_or_else(|| {
                                format!("Display {}", device_name.trim_start_matches(r"\\.\DISPLAY"))
                            });
                        let r = desc.DesktopCoordinates;
                        out.push(Monitor {
                            adapter: a,
                            output: o,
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
