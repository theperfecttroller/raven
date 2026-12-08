//! Embeds Raven's logo as the exe's icon (what Explorer, shortcuts and pinned
//! taskbar buttons show). The pixels come from the same code as the tray icon.

use std::path::PathBuf;

include!("src/icon_art.rs");

/// Sizes Windows picks from for Explorer views, shortcuts and the taskbar.
const SIZES: [u32; 7] = [16, 20, 24, 32, 48, 64, 256];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/icon_art.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let ico = out.join("raven.ico");
    std::fs::write(&ico, build_ico()).expect("write raven.ico");
    let rc = out.join("raven.rc");
    let ico_path = ico.display().to_string().replace('\\', "/");
    std::fs::write(&rc, format!("1 ICON \"{ico_path}\"\n")).expect("write raven.rc");
    embed_resource::compile(&rc, embed_resource::NONE).manifest_optional().expect("embed the exe icon");
}

/// A .ico holding the logo at every size in `SIZES`, each a 32-bit bitmap.
fn build_ico() -> Vec<u8> {
    let images: Vec<Vec<u8>> = SIZES.iter().map(|&s| dib(s)).collect();
    let mut f = Vec::new();
    // ICONDIR
    f.extend(0u16.to_le_bytes());
    f.extend(1u16.to_le_bytes()); // icon
    f.extend((SIZES.len() as u16).to_le_bytes());
    // ICONDIRENTRY per image
    let mut offset = 6 + 16 * SIZES.len() as u32;
    for (&s, img) in SIZES.iter().zip(&images) {
        let dim = if s >= 256 { 0 } else { s as u8 }; // 0 means 256
        f.extend([dim, dim, 0, 0]);
        f.extend(1u16.to_le_bytes()); // planes
        f.extend(32u16.to_le_bytes()); // bits per pixel
        f.extend((img.len() as u32).to_le_bytes());
        f.extend(offset.to_le_bytes());
        offset += img.len() as u32;
    }
    for img in images {
        f.extend(img);
    }
    f
}

/// One icon image: BITMAPINFOHEADER, BGRA rows bottom-up, then an all-zero
/// AND mask (the alpha channel does the masking).
fn dib(size: u32) -> Vec<u8> {
    let rgba = icon_rgba(size);
    let mask_row = size.div_ceil(32) * 4;
    let mut d = Vec::new();
    d.extend(40u32.to_le_bytes()); // header size
    d.extend((size as i32).to_le_bytes());
    d.extend((size as i32 * 2).to_le_bytes()); // colour + mask
    d.extend(1u16.to_le_bytes());
    d.extend(32u16.to_le_bytes());
    d.extend(0u32.to_le_bytes()); // BI_RGB
    d.extend((size * size * 4 + mask_row * size).to_le_bytes());
    d.extend([0u8; 16]); // resolution, palette
    for y in (0..size).rev() {
        for x in 0..size {
            let i = ((y * size + x) * 4) as usize;
            d.extend([rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3]]);
        }
    }
    d.extend(std::iter::repeat_n(0u8, (mask_row * size) as usize));
    d
}
