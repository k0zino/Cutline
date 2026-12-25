//! Covers are independent, editable stills. A design always points at an immutable
//! video frame or a local image, never at a flattened copy of the previous cover.
mod layout;
pub(crate) use layout::{encode_strip, render_card};
pub use layout::{RenderedCaption, compose_storyboard, render_caption_png};

use std::{fs, io::Cursor, sync::Arc};

use anyhow::Context;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, RgbImage, codecs::jpeg::JpegEncoder};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{media::{self, Engines}, project::Project, store::Workspace};

pub const IMAGE_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub struct Artwork {
    pub id: Uuid,
    pub name: String,
    pub model: Option<String>,
    pub width: u32,
    pub height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_rel: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Cover {
    pub id: Uuid,
    pub number: usize,
    pub turn_id: Option<Uuid>,
    pub design: Design,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Background {
    Source { id: Uuid, frame: i64 },
    Timeline { id: Uuid, frame: i64 },
    Image { id: Uuid },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum Ratio {
    #[serde(rename = "16:9")]
    Wide,
    #[serde(rename = "9:16")]
    Tall,
    #[serde(rename = "1:1")]
    Square,
    #[serde(rename = "3:4")]
    Portrait,
}

impl Ratio {
    pub fn dimensions(self) -> (u32, u32) {
        match self {
            Self::Wide => (1920, 1080),
            Self::Tall => (1080, 1920),
            Self::Square => (1440, 1440),
            Self::Portrait => (1080, 1440),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Generation {
    pub ratio: Ratio,
    pub prompt: String,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Face { #[default] Sans, Serif }

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Ink { #[default] White, Cream, Black }

fn hundred() -> u8 { 100 }
fn center() -> u8 { 50 }
fn lower_left() -> u8 { 6 }

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Design {
    pub background: Background,
    pub ratio: Ratio,
    pub title: String,
    #[serde(default)]
    subtitle: String,
    #[serde(default)]
    font: Face,
    #[serde(default)]
    color: Ink,
    /// Row-major index into a 3 by 3 alignment grid.
    #[serde(default = "lower_left")]
    position: u8,
    #[serde(default = "hundred")]
    size: u8,
    #[serde(default = "hundred")]
    zoom: u8,
    #[serde(default = "center")]
    focus_x: u8,
    #[serde(default = "center")]
    focus_y: u8,
}

impl Design {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.title.chars().count() <= 40 && self.title.split('\n').count() <= 2
            && !self.title.chars().any(|c| c.is_control() && c != '\n'), "封面标题最多 40 字、两行");
        anyhow::ensure!(self.subtitle.chars().count() <= 64 && !self.subtitle.chars().any(char::is_control),
            "副标题最多 64 字、单行");
        anyhow::ensure!(self.position <= 8 && (60..=140).contains(&self.size) && (100..=200).contains(&self.zoom)
            && self.focus_x <= 100 && self.focus_y <= 100, "封面排版或裁切参数超出范围");
        Ok(())
    }
}

// Only hold the most recently decoded background, across all projects. Changing
// typography and cropping should never cause another video seek or network call.
struct Cached {
    project: Uuid,
    source: Background,
    pixels: Arc<RgbImage>,
}

#[derive(Default)]
pub struct Cache(Mutex<Option<Cached>>);

async fn background(
    engines: &Engines, workspace: &Workspace, project: &Project, source: Background,
) -> anyhow::Result<RgbImage> {
    let (path, frame, count, width, height, rate) = match source {
        Background::Source { id, frame } => {
            let asset = project.asset(id)?;
            (workspace.source_path(asset), frame, asset.frames, asset.width, asset.height,
                project.rate.context("工程还没有帧率")?)
        }
        Background::Timeline { id, frame } => {
            let video = project.revision(id)?;
            (workspace.revision_dir(id).join("preview.mp4"), frame, video.frames, video.width, video.height, video.rate)
        }
        Background::Image { id } => {
            anyhow::ensure!(project.artwork.iter().any(|item| item.id == id), "找不到该底图");
            let bytes = tokio::fs::read(workspace.dir.join("artwork").join(format!("{id}.jpg"))).await
                .context("无法读取封面底图")?;
            return tokio::task::spawn_blocking(move || decode(bytes)).await?;
        }
    };
    anyhow::ensure!((0..count).contains(&frame), "封面帧号超出视频范围");
    let pixels = media::cover_frame(engines, &path, rate, frame).await?;
    RgbImage::from_raw(width, height, pixels).context("视频帧尺寸不符")
}

pub async fn render(
    engines: &Engines, workspace: &Workspace, project: &Project, design: &Design, preview: bool,
) -> anyhow::Result<Vec<u8>> {
    design.validate()?;
    let mut cache = engines.cover_cache.0.lock().await;
    let source = design.background;
    let pixels = match cache.as_ref().filter(|entry| entry.project == project.id && entry.source == source) {
        Some(hit) => hit.pixels.clone(),
        None => {
            let pixels = Arc::new(background(engines, workspace, project, source).await?);
            *cache = Some(Cached { project: project.id, source, pixels: pixels.clone() });
            pixels
        }
    };
    drop(cache);
    let design = design.clone();
    tokio::task::spawn_blocking(move || {
        let (w, h) = design.ratio.dimensions();
        let (w, h) = if preview { (w / 2, h / 2) } else { (w, h) };
        let image = layout::compose(&pixels, &design, w, h)?;
        jpeg(&image, if preview { 88 } else { 94 })
    }).await?
}

pub async fn save(
    engines: &Engines, workspace: &Workspace, project: &Project, design: Design, turn_id: Option<Uuid>,
) -> anyhow::Result<Cover> {
    let bytes = render(engines, workspace, project, &design, false).await?;
    let cover = Cover { id: Uuid::new_v4(), number: project.covers.len() + 1, turn_id, design };
    publish(workspace, "covers", cover.id, bytes, |project| project.covers.push(cover.clone())).await?;
    Ok(cover)
}

fn jpeg(image: &RgbImage, quality: u8) -> anyhow::Result<Vec<u8>> {
    let mut data = Vec::new();
    JpegEncoder::new_with_quality(&mut data, quality).encode_image(image)?;
    Ok(data)
}

fn decode(data: Vec<u8>) -> anyhow::Result<RgbImage> {
    let reader = ImageReader::new(Cursor::new(data)).with_guessed_format()?;
    anyhow::ensure!(matches!(reader.format(), Some(ImageFormat::Png | ImageFormat::Jpeg)), "请选择 JPG 或 PNG 图片");
    let mut decoder = reader.into_decoder().context("无法读取图片")?;
    let (w, h) = decoder.dimensions();
    anyhow::ensure!(w > 0 && h > 0 && w.max(h) <= 8192 && u64::from(w) * u64::from(h) <= 20_000_000,
        "底图尺寸过大，最长边限 8192 像素、总计 2000 万像素");
    let orientation = decoder.orientation().context("无法读取图片方向")?;
    let mut image = DynamicImage::from_decoder(decoder).context("图片不完整或无法解码")?;
    image.apply_orientation(orientation);
    if image.color().has_alpha() {
        let rgba = image.into_rgba8();
        return Ok(RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
            let p = rgba.get_pixel(x, y);
            image::Rgb([0, 1, 2].map(|i| (u16::from(p[i]) * u16::from(p[3]) / 255) as u8))
        }));
    }
    Ok(image.into_rgb8())
}

pub fn check_capacity(project: &Project) -> anyhow::Result<()> {
    anyhow::ensure!(project.artwork.len() < 48, "每个项目最多保存 48 张封面底图");
    Ok(())
}

pub async fn add_artwork(
    workspace: &Workspace, data: Vec<u8>, name: String, model: Option<String>,
) -> anyhow::Result<Artwork> {
    add_artwork_with_rel(workspace, data, name, model, None).await
}

pub async fn add_artwork_with_rel(
    workspace: &Workspace, data: Vec<u8>, name: String, model: Option<String>, workspace_rel: Option<String>,
) -> anyhow::Result<Artwork> {
    anyhow::ensure!(data.len() <= IMAGE_LIMIT, "底图不能超过 16 MiB");
    let (bytes, width, height) = tokio::task::spawn_blocking(move || {
        let image = decode(data)?;
        Ok::<_, anyhow::Error>((jpeg(&image, 96)?, image.width(), image.height()))
    }).await??;
    let item = Artwork { id: Uuid::new_v4(), name, model, width, height, workspace_rel };
    publish(workspace, "artwork", item.id, bytes, |project| project.artwork.push(item.clone())).await?;
    Ok(item)
}

async fn publish(
    workspace: &Workspace, folder: &str, id: Uuid, bytes: Vec<u8>, change: impl FnOnce(&mut Project),
) -> anyhow::Result<()> {
    let dir = workspace.dir.join(folder);
    let path = dir.join(format!("{id}.jpg"));
    tokio::fs::create_dir_all(&dir).await.context("无法创建封面目录")?;
    let tmp = tempfile::NamedTempFile::new_in(dir).context("无法暂存图片")?;
    tokio::fs::write(tmp.path(), bytes).await.context("无法写入图片")?;
    let mut installed = false;
    workspace.update(|project| {
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(&path)?;
        installed = true;
        change(project);
        Ok(())
    }).await.inspect_err(|_| {
        if installed { let _ = fs::remove_file(path); }
    }).context("未能保存封面文件")
}
