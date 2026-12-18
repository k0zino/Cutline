//! Speech-to-text transcription with frame-exact timestamps and per-asset caching.
//! Supports local faster-whisper, whisper-cli (whisper.cpp), OpenAI whisper CLI,
//! and OpenAI-compatible `/v1/audio/transcriptions` API.
use std::{
    env,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    agent::Provider,
    media::{Engines, path_arg},
    platform, process,
    time::Rate,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TranscriptWord {
    pub word: String,
    pub start_ms: u32,
    pub end_ms: u32,
    pub start_frame: i64,
    pub end_frame: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub id: usize,
    pub start_ms: u32,
    pub end_ms: u32,
    pub start_frame: i64,
    pub end_frame: i64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<TranscriptWord>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Transcript {
    pub engine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub duration_ms: u32,
    pub segments: Vec<TranscriptSegment>,
}

pub async fn load_cached(cache_path: &Path) -> Option<Transcript> {
    let bytes = tokio::fs::read(cache_path).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub async fn transcribe(
    engines: &Engines,
    provider: &Provider,
    media_path: &Path,
    cache_path: &Path,
    scratch: &Path,
    rate: Rate,
    total_frames: i64,
    language: Option<&str>,
    force: bool,
) -> anyhow::Result<Transcript> {
    if !force
        && let Some(cached) = load_cached(cache_path).await
    {
        return Ok(cached);
    }

    let tmp = tempfile::Builder::new().prefix(".asr-").tempdir_in(scratch)?;
    let wav = tmp.path().join("audio.wav");
    process::run(
        &engines.ffmpeg,
        [
            "-hide_banner", "-v", "error", "-y", "-nostdin",
            "-i", path_arg(media_path)?,
            "-map", "0:a:0", "-vn", "-sn", "-dn",
            "-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le",
            path_arg(&wav)?,
        ],
        Duration::from_secs(120),
    )
    .await
    .context("无法提取音频轨进行转写（请确认素材包含原声）")?;

    let duration_ms = ((total_frames as f64 / rate.native_fps()) * 1000.0).round() as u32;
    let transcript = if let Some(t) = try_faster_whisper(&wav, language, rate, total_frames, duration_ms).await? {
        t
    } else if let Some(t) = try_whisper_cpp(&wav, tmp.path(), language, rate, total_frames, duration_ms).await? {
        t
    } else if let Some(t) = try_whisper_cli(&wav, tmp.path(), language, rate, total_frames, duration_ms).await? {
        t
    } else if provider.ready() {
        let flac = tmp.path().join("audio.flac");
        process::run(
            &engines.ffmpeg,
            [
                "-hide_banner", "-v", "error", "-y", "-nostdin",
                "-i", path_arg(&wav)?,
                "-ar", "16000", "-ac", "1", "-c:a", "flac",
                path_arg(&flac)?,
            ],
            Duration::from_secs(60),
        )
        .await
        .context("压缩转写音频失败")?;
        transcribe_cloud(provider, &flac, language, rate, total_frames, duration_ms).await?
    } else {
        anyhow::bail!(
            "未检测到本机语音转写引擎（faster-whisper / whisper-cli / whisper），且未配置云端 API 密钥。\
            安装 `pip install faster-whisper`（推荐，全离线）或配置 API 密钥后即可自动转写对白。"
        );
    };

    if let Some(parent) = cache_path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&transcript)
        && let Some(parent) = cache_path.parent()
        && let Ok(tmp_cache) = tempfile::NamedTempFile::new_in(parent)
        && tokio::fs::write(tmp_cache.path(), &bytes).await.is_ok()
    {
        let _ = tmp_cache.persist(cache_path);
    }

    Ok(transcript)
}

fn ms_to_frame(ms: u32, rate: Rate, total_frames: i64) -> i64 {
    let f = ((f64::from(ms) / 1000.0) * rate.native_fps()).round() as i64;
    f.clamp(0, total_frames)
}

fn build_segment(
    id: usize,
    start_s: f64,
    end_s: f64,
    text: String,
    raw_words: Vec<(String, f64, f64)>,
    rate: Rate,
    total_frames: i64,
) -> Option<TranscriptSegment> {
    let text = text.trim().to_owned();
    if text.is_empty() {
        return None;
    }
    let start_ms = (start_s.max(0.0) * 1000.0).round() as u32;
    let end_ms = ((end_s.max(start_s) * 1000.0).round() as u32).max(start_ms + 1);
    let start_frame = ms_to_frame(start_ms, rate, total_frames).min(total_frames.saturating_sub(1));
    let end_frame = ms_to_frame(end_ms, rate, total_frames).max(start_frame + 1).min(total_frames);
    let words = raw_words
        .into_iter()
        .filter_map(|(w, ws, we)| {
            let w = w.trim().to_owned();
            if w.is_empty() {
                return None;
            }
            let w_start_ms = (ws.max(0.0) * 1000.0).round() as u32;
            let w_end_ms = ((we.max(ws) * 1000.0).round() as u32).max(w_start_ms + 1);
            let wf0 = ms_to_frame(w_start_ms, rate, total_frames).min(total_frames.saturating_sub(1));
            let wf1 = ms_to_frame(w_end_ms, rate, total_frames).max(wf0 + 1).min(total_frames);
            Some(TranscriptWord {
                word: w,
                start_ms: w_start_ms,
                end_ms: w_end_ms,
                start_frame: wf0,
                end_frame: wf1,
            })
        })
        .collect();
    Some(TranscriptSegment {
        id,
        start_ms,
        end_ms,
        start_frame,
        end_frame,
        text,
        words,
    })
}

async fn try_faster_whisper(
    wav: &Path,
    language: Option<&str>,
    rate: Rate,
    total_frames: i64,
    duration_ms: u32,
) -> anyhow::Result<Option<Transcript>> {
    let Some(python) = platform::find_executable("CUTLINE_PYTHON", &["python3", "python", "python.exe"]) else {
        return Ok(None);
    };
    let mut probe_cmd = tokio::process::Command::new(&python);
    probe_cmd
        .args(["-c", "import importlib.util, sys; sys.exit(0 if importlib.util.find_spec('faster_whisper') else 1)"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    platform::configure_background_command(&mut probe_cmd);
    let ok = tokio::time::timeout(Duration::from_secs(5), probe_cmd.status())
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|s| s.success());
    if !ok {
        return Ok(None);
    }
    let model_name = env::var("CUTLINE_WHISPER_MODEL").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "small".into());
    let script = r#"
import json, sys
from faster_whisper import WhisperModel
wav, model_name, lang = sys.argv[1], sys.argv[2], (sys.argv[3] or None)
model = WhisperModel(model_name, device="auto", compute_type="int8")
segs, info = model.transcribe(wav, language=lang, word_timestamps=True, vad_filter=True)
out = {"language": getattr(info, "language", None), "segments": []}
for s in segs:
    words = [{"word": w.word, "start": w.start, "end": w.end} for w in (s.words or [])]
    out["segments"].append({"start": s.start, "end": s.end, "text": s.text, "words": words})
print(json.dumps(out, ensure_ascii=False))
"#;
    let out = process::json(
        &python,
        ["-c", script, path_arg(wav)?, &model_name, language.unwrap_or("")],
        Duration::from_secs(600),
    )
    .await
    .context("faster-whisper 转写失败")?;
    Ok(Some(parse_segments_json("faster-whisper", &out, rate, total_frames, duration_ms)))
}

async fn try_whisper_cpp(
    wav: &Path,
    out_dir: &Path,
    language: Option<&str>,
    rate: Rate,
    total_frames: i64,
    duration_ms: u32,
) -> anyhow::Result<Option<Transcript>> {
    let Some(bin) = platform::find_executable("CUTLINE_WHISPER_CLI", &["whisper-cli", "whisper-cli.exe"]) else {
        return Ok(None);
    };
    let Some(model) = env::var_os("CUTLINE_WHISPER_MODEL")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_file())
    else {
        return Ok(None);
    };
    let prefix = out_dir.join("wcpp");
    let mut args = vec![
        "-m".to_string(),
        path_arg(&model)?.to_owned(),
        "-f".into(),
        path_arg(wav)?.to_owned(),
        "-oj".into(),
        "-of".into(),
        path_arg(&prefix)?.to_owned(),
    ];
    if let Some(lang) = language.filter(|s| !s.trim().is_empty()) {
        args.extend(["-l".into(), lang.to_owned()]);
    } else {
        args.extend(["-l".into(), "auto".into()]);
    }
    process::run(&bin, args, Duration::from_secs(600))
        .await
        .context("whisper-cli 转写失败")?;
    let json_path = out_dir.join("wcpp.json");
    let raw: Value = serde_json::from_slice(&tokio::fs::read(&json_path).await?)?;
    let language = raw["result"]["language"].as_str().map(str::to_owned);
    let mut segments = Vec::new();
    for item in raw["transcription"].as_array().into_iter().flatten() {
        let start_s = item["offsets"]["from"].as_f64().unwrap_or(0.0) / 1000.0;
        let end_s = item["offsets"]["to"].as_f64().unwrap_or(start_s * 1000.0) / 1000.0;
        let text = item["text"].as_str().unwrap_or_default().to_owned();
        if let Some(seg) = build_segment(segments.len() + 1, start_s, end_s, text, Vec::new(), rate, total_frames) {
            segments.push(seg);
        }
    }
    Ok(Some(Transcript {
        engine: "whisper-cli".into(),
        language,
        duration_ms,
        segments,
    }))
}

async fn try_whisper_cli(
    wav: &Path,
    out_dir: &Path,
    language: Option<&str>,
    rate: Rate,
    total_frames: i64,
    duration_ms: u32,
) -> anyhow::Result<Option<Transcript>> {
    let Some(bin) = platform::find_executable("CUTLINE_WHISPER_BIN", &["whisper", "whisper.exe"]) else {
        return Ok(None);
    };
    let model = env::var("CUTLINE_WHISPER_MODEL").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "small".into());
    let mut args = vec![
        path_arg(wav)?.to_owned(),
        "--model".into(),
        model,
        "--output_format".into(),
        "json".into(),
        "--word_timestamps".into(),
        "True".into(),
        "--output_dir".into(),
        path_arg(out_dir)?.to_owned(),
    ];
    if let Some(lang) = language.filter(|s| !s.trim().is_empty()) {
        args.extend(["--language".into(), lang.to_owned()]);
    }
    process::run(&bin, args, Duration::from_secs(600))
        .await
        .context("whisper CLI 转写失败")?;
    let json_path = out_dir.join("audio.json");
    let raw: Value = serde_json::from_slice(&tokio::fs::read(&json_path).await?)?;
    Ok(Some(parse_segments_json("whisper", &raw, rate, total_frames, duration_ms)))
}

async fn transcribe_cloud(
    provider: &Provider,
    flac: &Path,
    language: Option<&str>,
    rate: Rate,
    total_frames: i64,
    duration_ms: u32,
) -> anyhow::Result<Transcript> {
    let bytes = tokio::fs::read(flac).await?;
    let raw = provider.transcribe_audio_bytes(&bytes, "audio.flac", language).await?;
    Ok(parse_segments_json("cloud-asr", &raw, rate, total_frames, duration_ms))
}

fn parse_segments_json(
    engine: &str,
    raw: &Value,
    rate: Rate,
    total_frames: i64,
    duration_ms: u32,
) -> Transcript {
    let language = raw["language"].as_str().map(str::to_owned);
    let top_words: Vec<(String, f64, f64)> = raw["words"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| {
            Some((
                w["word"].as_str()?.to_owned(),
                w["start"].as_f64()?,
                w["end"].as_f64()?,
            ))
        })
        .collect();

    let mut segments = Vec::new();
    for item in raw["segments"].as_array().into_iter().flatten() {
        let start_s = item["start"].as_f64().unwrap_or(0.0);
        let end_s = item["end"].as_f64().unwrap_or(start_s);
        let text = item["text"].as_str().unwrap_or_default().to_owned();
        let seg_words: Vec<(String, f64, f64)> = item["words"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| {
                Some((
                    w["word"].as_str()?.to_owned(),
                    w["start"].as_f64()?,
                    w["end"].as_f64()?,
                ))
            })
            .collect();
        let words = if !seg_words.is_empty() {
            seg_words
        } else {
            top_words
                .iter()
                .filter(|(_, ws, we)| *ws >= start_s - 0.05 && *we <= end_s + 0.05)
                .cloned()
                .collect()
        };
        if let Some(seg) = build_segment(segments.len() + 1, start_s, end_s, text, words, rate, total_frames) {
            segments.push(seg);
        }
    }
    if segments.is_empty()
        && let Some(full_text) = raw["text"].as_str().filter(|t| !t.trim().is_empty())
        && let Some(seg) = build_segment(1, 0.0, f64::from(duration_ms) / 1000.0, full_text.to_owned(), top_words, rate, total_frames)
    {
        segments.push(seg);
    }
    Transcript {
        engine: engine.into(),
        language,
        duration_ms,
        segments,
    }
}
