//! Imported and synthesized sounds use the same sample clock and measurements.
pub mod catalog;
mod mix;
pub use mix::{Cue, CueOp, Mix, audition, finish_movie, has_timeline_audio, original, remix, trial_audio};

use std::{fs, path::Path, time::Duration};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{media::{Engines, path_arg}, process, project::Project, store::Workspace};

pub const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_MS: u32 = 600_000;

#[derive(Clone, Serialize, Deserialize)]
pub struct Sound {
    pub id: Uuid,
    pub turn_id: Option<Uuid>,
    pub name: String,
    pub credit: Option<catalog::Credit>,
    pub synth: Option<Synth>,
    pub analysis: Analysis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_rel: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Analysis {
    pub duration_ms: u32,
    pub lufs: Option<f32>,
    pub true_peak_db: Option<f32>,
    pub strongest_ms: u32,
    #[serde(default)]
    pub rms_bin_ms: u32,
    pub attacks_ms: Vec<u32>,
    pub quiet_ms: Vec<(u32, u32)>,
    pub rms_db: Vec<i16>,
}

pub async fn analyze(engines: &Engines, path: &Path, start_ms: u32, length_ms: u32) -> anyhow::Result<Analysis> {
    anyhow::ensure!(start_ms < MAX_MS && (1..=MAX_MS).contains(&length_ms), "分析范围超出限制");
    let out = process::run(&engines.ffmpeg, [
        "-nostdin", "-nostats", "-hide_banner", "-v", "info", "-protocol_whitelist", "file",
        "-format_whitelist", "mov,flac", "-ss", &format!("{start_ms}ms"), "-t", &format!("{length_ms}ms"),
        "-i", path_arg(path)?, "-map", "0:a:0", "-vn", "-sn", "-dn",
        "-af", "ebur128=peak=true:framelog=verbose", "-ar", "12000", "-ac", "1", "-f", "s16le", "pipe:1",
    ], Duration::from_secs(60)).await.context("无法分析音轨，请确认此范围含有声音")?;
    let log = String::from_utf8_lossy(&out.stderr);
    let metric = |name: &str| -> Option<f32> {
        log.lines().rev().find_map(|line| line.trim().strip_prefix(name))?
            .split_whitespace().next()?.parse::<f32>().ok().filter(|n| n.is_finite())
    };
    let duration_ms = (out.stdout.len() / 24) as u32;
    anyhow::ensure!(duration_ms > 0, "选定的音频范围为空");
    // 10 ms mono windows locate energy changes; the LUFS and true peak above
    // are measured on the original channels, before resampling/downmixing.
    let levels: Vec<f32> = out.stdout.chunks(240).map(|window| {
        let power = window.chunks_exact(2).map(|s| (i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0).powi(2)).sum::<f32>();
        (power / (window.len() / 2) as f32).sqrt()
    }).collect();
    let time = |i: usize| start_ms + (i as u32 * 10).min(duration_ms);
    let mut strongest = 0;
    let mut quiet_ms = Vec::new();
    let mut quiet = 0;
    let mut attacks = Vec::new();
    for (i, &level) in levels.iter().enumerate() {
        if level > levels[strongest] { strongest = i; }
        if level >= 0.008 {
            if i >= quiet + 25 { quiet_ms.push((time(quiet), time(i))); }
            quiet = i + 1;
        }
        let before = &levels[i.saturating_sub(8)..i];
        let rise = level - before.iter().sum::<f32>() / before.len().max(1) as f32;
        if rise > 0.006 && rise > level * 0.45 { attacks.push((rise, i)); }
    }
    if levels.len() >= quiet + 25 { quiet_ms.push((time(quiet), time(levels.len()))); }
    quiet_ms.sort_by_key(|(a, b)| std::cmp::Reverse(b - a));
    quiet_ms.truncate(16);
    quiet_ms.sort_unstable();
    attacks.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
    let mut attacks_ms = Vec::new();
    for (_, i) in attacks {
        if attacks_ms.iter().all(|&ms| time(i).abs_diff(ms) > 120) {
            attacks_ms.push(time(i));
            if attacks_ms.len() == 24 { break; }
        }
    }
    attacks_ms.sort_unstable();
    let bin = levels.len().div_ceil(48);
    let rms_db = levels.chunks(bin).map(|chunk| {
        let power = chunk.iter().map(|level| level * level).sum::<f32>() / chunk.len() as f32;
        (10.0 * power.max(1e-9).log10()).round() as i16
    }).collect();
    Ok(Analysis { duration_ms, lufs: metric("I:").filter(|n| *n > -70.0), true_peak_db: metric("Peak:"),
        strongest_ms: time(strongest), quiet_ms, attacks_ms, rms_db, rms_bin_ms: bin as u32 * 10 })
}

pub struct Input {
    pub name: String,
    pub bytes: Vec<u8>,
    pub credit: Option<catalog::Credit>,
    pub synth: Option<Synth>,
    pub workspace_rel: Option<String>,
}

// A candidate goes through the same decoder as a committed sound. Dropping the
// temporary file removes it without adding anything to project history.
async fn prepare(
    engines: &Engines, workspace: &Workspace, input: &Input, preview: bool,
) -> anyhow::Result<(tempfile::TempPath, u32)> {
    anyhow::ensure!(!input.bytes.is_empty() && input.bytes.len() <= MAX_BYTES, "音频不能为空或超过 64 MiB");
    let dir = workspace.dir.join("sounds");
    tokio::fs::create_dir_all(&dir).await?;
    let raw = tempfile::NamedTempFile::new_in(&dir)?.into_temp_path();
    let file = tempfile::Builder::new().suffix(".flac").tempfile_in(&dir)?.into_temp_path();
    tokio::fs::write(&raw, &input.bytes).await?;
    let mut args = vec!["-v", "error", "-xerror", "-nostdin", "-protocol_whitelist", "file"];
    if input.synth.is_some() {
        args.extend(["-f", "f32le", "-ar", "48000", "-ac", "1"]);
    } else {
        args.extend(["-format_whitelist", "mp3,wav,ogg,flac,mov,aac"]);
    }
    args.extend(["-i", path_arg(&raw)?, "-map", "0:a:0", "-map_metadata", "-1", "-vn", "-sn", "-dn",
        "-t", if preview { "30" } else { "601" }, "-ar", "48000", "-ac", "2", "-sample_fmt", "s16",
        "-c:a", "flac", "-y", path_arg(&file)?]);
    process::run(&engines.ffmpeg, args, Duration::from_secs(60)).await
        .context("无法读取音频，请选择可解码的 MP3、M4A、WAV、OGG 或 FLAC")?;
    let probe = process::json(&engines.ffprobe, ["-v", "error", "-show_entries", "stream=duration_ts", "-of", "json",
        path_arg(&file)?], Duration::from_secs(8)).await?;
    let samples = probe["streams"][0]["duration_ts"].as_u64().context("无法读取声音长度")?;
    anyhow::ensure!((48..=u64::from(MAX_MS) * 48).contains(&samples), "单条声音最长 10 分钟");
    Ok((file, (samples / 48) as u32))
}

pub async fn import(
    engines: &Engines, workspace: &Workspace, input: Input, turn_id: Option<Uuid>,
) -> anyhow::Result<Sound> {
    let (file, length) = prepare(engines, workspace, &input, false).await?;
    let mut analysis = analyze(engines, &file, 0, MAX_MS).await?;
    analysis.duration_ms = length;
    let sound = Sound {
        id: Uuid::new_v4(),
        name: input.name,
        turn_id,
        credit: input.credit,
        synth: input.synth,
        analysis,
        workspace_rel: input.workspace_rel,
    };
    let path = workspace.sound_path(sound.id);
    let mut installed = false;
    workspace.update(|project| {
        file.persist_noclobber(&path)?;
        installed = true;
        project.sounds.push(sound.clone());
        Ok(())
    }).await.inspect_err(|_| {
        if installed { let _ = fs::remove_file(&path); }
    }).context("无法保存声音素材")?;
    Ok(sound)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Synth {
    name: String,
    layers: Vec<Layer>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Wave { Sine, Triangle, Noise }

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Layer {
    wave: Wave,
    #[serde(default)]
    at_ms: u32,
    duration_ms: u32,
    #[serde(default)]
    attack_ms: u32,
    start_hz: f32,
    end_hz: f32,
    gain_db: f32,
}

impl Synth {
    pub fn build(self) -> anyhow::Result<Input> {
        anyhow::ensure!((1..=64).contains(&self.name.trim().chars().count()) && (1..=64).contains(&self.layers.len()),
            "合成需要一个名称和 1–64 个音层");
        let mut audio = Vec::<f32>::new();
        let mut seed = 7u32;
        for layer in &self.layers {
            anyhow::ensure!((5..=30_000).contains(&layer.duration_ms) && layer.at_ms <= 30_000 - layer.duration_ms
                && layer.attack_ms < layer.duration_ms && (-80.0..=0.0).contains(&layer.gain_db)
                && (15.0..=18_000.0).contains(&layer.start_hz) && (15.0..=18_000.0).contains(&layer.end_hz),
                "合成音层需要有效的起止时间、包络、频率和增益，合计最长 30 秒");
            let start = layer.at_ms as usize * 48;
            let len = layer.duration_ms as usize * 48;
            audio.resize(audio.len().max(start + len), 0.0);
            let attack = (layer.attack_ms as usize * 48).max(1);
            let gain = 10_f32.powf(layer.gain_db / 20.0);
            let (mut phase, mut noise) = (0.0f32, 0.0f32);
            for (i, sample) in audio[start..start + len].iter_mut().enumerate() {
                let t = i as f32 / len as f32;
                let hz = layer.start_hz * (layer.end_hz / layer.start_hz).powf(t);
                phase = (phase + hz / 48000.0).fract();
                let value = match layer.wave {
                    Wave::Sine => (phase * std::f32::consts::TAU).sin(),
                    Wave::Triangle => 1.0 - 4.0 * (phase - 0.5).abs(),
                    Wave::Noise => {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        noise += (seed as i32 as f32 / i32::MAX as f32 - noise)
                            * (1.0 - (-std::f32::consts::TAU * hz / 48000.0).exp());
                        noise
                    }
                };
                let envelope = if i < attack { i as f32 / attack as f32 }
                    else { ((len - i) as f32 / (len - attack) as f32).powi(2) };
                *sample += gain * envelope * value;
            }
        }
        let peak = audio.iter().map(|x| x.abs()).fold(0.94f32, f32::max);
        let bytes = audio.into_iter().flat_map(|x| (x * 0.94 / peak).to_le_bytes()).collect();
        Ok(Input { name: self.name.clone(), bytes, credit: None, synth: Some(self), workspace_rel: None })
    }
}

pub fn credits(project: &Project, mix: &Mix) -> String {
    let mut result = String::new();
    for item in &project.sounds {
        if mix.cues.iter().any(|cue| cue.sound_id == item.id) && let Some(c) = &item.credit {
            let license = if c.license == "by" { "CC BY" } else { "CC0" };
            result.push_str(&format!("{} — {}\n{}\n{} {} · {}\nExcerpted and mixed with video.\n\n",
                item.name, c.creator, c.page, license, c.version, c.license_url));
        }
    }
    result
}

pub mod windows;
