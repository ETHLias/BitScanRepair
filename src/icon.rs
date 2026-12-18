//! The app icon, drawn in code so the window, the tray and the packages share
//! it without image files or decoders: two drives (the mirrored copies) with
//! a green check badge.
//!
//! In the tray the badge shows what happens: the progress of a running job,
//! or a "!" when a pool needs attention.

/// A mark in the icon's corner (tray only).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Badge {
    None,
    /// A job runs: the share done, 0.0..=1.0.
    Progress(f32),
    /// A job runs and its size is not known yet: a turning arc (frame 0..8).
    Busy(u8),
    /// A pool needs attention (damaged files, mirroring paused).
    Alert,
}

/// RGBA pixels of the plain icon, `size`×`size`.
pub fn rgba(size: u32) -> Vec<u8> {
    with_badge(size, Badge::None)
}

/// RGBA pixels of the icon with a badge, `size`×`size`, with 4× supersampling.
pub fn with_badge(size: u32, badge: Badge) -> Vec<u8> {
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    let scale = 256.0 / size as f32;
    for y in 0..size {
        for x in 0..size {
            let (mut r, mut g, mut b, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for sy in 0..4 {
                for sx in 0..4 {
                    let fx = (x as f32 + (sx as f32 + 0.5) / 4.0) * scale;
                    let fy = (y as f32 + (sy as f32 + 0.5) / 4.0) * scale;
                    if let Some([pr, pg, pb]) = badge_sample(fx, fy, badge).or_else(|| sample(fx, fy)) {
                        r += pr;
                        g += pg;
                        b += pb;
                        a += 1.0;
                    }
                }
            }
            if a > 0.0 {
                out.extend_from_slice(&[(r / a) as u8, (g / a) as u8, (b / a) as u8, (a / 16.0 * 255.0) as u8]);
            } else {
                out.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }
    out
}

type Rgb = [f32; 3];

fn hex(h: u32) -> Rgb {
    [((h >> 16) & 255) as f32, ((h >> 8) & 255) as f32, (h & 255) as f32]
}

/// Distance from (x, y) to the segment a–b.
fn seg(x: f32, y: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (dx, dy) = (bx - ax, by - ay);
    let t = (((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    let (px, py) = (ax + t * dx - x, ay + t * dy - y);
    (px * px + py * py).sqrt()
}

/// Inside a rounded rectangle.
fn rrect(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> bool {
    let cx = x.clamp(x0 + r, x1 - r);
    let cy = y.clamp(y0 + r, y1 - r);
    x >= x0 && x <= x1 && y >= y0 && y <= y1 && (x - cx).powi(2) + (y - cy).powi(2) <= r * r
}

/// A check mark centred near (ox, oy), `s` times the base size.
fn check(x: f32, y: f32, s: f32, ox: f32, oy: f32, th: f32) -> bool {
    let p = |a: f32, b: f32| (ox + a * s, oy + b * s);
    let (a, b, c) = (p(-56.0, 0.0), p(-16.0, 40.0), p(60.0, -42.0));
    seg(x, y, a.0, a.1, b.0, b.1) < th || seg(x, y, b.0, b.1, c.0, c.1) < th
}

/// The two drives, stacked (256×256 canvas), each with a status light.
fn sample(x: f32, y: f32) -> Option<Rgb> {
    for (i, top) in [30.0f32, 112.0].iter().enumerate() {
        let (x0, x1, y0, y1) = (22.0, 214.0, *top, top + 70.0);
        if rrect(x, y, x0, y0, x1, y1, 16.0) {
            if rrect(x, y, x0 + 6.0, y0 + 6.0, x1 - 6.0, y1 - 6.0, 11.0) {
                if ((x - 52.0).powi(2) + (y - (y0 + 35.0)).powi(2)).sqrt() < 10.0 {
                    return Some(if i == 0 { hex(0x38BDF8) } else { hex(0x4ADE80) });
                }
                if (y - (y0 + 35.0)).abs() < 4.0 && x > 90.0 && x < 190.0 {
                    return Some(hex(0x334155));
                }
                return Some(hex(0xE2E8F0));
            }
            return Some(hex(0x334155));
        }
    }
    None
}

/// The round badge at the bottom right: a green check, or the tray's state.
fn badge_sample(x: f32, y: f32, badge: Badge) -> Option<Rgb> {
    let (cx, cy) = (182.0, 182.0);
    let (dx, dy) = (x - cx, y - cy);
    let d = (dx * dx + dy * dy).sqrt();
    if d > 66.0 {
        return None;
    }
    // A white rim keeps the badge apart from the drives and the tray.
    if d > 58.0 {
        return Some(hex(0xFFFFFF));
    }
    // Angle from 12 o'clock, clockwise, 0..1.
    let turn = (dx.atan2(-dy) / std::f32::consts::TAU).rem_euclid(1.0);
    let dark = hex(0x1E293B);
    let green = hex(0x22A447);
    Some(match badge {
        Badge::None => {
            if check(x, y, 0.62, cx + 2.0, cy + 4.0, 10.0) {
                hex(0xFFFFFF)
            } else {
                green
            }
        }
        Badge::Alert => {
            let bar = seg(x, y, cx, cy - 30.0, cx, cy + 5.0) < 8.5;
            let dot = ((x - cx).powi(2) + (y - (cy + 26.0)).powi(2)).sqrt() < 9.0;
            if bar || dot {
                hex(0xFFFFFF)
            } else {
                hex(0xDC2626)
            }
        }
        Badge::Progress(f) => {
            if turn <= f.clamp(0.0, 1.0) {
                hex(0x22C55E)
            } else {
                dark
            }
        }
        Badge::Busy(frame) => {
            let start = (frame % 8) as f32 / 8.0;
            if (turn - start).rem_euclid(1.0) < 0.3 && d > 28.0 {
                hex(0x22C55E)
            } else {
                dark
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_badges() {
        for s in [16, 22, 32, 64] {
            assert_eq!(rgba(s).len(), (s * s * 4) as usize);
        }
        // The badge changes the corner, not the drives.
        let (plain, busy) = (rgba(64), with_badge(64, Badge::Progress(0.5)));
        assert_ne!(plain, busy);
        let px = |v: &Vec<u8>, x: usize, y: usize| v[(y * 64 + x) * 4..(y * 64 + x) * 4 + 4].to_vec();
        assert_eq!(px(&plain, 20, 12), px(&busy, 20, 12));
        assert_eq!(px(&plain, 0, 0)[3], 0, "corners are transparent");
    }
}
