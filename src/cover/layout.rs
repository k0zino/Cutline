use std::{env, fs, path::Path, process::Command, sync::OnceLock};
#[cfg(any(target_os = "macos", windows))]
use std::path::PathBuf;

use ab_glyph::{Font, FontVec, GlyphId, OutlinedGlyph, point};
use anyhow::Context;
use image::{Rgb, RgbImage, imageops::{self, FilterType}};

use super::{Design, Face, Ink};

pub fn compose(source: &RgbImage, design: &Design, w: u32, h: u32) -> anyhow::Result<RgbImage> {
    let (sw, sh) = source.dimensions();
    let scale = (sw as f64 / w as f64).min(sh as f64 / h as f64) * 100.0 / design.zoom as f64;
    let cw = (w as f64 * scale).round().max(1.0).min(sw as f64) as u32;
    let ch = (h as f64 * scale).round().max(1.0).min(sh as f64) as u32;
    let x = sw.saturating_sub(cw) * u32::from(design.focus_x) / 100;
    let y = sh.saturating_sub(ch) * u32::from(design.focus_y) / 100;
    let crop = imageops::crop_imm(source, x, y, cw, ch);
    let mut canvas = imageops::resize(&*crop, w, h, FilterType::Triangle);
    if design.title.trim().is_empty() && design.subtitle.trim().is_empty() {
        return Ok(canvas);
    }

    let (w, h) = (w as f32, h as f32);
    let max_width = w * 0.86;
    let (font, tracking) = match design.font {
        Face::Sans => (load_face(FontSlot::Sans)?, 0.006),
        Face::Serif => (load_face(FontSlot::Serif)?, 0.06),
    };
    let em = (w * 0.164).min(h * 0.207) * design.size as f32 / 100.0;
    let title = design.title.trim();
    let lines = split_title(font, title, tracking, if w > h { 8.2 } else { 6.2 });
    let longest = lines.iter().map(|s| measure(font, s, tracking)).fold(0.0, f32::max);
    let em = em.min(max_width / longest.max(1.0));
    let mut rows = Vec::new();
    for line in lines {
        rows.push(Row::new(font, line, em, tracking, em * 0.16)?);
    }
    let subtitle = design.subtitle.trim();
    if !subtitle.is_empty() {
        let font = load_face(FontSlot::Medium)?;
        let tracking = if subtitle.is_ascii() { 0.18 } else { 0.10 };
        let measured = measure(font, subtitle, tracking).max(0.1);
        let size = (w.min(h) * 0.048).min(max_width / measured);
        rows.push(Row::new(font, subtitle, size, tracking, size * 0.68)?);
    }

    let horizontal = (design.position % 3) as f32 * 0.5;
    let vertical = (design.position / 3) as f32 * 0.5;
    let total: f32 = rows.iter().enumerate().map(|(i, row)| row.height + if i == 0 { 0.0 } else { row.gap }).sum();
    let mut top = h * 0.092 + (h * 0.816 - total) * vertical;
    let (ink, shade) = match design.color {
        Ink::White => ([255, 255, 255], 0),
        Ink::Cream => ([255, 229, 162], 0),
        Ink::Black => ([24, 23, 21], 255),
    };
    // Local contrast only, fading away from the text. Preserve the other side
    // of the frame for faces, the horizon or other subjects.
    for (x, y, p) in canvas.enumerate_pixels_mut() {
        let distance = (top - y as f32).max(y as f32 - top - total).max(0.0);
        let edge = (1.0 - distance / (h * 0.45)).max(0.0);
        let across = (x as f32 / w - horizontal).abs();
        let strength = edge * edge * (3.0 - 2.0 * edge) * (1.0 - across * 0.46);
        blend(p, [shade; 3], strength * if shade == 0 { 0.56 } else { 0.70 });
    }
    for (i, row) in rows.iter().enumerate() {
        if i > 0 { top += row.gap; }
        row.draw(&mut canvas, w * 0.07 + (max_width - row.width) * horizontal, top, ink);
        top += row.height;
    }
    Ok(canvas)
}

#[derive(Clone, Copy)]
enum FontSlot {
    Sans,
    Serif,
    Medium,
}

type Typeface = OnceLock<Option<FontVec>>;
static SANS: Typeface = OnceLock::new();
static SERIF: Typeface = OnceLock::new();
static MEDIUM: Typeface = OnceLock::new();

fn load_face(slot: FontSlot) -> anyhow::Result<&'static FontVec> {
    let cell = match slot {
        FontSlot::Sans => &SANS,
        FontSlot::Serif => &SERIF,
        FontSlot::Medium => &MEDIUM,
    };
    cell.get_or_init(|| resolve_font(slot))
        .as_ref()
        .context("找不到封面中文字体；Linux 请安装 Fontconfig 与 Noto CJK 字体，或通过 CUTLINE_FONT_SANS / CUTLINE_FONT_SERIF 指定字体文件")
}

fn resolve_font(slot: FontSlot) -> Option<FontVec> {
    let env_key = match slot {
        FontSlot::Sans => "CUTLINE_FONT_SANS",
        FontSlot::Serif => "CUTLINE_FONT_SERIF",
        FontSlot::Medium => "CUTLINE_FONT_MEDIUM",
    };
    if let Ok(spec) = env::var(env_key) {
        let spec = spec.trim();
        if !spec.is_empty() {
            let (path, idx) = spec
                .rsplit_once('#')
                .and_then(|(p, i)| Some((p, i.parse::<u32>().ok()?)))
                .unwrap_or((spec, 0));
            if let Some(font) = load_from_file(Path::new(path), &[idx, 0]) {
                return Some(font);
            }
        }
    }

    // Try OS-native system font files on macOS and Windows first, and fc-match on Linux (or Homebrew macOS).
    #[cfg(target_os = "macos")]
    {
        if let Some(font) = load_macos_font(slot) {
            return Some(font);
        }
    }
    #[cfg(windows)]
    {
        if let Some(font) = load_windows_font(slot) {
            return Some(font);
        }
    }

    let queries: &[&str] = match slot {
        FontSlot::Sans => &["Noto Sans CJK SC:weight=black", "Noto Sans CJK SC:weight=bold", "WenQuanYi Micro Hei", "sans-serif"],
        FontSlot::Serif => &["Noto Serif CJK SC:weight=bold", "Noto Serif CJK SC", "Noto Sans CJK SC:weight=bold", "serif"],
        FontSlot::Medium => &["Noto Sans CJK SC:weight=medium", "Noto Sans CJK SC", "WenQuanYi Micro Hei", "sans-serif"],
    };
    for query in queries {
        if let Some(font) = load_via_fontconfig(query) {
            return Some(font);
        }
    }
    None
}

fn load_via_fontconfig(family: &str) -> Option<FontVec> {
    let output = Command::new("fc-match")
        .args(["-f", "%{file}\n%{index}", family])
        .env_remove("OPENAI_API_KEY")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let (path, index) = std::str::from_utf8(&output.stdout).ok()?.split_once('\n')?;
    let index = index.trim().parse::<u32>().ok()?;
    let bytes = fs::read(path.trim()).ok()?;
    FontVec::try_from_vec_and_index(bytes, index).ok()
}

fn load_from_file(path: &Path, preferred_indices: &[u32]) -> Option<FontVec> {
    if !path.is_file() {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    for &idx in preferred_indices {
        if let Ok(font) = FontVec::try_from_vec_and_index(bytes.clone(), idx)
            && font.glyph_id('中').0 != 0
        {
            return Some(font);
        }
    }
    for idx in 0..8 {
        if let Ok(font) = FontVec::try_from_vec_and_index(bytes.clone(), idx)
            && font.glyph_id('中').0 != 0
        {
            return Some(font);
        }
    }
    FontVec::try_from_vec_and_index(bytes, 0).ok()
}

#[cfg(target_os = "macos")]
fn load_macos_font(slot: FontSlot) -> Option<FontVec> {
    let mut dirs = vec![
        PathBuf::from("/System/Library/Fonts"),
        PathBuf::from("/System/Library/Fonts/Supplemental"),
        PathBuf::from("/Library/Fonts"),
    ];
    if let Some(home) = crate::platform::home_dir() {
        dirs.insert(0, home.join("Library/Fonts"));
    }
    let candidates: &[(&str, &[u32])] = match slot {
        FontSlot::Sans => &[
            ("NotoSansCJKsc-Black.otf", &[0]),
            ("NotoSansCJKsc-Bold.otf", &[0]),
            ("PingFang.ttc", &[4, 2, 0]),
            ("Hiragino Sans GB.ttc", &[2, 0]),
            ("STHeiti Medium.ttc", &[0]),
            ("Arial Unicode.ttf", &[0]),
        ],
        FontSlot::Serif => &[
            ("NotoSerifCJKsc-Bold.otf", &[0]),
            ("NotoSerifCJKsc-SemiBold.otf", &[0]),
            ("Songti.ttc", &[1, 0, 2]),
            ("STSong.ttf", &[0]),
            ("PingFang.ttc", &[4, 2, 0]),
        ],
        FontSlot::Medium => &[
            ("NotoSansCJKsc-Medium.otf", &[0]),
            ("PingFang.ttc", &[2, 0]),
            ("Hiragino Sans GB.ttc", &[0]),
            ("STHeiti Light.ttc", &[0]),
            ("Arial Unicode.ttf", &[0]),
        ],
    };
    for (file, indices) in candidates {
        for dir in &dirs {
            if let Some(font) = load_from_file(&dir.join(file), indices) {
                return Some(font);
            }
        }
    }
    None
}

#[cfg(windows)]
fn load_windows_font(slot: FontSlot) -> Option<FontVec> {
    let mut dirs = Vec::new();
    if let Some(local) = env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(local).join("Microsoft").join("Windows").join("Fonts"));
    }
    let windir = env::var_os("WINDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    dirs.push(windir.join("Fonts"));

    let candidates: &[(&str, &[u32])] = match slot {
        FontSlot::Sans => &[
            ("NotoSansCJKsc-Black.otf", &[0]),
            ("NotoSansCJKsc-Bold.otf", &[0]),
            ("msyhbd.ttc", &[0]),
            ("Dengb.ttf", &[0]),
            ("simhei.ttf", &[0]),
            ("msyh.ttc", &[0]),
        ],
        FontSlot::Serif => &[
            ("NotoSerifCJKsc-Bold.otf", &[0]),
            ("simsunb.ttf", &[0]),
            ("simsun.ttc", &[0]),
            ("STSONG.TTF", &[0]),
            ("msyhbd.ttc", &[0]),
        ],
        FontSlot::Medium => &[
            ("NotoSansCJKsc-Medium.otf", &[0]),
            ("msyh.ttc", &[0]),
            ("Deng.ttf", &[0]),
            ("simhei.ttf", &[0]),
        ],
    };
    for (file, indices) in candidates {
        for dir in &dirs {
            if let Some(font) = load_from_file(&dir.join(file), indices) {
                return Some(font);
            }
        }
    }
    None
}

fn advance(font: &FontVec, id: GlyphId) -> f32 {
    font.h_advance_unscaled(id) / font.units_per_em().unwrap_or(1000.0)
}

fn measure(font: &FontVec, text: &str, tracking: f32) -> f32 {
    text.chars().map(|c| advance(font, font.glyph_id(c)) + tracking).sum::<f32>() - tracking
}

fn split_title<'a>(font: &FontVec, title: &'a str, tracking: f32, threshold: f32) -> Vec<&'a str> {
    let lines: Vec<_> = title.lines().map(str::trim).filter(|s| !s.is_empty()).collect();
    if lines.len() != 1 || title.contains('\n') || measure(font, title, tracking) <= threshold {
        return lines;
    }
    let best = title.char_indices().skip(1)
        .filter(|(i, ch)| (ch.is_whitespace() || !ch.is_ascii() || title[..*i].ends_with(' '))
            && !"。，、！？：；）》」".contains(*ch))
        .map(|(i, _)| (title[..i].trim_end(), title[i..].trim_start()))
        .min_by_key(|(a, b)| ((measure(font, a, tracking) - measure(font, b, tracking)).abs() * 100.0) as u32);
    best.map_or(lines, |(a, b)| vec![a, b])
}

struct Row {
    glyphs: Vec<OutlinedGlyph>,
    left: f32,
    top: f32,
    width: f32,
    height: f32,
    gap: f32,
}

impl Row {
    fn new(font: &'static FontVec, text: &str, em: f32, tracking: f32, gap: f32) -> anyhow::Result<Self> {
        let mut cursor = 0.0;
        let mut glyphs = Vec::new();
        let (mut left, mut top, mut right, mut bottom) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for c in text.chars() {
            let (chosen, id) = pick_glyph(font, c)
                .with_context(|| format!("当前字体不含「{c}」，请更换文字或安装相应字体"))?;
            let scale = em * chosen.height_unscaled() / chosen.units_per_em().unwrap_or(1000.0);
            if let Some(glyph) = chosen.outline_glyph(id.with_scale_and_position(scale, point(cursor, 0.0))) {
                let bounds = glyph.px_bounds();
                left = left.min(bounds.min.x);
                top = top.min(bounds.min.y);
                right = right.max(bounds.max.x);
                bottom = bottom.max(bounds.max.y);
                glyphs.push(glyph);
            }
            cursor += em * (advance(chosen, id) + tracking);
        }
        anyhow::ensure!(!glyphs.is_empty(), "无法绘制这行文字");
        Ok(Self { glyphs, left, top, width: right - left, height: bottom - top, gap })
    }

    fn draw(&self, image: &mut RgbImage, x: f32, y: f32, color: [u8; 3]) {
        for glyph in &self.glyphs {
            let origin = glyph.px_bounds().min;
            let gx = (x + origin.x - self.left).round() as i32;
            let gy = (y + origin.y - self.top).round() as i32;
            glyph.draw(|dx, dy, alpha| {
                let px = gx + dx as i32;
                let py = gy + dy as i32;
                if px >= 0 && py >= 0
                    && let Some(pixel) = image.get_pixel_mut_checked(px as u32, py as u32)
                {
                    blend(pixel, color, alpha);
                }
            });
        }
    }
}

fn pick_glyph(primary: &'static FontVec, c: char) -> Option<(&'static FontVec, GlyphId)> {
    let id = primary.glyph_id(c);
    if id.0 != 0 {
        return Some((primary, id));
    }
    for slot in [FontSlot::Sans, FontSlot::Medium, FontSlot::Serif] {
        if let Ok(fallback) = load_face(slot) {
            let fid = fallback.glyph_id(c);
            if fid.0 != 0 {
                return Some((fallback, fid));
            }
        }
    }
    None
}

fn blend(pixel: &mut Rgb<u8>, color: [u8; 3], alpha: f32) {
    for (channel, target) in pixel.0.iter_mut().zip(color) {
        *channel = (*channel as f32 + (target as f32 - *channel as f32) * alpha) as u8;
    }
}
