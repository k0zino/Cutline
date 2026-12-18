use anyhow::Context;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{audio::{Mix, Sound}, cover::{Artwork, Cover, Design}, time::Rate};

pub const MAX_ASSETS: usize = 64;
pub const MAX_CLIPS: usize = 256;
pub const MAX_SECONDS: i64 = 1800;
pub const MAX_OVERLAYS: usize = 64;
pub const MAX_CAPTIONS: usize = 256;

#[derive(Clone, Serialize, Deserialize)]
pub struct Asset {
    pub id: Uuid,
    pub name: String,
    pub extension: String,
    pub width: u32,
    pub height: u32,
    pub frames: i64,
    pub has_audio: bool,
    pub cuts: Vec<i64>,
    pub samples: Vec<i64>,
}

fn default_scale() -> f32 { 1.0 }
fn default_focus() -> u8 { 50 }
fn is_default_scale(v: &f32) -> bool { (*v - 1.0).abs() < 1e-4 }
fn is_default_focus(v: &u8) -> bool { *v == 50 }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionKind {
    Fade,
    Dissolve,
    WipeLeft,
    WipeRight,
    SlideUp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    pub kind: TransitionKind,
    pub duration_frames: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub id: Uuid,
    pub asset_id: Uuid,
    pub in_frame: i64,
    pub out_frame: i64,
    pub start_frame: i64,
    #[serde(default = "default_scale", skip_serializing_if = "is_default_scale")]
    pub scale: f32,
    #[serde(default = "default_focus", skip_serializing_if = "is_default_focus")]
    pub focus_x: u8,
    #[serde(default = "default_focus", skip_serializing_if = "is_default_focus")]
    pub focus_y: u8,
    #[serde(default = "default_scale", skip_serializing_if = "is_default_scale")]
    pub speed: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition_in: Option<Transition>,
}

impl Clip {
    pub fn source_frames(&self) -> i64 {
        self.out_frame - self.in_frame
    }

    pub fn duration(&self) -> i64 {
        let src = self.source_frames();
        if (self.speed - 1.0).abs() < 1e-4 {
            src
        } else {
            ((src as f64 / f64::from(self.speed)).round() as i64).max(1)
        }
    }

    pub fn end_frame(&self) -> i64 {
        self.start_frame + self.duration()
    }

    pub fn has_advanced_props(&self) -> bool {
        !is_default_scale(&self.scale)
            || !is_default_focus(&self.focus_x)
            || !is_default_focus(&self.focus_y)
            || !is_default_scale(&self.speed)
            || self.transition_in.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OverlaySource {
    Asset {
        id: Uuid,
        #[serde(default)]
        in_frame: i64,
    },
    Image {
        id: Uuid,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayMode {
    #[default]
    Full,
    Pip,
    SplitLeft,
    SplitRight,
    SplitTop,
}

fn default_pip_x() -> u8 { 72 }
fn default_pip_y() -> u8 { 8 }
fn default_pip_width() -> u8 { 24 }
fn default_opacity() -> u8 { 100 }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Overlay {
    #[serde(default = "Uuid::new_v4")]
    pub id: Uuid,
    pub source: OverlaySource,
    pub start_frame: i64,
    pub end_frame: i64,
    #[serde(default)]
    pub mode: OverlayMode,
    #[serde(default = "default_pip_x")]
    pub x: u8,
    #[serde(default = "default_pip_y")]
    pub y: u8,
    #[serde(default = "default_pip_width")]
    pub width_pct: u8,
    #[serde(default = "default_opacity")]
    pub opacity: u8,
    #[serde(default)]
    pub fade_frames: i64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptionStyle {
    #[default]
    Subtitle,
    Title,
    Callout,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptionPosition {
    Top,
    Center,
    #[default]
    Bottom,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptionColor {
    #[default]
    White,
    Yellow,
    Cream,
    Black,
}

fn default_caption_size() -> u8 { 100 }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Caption {
    #[serde(default = "Uuid::new_v4")]
    pub id: Uuid,
    pub start_frame: i64,
    pub end_frame: i64,
    pub text: String,
    #[serde(default)]
    pub style: CaptionStyle,
    #[serde(default)]
    pub position: CaptionPosition,
    #[serde(default)]
    pub color: CaptionColor,
    #[serde(default = "default_caption_size")]
    pub size: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlight: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Canvas {
    #[serde(rename = "native")]
    Native,
    #[serde(rename = "16:9")]
    Wide,
    #[serde(rename = "9:16")]
    Tall,
    #[serde(rename = "1:1")]
    Square,
    #[serde(rename = "3:4")]
    Portrait,
    #[serde(rename = "4:3")]
    Classic,
}

impl Canvas {
    pub fn dimensions(self, fallback_w: u32, fallback_h: u32) -> (u32, u32) {
        match self {
            Self::Native => canvas(fallback_w, fallback_h),
            Self::Wide => (1920, 1080),
            Self::Tall => (1080, 1920),
            Self::Square => (1080, 1080),
            Self::Portrait => (1080, 1440),
            Self::Classic => (1440, 1080),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Revision {
    pub id: Uuid,
    pub number: usize,
    pub parent: Option<Uuid>,
    pub actor: String,
    pub turn_id: Uuid,
    pub clips: Vec<Clip>,
    pub rate: Rate,
    pub width: u32,
    pub height: u32,
    pub frames: i64,
    pub focus_frame: i64,
    #[serde(default)]
    pub mix: Mix,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlays: Vec<Overlay>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub captions: Vec<Caption>,
}

impl Revision {
    pub fn visual_equals(&self, other: &Self) -> bool {
        self.clips == other.clips
            && self.width == other.width
            && self.height == other.height
            && self.overlays == other.overlays
            && self.captions == other.captions
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Selection {
    Timeline { revision_id: Uuid, start_frame: i64, end_frame: i64, clip_id: Option<Uuid> },
    Source { asset_id: Uuid, start_frame: i64, end_frame: i64 },
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Done,
    Failed,
    Stopped,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ToolStep {
    pub id: Uuid,
    pub tool: String,
    pub status: Status,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MixDraft {
    pub revision_id: Uuid,
    pub mix: Mix,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Turn {
    pub id: Uuid,
    pub user: String,
    pub selection: Option<Selection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<Design>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mix_draft: Option<MixDraft>,
    // Manual edits share the cancellable turn lifecycle without impersonating a model.
    pub model: Option<String>,
    pub reply: String,
    pub status: Status,
    pub steps: Vec<ToolStep>,
    pub revision: Option<Uuid>,
    pub notice: Option<String>,
}

impl Turn {
    pub fn new(user: String, selection: Option<Selection>, model: Option<String>) -> Self {
        Self {
            id: Uuid::new_v4(), user, selection, cover: None, mix_draft: None, model, reply: String::new(),
            status: Status::Running, steps: Vec::new(), revision: None, notice: None,
        }
    }

    pub fn finish(&mut self, status: Status, notice: Option<String>) {
        self.status = status;
        self.notice = notice;
        for step in self.steps.iter_mut().filter(|step| step.status == Status::Running) {
            step.status = status;
            step.summary = "未完成".into();
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: Uuid,
    pub name: String,
    pub created_at: u64,
    pub rate: Option<Rate>,
    pub assets: Vec<Asset>,
    pub revisions: Vec<Revision>,
    pub current: Option<Uuid>,
    pub turns: Vec<Turn>,
    #[serde(default)]
    pub artwork: Vec<Artwork>,
    #[serde(default)]
    pub covers: Vec<Cover>,
    #[serde(default)]
    pub sounds: Vec<Sound>,
}

impl Project {
    pub fn asset(&self, id: Uuid) -> anyhow::Result<&Asset> {
        self.assets.iter().find(|asset| asset.id == id).context("找不到该素材")
    }

    pub fn revision(&self, id: Uuid) -> anyhow::Result<&Revision> {
        self.revisions.iter().find(|revision| revision.id == id).context("找不到该剪辑版本")
    }

    pub fn sound(&self, id: Uuid) -> anyhow::Result<&Sound> {
        self.sounds.iter().find(|sound| sound.id == id).context("找不到该声音素材")
    }

    pub fn current(&self) -> Option<&Revision> {
        self.current.and_then(|id| self.revision(id).ok())
    }

    pub fn turn_mut(&mut self, id: Uuid) -> anyhow::Result<&mut Turn> {
        self.turns.last_mut().filter(|turn| turn.id == id).context("对话已切换")
    }

    pub fn validate_selection(&self, selection: Selection) -> anyhow::Result<()> {
        match selection {
            Selection::Source { asset_id, start_frame, end_frame } => {
                validate_range(start_frame, end_frame, self.asset(asset_id)?.frames)?;
            }
            Selection::Timeline { revision_id, start_frame, end_frame, clip_id } => {
                let revision = self.revision(revision_id)?;
                validate_range(start_frame, end_frame, revision.frames)?;
                if let Some(id) = clip_id {
                    let clip = revision.clips.iter().find(|clip| clip.id == id).context("选区里的片段已不存在")?;
                    anyhow::ensure!(
                        clip.start_frame <= start_frame && end_frame <= clip.end_frame(),
                        "选区不在所选片段内"
                    );
                }
            }
        }
        Ok(())
    }
}

fn validate_range(start: i64, end: i64, total: i64) -> anyhow::Result<()> {
    anyhow::ensure!(0 <= start && start < end && end <= total, "请选择有效的画面范围");
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    pub expected_revision: Option<Uuid>,
    #[serde(default)]
    pub operations: Vec<Operation>,
    pub mix: Option<Mix>,
    pub canvas: Option<Canvas>,
    pub overlays: Option<Vec<Overlay>>,
    pub captions: Option<Vec<Caption>>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Append {
        asset_id: Uuid,
        in_frame: i64,
        out_frame: i64,
        #[serde(default = "default_scale")]
        scale: f32,
        #[serde(default = "default_focus")]
        focus_x: u8,
        #[serde(default = "default_focus")]
        focus_y: u8,
        #[serde(default = "default_scale")]
        speed: f32,
        #[serde(default)]
        transition_in: Option<Transition>,
    },
    TrimStart { clip_id: Uuid, frames: i64 },
    TrimEnd { clip_id: Uuid, frames: i64 },
    Move { clip_id: Uuid, after_clip_id: Option<Uuid> },
    Remove { clip_id: Uuid },
    RemoveRange { start_frame: i64, end_frame: i64 },
    KeepRange { start_frame: i64, end_frame: i64 },
    Split { frame: i64 },
    SetClip {
        clip_id: Uuid,
        scale: Option<f32>,
        focus_x: Option<u8>,
        focus_y: Option<u8>,
        speed: Option<f32>,
        transition_in: Option<Transition>,
        #[serde(default)]
        clear_transition: bool,
    },
}

pub fn plan(project: &Project, turn: &Turn, edit: Edit) -> anyhow::Result<Revision> {
    anyhow::ensure!(edit.expected_revision == project.current, "版本已变化，请读取当前时间线后重试");
    if turn.revision.is_none() && let Some(Selection::Timeline { revision_id, .. }) = turn.selection {
        anyhow::ensure!(
            Some(revision_id) == project.current,
            "这条消息引用了历史版本。请先将该版本设为当前版本，再发出修改要求"
        );
    }
    anyhow::ensure!(edit.operations.len() <= MAX_CLIPS, "每批最多 {MAX_CLIPS} 项视频操作");
    let rate = project.rate.context("请先导入视频素材")?;
    let prev_rev = project.current();
    let original = prev_rev.map_or(&[][..], |revision| revision.clips.as_slice());
    let mut clips = original.to_vec();
    let mut split = None;
    for (position, operation) in edit.operations.into_iter().enumerate() {
        match operation {
            Operation::Append { asset_id, in_frame, out_frame, scale, focus_x, focus_y, speed, transition_in } => {
                let source = project.asset(asset_id)?;
                anyhow::ensure!(0 <= in_frame && in_frame < out_frame && out_frame <= source.frames, "素材入点或出点超出范围");
                validate_clip_props(scale, focus_x, focus_y, speed, transition_in, rate)?;
                clips.push(Clip {
                    id: Uuid::new_v4(), asset_id, in_frame, out_frame, start_frame: 0,
                    scale, focus_x, focus_y, speed, transition_in,
                });
            }
            Operation::TrimStart { clip_id, frames } => {
                let index = clip_index(&clips, clip_id)?;
                let clip = &mut clips[index];
                anyhow::ensure!((1..clip.source_frames()).contains(&frames), "裁剪后需要保留至少一帧");
                clip.in_frame += frames;
            }
            Operation::TrimEnd { clip_id, frames } => {
                let index = clip_index(&clips, clip_id)?;
                let clip = &mut clips[index];
                anyhow::ensure!((1..clip.source_frames()).contains(&frames), "裁剪后需要保留至少一帧");
                clip.out_frame -= frames;
            }
            Operation::Move { clip_id, after_clip_id } => {
                anyhow::ensure!(Some(clip_id) != after_clip_id, "不能把一个片段移到自己后面");
                let index = clip_index(&clips, clip_id)?;
                let clip = clips.remove(index);
                let destination = match after_clip_id {
                    Some(after) => clip_index(&clips, after)? + 1,
                    None => 0,
                };
                clips.insert(destination, clip);
            }
            Operation::Remove { clip_id } => {
                let index = clip_index(&clips, clip_id)?;
                clips.remove(index);
            }
            Operation::RemoveRange { start_frame, end_frame } | Operation::KeepRange { start_frame, end_frame } => {
                // Timeline coordinates are only unambiguous before the first mutation.
                anyhow::ensure!(position == 0, "范围剪辑必须是本批次的第一项操作");
                let keep = matches!(operation, Operation::KeepRange { .. });
                (clips, split) = cut_range(original, start_frame, end_frame, keep)?;
            }
            Operation::Split { frame } => {
                anyhow::ensure!(position == 0, "分割片段必须是本批次的第一项操作");
                (clips, split) = split_at(original, frame)?;
            }
            Operation::SetClip { clip_id, scale, focus_x, focus_y, speed, transition_in, clear_transition } => {
                let index = clip_index(&clips, clip_id)?;
                let clip = &mut clips[index];
                let next_scale = scale.unwrap_or(clip.scale);
                let next_fx = focus_x.unwrap_or(clip.focus_x);
                let next_fy = focus_y.unwrap_or(clip.focus_y);
                let next_speed = speed.unwrap_or(clip.speed);
                let next_trans = if clear_transition { None } else { transition_in.or(clip.transition_in) };
                validate_clip_props(next_scale, next_fx, next_fy, next_speed, next_trans, rate)?;
                clip.scale = next_scale;
                clip.focus_x = next_fx;
                clip.focus_y = next_fy;
                clip.speed = next_speed;
                clip.transition_in = next_trans;
            }
        }
    }
    anyhow::ensure!((1..=MAX_CLIPS).contains(&clips.len()), "时间线需要保留 1–{MAX_CLIPS} 个片段");
    let mut frames = 0;
    for (idx, clip) in clips.iter_mut().enumerate() {
        clip.start_frame = frames;
        if let Some(trans) = clip.transition_in {
            if idx == 0 && trans.kind != TransitionKind::Fade {
                clip.transition_in = Some(Transition { kind: TransitionKind::Fade, duration_frames: trans.duration_frames });
            }
            let max_dur = clip.duration().max(1);
            anyhow::ensure!(trans.duration_frames >= 1 && trans.duration_frames <= max_dur, "转场时长不能超过片段长度");
        }
        frames += clip.duration();
    }
    anyhow::ensure!(frames <= rate.max_frames(MAX_SECONDS), "单条成片最长 {} 分钟", MAX_SECONDS / 60);

    let (width, height) = match edit.canvas {
        Some(target) => {
            let first = project.asset(clips[0].asset_id)?;
            target.dimensions(first.width, first.height)
        }
        None => match prev_rev {
            Some(revision) => (revision.width, revision.height),
            None => {
                let first = project.asset(clips[0].asset_id)?;
                canvas(first.width, first.height)
            }
        },
    };

    let previous_mix = prev_rev.map(|r| r.mix.clone()).unwrap_or_default();
    let mut mix = match edit.mix {
        Some(mix) => mix,
        None => previous_mix.follow_cut(original, &clips, split, rate, frames),
    };
    mix.normalize();
    mix.validate(project, rate, frames)?;

    let previous_overlays = prev_rev.map(|r| r.overlays.clone()).unwrap_or_default();
    let overlays = match edit.overlays {
        Some(list) => {
            validate_overlays(project, &list, frames)?;
            list
        }
        None => clamp_overlays(&previous_overlays, frames),
    };

    let previous_captions = prev_rev.map(|r| r.captions.clone()).unwrap_or_default();
    let captions = match edit.captions {
        Some(list) => {
            validate_captions(&list, frames)?;
            list
        }
        None => clamp_captions(&previous_captions, frames),
    };

    let prev_dims = prev_rev.map(|r| (r.width, r.height));
    let changed = clips != original
        || mix != previous_mix
        || overlays != previous_overlays
        || captions != previous_captions
        || prev_dims.is_some_and(|d| d != (width, height));
    anyhow::ensure!(changed, "这批操作没有改变时间线");

    let focus_frame = if clips != original {
        first_change(original, &clips, frames)
    } else if overlays != previous_overlays {
        first_overlay_change(&previous_overlays, &overlays)
    } else if captions != previous_captions {
        first_caption_change(&previous_captions, &captions)
    } else if mix != previous_mix {
        mix.first_change(&previous_mix, rate)
    } else {
        0
    };

    Ok(Revision {
        id: Uuid::new_v4(),
        parent: project.current,
        number: project.revisions.len() + 1,
        actor: if turn.model.is_some() { "agent" } else { "user" }.into(),
        turn_id: turn.id,
        clips,
        rate,
        width,
        height,
        frames,
        focus_frame,
        mix,
        overlays,
        captions,
    })
}

fn validate_clip_props(
    scale: f32,
    focus_x: u8,
    focus_y: u8,
    speed: f32,
    transition_in: Option<Transition>,
    rate: Rate,
) -> anyhow::Result<()> {
    anyhow::ensure!((1.0..=3.0).contains(&scale), "缩放倍数须在 1.0–3.0 之间");
    anyhow::ensure!(focus_x <= 100 && focus_y <= 100, "焦点坐标须在 0–100 之间");
    anyhow::ensure!((0.25..=4.0).contains(&speed), "倍速须在 0.25–4.0 之间");
    if let Some(t) = transition_in {
        let max_t = rate.max_frames(2).max(2);
        anyhow::ensure!((1..=max_t).contains(&t.duration_frames), "转场时长须在 1 帧到 2 秒之间");
    }
    Ok(())
}

fn validate_overlays(project: &Project, overlays: &[Overlay], total: i64) -> anyhow::Result<()> {
    anyhow::ensure!(overlays.len() <= MAX_OVERLAYS, "最多叠加 {MAX_OVERLAYS} 条画中画/B-roll");
    for (i, ov) in overlays.iter().enumerate() {
        anyhow::ensure!(0 <= ov.start_frame && ov.start_frame < ov.end_frame && ov.end_frame <= total,
            "第 {} 条叠画起止帧超出成片范围（0..{total}）", i + 1);
        anyhow::ensure!(ov.x <= 100 && ov.y <= 100 && (5..=100).contains(&ov.width_pct) && ov.opacity <= 100,
            "第 {} 条叠画位置、宽度或透明度超出范围", i + 1);
        anyhow::ensure!(ov.fade_frames >= 0 && ov.fade_frames * 2 <= ov.end_frame - ov.start_frame,
            "第 {} 条叠画淡入淡出过长", i + 1);
        match &ov.source {
            OverlaySource::Asset { id, in_frame } => {
                let asset = project.asset(*id)?;
                let len = ov.end_frame - ov.start_frame;
                anyhow::ensure!(*in_frame >= 0 && *in_frame + len <= asset.frames,
                    "第 {} 条视频叠画超出素材时长（{} 帧）", i + 1, asset.frames);
            }
            OverlaySource::Image { id } => {
                anyhow::ensure!(project.artwork.iter().any(|a| a.id == *id), "找不到第 {} 条叠画使用的底图", i + 1);
            }
        }
    }
    Ok(())
}

fn clamp_overlays(list: &[Overlay], total: i64) -> Vec<Overlay> {
    list.iter()
        .filter_map(|ov| {
            if ov.start_frame >= total {
                return None;
            }
            let mut next = ov.clone();
            next.end_frame = next.end_frame.min(total);
            if next.end_frame <= next.start_frame {
                return None;
            }
            next.fade_frames = next.fade_frames.min((next.end_frame - next.start_frame) / 2);
            Some(next)
        })
        .collect()
}

fn validate_captions(captions: &[Caption], total: i64) -> anyhow::Result<()> {
    anyhow::ensure!(captions.len() <= MAX_CAPTIONS, "最多添加 {MAX_CAPTIONS} 条字幕");
    for (i, cap) in captions.iter().enumerate() {
        let trimmed = cap.text.trim();
        anyhow::ensure!(!trimmed.is_empty() && trimmed.chars().count() <= 160 && trimmed.lines().count() <= 3,
            "第 {} 条字幕须为 1–160 字且不超过 3 行", i + 1);
        anyhow::ensure!(!trimmed.chars().any(|c| c.is_control() && c != '\n'), "第 {} 条字幕含非法控制字符", i + 1);
        anyhow::ensure!(0 <= cap.start_frame && cap.start_frame < cap.end_frame && cap.end_frame <= total,
            "第 {} 条字幕起止帧超出成片范围（0..{total}）", i + 1);
        anyhow::ensure!((60..=160).contains(&cap.size), "第 {} 条字幕字号须在 60–160 之间", i + 1);
    }
    Ok(())
}

fn clamp_captions(list: &[Caption], total: i64) -> Vec<Caption> {
    list.iter()
        .filter_map(|cap| {
            if cap.start_frame >= total {
                return None;
            }
            let mut next = cap.clone();
            next.end_frame = next.end_frame.min(total);
            (next.end_frame > next.start_frame).then_some(next)
        })
        .collect()
}

fn first_overlay_change(before: &[Overlay], after: &[Overlay]) -> i64 {
    after.iter().filter(|o| !before.contains(o))
        .chain(before.iter().filter(|o| !after.contains(o)))
        .map(|o| o.start_frame).min().unwrap_or(0)
}

fn first_caption_change(before: &[Caption], after: &[Caption]) -> i64 {
    after.iter().filter(|c| !before.contains(c))
        .chain(before.iter().filter(|c| !after.contains(c)))
        .map(|c| c.start_frame).min().unwrap_or(0)
}

type Cut = (Vec<Clip>, Option<(Uuid, Uuid)>);

fn split_at(clips: &[Clip], frame: i64) -> anyhow::Result<Cut> {
    let total = clips.last().context("时间线还没有片段")?.end_frame();
    anyhow::ensure!(0 < frame && frame < total, "分割点须在时间线内部");
    let mut result = Vec::with_capacity(clips.len() + 1);
    let mut split = None;
    for clip in clips {
        if clip.start_frame < frame && frame < clip.end_frame() {
            let offset = (((frame - clip.start_frame) as f64) * f64::from(clip.speed)).round() as i64;
            let mid = (clip.in_frame + offset).clamp(clip.in_frame + 1, clip.out_frame - 1);
            let right_id = Uuid::new_v4();
            split = Some((clip.id, right_id));
            result.push(Clip { out_frame: mid, ..clip.clone() });
            result.push(Clip {
                id: right_id,
                in_frame: mid,
                transition_in: None,
                ..clip.clone()
            });
        } else {
            result.push(clip.clone());
        }
    }
    anyhow::ensure!(split.is_some(), "分割点正好落在切点上，无需重复分割");
    Ok((result, split))
}

fn cut_range(clips: &[Clip], start: i64, end: i64, keep: bool) -> anyhow::Result<Cut> {
    let total = clips.last().context("时间线还没有片段")?.end_frame();
    validate_range(start, end, total)?;
    let mut result = Vec::new();
    let mut split = None;
    for clip in clips {
        let mut slice = |left: i64, right: i64| {
            let from = left.max(clip.start_frame);
            let to = right.min(clip.end_frame());
            if from >= to {
                return;
            }
            // Preserve the original instance on the first surviving piece only.
            let mut id = clip.id;
            if result.last().is_some_and(|prev: &Clip| prev.id == clip.id) {
                id = Uuid::new_v4();
                split = Some((clip.id, id));
            }
            let (in_frame, out_frame) = if (clip.speed - 1.0).abs() < 1e-4 {
                (clip.in_frame + (from - clip.start_frame), clip.in_frame + (to - clip.start_frame))
            } else {
                let s_in = clip.in_frame + (((from - clip.start_frame) as f64) * f64::from(clip.speed)).round() as i64;
                let s_out = clip.in_frame + (((to - clip.start_frame) as f64) * f64::from(clip.speed)).round() as i64;
                let s_in = s_in.clamp(clip.in_frame, clip.out_frame - 1);
                let s_out = s_out.clamp(s_in + 1, clip.out_frame);
                (s_in, s_out)
            };
            result.push(Clip {
                id,
                in_frame,
                out_frame,
                transition_in: if from == clip.start_frame { clip.transition_in } else { None },
                ..clip.clone()
            });
        };
        if keep {
            slice(start, end);
        } else {
            slice(0, start);
            slice(end, total);
        }
    }
    Ok((result, split))
}

fn clip_index(clips: &[Clip], id: Uuid) -> anyhow::Result<usize> {
    clips.iter().position(|clip| clip.id == id).context("当前时间线上找不到该片段")
}

fn canvas(width: u32, height: u32) -> (u32, u32) {
    let (max_w, max_h) = if width < height { (1080, 1920) } else { (1920, 1080) };
    let w = width.min(max_w).min(width * max_h / height).max(2);
    let h = height.min(max_h).min(height * max_w / width).max(2);
    (w - w % 2, h - h % 2)
}

fn first_change(before: &[Clip], after: &[Clip], frames: i64) -> i64 {
    for (old, new) in before.iter().zip(after) {
        if old == new {
            continue;
        }
        if old.id == new.id && old.in_frame == new.in_frame && old.start_frame == new.start_frame
            && old.scale == new.scale && old.focus_x == new.focus_x && old.focus_y == new.focus_y
            && old.speed == new.speed && old.transition_in == new.transition_in
        {
            return old.end_frame().min(new.end_frame());
        }
        return new.start_frame;
    }
    after.get(before.len()).map_or(frames, |clip| clip.start_frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_clip(asset_id: Uuid, start_frame: i64, in_frame: i64, out_frame: i64) -> Clip {
        Clip {
            id: Uuid::new_v4(), asset_id, start_frame, in_frame, out_frame,
            scale: 1.0, focus_x: 50, focus_y: 50, speed: 1.0, transition_in: None,
        }
    }

    #[test]
    fn every_range_preserves_exact_source_frames_and_unique_instances() {
        let asset_id = Uuid::new_v4();
        let original = [mk_clip(asset_id, 0, 10, 14), mk_clip(asset_id, 4, 25, 26), mk_clip(asset_id, 5, 10, 14)];
        let frames = [10, 11, 12, 13, 25, 10, 11, 12, 13];
        for start in 0..9 {
            for end in start + 1..=9 {
                for keep in [false, true] {
                    let (cut, _) = cut_range(&original, start, end, keep).unwrap();
                    let actual = cut.iter().flat_map(|clip| clip.in_frame..clip.out_frame).collect::<Vec<_>>();
                    let expected = frames.iter().enumerate().filter_map(|(index, &frame)| {
                        ((start..end).contains(&(index as i64)) == keep).then_some(frame)
                    }).collect::<Vec<_>>();
                    assert_eq!(actual, expected, "{start}..{end}, keep={keep}");
                    let ids = cut.iter().map(|clip| clip.id).collect::<std::collections::HashSet<_>>();
                    assert_eq!(ids.len(), cut.len());
                }
            }
        }
        assert!(cut_range(&original, -1, 1, false).is_err());
        assert!(cut_range(&original, 0, 10, true).is_err());
        assert!(cut_range(&original, 4, 4, false).is_err());
    }

    #[test]
    fn split_creates_two_adjacent_clips_preserving_left_id() {
        let asset_id = Uuid::new_v4();
        let original = [mk_clip(asset_id, 0, 10, 70)];
        let (parts, split) = split_at(&original, 25).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].id, original[0].id);
        assert_eq!((parts[0].in_frame, parts[0].out_frame), (10, 35));
        assert_eq!((parts[1].in_frame, parts[1].out_frame), (35, 70));
        assert_eq!(split, Some((original[0].id, parts[1].id)));
        assert!(split_at(&original, 0).is_err());
        assert!(split_at(&original, 60).is_err());
    }
}
