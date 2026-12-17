use std::{fs, process::Command, sync::OnceLock};

use ab_glyph::{Font, FontVec, GlyphId, OutlinedGlyph, point};
use anyhow::Context;
use image::{Rgb, RgbImage, imageops::{self, FilterType}};

use super::{Design, Face, Ink};

pub fn compose(source: &RgbImage, design: &Design, w: u32, h: u32) -> anyhow::Result<RgbImage> {
    let (sw, sh) = source.dimensions();
    let scale = (sw as f64 / w as f64).min(sh as f64 / h as f64) * 100.0 / design.zoom as f64;
    let cw = (w as f64 * scale).round().max(1.0) as u32;
    let ch = (h as f64 * scale).round().max(1.0) as u32;
    let x = (sw - cw) * u32::from(design.focus_x) / 100;
    let y = (sh - ch) * u32::from(design.focus_y) / 100;
    let crop = imageops::crop_imm(source, x, y, cw, ch);
    let mut canvas = imageops::resize(&*crop, w, h, FilterType::Triangle);
    if design.title.trim().is_empty() && design.subtitle.trim().is_empty() {
        return Ok(canvas);
    }

    let (w, h) = (w as f32, h as f32);
    let max_width = w * 0.86;
    let (font, tracking) = match design.font {
        Face::Sans => (load(&SANS, "Noto Sans CJK SC:weight=black")?, 0.006),
        Face::Serif => (load(&SERIF, "Noto Serif CJK SC:weight=bold")?, 0.06),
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
        let font = load(&MEDIUM, "Noto Sans CJK SC:weight=medium")?;
        let tracking = if subtitle.is_ascii() { 0.18 } else { 0.10 };
        let size = (w.min(h) * 0.048).min(max_width / measure(font, subtitle, tracking));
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

type Typeface = OnceLock<Option<FontVec>>;
static SANS: Typeface = OnceLock::new();
static SERIF: Typeface = OnceLock::new();
static MEDIUM: Typeface = OnceLock::new();

fn load(slot: &'static Typeface, family: &str) -> anyhow::Result<&'static FontVec> {
    slot.get_or_init(|| {
        // Fontconfig also supplies the face index in multilingual .ttc files.
        let output = Command::new("fc-match").args(["-f", "%{file}\n%{index}", family])
            .env_remove("OPENAI_API_KEY").output().ok()?;
        let (path, index) = std::str::from_utf8(&output.stdout).ok()?.split_once('\n')?;
        FontVec::try_from_vec_and_index(fs::read(path).ok()?, index.parse().ok()?).ok()
    }).as_ref().context("找不到封面字体，请安装 Fontconfig 和 Noto CJK 字体")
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
    fn new(font: &FontVec, text: &str, em: f32, tracking: f32, gap: f32) -> anyhow::Result<Self> {
        let scale = em * font.height_unscaled() / font.units_per_em().unwrap_or(1000.0);
        let mut cursor = 0.0;
        let mut glyphs = Vec::new();
        let (mut left, mut top, mut right, mut bottom) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for c in text.chars() {
            let id = font.glyph_id(c);
            anyhow::ensure!(id.0 != 0, "当前字体不含「{c}」，请更换文字或安装相应字体");
            if let Some(glyph) = font.outline_glyph(id.with_scale_and_position(scale, point(cursor, 0.0))) {
                let bounds = glyph.px_bounds();
                left = left.min(bounds.min.x);
                top = top.min(bounds.min.y);
                right = right.max(bounds.max.x);
                bottom = bottom.max(bounds.max.y);
                glyphs.push(glyph);
            }
            cursor += em * (advance(font, id) + tracking);
        }
        anyhow::ensure!(!glyphs.is_empty(), "无法绘制这行文字");
        Ok(Self { glyphs, left, top, width: right - left, height: bottom - top, gap })
    }

    fn draw(&self, image: &mut RgbImage, x: f32, y: f32, color: [u8; 3]) {
        for glyph in &self.glyphs {
            let origin = glyph.px_bounds().min;
            let x = (x + origin.x - self.left).round() as u32;
            let y = (y + origin.y - self.top).round() as u32;
            glyph.draw(|dx, dy, alpha| {
                if let Some(pixel) = image.get_pixel_mut_checked(x + dx, y + dy) {
                    blend(pixel, color, alpha);
                }
            });
        }
    }
}

fn blend(pixel: &mut Rgb<u8>, color: [u8; 3], alpha: f32) {
    for (channel, target) in pixel.0.iter_mut().zip(color) {
        *channel = (*channel as f32 + (target as f32 - *channel as f32) * alpha) as u8;
    }
}
