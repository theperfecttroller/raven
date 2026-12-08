// Raven's logo as pixels: a dark disc with a red "record" dot. Shared by the
// tray, the window icon and (via `include!` in build.rs) the exe's icon.
// (Plain comments: `//!` isn't allowed in an `include!`d file.)

/// The logo at `size`×`size`, as straight-alpha RGBA bytes.
pub fn icon_rgba(size: u32) -> Vec<u8> {
    let mut px = vec![0u8; (size * size * 4) as usize];
    let c = size as f32 / 2.0;
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 + 0.5 - c;
            let dy = y as f32 + 0.5 - c;
            let d = (dx * dx + dy * dy).sqrt();
            let i = ((y * size + x) * 4) as usize;
            let outer = c - 0.5;
            let a_outer = (outer - d + 0.5).clamp(0.0, 1.0);
            let a_dot = (c * 0.42 - d + 0.5).clamp(0.0, 1.0);
            // body #1c1b22 blended with dot #e5484d
            let (r, g, b) = (
                0x1c as f32 * (1.0 - a_dot) + 0xe5 as f32 * a_dot,
                0x1b as f32 * (1.0 - a_dot) + 0x48 as f32 * a_dot,
                0x22 as f32 * (1.0 - a_dot) + 0x4d as f32 * a_dot,
            );
            px[i] = r as u8;
            px[i + 1] = g as u8;
            px[i + 2] = b as u8;
            px[i + 3] = (a_outer * 255.0) as u8;
        }
    }
    px
}
