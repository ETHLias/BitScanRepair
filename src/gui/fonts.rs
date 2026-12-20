//! Fonts and sizes: a system CJK font as a fallback (egui's own fonts have no
//! Chinese, Japanese or Korean characters), and the user's text and UI sizes.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use eframe::egui::{self, FontData, FontDefinitions, FontFamily, TextStyle};

/// Smallest and largest UI zoom and text size (as factors of the defaults).
pub const UI_SCALE: std::ops::RangeInclusive<f32> = 0.6..=2.5;
pub const TEXT_SCALE: std::ops::RangeInclusive<f32> = 0.7..=2.0;

/// A font file and the face to use in it (font collections hold several).
fn candidates() -> Vec<(PathBuf, u32)> {
    let mut out = Vec::new();
    // Set by the user to a font of their choice (`file.ttc` or `file.ttc:2`).
    if let Ok(v) = std::env::var("BITSCANREPAIR_CJK_FONT") {
        match v.rsplit_once(':').and_then(|(f, i)| i.parse().ok().map(|i| (f.to_string(), i))) {
            Some((f, i)) => out.push((PathBuf::from(f), i)),
            None => out.push((PathBuf::from(v), 0)),
        }
    }
    #[cfg(windows)]
    {
        let dir = PathBuf::from(std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into())).join("Fonts");
        for f in ["msyh.ttc", "msyh.ttf", "msjh.ttc", "simhei.ttf", "simsun.ttc", "YuGothM.ttc", "malgun.ttf"] {
            out.push((dir.join(f), 0));
        }
    }
    #[cfg(target_os = "macos")]
    {
        for f in ["/System/Library/Fonts/PingFang.ttc", "/System/Library/Fonts/STHeiti Light.ttc", "/System/Library/Fonts/Hiragino Sans GB.ttc"] {
            out.push((PathBuf::from(f), 0));
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // Ask fontconfig for the best Simplified Chinese font first.
        if let Ok(o) = std::process::Command::new("fc-match").args(["-f", "%{file}\n%{index}", ":lang=zh-cn"]).output() {
            let s = String::from_utf8_lossy(&o.stdout);
            let mut l = s.lines();
            if let (Some(f), Some(i)) = (l.next(), l.next().and_then(|i| i.trim().parse().ok())) {
                out.push((PathBuf::from(f), i));
            }
        }
        for (f, i) in [
            ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 2),
            ("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", 2),
            ("/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc", 2),
            ("/usr/share/fonts/opentype/noto/NotoSansCJKsc-Regular.otf", 0),
            ("/usr/share/fonts/truetype/wqy/wqy-microhei.ttc", 0),
            ("/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc", 0),
            ("/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc", 0),
            ("/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf", 0),
        ] {
            out.push((PathBuf::from(f), i));
        }
    }
    out
}

/// The font data, if `path` holds a usable outline font with a face `index`
/// that has Chinese characters (a bad font would make egui panic).
fn load(path: &Path, index: u32) -> Option<FontData> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(ext.as_str(), "ttf" | "otf" | "ttc" | "otc") {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    {
        use ab_glyph::Font as _;
        let f = ab_glyph::FontRef::try_from_slice_and_index(&bytes, index).ok()?;
        // 中 (middle): any font meant for Chinese has it.
        if f.glyph_id('中').0 == 0 {
            return None;
        }
    }
    let mut d = FontData::from_owned(bytes);
    d.index = index;
    Some(d)
}

/// The first usable CJK font on this system, read once.
fn cjk_font() -> Option<Arc<FontData>> {
    static FONT: OnceLock<Option<Arc<FontData>>> = OnceLock::new();
    FONT.get_or_init(|| candidates().into_iter().find_map(|(p, i)| load(&p, i)).map(Arc::new)).clone()
}

/// egui's fonts, then the CJK font for characters they do not have.
pub fn install(ctx: &egui::Context) {
    let mut defs = FontDefinitions::default();
    if let Some(f) = cjk_font() {
        defs.font_data.insert("cjk".into(), f);
        for fam in [FontFamily::Proportional, FontFamily::Monospace] {
            defs.families.entry(fam).or_default().push("cjk".into());
        }
    }
    ctx.set_fonts(defs);
}

/// Text sizes: egui's defaults times `scale`.
pub fn apply_text_scale(ctx: &egui::Context, scale: f32) {
    let base = egui::Style::default().text_styles;
    ctx.style_mut(|s| {
        for (style, font) in s.text_styles.iter_mut() {
            if let Some(b) = base.get(style) {
                font.size = (b.size * scale).max(6.0);
            }
        }
    });
}

/// Height of a table row that fits one line of body text (at least `min`).
pub fn row_height(ui: &egui::Ui, min: f32) -> f32 {
    (ui.text_style_height(&TextStyle::Body) + 8.0).max(min)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The system CJK font (if any) loads into egui and draws Chinese text
    /// at every size, without panicking.
    #[test]
    fn chinese_text_draws() {
        let ctx = egui::Context::default();
        install(&ctx);
        for scale in [*TEXT_SCALE.start(), 1.0, *TEXT_SCALE.end()] {
            apply_text_scale(&ctx, scale);
            let _ = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.label("文件夹 照片 2024 — 數據 保護");
                    ui.monospace("错误: 校验和不匹配");
                });
            });
        }
        // Glyphs the app draws as icons.
        ctx.fonts(|f| assert!(f.has_glyphs(&egui::FontId::proportional(14.0), "▶◀📁📂📄✔⚠"), "an icon glyph is missing"));
        if let Some(f) = cjk_font() {
            ctx.fonts(|fo| assert!(fo.has_glyphs(&egui::FontId::proportional(14.0), "文件夹數據")));
            eprintln!("CJK font: {} bytes, face {}", f.font.len(), f.index);
        } else {
            eprintln!("No CJK font on this system: Chinese shows as boxes");
        }
    }
}
