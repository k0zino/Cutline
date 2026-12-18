//! Source probing, scene sampling, and media verification adapted from CutBot's
//! `src/adapters/rough_cut_media.rs` and `src/adapters/media.rs`.
use std::{path::{Path, PathBuf}, time::Duration};

use anyhow::Context;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::Value;

use crate::{process, project::Revision, time::{Rate, TICKS_PER_SECOND}};

pub const MAX_SOURCE_SECONDS: i64 = 300;

pub struct Engines {
    pub filmcraft: PathBuf,
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub cover_cache: crate::cover::Cache,
}

#[derive(Clone, Serialize)]
pub struct EngineStatus {
    pub filmcraft: bool,
    pub ffmpeg: bool,
    pub ffprobe: bool,
}

impl Engines {
    pub fn from_env() -> Self {
        let filmcraft = crate::platform::find_executable(
            "FILMCRAFT_CLI",
            &["filmcraft-cli", "filmcraft.cli", "filmcraft-cli.exe", "filmcraft.cli.exe"],
        )
        .unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "filmcraft-cli.exe" } else { "filmcraft-cli" }));
        let ffmpeg = crate::platform::find_executable("FFMPEG", &["ffmpeg", "ffmpeg.exe"])
            .unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" }));
        let ffprobe = crate::platform::find_executable("FFPROBE", &["ffprobe", "ffprobe.exe"])
            .unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" }));
        Self {
            filmcraft,
            ffmpeg,
            ffprobe,
            cover_cache: Default::default(),
        }
    }

    pub async fn status(&self) -> EngineStatus {
        let timeout = Duration::from_secs(5);
        let (filmcraft, ffmpeg, ffprobe) = tokio::join!(
            process::run(&self.filmcraft, ["--version"], timeout),
            process::run(&self.ffmpeg, ["-version"], timeout),
            process::run(&self.ffprobe, ["-version"], timeout),
        );
        EngineStatus { filmcraft: filmcraft.is_ok(), ffmpeg: ffmpeg.is_ok(), ffprobe: ffprobe.is_ok() }
    }
}

pub struct MediaInfo {
    pub ticks: i64,
    pub rate: Rate,
    pub width: u32,
    pub height: u32,
    pub has_audio: bool,
}

pub async fn probe(engines: &Engines, path: &Path) -> anyhow::Result<MediaInfo> {
    let path = path_arg(path)?;
    let info = process::json(&engines.ffprobe, [
        "-v", "error", "-protocol_whitelist", "file", "-format_whitelist", "mov",
        "-show_entries", "stream=codec_type,width,height,sample_aspect_ratio,avg_frame_rate,r_frame_rate,start_pts,duration_ts,time_base:stream_disposition=attached_pic:stream_side_data=rotation",
        "-of", "json", "-i", path,
    ], Duration::from_secs(10)).await.context("无法读取视频，请使用可正常播放的 MP4 或 MOV")?;
    let streams = info["streams"].as_array().context("素材没有可读的音视频流")?;
    let mut pictures = streams.iter().filter(|stream| stream["codec_type"] == "video");
    let picture = pictures.next().context("素材没有视频轨")?;
    let audio_count = streams.iter().filter(|stream| stream["codec_type"] == "audio").count();
    anyhow::ensure!(
        pictures.next().is_none() && audio_count <= 1 && picture["disposition"]["attached_pic"] == 0
            && picture["start_pts"] == 0,
        "素材须有一条从零开始的视频轨，以及至多一条原声音轨"
    );
    let width = picture["width"].as_u64().filter(|w| (2..=4096).contains(w)).context("不支持该视频宽度")? as u32;
    let height = picture["height"].as_u64().filter(|h| (2..=4096).contains(h)).context("不支持该视频高度")? as u32;
    anyhow::ensure!(width * height <= 4096 * 2160, "素材分辨率超出 4K 范围");
    anyhow::ensure!(
        picture["sample_aspect_ratio"].as_str().is_none_or(|ratio| ratio == "1:1" || ratio == "N/A"),
        "素材需要使用方形像素"
    );
    anyhow::ensure!(
        picture["side_data_list"].as_array().into_iter().flatten()
            .all(|side| side["rotation"].as_i64().is_none_or(|angle| angle % 360 == 0)),
        "素材包含旋转信息；请先导出成画面方向已校正的视频"
    );
    let rate = picture["avg_frame_rate"].as_str().and_then(Rate::parse)
        .filter(|rate| picture["r_frame_rate"].as_str().and_then(Rate::parse).as_ref() == Some(rate))
        .context("素材帧率无法识别，请使用常见的固定帧率")?;
    let ticks = duration_ticks(picture).context("素材没有可读的精确时长")?;
    anyhow::ensure!(ticks <= MAX_SOURCE_SECONDS * TICKS_PER_SECOND, "单个素材最长 5 分钟");
    Ok(MediaInfo { ticks, rate, width, height, has_audio: audio_count == 1 })
}

fn duration_ticks(stream: &Value) -> Option<i64> {
    let count = stream["duration_ts"].as_i64().filter(|&count| count > 0)?;
    let (num, den) = stream["time_base"].as_str()?.split_once('/')?;
    let num = num.parse::<u32>().ok().filter(|&n| n > 0)?;
    let den = den.parse::<u32>().ok().filter(|&n| n > 0)?;
    let ticks = i128::from(count) * i128::from(num) * i128::from(TICKS_PER_SECOND);
    i64::try_from(ticks / i128::from(den)).ok()
}

fn clock(rate: Rate) -> String {
    format!("fps={}/{}:start_time=0:round=up", rate.num, rate.den)
}

pub async fn cover_frame(engines: &Engines, path: &Path, rate: Rate, frame: i64) -> anyhow::Result<Vec<u8>> {
    // Keep absolute timestamps across the seek. Use the same frame clock and rounding
    // as look_at_frames, including on sources with a different native frame rate.
    let seek = (frame as f64 / rate.native_fps() - 1.0).max(0.0);
    let filter = format!("fps={}/{}:round=up,select=eq(pts\\,{frame}),format=rgb24", rate.num, rate.den);
    let output = process::run(&engines.ffmpeg, [
        "-v", "error", "-nostdin", "-protocol_whitelist", "file", "-format_whitelist", "mov",
        "-threads", "2", "-ss", &seek.to_string(), "-copyts", "-i", path_arg(path)?,
        "-map", "0:v:0", "-an", "-sn", "-dn", "-vf", &filter,
        "-frames:v", "1", "-fps_mode", "passthrough", "-threads:v", "1", "-f", "rawvideo", "pipe:1",
    ], Duration::from_secs(20)).await?;
    anyhow::ensure!(!output.stdout.is_empty(), "未能从视频读取指定帧");
    Ok(output.stdout)
}

pub async fn scene_cuts(engines: &Engines, path: &Path, frames: i64, rate: Rate) -> anyhow::Result<Vec<i64>> {
    let filter = format!("{},scale=96:54,format=rgb24,scdet=t=20,metadata=mode=print:key=lavfi.scd.time:file=-", clock(rate));
    let output = process::run(&engines.ffmpeg, [
        "-hide_banner", "-v", "error", "-nostdin", "-protocol_whitelist", "file",
        "-format_whitelist", "mov", "-threads", "2", "-i", path_arg(path)?,
        "-map", "0:v:0", "-an", "-sn", "-dn", "-filter_threads", "1",
        "-vf", &filter, "-frames:v", &frames.to_string(), "-f", "null", "-",
    ], Duration::from_secs(30)).await?;
    Ok(std::str::from_utf8(&output.stdout)?.lines().filter_map(|line| {
        line.strip_prefix("frame:")?.split_ascii_whitespace().next()?.parse::<i64>().ok()
    }).filter(|frame| (1..frames).contains(frame)).take(128).collect())
}

pub fn sample_frames(frames: i64, cuts: &[i64]) -> Vec<i64> {
    let mut picks: Vec<_> = [1, 3, 5].map(|part| frames * part / 6).to_vec();
    picks.dedup();
    let mut start = 0;
    let mut uncovered = Vec::new();
    for end in cuts.iter().copied().chain([frames]) {
        if end > start && !picks.iter().any(|f| (start..end).contains(f)) {
            uncovered.push((end - start, start));
        }
        start = end;
    }
    uncovered.sort_unstable();
    let remaining = 8 - picks.len();
    picks.extend(uncovered.into_iter().take(remaining).map(|(duration, start)| start + duration / 2));
    picks.sort_unstable();
    picks
}

pub async fn extract(
    engines: &Engines,
    path: &Path,
    scratch: &Path,
    frames: &[i64],
    rate: Rate,
) -> anyhow::Result<Vec<Vec<u8>>> {
    anyhow::ensure!(
        (1..=8).contains(&frames.len()) && frames[0] >= 0
            && frames.windows(2).all(|pair| pair[0] < pair[1]),
        "请提供 1–8 个递增且不重复的帧号"
    );
    extract_jpegs(engines, path, scratch, frames, rate, 384).await
}

async fn extract_jpegs(
    engines: &Engines,
    path: &Path,
    scratch: &Path,
    frames: &[i64],
    rate: Rate,
    size: u32,
) -> anyhow::Result<Vec<Vec<u8>>> {
    let selected = frames.iter().map(|frame| format!("eq(n\\,{frame})")).collect::<Vec<_>>().join("+");
    let filter = format!(
        "{},select={selected},scale='min(iw,{size})':'min(ih,{size})':force_original_aspect_ratio=decrease:force_divisible_by=2,setsar=1",
        clock(rate)
    );
    let dir = tempfile::Builder::new().prefix(".frames-").tempdir_in(scratch)?;
    let pattern_dir = crate::platform::ffmpeg_pattern_dir(dir.path()).context("编辑引擎需要可读的 Unicode 文件路径")?;
    let pattern = format!("{pattern_dir}/frame-%03d.jpg");
    process::run(&engines.ffmpeg, [
        "-hide_banner", "-v", "error", "-nostdin", "-protocol_whitelist", "file",
        "-format_whitelist", "mov", "-threads", "2", "-i", path_arg(path)?,
        "-map", "0:v:0", "-an", "-sn", "-dn", "-frames:v", &frames.len().to_string(),
        "-filter_threads", "1", "-vf", &filter, "-fps_mode", "passthrough", "-threads:v", "1",
        "-c:v", "mjpeg", "-q:v", "6", "-start_number", "0", "-f", "image2", &pattern,
    ], Duration::from_secs(45)).await?;
    let mut images = Vec::with_capacity(frames.len());
    for index in 0..frames.len() {
        let file = dir.path().join(format!("frame-{index:03}.jpg"));
        let meta = tokio::fs::metadata(&file).await.context("没有读到请求的帧")?;
        anyhow::ensure!(meta.len() <= 128 * 1024, "样帧图片过大");
        let bytes = tokio::fs::read(&file).await?;
        anyhow::ensure!(bytes.starts_with(&[0xff, 0xd8]) && bytes.ends_with(&[0xff, 0xd9]), "样帧图片无效");
        images.push(bytes);
    }
    Ok(images)
}

#[derive(Serialize)]
pub struct TimelinePreview {
    frames: Vec<i64>,
    thumbnails: Vec<String>,
    peaks: Vec<u8>,
}

pub async fn timeline_preview(
    engines: &Engines, path: &Path, scratch: &Path, total: i64, rate: Rate, audio: bool, cuts: &[i64],
) -> anyhow::Result<TimelinePreview> {
    let count = total.min(16);
    let mut samples: Vec<_> = (0..count).map(|i| (2 * i + 1) * total / (2 * count)).collect();
    // Give even a one-frame insert its own image. Limit extra decoding on
    // sources with many detected cuts; rendered timelines have at most 32 clips.
    let mut start = 0;
    for end in cuts.iter().copied().chain([total]) {
        if samples.len() < 48 && start < end && !samples.iter().any(|n| (start..end).contains(n)) {
            samples.push((start + end) / 2);
        }
        start = end;
    }
    samples.sort_unstable();
    let (images, peaks) = tokio::join!(
        extract_jpegs(engines, path, scratch, &samples, rate, 160),
        async {
            if !audio { return Vec::new(); }
            audio_peaks(engines, path, total, rate).await.unwrap_or_default()
        }
    );
    Ok(TimelinePreview {
        frames: samples,
        thumbnails: images?.iter().map(|image| STANDARD.encode(image)).collect(),
        peaks,
    })
}

async fn audio_peaks(engines: &Engines, path: &Path, total: i64, rate: Rate) -> anyhow::Result<Vec<u8>> {
    // Bin the signal by video time, including any lead-in and trailing silence.
    let samples = (total * i64::from(rate.den) * 8000 / i64::from(rate.num)) as usize;
    let output = process::run(&engines.ffmpeg, [
        "-v", "error", "-nostdin", "-protocol_whitelist", "file", "-format_whitelist", "mov",
        "-threads", "2", "-i", path_arg(path)?, "-map", "0:a:0", "-vn", "-sn", "-dn",
        "-af", "aresample=8000:async=1:first_pts=0", "-ac", "1",
        "-t", &MAX_SOURCE_SECONDS.to_string(), "-f", "s16le", "pipe:1",
    ], Duration::from_secs(30)).await?;
    let mut peaks = vec![0u16; 512];
    for (i, pair) in output.stdout.chunks_exact(2).take(samples).enumerate() {
        let value = i16::from_le_bytes([pair[0], pair[1]]).unsigned_abs();
        let bin = i * peaks.len() / samples;
        peaks[bin] = peaks[bin].max(value);
    }
    let max = peaks.iter().copied().max().unwrap_or_default().max(1024);
    Ok(peaks.into_iter().map(|peak| (255.0 * (peak as f64 / max as f64).sqrt()) as u8).collect())
}

pub async fn verify_export(
    engines: &Engines,
    path: &Path,
    revision: &Revision,
    needs_audio: bool,
) -> anyhow::Result<()> {
    let path = path_arg(path)?;
    let probe = process::json(&engines.ffprobe, [
        "-v", "error", "-show_entries", "stream=codec_type,codec_name,width,height,avg_frame_rate,nb_frames,duration",
        "-of", "json", "-i", path,
    ], Duration::from_secs(10)).await?;
    let streams = probe["streams"].as_array().context("成片没有可读的音视频流")?;
    let video = streams.iter().find(|stream| stream["codec_type"] == "video").context("成片没有画面")?;
    let audio = streams.iter().find(|stream| stream["codec_type"] == "audio");
    anyhow::ensure!(
        video["codec_name"] == "h264" && video["width"] == revision.width && video["height"] == revision.height
            && video["avg_frame_rate"].as_str().and_then(Rate::parse) == Some(revision.rate)
            && video["nb_frames"].as_str().and_then(|frames| frames.parse::<i64>().ok()) == Some(revision.frames),
        "成片的编码、尺寸、帧率或帧数与时间线不一致"
    );
    anyhow::ensure!(!needs_audio || audio.is_some_and(|stream| stream["codec_name"] == "aac"), "成片缺少 AAC 音轨");
    if revision.mix != crate::audio::Mix::default() {
        let expected = revision.frames as f64 / revision.rate.native_fps();
        let duration = audio.and_then(|a| a["duration"].as_str()).and_then(|v| v.parse::<f64>().ok());
        anyhow::ensure!(duration.is_some_and(|d| (d - expected).abs() <= 0.023), "混音时长与画面不符");
    }
    process::run(&engines.ffmpeg, [
        "-v", "error", "-xerror", "-nostdin", "-threads", "2", "-i", path,
        "-map", "0:v:0", "-map", "0:a:0?", "-f", "null", "-",
    ], Duration::from_secs(120)).await.context("成片未通过完整解码检查")?;
    Ok(())
}

pub fn path_arg(path: &Path) -> anyhow::Result<&str> {
    path.to_str().context("编辑引擎需要可读的 Unicode 文件路径")
}
