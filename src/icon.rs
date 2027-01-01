//! The ClearClip icon: a plain rectangle with "CC" inside, drawn at any size.
//!
//! The build script turns it into the icon of the executable; the tray and the window draw it live.

pub const BLUE: [u8; 3] = [0x3B, 0x82, 0xF6];
#[allow(dead_code)] // the build script only needs the blue one
pub const GREY: [u8; 3] = [0x6B, 0x6B, 0x74];

/// Everything is measured in 32nds of the icon size.
fn letter_c(x: f32, y: f32, cx: f32) -> bool {
    const CY: f32 = 16.0;
    const W: f32 = 4.9; // half width
    const H: f32 = 6.4; // half height
    const T: f32 = 2.7; // stroke
    let (dx, dy) = (x - cx, y - CY);
    let inside = |w: f32, h: f32| (dx / w).powi(2) + (dy / h).powi(2) <= 1.0;
    inside(W, H) && !inside(W - T, H - T) && !(dx > 0.9 && dy.abs() < 2.5)
}

/// RGBA pixels of an `n` x `n` icon.
pub fn rgba(n: u32, color: [u8; 3]) -> Vec<u8> {
    const SUB: u32 = 6;
    let mut px = Vec::with_capacity((n * n * 4) as usize);
    for y in 0..n {
        for x in 0..n {
            let (mut tile, mut text) = (0, 0);
            for s in 0..SUB * SUB {
                let at = |p: u32, k: u32| (p as f32 + (k as f32 + 0.5) / SUB as f32) * 32.0 / n as f32;
                let (u, v) = (at(x, s % SUB), at(y, s / SUB));
                if (4.0..28.0).contains(&v) {
                    tile += 1;
                    text += u32::from(letter_c(u, v, 10.1) || letter_c(u, v, 22.1));
                }
            }
            let white = text as f32 / tile.max(1) as f32;
            px.extend(color.map(|c| (f32::from(c) + (255.0 - f32::from(c)) * white).round() as u8));
            px.push((tile * 255 / (SUB * SUB)) as u8);
        }
    }
    px
}
