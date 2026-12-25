//! Source probing, scene sampling, and media verification adapted from CutBot's
//! `src/adapters/rough_cut_media.rs` and `src/adapters/media.rs`.
use std::{path::{Path, PathBuf}, time::Duration};

use anyhow::Context;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::Value;

use crate::{process, project::Revision, time::{Rate, TICKS_PER_SECOND}};

pub const MAX_SOURCE_SECONDS: i64 = 3600;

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
        let check_filmcraft = async {
            if self.filmcraft.is_file() {
                process::run(&self.filmcraft, ["--version"], timeout).await.is_ok()
            } else {
                false
            }
        };
        let (filmcraft, ffmpeg, ffprobe) = tokio::join!(
            check_filmcraft,
            process::run(&self.ffmpeg, ["-version"], timeout),
            process::run(&self.ffprobe, ["-version"], timeout),
        );
        EngineStatus { filmcraft, ffmpeg: ffmpeg.is_ok(), ffprobe: ffprobe.is_ok() }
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
    anyhow::ensure!(ticks <= MAX_SOURCE_SECONDS * TICKS_PER_SECOND, "单个素材最长 {} 分钟", MAX_SOURCE_SECONDS / 60);
    Ok(MediaInfo { ticks, rate, width, height, has_audio: audio_count == 1 })
}

/// Accept real-world videos (phone vertical rotation, VFR, non-zero start_pts,
/// multi-audio OBS recordings, MKV/WebM) by auto-normalizing only when strict `probe` fails.
/// Already-clean CFR MP4/MOV clips take the zero-reencode fast path.
pub async fn probe_or_normalize(
    engines: &Engines,
    incoming: tempfile::NamedTempFile,
    media_dir: &Path,
    extension: &str,
    preferred_rate: Option<Rate>,
) -> anyhow::Result<(tempfile::NamedTempFile, MediaInfo, String)> {
    if matches!(extension, "mp4" | "mov")
        && let Ok(info) = probe(engines, incoming.path()).await
    {
        return Ok((incoming, info, extension.to_owned()));
    }
    let (normalized, clean_info) = normalize_to_mp4(engines, incoming.path(), media_dir, preferred_rate).await?;
    Ok((normalized, clean_info, "mp4".into()))
}

pub async fn normalize_to_mp4(
    engines: &Engines,
    source: &Path,
    media_dir: &Path,
    preferred_rate: Option<Rate>,
) -> anyhow::Result<(tempfile::NamedTempFile, MediaInfo)> {
    let raw_path = path_arg(source)?;
    let info = process::json(&engines.ffprobe, [
        "-v", "error", "-protocol_whitelist", "file",
        "-format_whitelist", "mov,matroska,webm",
        "-show_entries", "stream=index,codec_type,width,height,avg_frame_rate,r_frame_rate,duration:stream_disposition=attached_pic:format=duration",
        "-of", "json", "-i", raw_path,
    ], Duration::from_secs(15)).await.context("无法读取视频，请使用可正常播放的 MP4、MOV、MKV 或 WebM")?;
    let streams = info["streams"].as_array().context("素材没有可读的音视频流")?;
    let video_stream = streams.iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] == 0)
        .context("素材没有可用视频轨")?;
    let video_idx = video_stream["index"].as_u64().context("找不到视频流索引")?;
    let audio_idx = streams.iter().find(|s| s["codec_type"] == "audio").and_then(|s| s["index"].as_u64());
    let duration = info["format"]["duration"].as_str().and_then(|s| s.parse::<f64>().ok())
        .or_else(|| video_stream["duration"].as_str().and_then(|s| s.parse::<f64>().ok()));
    anyhow::ensure!(
        duration.is_none_or(|d| d > 0.0 && d <= MAX_SOURCE_SECONDS as f64),
        "单个素材最长 {} 分钟", MAX_SOURCE_SECONDS / 60
    );
    let target_rate = preferred_rate
        .or_else(|| video_stream["r_frame_rate"].as_str().and_then(Rate::parse))
        .or_else(|| video_stream["avg_frame_rate"].as_str().and_then(Rate::parse))
        .or_else(|| snap_fps(video_stream["avg_frame_rate"].as_str()))
        .unwrap_or(Rate { num: 30, den: 1 });

    let normalized = tempfile::Builder::new().prefix(".norm-").suffix(".mp4").tempfile_in(media_dir)?;
    let vf = format!(
        "setpts=PTS-STARTPTS,fps={}/{}:start_time=0,scale='min(trunc(iw*sar/2)*2,3840)':'min(trunc(ih/2)*2,2160)':force_original_aspect_ratio=decrease:force_divisible_by=2,setsar=1",
        target_rate.num, target_rate.den
    );
    let mut args = vec![
        "-v".to_string(), "error".into(), "-y".into(), "-nostdin".into(),
        "-protocol_whitelist".into(), "file".into(),
        "-format_whitelist".into(), "mov,matroska,webm".into(),
        "-i".into(), raw_path.to_owned(),
        "-map".into(), format!("0:{video_idx}"),
    ];
    if let Some(aidx) = audio_idx {
        args.extend(["-map".into(), format!("0:{aidx}")]);
    }
    args.extend([
        "-sn".into(), "-dn".into(), "-map_metadata".into(), "-1".into(),
        "-vf".into(), vf,
        "-c:v".into(), "libx264".into(), "-preset".into(), "veryfast".into(), "-crf".into(), "18".into(),
        "-pix_fmt".into(), "yuv420p".into(), "-video_track_timescale".into(), "90000".into(),
    ]);
    if audio_idx.is_some() {
        args.extend([
            "-c:a".into(), "aac".into(), "-b:a".into(), "192k".into(), "-ar".into(), "48000".into(), "-ac".into(), "2".into(),
            "-af".into(), "aresample=48000:async=1:first_pts=0".into(),
        ]);
    } else {
        args.push("-an".into());
    }
    args.extend(["-movflags".into(), "+faststart".into(), path_arg(normalized.path())?.to_owned()]);
    process::run(&engines.ffmpeg, args, Duration::from_secs(300)).await.context("无法规范化该视频素材")?;
    let clean_info = probe(engines, normalized.path()).await.context("规范化后的视频校验失败")?;
    Ok((normalized, clean_info))
}

fn snap_fps(raw: Option<&str>) -> Option<Rate> {
    let raw = raw?;
    let (n, d) = raw.split_once('/').unwrap_or((raw, "1"));
    let fps = n.parse::<f64>().ok()? / d.parse::<f64>().ok()?;
    if !fps.is_finite() || fps <= 0.5 || fps > 125.0 {
        return None;
    }
    let candidates = [
        Rate { num: 24000, den: 1001 },
        Rate { num: 24, den: 1 },
        Rate { num: 25, den: 1 },
        Rate { num: 30000, den: 1001 },
        Rate { num: 30, den: 1 },
        Rate { num: 50, den: 1 },
        Rate { num: 60000, den: 1001 },
        Rate { num: 60, den: 1 },
    ];
    candidates.into_iter().min_by(|a, b| {
        (a.native_fps() - fps).abs().total_cmp(&(b.native_fps() - fps).abs())
    })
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

/// Extract a labeled storyboard contact sheet JPEG covering up to 25 frames.
pub async fn storyboard(
    engines: &Engines,
    path: &Path,
    scratch: &Path,
    frames: &[i64],
    rate: Rate,
    cols: usize,
) -> anyhow::Result<Vec<u8>> {
    storyboard_sized(engines, path, scratch, frames, rate, cols, 320).await
}

pub async fn storyboard_sized(
    engines: &Engines,
    path: &Path,
    scratch: &Path,
    frames: &[i64],
    rate: Rate,
    cols: usize,
    tile_size: u32,
) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(
        (1..=25).contains(&frames.len()) && frames[0] >= 0
            && frames.windows(2).all(|pair| pair[0] < pair[1]),
        "故事板需要 1–25 个递增帧号"
    );
    let images = extract_jpegs(engines, path, scratch, frames, rate, tile_size.clamp(160, 480)).await?;
    let tiles: Vec<(i64, Vec<u8>)> = frames.iter().copied().zip(images).collect();
    tokio::task::spawn_blocking(move || crate::cover::compose_storyboard(&tiles, rate, cols)).await?
}

async fn extract_jpegs(
    engines: &Engines,
    path: &Path,
    scratch: &Path,
    frames: &[i64],
    rate: Rate,
    size: u32,
) -> anyhow::Result<Vec<Vec<u8>>> {
    // Use fast input seeking when fetching sparse frames far into a video so long 4K clips never time out.
    let max_frame = frames.last().copied().unwrap_or(0);
    if (frames.len() <= 8 && max_frame > rate.max_frames(10).max(240))
        || max_frame > rate.max_frames(5 * frames.len() as i64)
    {
        // Two seeks at a time, retaining the caller's exact frame order and
        // falling back to the sequential decoder if any seek misses.
        let mut results = Vec::with_capacity(frames.len());
        let get = |f| extract_single_seek(engines, path, f, rate, size);
        for pair in frames.chunks(2) {
            if let [a, b] = *pair {
                let Ok((first, second)) = tokio::try_join!(get(a), get(b)) else { break };
                results.extend([first, second]);
            } else if let Ok(last) = get(pair[0]).await {
                results.push(last);
            }
        }
        if results.len() == frames.len() {
            return Ok(results);
        }
    }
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
    ], Duration::from_secs(90)).await?;
    let mut images = Vec::with_capacity(frames.len());
    for index in 0..frames.len() {
        let file = dir.path().join(format!("frame-{index:03}.jpg"));
        let meta = tokio::fs::metadata(&file).await.context("没有读到请求的帧")?;
        anyhow::ensure!(meta.len() <= 256 * 1024, "样帧图片过大");
        let bytes = tokio::fs::read(&file).await?;
        anyhow::ensure!(bytes.starts_with(&[0xff, 0xd8]) && bytes.ends_with(&[0xff, 0xd9]), "样帧图片无效");
        images.push(bytes);
    }
    Ok(images)
}

async fn extract_single_seek(
    engines: &Engines,
    path: &Path,
    frame: i64,
    rate: Rate,
    size: u32,
) -> anyhow::Result<Vec<u8>> {
    let seek = (frame as f64 / rate.native_fps() - 1.5).max(0.0);
    let filter = format!(
        "fps={}/{}:round=up,select=eq(pts\\,{frame}),scale='min(iw,{size})':'min(ih,{size})':force_original_aspect_ratio=decrease:force_divisible_by=2,setsar=1",
        rate.num, rate.den
    );
    let output = process::run(&engines.ffmpeg, [
        "-hide_banner", "-v", "error", "-nostdin", "-protocol_whitelist", "file",
        "-format_whitelist", "mov", "-threads", "2", "-ss", &format!("{seek:.3}"), "-copyts",
        "-i", path_arg(path)?, "-map", "0:v:0", "-an", "-sn", "-dn", "-vf", &filter,
        "-frames:v", "1", "-fps_mode", "passthrough", "-threads:v", "1",
        "-c:v", "mjpeg", "-q:v", "6", "-f", "image2pipe", "pipe:1",
    ], Duration::from_secs(20)).await?;
    anyhow::ensure!(
        output.stdout.len() <= 256 * 1024
            && output.stdout.starts_with(&[0xff, 0xd8])
            && output.stdout.ends_with(&[0xff, 0xd9]),
        "快速取帧失败"
    );
    Ok(output.stdout)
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
    // sources with many detected cuts and timelines with many clips.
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
    // FFmpeg reduces each time bin to one peak. An hour of audio used to
    // stream 57.6 MB of PCM into a Vec to produce these 512 values.
    let samples = total * i64::from(rate.den) * 8000 / i64::from(rate.num);
    let step = ((samples + 511) / 512).max(1);
    let filter = format!(
        "aresample=8000:async=1:first_pts=0,aformat=channel_layouts=mono,atrim=end_sample={samples},\
         asetnsamples=n={step},astats=metadata=1:reset=1:measure_perchannel=none:measure_overall=Peak_level,\
         ametadata=mode=print:key=lavfi.astats.Overall.Peak_level:file=-"
    );
    let output = process::run(&engines.ffmpeg, [
        "-v", "error", "-nostdin", "-protocol_whitelist", "file", "-format_whitelist", "mov",
        "-threads", "2", "-i", path_arg(path)?, "-map", "0:a:0", "-vn", "-sn", "-dn",
        "-af", &filter, "-f", "null", "-",
    ], Duration::from_secs(60)).await?;
    let mut peaks = vec![0.0f64; 512];
    for (i, db) in std::str::from_utf8(&output.stdout)?.lines()
        .filter_map(|line| line.strip_prefix("lavfi.astats.Overall.Peak_level="))
        .take(512).enumerate()
    {
        let bin = (i as i64 * step * 512 / samples.max(1)).min(511) as usize;
        peaks[bin] = 10.0f64.powf(db.parse::<f64>()? / 20.0);
    }
    let max = peaks.iter().copied().fold(1.0 / 32.0, f64::max);
    Ok(peaks.into_iter().map(|peak| (255.0 * (peak / max).sqrt()) as u8).collect())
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
