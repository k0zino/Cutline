use std::{collections::HashSet, path::{Path, PathBuf}, time::Duration};

use serde::{Deserialize, Serialize};
use tokio::fs;
use uuid::Uuid;

use super::{Analysis, Engines, Workspace, analyze, path_arg, process};
use crate::{media, project::{Clip, Project, Revision}, time::Rate};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Mix {
    pub source_gain_db: f32,
    pub duck_music: bool,
    pub cues: Vec<Cue>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role { Music, Effect, Ambience }

impl Role {
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "music" => Ok(Self::Music),
            "effect" | "sfx" => Ok(Self::Effect),
            "ambience" | "ambient" => Ok(Self::Ambience),
            other => anyhow::bail!("未知声音角色「{other}」（可选 music、effect、ambience）"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Cue {
    pub sound_id: Uuid,
    pub role: Role,
    pub at_ms: u32,
    #[serde(default)]
    pub in_ms: u32,
    // Offset of the picture event within an effect, e.g. a swell that peaks
    // on a cut can begin in the preceding shot.
    #[serde(default)]
    pub sync_ms: u32,
    pub duration_ms: u32,
    pub gain_db: f32,
    #[serde(default)]
    pub fade_in_ms: u32,
    #[serde(default)]
    pub fade_out_ms: u32,
}

impl Cue {
    #[allow(clippy::too_many_arguments)]
    pub fn from_parts(
        sound_id: Uuid,
        role: &str,
        at_ms: u32,
        in_ms: u32,
        sync_ms: u32,
        duration_ms: u32,
        gain_db: f32,
        fade_in_ms: u32,
        fade_out_ms: u32,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            sound_id,
            role: Role::parse(role)?,
            at_ms,
            in_ms,
            sync_ms,
            duration_ms,
            gain_db,
            fade_in_ms,
            fade_out_ms,
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum CueOp {
    Add {
        sound_id: String,
        role: String,
        at_ms: u32,
        #[serde(default)]
        in_ms: u32,
        #[serde(default)]
        sync_ms: u32,
        duration_ms: u32,
        gain_db: f32,
        #[serde(default)]
        fade_in_ms: u32,
        #[serde(default)]
        fade_out_ms: u32,
    },
    Patch {
        /// 1-based cue index (`1`, `2`, ...) in current mix.cues
        index: usize,
        role: Option<String>,
        at_ms: Option<u32>,
        in_ms: Option<u32>,
        sync_ms: Option<u32>,
        duration_ms: Option<u32>,
        gain_db: Option<f32>,
        fade_in_ms: Option<u32>,
        fade_out_ms: Option<u32>,
    },
    Remove {
        /// 1-based cue index (`1`, `2`, ...)
        index: usize,
    },
    Clear,
}

fn ms(rate: Rate, frame: i64) -> u32 {
    let n = i64::from(rate.num);
    ((frame * 1000 * i64::from(rate.den) + n / 2) / n) as u32
}

// Last video frame whose rounded millisecond boundary is <= the cue time.
fn frame_at(rate: Rate, time: u32) -> i64 {
    ((2 * i64::from(time) + 1) * i64::from(rate.num) - 1) / (2000 * i64::from(rate.den))
}

fn is_descendant(old_id: Uuid, candidate_id: Uuid, splits: &[(Uuid, Uuid)]) -> bool {
    if old_id == candidate_id {
        return true;
    }
    let mut reachable = HashSet::new();
    reachable.insert(old_id);
    let mut changed = true;
    while changed {
        changed = false;
        for &(from, to) in splits {
            if reachable.contains(&from) && reachable.insert(to) {
                if to == candidate_id {
                    return true;
                }
                changed = true;
            }
        }
    }
    false
}

impl Mix {
    pub fn normalize(&mut self) {
        if !self.cues.iter().any(|cue| cue.role == Role::Music) {
            self.duck_music = false;
        }
    }

    pub fn apply_ops(&mut self, project: &Project, ops: &[CueOp]) -> anyhow::Result<()> {
        for op in ops {
            match op {
                CueOp::Add {
                    sound_id, role, at_ms, in_ms, sync_ms, duration_ms, gain_db, fade_in_ms, fade_out_ms,
                } => {
                    let sid = project.resolve_sound_id(sound_id)?;
                    self.cues.push(Cue::from_parts(
                        sid, role, *at_ms, *in_ms, *sync_ms, *duration_ms, *gain_db, *fade_in_ms, *fade_out_ms,
                    )?);
                }
                CueOp::Patch {
                    index, role, at_ms, in_ms, sync_ms, duration_ms, gain_db, fade_in_ms, fade_out_ms,
                } => {
                    anyhow::ensure!(*index >= 1 && *index <= self.cues.len(), "找不到第 {index} 段混音条目");
                    let cue = &mut self.cues[*index - 1];
                    if let Some(r) = role { cue.role = Role::parse(r)?; }
                    if let Some(v) = at_ms { cue.at_ms = *v; }
                    if let Some(v) = in_ms { cue.in_ms = *v; }
                    if let Some(v) = sync_ms { cue.sync_ms = *v; }
                    if let Some(v) = duration_ms { cue.duration_ms = *v; }
                    if let Some(v) = gain_db { cue.gain_db = *v; }
                    if let Some(v) = fade_in_ms { cue.fade_in_ms = *v; }
                    if let Some(v) = fade_out_ms { cue.fade_out_ms = *v; }
                }
                CueOp::Remove { index } => {
                    anyhow::ensure!(*index >= 1 && *index <= self.cues.len(), "找不到第 {index} 段混音条目");
                    self.cues.remove(*index - 1);
                }
                CueOp::Clear => self.cues.clear(),
            }
        }
        Ok(())
    }

    pub fn validate(&self, project: &Project, rate: Rate, frames: i64) -> anyhow::Result<()> {
        let total = ms(rate, frames);
        anyhow::ensure!((-96.0..=18.0).contains(&self.source_gain_db) && self.cues.len() <= 64,
            "原声增益须在 -96 到 +18 dB 之间，最多混合 64 段声音");
        for (index, cue) in self.cues.iter().enumerate() {
            let sound = project.sound(cue.sound_id)?;
            anyhow::ensure!(cue.duration_ms > 0 && cue.duration_ms <= total && cue.at_ms <= total - cue.duration_ms
                && cue.duration_ms <= sound.analysis.duration_ms && cue.in_ms <= sound.analysis.duration_ms - cue.duration_ms
                && cue.sync_ms < cue.duration_ms
                && cue.fade_in_ms <= cue.duration_ms && cue.fade_out_ms <= cue.duration_ms - cue.fade_in_ms
                && (-96.0..=18.0).contains(&cue.gain_db),
                "第 {} 段声音超出范围：成片 {} ms，素材 {} ms，同步点必须在片段内，淡入淡出之和不能超过片长，增益须为 -96 到 +18 dB",
                index + 1, total, sound.analysis.duration_ms);
        }
        Ok(())
    }

    pub fn follow_cut(&self, before: &[Clip], after: &[Clip], split: Option<(Uuid, Uuid)>, rate: Rate, frames: i64) -> Self {
        let splits: Vec<(Uuid, Uuid)> = split.into_iter().collect();
        self.follow_cut_multi(before, after, &splits, rate, frames)
    }

    pub fn follow_cut_multi(&self, before: &[Clip], after: &[Clip], splits: &[(Uuid, Uuid)], rate: Rate, frames: i64) -> Self {
        let mut mix = self.clone();
        let total = ms(rate, frames);
        // Preserve instance identity even when the same source appears multiple times or splits across multiple cuts.
        mix.cues.retain_mut(|cue| {
            if cue.role == Role::Effect {
                let anchor = cue.at_ms + cue.sync_ms;
                let Some(old) = before.iter().find(|c| (ms(rate, c.start_frame)..ms(rate, c.end_frame())).contains(&anchor))
                    else { return false };
                let frame = frame_at(rate, anchor);
                let src_off = (((frame - old.start_frame) as f64) * f64::from(old.speed)).round() as i64;
                let source = old.in_frame + src_off;
                let Some(new) = after.iter().find(|c| is_descendant(old.id, c.id, splits)
                    && (c.in_frame..c.out_frame).contains(&source)) else { return false };
                let new_off = (((source - new.in_frame) as f64) / f64::from(new.speed)).round() as i64;
                let new_frame = new.start_frame + new_off;
                let repositioned = (ms(rate, new_frame) + anchor.saturating_sub(ms(rate, frame))).min(ms(rate, new_frame + 1).saturating_sub(1));
                let trimmed = cue.sync_ms.saturating_sub(repositioned);
                if trimmed >= cue.duration_ms {
                    return false;
                }
                cue.in_ms += trimmed;
                cue.duration_ms -= trimmed;
                cue.fade_in_ms = cue.fade_in_ms.saturating_sub(trimmed);
                cue.sync_ms -= trimmed;
                cue.at_ms = repositioned - cue.sync_ms;
            }
            if cue.at_ms >= total { return false; }
            cue.duration_ms = cue.duration_ms.min(total - cue.at_ms);
            if cue.duration_ms == 0 { return false; }
            cue.sync_ms = cue.sync_ms.min(cue.duration_ms - 1);
            cue.fade_out_ms = cue.fade_out_ms.min(cue.duration_ms);
            cue.fade_in_ms = cue.fade_in_ms.min(cue.duration_ms - cue.fade_out_ms);
            true
        });
        mix
    }

    pub fn first_change(&self, previous: &Self, rate: Rate) -> i64 {
        if self.source_gain_db != previous.source_gain_db || self.duck_music != previous.duck_music { return 0; }
        let start = self.cues.iter().filter(|c| !previous.cues.contains(c))
            .chain(previous.cues.iter().filter(|c| !self.cues.contains(c)))
            .map(|c| c.at_ms).min().unwrap_or(0);
        frame_at(rate, start)
    }
}

pub fn has_timeline_audio(project: &Project, video: &Revision) -> bool {
    video.clips.iter().any(|clip| clip.gain_db > -95.9 && project.asset(clip.asset_id).is_ok_and(|asset| asset.has_audio))
        || video.overlays.iter().any(|ov| ov.has_active_audio(project))
}

pub fn original(dir: &Path, project: &Project, video: &Revision) -> Option<PathBuf> {
    has_timeline_audio(project, video).then(|| dir.join(if video.mix == Mix::default() { "preview.mp4" } else { "original.m4a" }))
}

// Every trial and final mix uses the same unmodified stem, including after undo.
pub async fn audition(
    engines: &Engines, ws: &Workspace, project: &Project, video: &Revision, mix: &Mix, start_ms: u32, duration_ms: Option<u32>,
) -> anyhow::Result<Analysis> {
    let total = ms(video.rate, video.frames);
    anyhow::ensure!(start_ms < total, "试混分析起点已超出成片");
    let trial = trial_audio(engines, ws, project, video, mix).await?;
    analyze(engines, &trial, start_ms, duration_ms.unwrap_or(total).min(total - start_ms)).await
}

pub async fn trial_audio(
    engines: &Engines, ws: &Workspace, project: &Project, video: &Revision, mix: &Mix,
) -> anyhow::Result<tempfile::TempPath> {
    mix.validate(project, video.rate, video.frames)?;
    let file = tempfile::Builder::new().prefix(".audition-").suffix(".m4a").tempfile_in(&ws.dir)?.into_temp_path();
    let dry = original(&ws.revision_dir(video.id), project, video);
    if mix.cues.is_empty() && mix.source_gain_db == 0.0 && let Some(path) = dry {
        copy_original(engines, &path, &file).await?;
    } else {
        mixdown(engines, ws, video, mix, dry.as_deref(), &file).await?;
    }
    Ok(file)
}

async fn copy_original(engines: &Engines, path: &Path, output: &Path) -> anyhow::Result<()> {
    process::run(&engines.ffmpeg, ["-nostdin", "-y", "-v", "error", "-i", path_arg(path)?,
        "-map", "0:a:0", "-c:a", "copy", path_arg(output)?], Duration::from_secs(30)).await?;
    Ok(())
}

fn gain(db: f32) -> String {
    if db <= -96.0 { "0".into() } else { format!("{db}dB") }
}

async fn mixdown(
    engines: &Engines, ws: &Workspace, video: &Revision, mix: &Mix, dry: Option<&Path>, output: &Path,
) -> anyhow::Result<()> {
    let samples = (video.frames as f64 / video.rate.native_fps() * 48000.0).round() as u32;
    let mut inputs = vec!["-v".to_string(), "error".into(), "-nostdin".into(), "-filter_complex_threads".into(), "2".into()];
    if let Some(path) = dry {
        inputs.extend(["-i".into(), path_arg(path)?.into()]);
    } else {
        inputs.extend(["-f".into(), "lavfi".into(), "-i".into(), "anullsrc=r=48000:cl=stereo".into()]);
    }
    let duck = dry.is_some() && mix.duck_music && mix.cues.iter().any(|cue| cue.role == Role::Music);
    // Keep the compressor inputs in step. With mismatched AAC/FLAC block
    // sizes FFmpeg can drop queued music samples when the shorter input ends.
    let split = if duck { ",asetnsamples=n=1024:p=0,asplit=2[key]" } else { "" };
    let mut graph = format!(
        "[0:a:0]aresample=48000:async=1:first_pts=0,aformat=channel_layouts=stereo,apad=whole_len={samples},atrim=end_sample={samples},volume={}{split}[dry];",
        gain(mix.source_gain_db)
    );
    let mut tracks = String::from("[dry]");
    let mut music = String::new();
    let mut count = 1;
    let mut beds = 0;
    for (index, cue) in mix.cues.iter().enumerate() {
        let n = index + 1;
        inputs.extend(["-ss".into(), format!("{}ms", cue.in_ms), "-t".into(), format!("{}ms", cue.duration_ms),
            "-i".into(), path_arg(&ws.sound_path(cue.sound_id))?.into()]);
        graph.push_str(&format!("[{n}:a:0]asetpts=PTS-STARTPTS,volume={}", gain(cue.gain_db)));
        if cue.fade_in_ms > 0 {
            graph.push_str(&format!(",afade=t=in:ns={}", cue.fade_in_ms * 48));
        }
        if cue.fade_out_ms > 0 {
            graph.push_str(&format!(",afade=t=out:ss={}:ns={}", (cue.duration_ms - cue.fade_out_ms) * 48, cue.fade_out_ms * 48));
        }
        graph.push_str(&format!(",adelay={}S:all=1[s{n}];", cue.at_ms * 48));
        if duck && cue.role == Role::Music {
            music.push_str(&format!("[s{n}]"));
            beds += 1;
        } else {
            tracks.push_str(&format!("[s{n}]"));
            count += 1;
        }
    }
    if duck {
        graph.push_str(&format!("{music}amix=inputs={beds}:normalize=0,asetnsamples=n=1024:p=0[bed];[bed][key]sidechaincompress=threshold=0.035:ratio=5:attack=15:release=320[duck];"));
        tracks.push_str("[duck]");
        count += 1;
    }
    graph.push_str(&format!("{tracks}amix=inputs={count}:duration=first:normalize=0,alimiter=limit=0.83:attack=5:release=80:level=0:latency=1,atrim=end_sample={samples}[out]"));
    inputs.extend(["-filter_complex".into(), graph, "-map".into(), "[out]".into(),
        "-c:a".into(), "aac".into(), "-b:a".into(), "192k".into(), "-y".into(), path_arg(output)?.into()]);
    process::run(&engines.ffmpeg, inputs, Duration::from_secs(120)).await?;
    Ok(())
}

pub async fn remix(
    engines: &Engines, ws: &Workspace, project: &Project, parent: &Revision, video: &Revision,
) -> anyhow::Result<tempfile::TempDir> {
    let staged = tempfile::Builder::new().prefix(".remix-").tempdir_in(ws.dir.join("revisions"))?;
    let dir = ws.revision_dir(parent.id);
    if dir.join("timeline.fcproj").is_file() {
        fs::copy(dir.join("timeline.fcproj"), staged.path().join("timeline.fcproj")).await?;
    }
    fs::copy(dir.join("poster.jpg"), staged.path().join("poster.jpg")).await?;
    let dry = original(&dir, project, parent);
    mux(engines, ws, video, &dir.join("preview.mp4"), dry.as_deref(), staged.path()).await?;
    media::verify_export(engines, &staged.path().join("preview.mp4"), video,
        dry.is_some() || !video.mix.cues.is_empty()).await?;
    Ok(staged)
}

pub async fn finish_movie(
    engines: &Engines, ws: &Workspace, project: &Project, video: &Revision, dir: &Path,
) -> anyhow::Result<()> {
    if video.mix == Mix::default() { return Ok(()); }
    let movie = dir.join("preview.mp4");
    let dry = has_timeline_audio(project, video).then_some(movie.as_path());
    mux(engines, ws, video, &movie, dry, dir).await
}

async fn mux(
    engines: &Engines, ws: &Workspace, video: &Revision, movie: &Path, dry: Option<&Path>, dir: &Path,
) -> anyhow::Result<()> {
    let mixed = dir.join("mix.m4a");
    let mut audio = dry;
    if video.mix != Mix::default() {
        if let Some(path) = dry {
            copy_original(engines, path, &dir.join("original.m4a")).await?;
        }
        mixdown(engines, ws, video, &video.mix, dry, &mixed).await?;
        audio = Some(&mixed);
    }
    let output = dir.join("mux.mp4");
    let mut args = vec!["-nostdin", "-v", "error", "-i", path_arg(movie)?];
    if let Some(path) = audio { args.extend(["-i", path_arg(path)?, "-map", "0:v:0", "-map", "1:a:0"]); }
    else { args.extend(["-map", "0:v:0"]); }
    args.extend(["-c", "copy", "-movflags", "+faststart", path_arg(&output)?]);
    process::run(&engines.ffmpeg, args, Duration::from_secs(45)).await?;
    fs::rename(output, dir.join("preview.mp4")).await?;
    if mixed.exists() { fs::remove_file(mixed).await?; }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subframe_effects_keep_their_picture_at_fractional_frame_rates() {
        for fps in ["24000/1001", "30000/1001", "60000/1001", "24", "30", "120"] {
            let rate = Rate::parse(fps).unwrap();
            for frame in 0..rate.max_frames(180) {
                assert_eq!(frame_at(rate, ms(rate, frame)), frame);
                assert_eq!(frame_at(rate, ms(rate, frame + 1) - 1), frame);
            }
        }
    }

    #[test]
    fn sync_point_follows_its_own_shot_even_when_the_swell_starts_in_another() {
        let rate = Rate::parse("30").unwrap();
        let first = Clip {
            id: Uuid::new_v4(), asset_id: Uuid::new_v4(), start_frame: 0, in_frame: 0, out_frame: 150,
            scale: 1.0, focus_x: 50, focus_y: 50, speed: 1.0, gain_db: 0.0, transition_in: None,
        };
        let repeated = Clip { id: Uuid::new_v4(), start_frame: 150, ..first.clone() };
        let mix = Mix { cues: vec![Cue {
            sound_id: Uuid::new_v4(), role: Role::Effect, at_ms: 4370, in_ms: 0, sync_ms: 630,
            duration_ms: 1750, gain_db: -7.0, fade_in_ms: 120, fade_out_ms: 460,
        }], ..Mix::default() };
        let original = [first.clone(), repeated.clone()];
        let kept = mix.follow_cut(&original, &[Clip { start_frame: 0, ..repeated.clone() }], None, rate, 150);
        let cue = &kept.cues[0];
        assert_eq!((cue.at_ms, cue.in_ms, cue.sync_ms, cue.duration_ms), (0, 630, 0, 1120));
        let replacement = Clip { id: Uuid::new_v4(), ..first };
        assert!(mix.follow_cut(&original, &[replacement], None, rate, 150).cues.is_empty());
    }
}
