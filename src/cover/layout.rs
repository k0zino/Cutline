use std::{env, fs, path::Path, process::Command, sync::OnceLock};
#[cfg(any(target_os = "macos", windows))]
use std::path::PathBuf;

use ab_glyph::{Font, FontVec, GlyphId, OutlinedGlyph, point};
use anyhow::Context;
use image::{
    ImageEncoder, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage,
    codecs::{jpeg::JpegEncoder, png::PngEncoder},
    imageops::{self, FilterType},
};

use crate::{
    project::{Caption, CaptionColor, CaptionPosition, CaptionStyle},
    time::Rate,
};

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

fn blend_rgba(pixel: &mut Rgba<u8>, color: [u8; 3], alpha: f32) {
    let a = alpha.clamp(0.0, 1.0);
    if a <= 0.0 {
        return;
    }
    let dst_a = pixel.0[3] as f32 / 255.0;
    let out_a = a + dst_a * (1.0 - a);
    if out_a <= 0.0 {
        return;
    }
    for i in 0..3 {
        let src_c = color[i] as f32;
        let dst_c = pixel.0[i] as f32;
        pixel.0[i] = ((src_c * a + dst_c * dst_a * (1.0 - a)) / out_a).round().clamp(0.0, 255.0) as u8;
    }
    pixel.0[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

pub struct RenderedCaption {
    pub height: u32,
    pub png: Vec<u8>,
    pub x: u32,
    pub y: u32,
}

/// Render a single timed caption into a tight transparent RGBA PNG and canvas `(x, y)` position.
pub fn render_caption_png(caption: &Caption, canvas_w: u32, canvas_h: u32) -> anyhow::Result<RenderedCaption> {
    render_card(caption, canvas_w, canvas_h, false)
}

pub(crate) fn render_card(caption: &Caption, canvas_w: u32, canvas_h: u32, strip: bool) -> anyhow::Result<RenderedCaption> {
    let slot = match caption.style {
        CaptionStyle::Title => FontSlot::Sans,
        CaptionStyle::Subtitle | CaptionStyle::Callout => FontSlot::Medium,
    };
    let font = load_face(slot).or_else(|_| load_face(FontSlot::Sans))?;
    let short_side = canvas_w.min(canvas_h) as f32;
    let max_width = canvas_w as f32 * 0.86;
    let base_em = match caption.style {
        CaptionStyle::Subtitle => short_side * 0.044,
        CaptionStyle::Title => short_side * 0.078,
        CaptionStyle::Callout => short_side * 0.046,
    } * (caption.size as f32 / 100.0);
    let tracking = 0.025;
    let wrap_limit = (max_width / base_em.max(12.0)).max(6.0);
    let lines = wrap_caption_lines(font, caption.text.trim(), tracking, wrap_limit);
    let longest = lines.iter().map(|s| measure(font, s, tracking)).fold(0.0f32, f32::max);
    let em = base_em.min((max_width * 0.94) / longest.max(1.0)).max(14.0);

    let highlight = caption.highlight.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let (primary_ink, highlight_ink, pill_bg): ([u8; 3], [u8; 3], Option<([u8; 3], f32)>) = match (caption.style, caption.color) {
        (CaptionStyle::Callout, _) => ([20, 20, 22], [180, 36, 24], Some(([255, 214, 79], 0.94))),
        (CaptionStyle::Subtitle, CaptionColor::White) => ([255, 255, 255], [255, 216, 77], Some(([14, 14, 18], 0.72))),
        (CaptionStyle::Subtitle, CaptionColor::Yellow) => ([255, 224, 96], [255, 255, 255], Some(([14, 14, 18], 0.76))),
        (CaptionStyle::Subtitle, CaptionColor::Cream) => ([255, 232, 178], [255, 255, 255], Some(([14, 14, 18], 0.72))),
        (CaptionStyle::Subtitle, CaptionColor::Black) => ([20, 20, 22], [190, 40, 30], Some(([250, 249, 245], 0.88))),
        (CaptionStyle::Title, CaptionColor::White) => ([255, 255, 255], [255, 216, 77], Some(([12, 12, 16], 0.50))),
        (CaptionStyle::Title, CaptionColor::Yellow) => ([255, 224, 96], [255, 255, 255], Some(([12, 12, 16], 0.52))),
        (CaptionStyle::Title, CaptionColor::Cream) => ([255, 232, 178], [255, 255, 255], Some(([12, 12, 16], 0.50))),
        (CaptionStyle::Title, CaptionColor::Black) => ([20, 20, 22], [190, 40, 30], Some(([250, 249, 245], 0.80))),
    };

    let mut rows = Vec::new();
    for line in &lines {
        rows.push(CaptionRow::new(font, line, em, tracking, highlight)?);
    }
    anyhow::ensure!(!rows.is_empty(), "字幕内容为空");

    let line_gap = em * 0.28;
    let content_w = rows.iter().map(|r| r.width).fold(0.0f32, f32::max);
    let content_h: f32 = rows.iter().map(|r| r.height).sum::<f32>() + line_gap * (rows.len().saturating_sub(1) as f32);
    let pad_x = (em * 0.62).round();
    let pad_y = (em * 0.38).round();
    let box_w = ((content_w + pad_x * 2.0).ceil() as u32).clamp(4, canvas_w);
    let box_h = ((content_h + pad_y * 2.0).ceil() as u32).clamp(4, canvas_h);
    let mut img = RgbaImage::from_pixel(box_w, box_h, Rgba([0, 0, 0, 0]));

    if let Some((bg_color, bg_alpha)) = pill_bg {
        let radius = (em * 0.34).min(box_h as f32 * 0.45);
        fill_rounded_rect(&mut img, bg_color, bg_alpha, radius);
    }

    let mut y = pad_y;
    for (idx, row) in rows.iter().enumerate() {
        if idx > 0 {
            y += line_gap;
        }
        let x = ((box_w as f32 - row.width) * 0.5).max(0.0);
        // Subtle 2px dark shadow for legibility on bright frames.
        if caption.color != CaptionColor::Black && caption.style != CaptionStyle::Callout {
            row.draw_rgba(&mut img, x + 1.5, y + 2.0, [0, 0, 0], [0, 0, 0], 0.55);
        }
        row.draw_rgba(&mut img, x, y, primary_ink, highlight_ink, 1.0);
        y += row.height;
    }

    let x = canvas_w.saturating_sub(box_w) / 2;
    let margin_y = ((canvas_h as f32 * 0.075).round() as u32).min(canvas_h.saturating_sub(box_h));
    let y = match caption.position {
        CaptionPosition::Top => margin_y,
        CaptionPosition::Center => canvas_h.saturating_sub(box_h) / 2,
        CaptionPosition::Bottom => canvas_h.saturating_sub(box_h).saturating_sub(margin_y),
    };

    // Share one constant-sized PNG stream across many cards. Keep the same even
    // placement as FFmpeg's yuv420p overlay and avoid rasterizing a full canvas.
    let (img, x, y) = if strip {
        let top = y / 64 * 64;
        let bottom = (y + box_h).div_ceil(64).saturating_mul(64).min(canvas_h);
        let mut pad = RgbaImage::new(canvas_w, bottom - top);
        imageops::replace(&mut pad, &img, i64::from(x & !1), i64::from((y - top) & !1));
        (pad, 0, top)
    } else {
        (img, x, y)
    };
    Ok(RenderedCaption { png: encode_strip(&img)?, x, y, height: img.height() })
}

pub(crate) fn encode_strip(img: &RgbaImage) -> anyhow::Result<Vec<u8>> {
    use image::codecs::png::{CompressionType, FilterType};
    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::NoFilter)
        .write_image(img, img.width(), img.height(), image::ExtendedColorType::Rgba8)?;
    Ok(png)
}

struct CaptionRow {
    glyphs: Vec<(OutlinedGlyph, bool)>,
    left: f32,
    top: f32,
    width: f32,
    height: f32,
}

impl CaptionRow {
    fn new(font: &'static FontVec, text: &str, em: f32, tracking: f32, highlight: Option<&str>) -> anyhow::Result<Self> {
        let mut cursor = 0.0;
        let mut glyphs = Vec::new();
        let (mut left, mut top, mut right, mut bottom) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        let hl_mask = highlight_char_mask(text, highlight);
        for (idx, c) in text.chars().enumerate() {
            let (chosen, id) = pick_glyph(font, c)
                .with_context(|| format!("当前字体不含「{c}」，请更换字幕文字或安装对应字体"))?;
            let scale = em * chosen.height_unscaled() / chosen.units_per_em().unwrap_or(1000.0);
            if let Some(glyph) = chosen.outline_glyph(id.with_scale_and_position(scale, point(cursor, 0.0))) {
                let bounds = glyph.px_bounds();
                left = left.min(bounds.min.x);
                top = top.min(bounds.min.y);
                right = right.max(bounds.max.x);
                bottom = bottom.max(bounds.max.y);
                glyphs.push((glyph, hl_mask.get(idx).copied().unwrap_or(false)));
            }
            cursor += em * (advance(chosen, id) + tracking);
        }
        anyhow::ensure!(!glyphs.is_empty(), "无法绘制这行字幕");
        Ok(Self { glyphs, left, top, width: right - left, height: bottom - top })
    }

    fn draw_rgba(&self, image: &mut RgbaImage, x: f32, y: f32, color: [u8; 3], hl_color: [u8; 3], opacity: f32) {
        for (glyph, is_hl) in &self.glyphs {
            let origin = glyph.px_bounds().min;
            let gx = (x + origin.x - self.left).round() as i32;
            let gy = (y + origin.y - self.top).round() as i32;
            let ink = if *is_hl { hl_color } else { color };
            glyph.draw(|dx, dy, alpha| {
                let px = gx + dx as i32;
                let py = gy + dy as i32;
                if px >= 0 && py >= 0
                    && let Some(pixel) = image.get_pixel_mut_checked(px as u32, py as u32)
                {
                    blend_rgba(pixel, ink, alpha * opacity);
                }
            });
        }
    }
}

fn highlight_char_mask(text: &str, highlight: Option<&str>) -> Vec<bool> {
    let chars: Vec<char> = text.chars().collect();
    let mut mask = vec![false; chars.len()];
    let Some(needle) = highlight else { return mask };
    let needle_chars: Vec<char> = needle.chars().collect();
    if needle_chars.is_empty() || needle_chars.len() > chars.len() {
        return mask;
    }
    for i in 0..=chars.len() - needle_chars.len() {
        if chars[i..i + needle_chars.len()]
            .iter()
            .zip(&needle_chars)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            for slot in &mut mask[i..i + needle_chars.len()] {
                *slot = true;
            }
        }
    }
    mask
}

fn wrap_caption_lines(font: &FontVec, text: &str, tracking: f32, max_units: f32) -> Vec<String> {
    let mut out = Vec::new();
    for raw_line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if measure(font, raw_line, tracking) <= max_units || out.len() >= 2 {
            out.push(raw_line.to_owned());
            continue;
        }
        let mut current = String::new();
        for ch in raw_line.chars() {
            let mut next = current.clone();
            next.push(ch);
            if !current.is_empty() && measure(font, &next, tracking) > max_units && out.len() < 2 {
                out.push(current.trim().to_owned());
                current = ch.to_string();
            } else {
                current.push(ch);
            }
        }
        if !current.trim().is_empty() {
            out.push(current.trim().to_owned());
        }
    }
    out.truncate(3);
    out
}

fn fill_rounded_rect(img: &mut RgbaImage, color: [u8; 3], alpha: f32, radius: f32) {
    let (w, h) = img.dimensions();
    let (wf, hf) = (w as f32, h as f32);
    for (x, y, p) in img.enumerate_pixels_mut() {
        let xf = x as f32 + 0.5;
        let yf = y as f32 + 0.5;
        let dx = (radius - xf).max(0.0).max(xf - (wf - radius));
        let dy = (radius - yf).max(0.0).max(yf - (hf - radius));
        let dist = (dx * dx + dy * dy).sqrt();
        let coverage = (radius + 0.5 - dist).clamp(0.0, 1.0);
        if coverage > 0.0 {
            blend_rgba(p, color, alpha * coverage);
        }
    }
}

/// Compose a grid contact sheet JPEG from `(frame_index, jpeg_bytes)` tiles, burning exact
/// `f{frame} MM:SS.s` labels onto each tile using a built-in zero-dependency bitmap font.
pub fn compose_storyboard(tiles: &[(i64, Vec<u8>)], rate: Rate, cols: usize) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(!tiles.is_empty(), "没有可用于拼图的视频帧");
    let decoded: Vec<(i64, RgbImage)> = tiles
        .iter()
        .map(|(frame, bytes)| {
            let img = image::load_from_memory_with_format(bytes, ImageFormat::Jpeg)
                .context("无法解码样帧")?
                .into_rgb8();
            Ok((*frame, img))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    let tile_w = decoded[0].1.width().max(64);
    let tile_h = decoded[0].1.height().max(48);
    let cols = cols.clamp(1, decoded.len());
    let rows = decoded.len().div_ceil(cols);
    let gap = 4u32;
    let canvas_w = cols as u32 * tile_w + (cols.saturating_sub(1) as u32) * gap;
    let canvas_h = rows as u32 * tile_h + (rows.saturating_sub(1) as u32) * gap;
    let mut sheet = RgbImage::from_pixel(canvas_w, canvas_h, Rgb([18, 18, 20]));

    for (idx, (frame, img)) in decoded.iter().enumerate() {
        let col = (idx % cols) as u32;
        let row = (idx / cols) as u32;
        let ox = col * (tile_w + gap);
        let oy = row * (tile_h + gap);
        let fitted = if img.width() == tile_w && img.height() == tile_h {
            img.clone()
        } else {
            imageops::resize(img, tile_w, tile_h, FilterType::Triangle)
        };
        imageops::replace(&mut sheet, &fitted, i64::from(ox), i64::from(oy));
        let ms = (*frame * 1000 * i64::from(rate.den)) / i64::from(rate.num);
        let label = format!("f{frame} {:02}:{:02}.{}", ms / 60_000, (ms / 1000) % 60, (ms % 1000) / 100);
        draw_tile_badge(&mut sheet, ox + 6, oy + tile_h.saturating_sub(22), &label);
    }

    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 85).encode_image(&sheet)?;
    Ok(out)
}

fn draw_tile_badge(img: &mut RgbImage, x: u32, y: u32, text: &str) {
    let scale = 2u32;
    let char_w = 6 * scale;
    let pad_x = 5u32;
    let pad_y = 3u32;
    let bw = (text.len() as u32) * char_w + pad_x * 2;
    let bh = 7 * scale + pad_y * 2;
    for dy in 0..bh {
        for dx in 0..bw {
            if let Some(p) = img.get_pixel_mut_checked(x + dx, y + dy) {
                blend(p, [10, 10, 14], 0.78);
            }
        }
    }
    let mut cx = x + pad_x;
    for ch in text.chars() {
        let rows = bitmap_5x7(ch);
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5u32 {
                if (bits >> (4 - rx)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            if let Some(p) = img.get_pixel_mut_checked(cx + rx * scale + sx, y + pad_y + (ry as u32) * scale + sy) {
                                *p = Rgb([255, 255, 255]);
                            }
                        }
                    }
                }
            }
        }
        cx += char_w;
    }
}

fn bitmap_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'f' | 'F' => [0x06, 0x08, 0x1E, 0x08, 0x08, 0x08, 0x08],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        _ => [0; 7],
    }
}
