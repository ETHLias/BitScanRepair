//! Write the icon files used by the packages from the icon drawn in code
//! (src/icon.rs): packaging/bitscanrepair.png (256×256, Linux) and
//! packaging/windows/bitscanrepair.ico (16–256, Windows .exe).
//!
//! Run after changing the icon: cargo run --example make_icons
//! An optional argument writes a preview sheet with the tray badges instead.

use bsr::icon::{with_badge, Badge};

fn png(size: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, size, size);
    e.set_color(png::ColorType::Rgba);
    e.set_depth(png::BitDepth::Eight);
    e.set_compression(png::Compression::Best);
    e.write_header().unwrap().write_image_data(rgba).unwrap();
    out
}

fn main() {
    if let Some(sheet) = std::env::args().nth(1) {
        // Preview: plain, progress, busy and alert at tray sizes, on light and dark.
        let badges = [Badge::None, Badge::Progress(0.35), Badge::Busy(1), Badge::Alert];
        let sizes = [64u32, 32, 22, 16];
        let (cw, w, h) = (80u32, 80 * 4, 2 * 80 * 4);
        let mut img = vec![0u8; (w * h * 4) as usize];
        for (bi, b) in badges.iter().enumerate() {
            for (si, &s) in sizes.iter().enumerate() {
                for dark in [false, true] {
                    let bg: [f32; 3] = if dark { [40.0, 42.0, 48.0] } else { [240.0, 240.0, 240.0] };
                    let (ox, oy) = (bi as u32 * cw, (si as u32 + if dark { 4 } else { 0 }) * 80);
                    let px = with_badge(s, *b);
                    for y in 0..80 {
                        for x in 0..cw {
                            let i = (((oy + y) * w + ox + x) * 4) as usize;
                            let (ix, iy) = (x as i32 - (40 - s as i32 / 2), y as i32 - (40 - s as i32 / 2));
                            let mut c = bg;
                            if ix >= 0 && iy >= 0 && (ix as u32) < s && (iy as u32) < s {
                                let j = ((iy as u32 * s + ix as u32) * 4) as usize;
                                let a = px[j + 3] as f32 / 255.0;
                                for k in 0..3 {
                                    c[k] = px[j + k] as f32 * a + bg[k] * (1.0 - a);
                                }
                            }
                            img[i..i + 4].copy_from_slice(&[c[0] as u8, c[1] as u8, c[2] as u8, 255]);
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        let mut e = png::Encoder::new(&mut out, w, h);
        e.set_color(png::ColorType::Rgba);
        e.write_header().unwrap().write_image_data(&img).unwrap();
        std::fs::write(&sheet, out).unwrap();
        println!("{sheet}");
        return;
    }
    std::fs::write("packaging/bitscanrepair.png", png(256, &bsr::icon::rgba(256))).unwrap();
    // .ico: a directory of PNG images (Windows Vista and later).
    let sizes = [16u32, 20, 24, 32, 40, 48, 64, 128, 256];
    let imgs: Vec<Vec<u8>> = sizes.iter().map(|&s| png(s, &bsr::icon::rgba(s))).collect();
    let mut ico = vec![0u8, 0, 1, 0];
    ico.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (s, data) in sizes.iter().zip(&imgs) {
        let b = if *s >= 256 { 0 } else { *s as u8 };
        ico.extend_from_slice(&[b, b, 0, 0]);
        ico.extend_from_slice(&1u16.to_le_bytes()); // planes
        ico.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        ico.extend_from_slice(&(data.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }
    for d in &imgs {
        ico.extend_from_slice(d);
    }
    std::fs::write("packaging/windows/bitscanrepair.ico", ico).unwrap();
    println!("packaging/bitscanrepair.png, packaging/windows/bitscanrepair.ico");
}
