use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    audio::{CueOp, Mix, Sound},
    cover::{Artwork, Cover, Design},
    preview_tasks::{PreviewTask, RevisionTiming},
    time::Rate,
};

pub const MAX_ASSETS: usize = 64;
pub const MAX_CLIPS: usize = 256;
pub const MAX_SECONDS: i64 = 1800;
pub const MAX_TRACKS: usize = 32;
pub const MAX_OVERLAYS: usize = 128;
pub const MAX_CAPTIONS: usize = 4096;
pub const MAX_SELECTIONS: usize = 8;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_rel: Option<String>,
}

fn default_scale() -> f32 { 1.0 }
fn default_focus() -> u8 { 50 }
fn default_zero_db() -> f32 { 0.0 }
fn default_muted_db() -> f32 { -96.0 }
fn default_overlay_track() -> usize { 1 }
fn is_default_scale(v: &f32) -> bool { (*v - 1.0).abs() < 1e-4 }
fn is_default_focus(v: &u8) -> bool { *v == 50 }
fn is_zero_db(v: &f32) -> bool { v.abs() < 1e-4 }
fn is_muted_db(v: &f32) -> bool { *v <= -95.9 }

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
    #[serde(default = "default_zero_db", skip_serializing_if = "is_zero_db")]
    pub gain_db: f32,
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
            || !is_zero_db(&self.gain_db)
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
    SplitBottom,
}

fn default_pip_x() -> u8 { 72 }
fn default_pip_y() -> u8 { 8 }
fn default_pip_width() -> u8 { 24 }
fn default_opacity() -> u8 { 100 }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Overlay {
    #[serde(default = "Uuid::new_v4")]
    pub id: Uuid,
    /// 1-based upper track number (`1` = 视频轨 2, `2` = 视频轨 3, up to `MAX_TRACKS`).
    /// Overlapping items sharing the same track are automatically separated onto free lanes.
    #[serde(default = "default_overlay_track")]
    pub track: usize,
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
    #[serde(default = "default_scale", skip_serializing_if = "is_default_scale")]
    pub scale: f32,
    #[serde(default = "default_focus", skip_serializing_if = "is_default_focus")]
    pub focus_x: u8,
    #[serde(default = "default_focus", skip_serializing_if = "is_default_focus")]
    pub focus_y: u8,
    #[serde(default = "default_scale", skip_serializing_if = "is_default_scale")]
    pub speed: f32,
    /// Audio gain in dB for video overlays (`<= -96` = muted, `0` = unity gain).
    #[serde(default = "default_muted_db", skip_serializing_if = "is_muted_db")]
    pub gain_db: f32,
}

impl Overlay {
    pub fn duration(&self) -> i64 {
        self.end_frame - self.start_frame
    }

    pub fn required_source_frames(&self) -> i64 {
        let dur = self.duration().max(1);
        if (self.speed - 1.0).abs() < 1e-4 {
            dur
        } else {
            ((dur as f64 * f64::from(self.speed)).round() as i64).max(1)
        }
    }

    pub fn has_active_audio(&self, project: &Project) -> bool {
        self.gain_db > -95.9
            && matches!(self.source, OverlaySource::Asset { id, .. } if project.asset(id).is_ok_and(|a| a.has_audio))
    }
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
    /// Provenance for targeted transcript refresh. Older and authored captions have no owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_asset: Option<Uuid>,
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
    /// Two revisions are visually AND dry-stem identical only when all visual layers and clip/overlay audio match.
    pub fn visual_equals(&self, other: &Self) -> bool {
        self.clips == other.clips
            && self.width == other.width
            && self.height == other.height
            && self.overlays == other.overlays
            && self.captions == other.captions
    }

    /// Number of active visual tracks (Track 1 spine + distinct upper overlay tracks).
    pub fn track_count(&self) -> usize {
        let upper: HashSet<usize> = self.overlays.iter().map(|o| o.track.max(1)).collect();
        1 + upper.len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Selection {
    Caption { revision_id: Uuid, start_frame: i64, end_frame: i64, caption_id: Uuid },
    Overlay { revision_id: Uuid, start_frame: i64, end_frame: i64, overlay_id: Uuid },
    Timeline { revision_id: Uuid, start_frame: i64, end_frame: i64, clip_id: Option<Uuid> },
    Source { asset_id: Uuid, start_frame: i64, end_frame: i64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewState {
    Saved,
    Pending,
    Generating,
    Playable,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewError {
    pub code: String,
    pub message: String,
}

impl PreviewError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewStatus {
    pub state: PreviewState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<PreviewError>,
}

impl PreviewStatus {
    pub fn saved() -> Self { Self { state: PreviewState::Saved, error: None } }
    pub fn pending() -> Self { Self { state: PreviewState::Pending, error: None } }
    pub fn generating() -> Self { Self { state: PreviewState::Generating, error: None } }
    pub fn playable() -> Self { Self { state: PreviewState::Playable, error: None } }
    pub fn failed(error: PreviewError) -> Self { Self { state: PreviewState::Failed, error: Some(error) } }
    pub fn is_playable(&self) -> bool { self.state == PreviewState::Playable && self.error.is_none() }
}

fn normalize_preview_status(mut status: PreviewStatus) -> PreviewStatus {
    match status.state {
        PreviewState::Failed => {
            if status.error.is_none() {
                status.error = Some(PreviewError::new("preview_failed", "预览生成失败"));
            }
        }
        _ => status.error = None,
    }
    status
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

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

impl TurnUsage {
    pub fn add(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(other.cache_write_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        if let Some(c) = other.cost_usd {
            *self.cost_usd.get_or_insert(0.0) += c;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.total_tokens == 0 && self.input_tokens == 0 && self.output_tokens == 0
    }
}

/// Present only in live UI snapshots; never restore an approval from a project file.
#[derive(Clone, Serialize)]
pub struct ToolApproval {
    pub id: Uuid,
    pub tool: String,
    pub input: String,
    pub cwd: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Turn {
    pub id: Uuid,
    pub user: String,
    pub selection: Option<Selection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_selections: Vec<Selection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<Design>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mix_draft: Option<MixDraft>,
    // Manual edits share the cancellable turn lifecycle without impersonating a model.
    pub model: Option<String>,
    pub reply: String,
    pub status: Status,
    pub steps: Vec<ToolStep>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ToolApproval>,
    pub revision: Option<Uuid>,
    pub notice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TurnUsage>,
}

impl Turn {
    pub fn new(user: String, selection: Option<Selection>, model: Option<String>) -> Self {
        Self {
            id: Uuid::new_v4(), user, selection, additional_selections: Vec::new(),
            cover: None, mix_draft: None, model, reply: String::new(),
            status: Status::Running, steps: Vec::new(), approval: None, revision: None, notice: None, usage: None,
        }
    }

    /// All attached references in stable wire order: the legacy first `selection`
    /// followed by `additional_selections`.
    pub fn selections(&self) -> impl Iterator<Item = Selection> + '_ {
        self.selection
            .into_iter()
            .chain(self.additional_selections.iter().copied())
    }

    // Historical references are fine for discussion. Before the turn's first
    // edit, every version-specific reference must point at the current cut.
    pub fn check_edit_references(&self, current: Option<Uuid>) -> anyhow::Result<()> {
        if self.revision.is_none() {
            for selection in self.selections() {
                let revision_id = match selection {
                    Selection::Source { .. } => continue,
                    Selection::Timeline { revision_id, .. } | Selection::Caption { revision_id, .. }
                    | Selection::Overlay { revision_id, .. } => revision_id,
                };
                anyhow::ensure!(
                    Some(revision_id) == current,
                    "这条消息引用了历史版本。请先将该版本设为当前版本，再发出修改要求"
                );
            }
        }
        Ok(())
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
    /// Preview lifecycle records keyed by immutable revision id. Older projects
    /// without this field load with an empty map and resolve compatibility on read.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub previews: BTreeMap<Uuid, PreviewStatus>,
    /// Version-bound preview task state (T08-B). Old projects load empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub preview_tasks: BTreeMap<Uuid, PreviewTask>,
    /// Separate measured commit and preview durations keyed by revision id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub timings: BTreeMap<Uuid, RevisionTiming>,
    pub turns: Vec<Turn>,
    #[serde(default)]
    pub artwork: Vec<Artwork>,
    #[serde(default)]
    pub covers: Vec<Cover>,
    #[serde(default)]
    pub sounds: Vec<Sound>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_issues: Vec<String>,
}

fn parse_alias_index(raw: &str, prefixes: &[&str]) -> Option<usize> {
    let trimmed = raw.trim().to_ascii_lowercase();
    for p in prefixes {
        if let Some(num) = trimmed.strip_prefix(p)
            && let Ok(idx) = num.parse::<usize>()
            && idx >= 1
        {
            return Some(idx - 1);
        }
    }
    None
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

    /// Explicit persisted preview lifecycle record for a revision, if present.
    pub fn preview_record(&self, revision_id: Uuid) -> Option<&PreviewStatus> {
        self.previews.get(&revision_id)
    }

    /// Resolve the preview lifecycle status for a revision.
    ///
    /// Projects saved before preview records existed have no map entry. If a
    /// legacy `preview.mp4` exists they are reported as `Playable`; otherwise
    /// they safely default to `Saved`. A stored `Playable` entry whose file is
    /// missing is reported as failed with a structured `preview_missing` error.
    pub fn preview_status(&self, revision_id: Uuid, preview_exists: bool) -> anyhow::Result<PreviewStatus> {
        self.revision(revision_id)?;
        if let Some(status) = self.previews.get(&revision_id) {
            if status.state == PreviewState::Playable && !preview_exists {
                return Ok(PreviewStatus::failed(PreviewError::new(
                    "preview_missing",
                    "预览文件不存在",
                )));
            }
            return Ok(normalize_preview_status(status.clone()));
        }
        Ok(if preview_exists { PreviewStatus::playable() } else { PreviewStatus::saved() })
    }

    pub fn set_preview_status(&mut self, revision_id: Uuid, status: PreviewStatus) -> anyhow::Result<()> {
        self.revision(revision_id)?;
        let status = normalize_preview_status(status);
        if status.state == PreviewState::Failed {
            anyhow::ensure!(status.error.is_some(), "failed 状态必须提供错误原因");
        } else {
            anyhow::ensure!(status.error.is_none(), "只有 failed 状态可以携带错误原因");
        }
        self.previews.insert(revision_id, status);
        Ok(())
    }

    pub fn set_preview_state(&mut self, revision_id: Uuid, state: PreviewState) -> anyhow::Result<()> {
        let status = match state {
            PreviewState::Saved => PreviewStatus::saved(),
            PreviewState::Pending => PreviewStatus::pending(),
            PreviewState::Generating => PreviewStatus::generating(),
            PreviewState::Playable => PreviewStatus::playable(),
            PreviewState::Failed => PreviewStatus::failed(PreviewError::new("preview_failed", "预览生成失败")),
        };
        self.set_preview_status(revision_id, status)
    }

    pub fn mark_preview_failed(&mut self, revision_id: Uuid, error: PreviewError) -> anyhow::Result<()> {
        self.set_preview_status(revision_id, PreviewStatus::failed(error))
    }

    pub fn set_commit_elapsed_ms(&mut self, revision_id: Uuid, elapsed_ms: u64) -> anyhow::Result<()> {
        self.revision(revision_id)?;
        self.timings.entry(revision_id).or_default().commit_elapsed_ms = Some(elapsed_ms);
        Ok(())
    }

    pub fn set_preview_elapsed_ms(&mut self, revision_id: Uuid, elapsed_ms: u64) -> anyhow::Result<()> {
        self.revision(revision_id)?;
        self.timings.entry(revision_id).or_default().preview_elapsed_ms = Some(elapsed_ms);
        Ok(())
    }

    /// Clear only the previous preview attempt duration while preserving the
    /// measured commit duration for the revision.
    pub fn clear_preview_elapsed_ms(&mut self, revision_id: Uuid) -> anyhow::Result<()> {
        self.revision(revision_id)?;
        let remove_empty = if let Some(timing) = self.timings.get_mut(&revision_id) {
            timing.preview_elapsed_ms = None;
            *timing == RevisionTiming::default()
        } else {
            false
        };
        if remove_empty {
            self.timings.remove(&revision_id);
        }
        Ok(())
    }

    /// Validate that a new revision would keep immutable version identity and
    /// contiguous `v1..vN` numbering.
    pub fn validate_new_revision(&self, revision: &Revision) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.revisions.iter().any(|existing| existing.id == revision.id),
            "版本 {} 已存在，拒绝重复提交",
            revision.id
        );
        anyhow::ensure!(
            !self.revisions.iter().any(|existing| existing.number == revision.number),
            "版本编号 {} 已存在，拒绝重复提交",
            revision.number
        );
        let expected = self.revisions.len() + 1;
        anyhow::ensure!(
            revision.number == expected,
            "版本编号应为 {expected}，收到 {}",
            revision.number
        );
        Ok(())
    }

    pub fn turn_mut(&mut self, id: Uuid) -> anyhow::Result<&mut Turn> {
        self.turns.last_mut().filter(|turn| turn.id == id).context("对话已切换")
    }

    /// Resolve either a short alias (`a1`, `asset1`) or a full UUID string to an Asset UUID.
    pub fn resolve_asset_id(&self, raw: &str) -> anyhow::Result<Uuid> {
        let s = raw.trim();
        if let Ok(id) = s.parse::<Uuid>() {
            self.asset(id)?;
            return Ok(id);
        }
        if let Some(idx) = parse_alias_index(s, &["asset", "a"])
            && let Some(asset) = self.assets.get(idx)
        {
            return Ok(asset.id);
        }
        anyhow::bail!("找不到视频素材「{s}」（可用 a1..a{} 或完整 UUID）", self.assets.len())
    }

    /// Resolve either a short alias (`s1`, `sound1`) or a full UUID string to a Sound UUID.
    pub fn resolve_sound_id(&self, raw: &str) -> anyhow::Result<Uuid> {
        let s = raw.trim();
        if let Ok(id) = s.parse::<Uuid>() {
            self.sound(id)?;
            return Ok(id);
        }
        if let Some(idx) = parse_alias_index(s, &["sound", "s"])
            && let Some(sound) = self.sounds.get(idx)
        {
            return Ok(sound.id);
        }
        anyhow::bail!("找不到声音素材「{s}」（可用 s1..s{} 或完整 UUID）", self.sounds.len())
    }

    /// Resolve either a short alias (`img1`, `art1`) or a full UUID string to an Artwork UUID.
    pub fn resolve_artwork_id(&self, raw: &str) -> anyhow::Result<Uuid> {
        let s = raw.trim();
        if let Ok(id) = s.parse::<Uuid>() {
            anyhow::ensure!(self.artwork.iter().any(|a| a.id == id), "找不到该图片素材");
            return Ok(id);
        }
        if let Some(idx) = parse_alias_index(s, &["artwork", "image", "img", "art"])
            && let Some(art) = self.artwork.get(idx)
        {
            return Ok(art.id);
        }
        anyhow::bail!("找不到图片素材「{s}」（可用 img1..img{} 或完整 UUID）", self.artwork.len())
    }

    /// Resolve `"current"`, `"latest"`, `"v1"`, `"r1"`, or a full UUID string to a Revision UUID.
    pub fn resolve_revision_id(&self, raw: &str) -> anyhow::Result<Uuid> {
        let s = raw.trim();
        if matches!(s.to_ascii_lowercase().as_str(), "current" | "latest") {
            return self.current.context("当前还没有已生成的剪辑版本");
        }
        if let Ok(id) = s.parse::<Uuid>() {
            self.revision(id)?;
            return Ok(id);
        }
        if let Some(idx) = parse_alias_index(s, &["version", "rev", "v", "r"]) {
            let number = idx + 1;
            if let Some(rev) = self.revisions.iter().find(|r| r.number == number) {
                return Ok(rev.id);
            }
        }
        anyhow::bail!("找不到剪辑版本「{s}」（可用 current、v1..v{} 或完整 UUID）", self.revisions.len())
    }

    pub fn resolve_expected_revision(&self, raw: Option<&str>) -> anyhow::Result<Option<Uuid>> {
        let Some(s) = raw.map(str::trim) else {
            return Ok(None);
        };
        if s.is_empty() || matches!(s.to_ascii_lowercase().as_str(), "null" | "none" | "empty") {
            return Ok(None);
        }
        if matches!(s.to_ascii_lowercase().as_str(), "current" | "latest") {
            return Ok(self.current);
        }
        Ok(Some(self.resolve_revision_id(s)?))
    }

    pub fn asset_alias(&self, id: Uuid) -> String {
        self.assets
            .iter()
            .position(|a| a.id == id)
            .map(|i| format!("a{}", i + 1))
            .unwrap_or_else(|| id.to_string())
    }

    pub fn sound_alias(&self, id: Uuid) -> String {
        self.sounds
            .iter()
            .position(|s| s.id == id)
            .map(|i| format!("s{}", i + 1))
            .unwrap_or_else(|| id.to_string())
    }

    pub fn artwork_alias(&self, id: Uuid) -> String {
        self.artwork
            .iter()
            .position(|a| a.id == id)
            .map(|i| format!("img{}", i + 1))
            .unwrap_or_else(|| id.to_string())
    }

    pub fn validate_selection(&self, selection: Selection) -> anyhow::Result<()> {
        match selection {
            Selection::Caption { revision_id, start_frame, end_frame, caption_id } => {
                let rev = self.revision(revision_id)?;
                anyhow::ensure!(rev.captions.iter().any(|c| c.id == caption_id
                    && (c.start_frame, c.end_frame) == (start_frame, end_frame)), "引用的字幕已变化，请重新选择");
            }
            Selection::Overlay { revision_id, start_frame, end_frame, overlay_id } => {
                let rev = self.revision(revision_id)?;
                anyhow::ensure!(rev.overlays.iter().any(|o| o.id == overlay_id
                    && (o.start_frame, o.end_frame) == (start_frame, end_frame)), "引用的叠画已变化，请重新选择");
            }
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

    /// Validate a complete prompt selection batch before the turn is created.
    /// The legacy `selection` is the first reference; `additional_selections`
    /// cannot exist without it, the combined list is bounded, duplicates are
    /// rejected, and every reference reuses the existing version safety checks.
    pub fn validate_selections(
        &self,
        selection: Option<Selection>,
        additional_selections: &[Selection],
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            selection.is_some() || additional_selections.is_empty(),
            "提供附加选区时必须同时提供首个选区"
        );
        let total = usize::from(selection.is_some()) + additional_selections.len();
        anyhow::ensure!(total <= MAX_SELECTIONS, "最多同时引用 {MAX_SELECTIONS} 个选区");
        let mut seen = HashSet::with_capacity(total);
        for item in selection.into_iter().chain(additional_selections.iter().copied()) {
            anyhow::ensure!(seen.insert(item), "引用的选区不能重复");
            self.validate_selection(item)?;
        }
        Ok(())
    }
}

pub fn resolve_clip_id(clips: &[Clip], raw: &str) -> anyhow::Result<Uuid> {
    let s = raw.trim();
    if let Ok(id) = s.parse::<Uuid>() {
        anyhow::ensure!(clips.iter().any(|c| c.id == id), "当前时间线上找不到片段 {id}");
        return Ok(id);
    }
    if let Some(idx) = parse_alias_index(s, &["clip", "c"])
        && let Some(clip) = clips.get(idx)
    {
        return Ok(clip.id);
    }
    anyhow::bail!("当前时间线上找不到片段「{s}」（可用 c1..c{} 或完整 UUID）", clips.len())
}

fn resolve_overlay_index(overlays: &[Overlay], raw: &str) -> anyhow::Result<usize> {
    let s = raw.trim();
    if let Ok(id) = s.parse::<Uuid>()
        && let Some(idx) = overlays.iter().position(|o| o.id == id)
    {
        return Ok(idx);
    }
    if let Some(idx) = parse_alias_index(s, &["overlay", "ov", "layer"])
        && idx < overlays.len()
    {
        return Ok(idx);
    }
    anyhow::bail!("找不到叠画片段「{s}」（可用 ov1..ov{} 或完整 UUID）", overlays.len())
}

fn resolve_caption_index(captions: &[Caption], raw: &str) -> anyhow::Result<usize> {
    let s = raw.trim();
    if let Ok(id) = s.parse::<Uuid>()
        && let Some(idx) = captions.iter().position(|c| c.id == id)
    {
        return Ok(idx);
    }
    if let Some(idx) = parse_alias_index(s, &["caption", "cap", "sub"])
        && idx < captions.len()
    {
        return Ok(idx);
    }
    anyhow::bail!("找不到字幕「{s}」（可用 cap1..cap{} 或完整 UUID）", captions.len())
}

fn validate_range(start: i64, end: i64, total: i64) -> anyhow::Result<()> {
    anyhow::ensure!(0 <= start && start < end && end <= total, "请选择有效的画面范围");
    Ok(())
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameSpan {
    pub start_frame: i64,
    pub end_frame: i64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OverlaySourceInput {
    Asset {
        id: String,
        #[serde(default)]
        in_frame: i64,
    },
    Image {
        id: String,
    },
}

impl OverlaySourceInput {
    fn resolve(&self, project: &Project) -> anyhow::Result<OverlaySource> {
        match self {
            Self::Asset { id, in_frame } => Ok(OverlaySource::Asset {
                id: project.resolve_asset_id(id)?,
                in_frame: *in_frame,
            }),
            Self::Image { id } => Ok(OverlaySource::Image {
                id: project.resolve_artwork_id(id)?,
            }),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayInput {
    pub id: Option<String>,
    #[serde(default = "default_overlay_track")]
    pub track: usize,
    pub source: OverlaySourceInput,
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
    #[serde(default = "default_scale")]
    pub scale: f32,
    #[serde(default = "default_focus")]
    pub focus_x: u8,
    #[serde(default = "default_focus")]
    pub focus_y: u8,
    #[serde(default = "default_scale")]
    pub speed: f32,
    #[serde(default = "default_muted_db")]
    pub gain_db: f32,
}

impl OverlayInput {
    fn into_overlay(self, project: &Project) -> anyhow::Result<Overlay> {
        let id = match self.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => raw.parse::<Uuid>().unwrap_or_else(|_| Uuid::new_v4()),
            None => Uuid::new_v4(),
        };
        Ok(Overlay {
            id,
            track: self.track.max(1),
            source: self.source.resolve(project)?,
            start_frame: self.start_frame,
            end_frame: self.end_frame,
            mode: self.mode,
            x: self.x,
            y: self.y,
            width_pct: self.width_pct,
            opacity: self.opacity,
            fade_frames: self.fade_frames,
            scale: self.scale,
            focus_x: self.focus_x,
            focus_y: self.focus_y,
            speed: self.speed,
            gain_db: self.gain_db,
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum OverlayOp {
    Add {
        #[serde(default = "default_overlay_track")]
        track: usize,
        source: OverlaySourceInput,
        start_frame: i64,
        end_frame: i64,
        #[serde(default)]
        mode: OverlayMode,
        #[serde(default = "default_pip_x")]
        x: u8,
        #[serde(default = "default_pip_y")]
        y: u8,
        #[serde(default = "default_pip_width")]
        width_pct: u8,
        #[serde(default = "default_opacity")]
        opacity: u8,
        #[serde(default)]
        fade_frames: i64,
        #[serde(default = "default_scale")]
        scale: f32,
        #[serde(default = "default_focus")]
        focus_x: u8,
        #[serde(default = "default_focus")]
        focus_y: u8,
        #[serde(default = "default_scale")]
        speed: f32,
        #[serde(default = "default_muted_db")]
        gain_db: f32,
    },
    Patch {
        id: String,
        track: Option<usize>,
        source: Option<OverlaySourceInput>,
        start_frame: Option<i64>,
        end_frame: Option<i64>,
        mode: Option<OverlayMode>,
        x: Option<u8>,
        y: Option<u8>,
        width_pct: Option<u8>,
        opacity: Option<u8>,
        fade_frames: Option<i64>,
        scale: Option<f32>,
        focus_x: Option<u8>,
        focus_y: Option<u8>,
        speed: Option<f32>,
        gain_db: Option<f32>,
    },
    Remove {
        id: String,
    },
    Clear,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum CaptionOp {
    Add {
        start_frame: i64,
        end_frame: i64,
        text: String,
        #[serde(default)]
        style: CaptionStyle,
        #[serde(default)]
        position: CaptionPosition,
        #[serde(default)]
        color: CaptionColor,
        #[serde(default = "default_caption_size")]
        size: u8,
        #[serde(default)]
        highlight: Option<String>,
    },
    Patch {
        id: String,
        start_frame: Option<i64>,
        end_frame: Option<i64>,
        text: Option<String>,
        style: Option<CaptionStyle>,
        position: Option<CaptionPosition>,
        color: Option<CaptionColor>,
        size: Option<u8>,
        highlight: Option<String>,
        #[serde(default)]
        clear_highlight: bool,
    },
    Remove {
        id: String,
    },
    Clear,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MixInput {
    pub source_gain_db: Option<f32>,
    pub duck_music: Option<bool>,
    #[serde(default)]
    pub cues: Vec<CueInput>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CueInput {
    pub sound_id: String,
    pub role: String,
    pub at_ms: u32,
    #[serde(default)]
    pub in_ms: u32,
    #[serde(default)]
    pub sync_ms: u32,
    pub duration_ms: u32,
    pub gain_db: f32,
    #[serde(default)]
    pub fade_in_ms: u32,
    #[serde(default)]
    pub fade_out_ms: u32,
}

impl MixInput {
    pub fn into_mix(self, project: &Project) -> anyhow::Result<Mix> {
        let mut cues = Vec::with_capacity(self.cues.len());
        for c in self.cues {
            let sound_id = project.resolve_sound_id(&c.sound_id)?;
            cues.push(crate::audio::Cue::from_parts(
                sound_id,
                &c.role,
                c.at_ms,
                c.in_ms,
                c.sync_ms,
                c.duration_ms,
                c.gain_db,
                c.fade_in_ms,
                c.fade_out_ms,
            )?);
        }
        Ok(Mix {
            source_gain_db: self.source_gain_db.unwrap_or(0.0),
            duck_music: self.duck_music.unwrap_or(false),
            cues,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    pub expected_revision: Option<String>,
    #[serde(default)]
    pub operations: Vec<Operation>,
    pub mix: Option<MixInput>,
    #[serde(default)]
    pub cue_ops: Vec<CueOp>,
    pub source_gain_db: Option<f32>,
    pub duck_music: Option<bool>,
    pub canvas: Option<Canvas>,
    pub overlays: Option<Vec<OverlayInput>>,
    #[serde(default)]
    pub overlay_ops: Vec<OverlayOp>,
    pub captions: Option<Vec<Caption>>,
    #[serde(default)]
    pub caption_ops: Vec<CaptionOp>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Append {
        asset_id: String,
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
        #[serde(default = "default_zero_db")]
        gain_db: f32,
        #[serde(default)]
        transition_in: Option<Transition>,
    },
    TrimStart { clip_id: String, frames: i64 },
    TrimEnd { clip_id: String, frames: i64 },
    Move { clip_id: String, after_clip_id: Option<String> },
    Remove { clip_id: String },
    RemoveRange { start_frame: i64, end_frame: i64 },
    RemoveRanges { ranges: Vec<FrameSpan> },
    KeepRange { start_frame: i64, end_frame: i64 },
    KeepRanges { ranges: Vec<FrameSpan> },
    Split { frame: i64 },
    Splits { frames: Vec<i64> },
    SetClip {
        clip_id: String,
        scale: Option<f32>,
        focus_x: Option<u8>,
        focus_y: Option<u8>,
        speed: Option<f32>,
        gain_db: Option<f32>,
        transition_in: Option<Transition>,
        #[serde(default)]
        clear_transition: bool,
    },
    /// Insert a new source segment as a new main-track clip at an existing
    /// timeline clip boundary (`0..=frames`), shifting later clips without
    /// re-cutting any existing clip source range. Used by speech seam restore
    /// (`restore_pause`) and manual insert/restore flows.
    ///
    /// `timeline_frame` is always in the **current working/result timeline
    /// coordinates**: multiple `InsertSource` operations execute in order, so
    /// each later operation sees the earlier insertions already applied (and
    /// any preceding `RemoveRanges`/`Trim`/`Move` operations).
    InsertSource {
        asset_id: String,
        in_frame: i64,
        out_frame: i64,
        timeline_frame: i64,
        #[serde(default = "default_scale")]
        scale: f32,
        #[serde(default = "default_focus")]
        focus_x: u8,
        #[serde(default = "default_focus")]
        focus_y: u8,
        #[serde(default = "default_scale")]
        speed: f32,
        #[serde(default = "default_zero_db")]
        gain_db: f32,
        #[serde(default)]
        transition_in: Option<Transition>,
    },
}

#[derive(Clone)]
struct WorkingClip {
    clip: Clip,
    origin: Option<Uuid>,
}

fn refresh_starts(working: &mut [WorkingClip]) -> i64 {
    let mut acc = 0;
    for item in working {
        item.clip.start_frame = acc;
        acc += item.clip.duration();
    }
    acc
}

fn working_index(working: &[WorkingClip], raw: &str) -> anyhow::Result<usize> {
    let clips: Vec<Clip> = working.iter().map(|w| w.clip.clone()).collect();
    let id = resolve_clip_id(&clips, raw)?;
    working.iter().position(|w| w.clip.id == id).context("当前时间线上找不到该片段")
}

pub fn plan(project: &Project, turn: &Turn, edit: Edit) -> anyhow::Result<Revision> {
    plan_base(project, turn, edit, false)
}

// Automatic captions require the final clip mapping before we can check for a no-op.
pub(crate) fn plan_base(project: &Project, turn: &Turn, edit: Edit, pending_captions: bool) -> anyhow::Result<Revision> {
    let expected = project.resolve_expected_revision(edit.expected_revision.as_deref())?;
    anyhow::ensure!(expected == project.current, "版本已变化，请读取当前时间线后重试");
    turn.check_edit_references(project.current)?;
    anyhow::ensure!(edit.operations.len() <= MAX_CLIPS, "每批最多 {MAX_CLIPS} 项视频操作");
    let rate = project.rate.context("请先导入视频素材")?;
    let prev_rev = project.current();
    let original = prev_rev.map_or(&[][..], |revision| revision.clips.as_slice());
    let mut working: Vec<WorkingClip> = original
        .iter()
        .map(|c| WorkingClip { clip: c.clone(), origin: Some(c.id) })
        .collect();
    let mut split_map: Vec<(Uuid, Uuid)> = Vec::new();
    let mut has_source_insertion = false;

    for operation in edit.operations {
        refresh_starts(&mut working);
        match operation {
            Operation::Append { asset_id, in_frame, out_frame, scale, focus_x, focus_y, speed, gain_db, transition_in } => {
                let resolved_asset = project.resolve_asset_id(&asset_id)?;
                let source = project.asset(resolved_asset)?;
                anyhow::ensure!(0 <= in_frame && in_frame < out_frame && out_frame <= source.frames, "素材入点或出点超出范围");
                validate_clip_props(scale, focus_x, focus_y, speed, gain_db, transition_in, rate)?;
                working.push(WorkingClip {
                    clip: Clip {
                        id: Uuid::new_v4(),
                        asset_id: resolved_asset,
                        in_frame,
                        out_frame,
                        start_frame: 0,
                        scale,
                        focus_x,
                        focus_y,
                        speed,
                        gain_db,
                        transition_in,
                    },
                    origin: None,
                });
            }
            Operation::TrimStart { clip_id, frames } => {
                let index = working_index(&working, &clip_id)?;
                let clip = &mut working[index].clip;
                anyhow::ensure!((1..clip.source_frames()).contains(&frames), "裁剪后需要保留至少一帧");
                clip.in_frame += frames;
            }
            Operation::TrimEnd { clip_id, frames } => {
                let index = working_index(&working, &clip_id)?;
                let clip = &mut working[index].clip;
                anyhow::ensure!((1..clip.source_frames()).contains(&frames), "裁剪后需要保留至少一帧");
                clip.out_frame -= frames;
            }
            Operation::Move { clip_id, after_clip_id } => {
                let index = working_index(&working, &clip_id)?;
                let moving_id = working[index].clip.id;
                let after_resolved = match after_clip_id.as_deref().map(str::trim).filter(|s| !s.is_empty() && *s != "null") {
                    Some(after_raw) => {
                        let clips: Vec<Clip> = working.iter().map(|w| w.clip.clone()).collect();
                        let aid = resolve_clip_id(&clips, after_raw)?;
                        anyhow::ensure!(aid != moving_id, "不能把一个片段移到自己后面");
                        Some(aid)
                    }
                    None => None,
                };
                let item = working.remove(index);
                let destination = match after_resolved {
                    Some(aid) => working.iter().position(|w| w.clip.id == aid).context("找不到目标位置片段")? + 1,
                    None => 0,
                };
                working.insert(destination, item);
            }
            Operation::Remove { clip_id } => {
                let index = working_index(&working, &clip_id)?;
                working.remove(index);
            }
            Operation::RemoveRange { start_frame, end_frame } => {
                let (next, splits) = cut_working_ranges(&working, &[FrameSpan { start_frame, end_frame }], false)?;
                working = next;
                split_map.extend(splits);
            }
            Operation::RemoveRanges { ranges } => {
                anyhow::ensure!(!ranges.is_empty(), "请至少提供一段要删除的区间");
                let (next, splits) = cut_working_ranges(&working, &ranges, false)?;
                working = next;
                split_map.extend(splits);
            }
            Operation::KeepRange { start_frame, end_frame } => {
                let (next, splits) = cut_working_ranges(&working, &[FrameSpan { start_frame, end_frame }], true)?;
                working = next;
                split_map.extend(splits);
            }
            Operation::KeepRanges { ranges } => {
                anyhow::ensure!(!ranges.is_empty(), "请至少提供一段要保留的区间");
                let (next, splits) = cut_working_ranges(&working, &ranges, true)?;
                working = next;
                split_map.extend(splits);
            }
            Operation::Split { frame } => {
                let (next, splits) = split_working_at(&working, &[frame])?;
                working = next;
                split_map.extend(splits);
            }
            Operation::Splits { frames } => {
                anyhow::ensure!(!frames.is_empty(), "请提供至少一个分割帧");
                let (next, splits) = split_working_at(&working, &frames)?;
                working = next;
                split_map.extend(splits);
            }
            Operation::SetClip { clip_id, scale, focus_x, focus_y, speed, gain_db, transition_in, clear_transition } => {
                let index = working_index(&working, &clip_id)?;
                let clip = &mut working[index].clip;
                let next_scale = scale.unwrap_or(clip.scale);
                let next_fx = focus_x.unwrap_or(clip.focus_x);
                let next_fy = focus_y.unwrap_or(clip.focus_y);
                let next_speed = speed.unwrap_or(clip.speed);
                let next_gain = gain_db.unwrap_or(clip.gain_db);
                let next_trans = if clear_transition { None } else { transition_in.or(clip.transition_in) };
                validate_clip_props(next_scale, next_fx, next_fy, next_speed, next_gain, next_trans, rate)?;
                clip.scale = next_scale;
                clip.focus_x = next_fx;
                clip.focus_y = next_fy;
                clip.speed = next_speed;
                clip.gain_db = next_gain;
                clip.transition_in = next_trans;
            }
            Operation::InsertSource {
                asset_id,
                in_frame,
                out_frame,
                timeline_frame,
                scale,
                focus_x,
                focus_y,
                speed,
                gain_db,
                transition_in,
            } => {
                let resolved_asset = project.resolve_asset_id(&asset_id)?;
                let source = project.asset(resolved_asset)?;
                anyhow::ensure!(
                    0 <= in_frame && in_frame < out_frame && out_frame <= source.frames,
                    "素材入点或出点超出范围"
                );
                validate_clip_props(scale, focus_x, focus_y, speed, gain_db, transition_in, rate)?;
                let total = working.last().map(|item| item.clip.end_frame()).unwrap_or(0);
                anyhow::ensure!(
                    (0..=total).contains(&timeline_frame),
                    "插入点 {timeline_frame} 须在时间线范围 0..={total} 内"
                );
                let index = if working.is_empty() {
                    anyhow::ensure!(timeline_frame == 0, "空时间线只能在帧 0 插入片段");
                    0
                } else if timeline_frame == total {
                    working.len()
                } else {
                    working
                        .iter()
                        .position(|item| item.clip.start_frame == timeline_frame)
                        .with_context(|| format!("插入点 {timeline_frame} 必须在主轨片段边界（0..{total}）"))?
                };
                working.insert(
                    index,
                    WorkingClip {
                        clip: Clip {
                            id: Uuid::new_v4(),
                            asset_id: resolved_asset,
                            in_frame,
                            out_frame,
                            start_frame: timeline_frame,
                            scale,
                            focus_x,
                            focus_y,
                            speed,
                            gain_db,
                            transition_in,
                        },
                        origin: None,
                    },
                );
                has_source_insertion = true;
            }
        }
    }

    anyhow::ensure!((1..=MAX_CLIPS).contains(&working.len()), "时间线需要保留 1–{MAX_CLIPS} 个片段");
    let frames = refresh_starts(&mut working);
    for (idx, item) in working.iter_mut().enumerate() {
        let clip = &mut item.clip;
        if let Some(trans) = clip.transition_in {
            if idx == 0 && trans.kind != TransitionKind::Fade {
                clip.transition_in = Some(Transition { kind: TransitionKind::Fade, duration_frames: trans.duration_frames });
            }
            let max_dur = clip.duration().max(1);
            anyhow::ensure!(trans.duration_frames >= 1 && trans.duration_frames <= max_dur, "转场时长不能超过片段长度");
        }
    }
    anyhow::ensure!(frames <= rate.max_frames(MAX_SECONDS), "单条成片最长 {} 分钟", MAX_SECONDS / 60);

    let projection = build_projection(original, &working);
    let clips: Vec<Clip> = working.into_iter().map(|w| w.clip).collect();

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
        Some(mix_in) => mix_in.into_mix(project)?,
        None => {
            if clips != original {
                let base = if has_source_insertion {
                    follow_music_insertion(&previous_mix, &projection, rate)
                } else {
                    previous_mix.clone()
                };
                base.follow_cut_multi(original, &clips, &split_map, rate, frames)
            } else {
                previous_mix.clone()
            }
        }
    };
    if let Some(g) = edit.source_gain_db {
        mix.source_gain_db = g;
    }
    if let Some(d) = edit.duck_music {
        mix.duck_music = d;
    }
    if !edit.cue_ops.is_empty() {
        mix.apply_ops(project, &edit.cue_ops)?;
    }
    mix.normalize();
    mix.validate(project, rate, frames)?;

    let previous_overlays = prev_rev.map(|r| r.overlays.clone()).unwrap_or_default();
    let mut overlays = match edit.overlays {
        Some(list) => list
            .into_iter()
            .map(|item| item.into_overlay(project))
            .collect::<anyhow::Result<Vec<_>>>()?,
        None => {
            if clips != original {
                follow_overlays_with_insertion(
                    project,
                    &previous_overlays,
                    &projection,
                    frames,
                    has_source_insertion,
                )
            } else {
                clamp_overlays(&previous_overlays, frames)
            }
        }
    };
    if !edit.overlay_ops.is_empty() {
        apply_overlay_ops(project, &mut overlays, edit.overlay_ops)?;
    }
    pack_non_colliding_tracks(&mut overlays);
    validate_overlays(project, &overlays, rate, frames)?;

    let previous_captions = prev_rev.map(|r| r.captions.clone()).unwrap_or_default();
    let mut captions = match edit.captions {
        Some(list) => list,
        None => {
            if clips != original {
                follow_captions_with_insertion(
                    &previous_captions,
                    &projection,
                    frames,
                    has_source_insertion,
                )
            } else {
                clamp_captions(&previous_captions, frames)
            }
        }
    };
    if !edit.caption_ops.is_empty() {
        apply_caption_ops(&mut captions, edit.caption_ops)?;
    }
    validate_captions(&captions, frames)?;

    let prev_dims = prev_rev.map(|r| (r.width, r.height));
    let changed = clips != original
        || mix != previous_mix
        || overlays != previous_overlays
        || captions != previous_captions
        || prev_dims.is_some_and(|d| d != (width, height));
    anyhow::ensure!(changed || pending_captions, "这批操作没有改变时间线");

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

#[derive(Clone, Copy, Debug)]
struct SpanMap {
    b_start: i64,
    b_end: i64,
    a_start: i64,
    a_end: i64,
}

fn build_projection(before: &[Clip], after: &[WorkingClip]) -> Vec<SpanMap> {
    if before.is_empty() {
        return Vec::new();
    }
    let old_by_id: HashMap<Uuid, &Clip> = before.iter().map(|c| (c.id, c)).collect();
    let mut spans = Vec::new();
    for item in after {
        let Some(origin_id) = item.origin else { continue };
        let Some(old) = old_by_id.get(&origin_id) else { continue };
        let new = &item.clip;
        let src_start = new.in_frame.max(old.in_frame);
        let src_end = new.out_frame.min(old.out_frame);
        if src_start >= src_end {
            continue;
        }
        let b_start = old.start_frame + ((src_start - old.in_frame) as f64 / f64::from(old.speed)).round() as i64;
        let b_end = (old.start_frame + ((src_end - old.in_frame) as f64 / f64::from(old.speed)).round() as i64)
            .max(b_start + 1)
            .min(old.end_frame());
        let a_start = new.start_frame + ((src_start - new.in_frame) as f64 / f64::from(new.speed)).round() as i64;
        let a_end = (new.start_frame + ((src_end - new.in_frame) as f64 / f64::from(new.speed)).round() as i64)
            .max(a_start + 1)
            .min(new.end_frame());
        spans.push(SpanMap { b_start, b_end, a_start, a_end });
    }
    spans
}

/// Deterministic half-away-from-zero rounding of `offset * target_len / source_len`
/// for non-negative offsets/lengths, matching `f64::round` for project frame
/// ranges while keeping checked arithmetic for extreme coordinates.
fn map_span_offset(offset: i64, source_len: i64, target_len: i64) -> Option<i64> {
    if offset < 0 || source_len <= 0 || target_len <= 0 {
        return None;
    }
    let numerator = i128::from(offset).checked_mul(i128::from(target_len))?;
    let denominator = i128::from(source_len);
    let mut quotient = numerator / denominator;
    let remainder = numerator % denominator;
    if remainder * 2 >= denominator {
        quotient += 1;
    }
    i64::try_from(quotient).ok()
}

/// Project an interval `[start, end)` from the old timeline onto the new timeline,
/// returning `(new_start, new_end, trimmed_front_old_frames)` when at least 1 frame survives.
fn project_interval(
    start: i64,
    end: i64,
    spans: &[SpanMap],
    total: i64,
    bridge_insertions: bool,
) -> Option<(i64, i64, i64)> {
    if spans.is_empty() || start >= end || total <= 0 {
        return None;
    }
    // Each piece is (new_start, new_end, trimmed_front_old_frames). Removal gaps
    // collapse via result adjacency; only when this batch contains an actual
    // `InsertSource` (`bridge_insertions`) do we also merge pieces whose parent
    // spans are contiguous but result ranges are separated by the inserted clip,
    // extending the interval across the insertion (matching T29
    // SpeechTimelineProjection). Legacy Append+Move batches keep their pre-existing
    // projection behavior instead of being treated as source insertions.
    let mut pieces: Vec<(i64, i64, i64)> = Vec::new();
    let mut prev_overlap: Option<(usize, i64)> = None;
    for (span_index, sp) in spans.iter().enumerate() {
        let ov_s = start.max(sp.b_start);
        let ov_e = end.min(sp.b_end);
        if ov_s >= ov_e {
            continue;
        }
        let Some(b_len) = sp.b_end.checked_sub(sp.b_start).filter(|&len| len > 0) else {
            continue;
        };
        let Some(a_len) = sp.a_end.checked_sub(sp.a_start).filter(|&len| len > 0) else {
            continue;
        };
        let Some(m_s_offset) = ov_s
            .checked_sub(sp.b_start)
            .and_then(|offset| map_span_offset(offset, b_len, a_len))
        else {
            continue;
        };
        let Some(last_a_offset) = a_len.checked_sub(1) else {
            continue;
        };
        let Some(m_s) = sp.a_start.checked_add(m_s_offset.min(last_a_offset)) else {
            continue;
        };
        let Some(m_e_offset) = ov_e
            .checked_sub(sp.b_start)
            .and_then(|offset| map_span_offset(offset, b_len, a_len))
        else {
            continue;
        };
        let Some(a_end) = sp.a_start.checked_add(a_len) else {
            continue;
        };
        let Some(min_m_e) = m_s.checked_add(1) else {
            continue;
        };
        let Some(m_e) = sp.a_start.checked_add(m_e_offset).map(|end| end.min(a_end).max(min_m_e))
        else {
            continue;
        };
        let front_trim = (ov_s - start).max(0);
        let parent_contiguous = bridge_insertions
            && prev_overlap
                .is_some_and(|(prev_index, prev_end)| prev_index + 1 == span_index && ov_s <= prev_end);
        if let Some(last) = pieces.last_mut()
            && (m_s <= last.1.saturating_add(1) || parent_contiguous)
        {
            last.1 = last.1.max(m_e);
        } else {
            pieces.push((m_s, m_e, front_trim));
        }
        prev_overlap = Some((span_index, ov_e));
    }
    let (best_s, best_e, front_trim) = pieces.into_iter().max_by_key(|(s, e, _)| e - s)?;
    let clamped_s = best_s.clamp(0, total - 1);
    let clamped_e = best_e.clamp(clamped_s + 1, total);
    (clamped_e > clamped_s).then_some((clamped_s, clamped_e, front_trim))
}

/// Project a parent-timeline point through surviving spans using the same
/// proportional mapping as `project_interval` (important for respeeded or
/// partially trimmed clips whose old/new span lengths differ). The result is
/// clamped to the span's `[a_start, a_end)` half-open range. Frames in removed
/// gaps return `None`; a frame at an insertion seam maps after the inserted
/// segment via the right-hand span.
fn project_point(spans: &[SpanMap], parent_frame: i64) -> Option<i64> {
    for sp in spans {
        if sp.b_start <= parent_frame && parent_frame < sp.b_end {
            let b_len = sp.b_end.checked_sub(sp.b_start)?;
            let a_len = sp.a_end.checked_sub(sp.a_start)?;
            if b_len <= 0 || a_len <= 0 {
                continue;
            }
            let offset = parent_frame.checked_sub(sp.b_start)?;
            let mapped_offset = map_span_offset(offset, b_len, a_len)?;
            let clamped_offset = mapped_offset.min(a_len - 1).max(0);
            let mapped = sp.a_start.checked_add(clamped_offset)?;
            return (mapped >= 0).then_some(mapped);
        }
    }
    None
}

fn is_effect_role(cue: &crate::audio::Cue) -> bool {
    matches!(
        serde_json::to_value(&cue.role),
        Ok(serde_json::Value::String(role)) if role == "effect"
    )
}

fn frame_at_ms(rate: Rate, at_ms: u32) -> Option<i64> {
    if rate.num == 0 || rate.den == 0 {
        return None;
    }
    let numerator = (2i128 * i128::from(at_ms) + 1) * i128::from(rate.num) - 1;
    let denominator = 2000i128 * i128::from(rate.den);
    i64::try_from(numerator / denominator).ok()
}

fn ms_at_frame(rate: Rate, frame: i64) -> Option<u32> {
    if rate.num == 0 || rate.den == 0 || frame < 0 {
        return None;
    }
    let n = i128::from(rate.num);
    let value = (i128::from(frame) * 1000 * i128::from(rate.den) + n / 2) / n;
    u32::try_from(value).ok()
}

/// Project a music/ambience anchor millisecond through the old→new span map,
/// preserving the anchor's intra-frame millisecond remainder (same formula as
/// `SpeechTimelineProjection::project_ms` and `audio/mix.rs`).
fn project_cue_ms(at_ms: u32, spans: &[SpanMap], rate: Rate) -> Option<u32> {
    let parent_frame = frame_at_ms(rate, at_ms)?;
    let parent_ms = ms_at_frame(rate, parent_frame)?;
    let remainder = at_ms.checked_sub(parent_ms)?;
    let result_frame = project_point(spans, parent_frame)?;
    let base = ms_at_frame(rate, result_frame)?;
    let next = ms_at_frame(rate, result_frame.checked_add(1)?)?;
    let upper = next.checked_sub(1)?;
    let candidate = base.checked_add(remainder)?;
    Some(candidate.min(upper))
}

/// Music/ambience cues keep their absolute anchors, so when a source clip is
/// inserted they follow the old→new timeline mapping like captions/overlays.
/// Effect cues are repositioned by source mapping in `Mix::follow_cut_multi`
/// and are left untouched here. Anchors inside a removed gap are dropped.
fn follow_music_insertion(mix: &Mix, spans: &[SpanMap], rate: Rate) -> Mix {
    let mut next = mix.clone();
    next.cues.retain_mut(|cue| {
        if is_effect_role(cue) {
            return true;
        }
        match project_cue_ms(cue.at_ms, spans, rate) {
            Some(ms) => {
                cue.at_ms = ms;
                true
            }
            None => false,
        }
    });
    next
}

fn follow_captions_with_insertion(
    list: &[Caption],
    spans: &[SpanMap],
    total: i64,
    bridge_insertions: bool,
) -> Vec<Caption> {
    list.iter()
        .filter_map(|cap| {
            let (ns, ne, _) = project_interval(
                cap.start_frame,
                cap.end_frame,
                spans,
                total,
                bridge_insertions,
            )?;
            let mut next = cap.clone();
            next.start_frame = ns;
            next.end_frame = ne;
            Some(next)
        })
        .collect()
}

#[cfg_attr(not(test), allow(dead_code))]
fn follow_captions(list: &[Caption], spans: &[SpanMap], total: i64) -> Vec<Caption> {
    follow_captions_with_insertion(list, spans, total, false)
}

fn follow_overlays_with_insertion(
    project: &Project,
    list: &[Overlay],
    spans: &[SpanMap],
    total: i64,
    bridge_insertions: bool,
) -> Vec<Overlay> {
    list.iter()
        .filter_map(|ov| {
            let (ns, ne, front_trim) = project_interval(
                ov.start_frame,
                ov.end_frame,
                spans,
                total,
                bridge_insertions,
            )?;
            let mut next = ov.clone();
            next.start_frame = ns;
            next.end_frame = ne;
            if front_trim > 0
                && let OverlaySource::Asset { in_frame, .. } = &mut next.source
            {
                let src_shift = (front_trim as f64 * f64::from(next.speed)).round() as i64;
                *in_frame = in_frame.saturating_add(src_shift);
            }
            if let OverlaySource::Asset { id, in_frame } = &next.source
                && let Ok(asset) = project.asset(*id)
            {
                let avail_src = (asset.frames - *in_frame).max(0);
                let max_tl = ((avail_src as f64) / f64::from(next.speed)).floor() as i64;
                if max_tl <= 0 {
                    return None;
                }
                next.end_frame = next.end_frame.min(next.start_frame + max_tl);
            }
            if next.end_frame <= next.start_frame {
                return None;
            }
            next.fade_frames = next.fade_frames.min((next.end_frame - next.start_frame) / 2);
            Some(next)
        })
        .collect()
}

/// Ensure overlays that collide in time on the same `track` automatically spill onto higher tracks,
/// giving true non-overlapping multi-track lanes (`1..=MAX_TRACKS`).
pub fn pack_non_colliding_tracks(overlays: &mut [Overlay]) {
    let mut order: Vec<usize> = (0..overlays.len()).collect();
    order.sort_by_key(|&i| (overlays[i].track.max(1), overlays[i].start_frame, overlays[i].end_frame));
    let mut lane_occupied: HashMap<usize, Vec<(i64, i64)>> = HashMap::new();
    for idx in order {
        let desired = overlays[idx].track.max(1);
        let s = overlays[idx].start_frame;
        let e = overlays[idx].end_frame;
        let mut chosen = desired;
        while chosen < MAX_TRACKS {
            let busy = lane_occupied
                .get(&chosen)
                .is_some_and(|spans| spans.iter().any(|&(os, oe)| s < oe && os < e));
            if !busy {
                break;
            }
            chosen += 1;
        }
        overlays[idx].track = chosen;
        lane_occupied.entry(chosen).or_default().push((s, e));
    }
}

fn apply_overlay_ops(project: &Project, overlays: &mut Vec<Overlay>, ops: Vec<OverlayOp>) -> anyhow::Result<()> {
    for op in ops {
        match op {
            OverlayOp::Add {
                track, source, start_frame, end_frame, mode, x, y, width_pct, opacity,
                fade_frames, scale, focus_x, focus_y, speed, gain_db,
            } => {
                overlays.push(Overlay {
                    id: Uuid::new_v4(),
                    track: track.max(1),
                    source: source.resolve(project)?,
                    start_frame,
                    end_frame,
                    mode,
                    x,
                    y,
                    width_pct,
                    opacity,
                    fade_frames,
                    scale,
                    focus_x,
                    focus_y,
                    speed,
                    gain_db,
                });
            }
            OverlayOp::Patch {
                id, track, source, start_frame, end_frame, mode, x, y, width_pct, opacity,
                fade_frames, scale, focus_x, focus_y, speed, gain_db,
            } => {
                let idx = resolve_overlay_index(overlays, &id)?;
                let ov = &mut overlays[idx];
                if let Some(t) = track { ov.track = t.max(1); }
                if let Some(src) = source { ov.source = src.resolve(project)?; }
                if let Some(s) = start_frame { ov.start_frame = s; }
                if let Some(e) = end_frame { ov.end_frame = e; }
                if let Some(m) = mode { ov.mode = m; }
                if let Some(v) = x { ov.x = v; }
                if let Some(v) = y { ov.y = v; }
                if let Some(v) = width_pct { ov.width_pct = v; }
                if let Some(v) = opacity { ov.opacity = v; }
                if let Some(v) = fade_frames { ov.fade_frames = v; }
                if let Some(v) = scale { ov.scale = v; }
                if let Some(v) = focus_x { ov.focus_x = v; }
                if let Some(v) = focus_y { ov.focus_y = v; }
                if let Some(v) = speed { ov.speed = v; }
                if let Some(v) = gain_db { ov.gain_db = v; }
            }
            OverlayOp::Remove { id } => {
                let idx = resolve_overlay_index(overlays, &id)?;
                overlays.remove(idx);
            }
            OverlayOp::Clear => overlays.clear(),
        }
    }
    Ok(())
}

fn apply_caption_ops(captions: &mut Vec<Caption>, ops: Vec<CaptionOp>) -> anyhow::Result<()> {
    for op in ops {
        match op {
            CaptionOp::Add { start_frame, end_frame, text, style, position, color, size, highlight } => {
                captions.push(Caption {
                    transcript_asset: None,
                    id: Uuid::new_v4(),
                    start_frame,
                    end_frame,
                    text,
                    style,
                    position,
                    color,
                    size,
                    highlight,
                });
            }
            CaptionOp::Patch {
                id, start_frame, end_frame, text, style, position, color, size, highlight, clear_highlight,
            } => {
                let idx = resolve_caption_index(captions, &id)?;
                let cap = &mut captions[idx];
                if let Some(s) = start_frame { cap.start_frame = s; }
                if let Some(e) = end_frame { cap.end_frame = e; }
                if let Some(t) = text { cap.text = t; }
                if let Some(st) = style { cap.style = st; }
                if let Some(pos) = position { cap.position = pos; }
                if let Some(col) = color { cap.color = col; }
                if let Some(sz) = size { cap.size = sz; }
                if clear_highlight {
                    cap.highlight = None;
                } else if let Some(hl) = highlight {
                    cap.highlight = (!hl.is_empty()).then_some(hl);
                }
            }
            CaptionOp::Remove { id } => {
                let idx = resolve_caption_index(captions, &id)?;
                captions.remove(idx);
            }
            CaptionOp::Clear => captions.clear(),
        }
    }
    captions.sort_by_key(|c| (c.start_frame, c.end_frame));
    Ok(())
}

fn validate_clip_props(
    scale: f32,
    focus_x: u8,
    focus_y: u8,
    speed: f32,
    gain_db: f32,
    transition_in: Option<Transition>,
    rate: Rate,
) -> anyhow::Result<()> {
    anyhow::ensure!((1.0..=3.0).contains(&scale), "缩放倍数须在 1.0–3.0 之间");
    anyhow::ensure!(focus_x <= 100 && focus_y <= 100, "焦点坐标须在 0–100 之间");
    anyhow::ensure!((0.25..=4.0).contains(&speed), "倍速须在 0.25–4.0 之间");
    anyhow::ensure!((-96.0..=18.0).contains(&gain_db), "片段音量增益须在 -96 到 +18 dB 之间");
    if let Some(t) = transition_in {
        let max_t = rate.max_frames(2).max(2);
        anyhow::ensure!((1..=max_t).contains(&t.duration_frames), "转场时长须在 1 帧到 2 秒之间");
    }
    Ok(())
}

fn validate_overlays(project: &Project, overlays: &[Overlay], rate: Rate, total: i64) -> anyhow::Result<()> {
    anyhow::ensure!(overlays.len() <= MAX_OVERLAYS, "最多叠加 {MAX_OVERLAYS} 条多轨画面片段");
    for (i, ov) in overlays.iter().enumerate() {
        anyhow::ensure!((1..=MAX_TRACKS).contains(&ov.track), "第 {} 条轨道号须在 1–{MAX_TRACKS} 之间", i + 1);
        anyhow::ensure!(0 <= ov.start_frame && ov.start_frame < ov.end_frame && ov.end_frame <= total,
            "第 {} 条叠画起止帧超出成片范围（0..{total}）", i + 1);
        anyhow::ensure!(ov.x <= 100 && ov.y <= 100 && (5..=100).contains(&ov.width_pct) && ov.opacity <= 100,
            "第 {} 条叠画位置、宽度或透明度超出范围", i + 1);
        anyhow::ensure!(ov.fade_frames >= 0 && ov.fade_frames * 2 <= ov.end_frame - ov.start_frame,
            "第 {} 条叠画淡入淡出过长", i + 1);
        validate_clip_props(ov.scale, ov.focus_x, ov.focus_y, ov.speed, ov.gain_db, None, rate)?;
        match &ov.source {
            OverlaySource::Asset { id, in_frame } => {
                let asset = project.asset(*id)?;
                let needed = ov.required_source_frames();
                anyhow::ensure!(*in_frame >= 0 && *in_frame + needed <= asset.frames,
                    "第 {} 条多轨视频超出素材时长（需要 {} 帧，素材共 {} 帧）", i + 1, needed, asset.frames);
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

pub(crate) fn validate_captions(captions: &[Caption], total: i64) -> anyhow::Result<()> {
    anyhow::ensure!(captions.len() <= MAX_CAPTIONS, "共 {} 条字幕，超过单版上限 {MAX_CAPTIONS} 条。请分段剪辑，当前版本未改变", captions.len());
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

pub(crate) fn first_caption_change(before: &[Caption], after: &[Caption]) -> i64 {
    let old: HashMap<_, _> = before.iter().map(|c| (c.id, c)).collect();
    let new: HashMap<_, _> = after.iter().map(|c| (c.id, c)).collect();
    after.iter().filter(|c| old.get(&c.id) != Some(c))
        .chain(before.iter().filter(|c| new.get(&c.id) != Some(c)))
        .map(|c| c.start_frame).min().unwrap_or(0)
}

fn split_working_at(working: &[WorkingClip], frames: &[i64]) -> anyhow::Result<(Vec<WorkingClip>, Vec<(Uuid, Uuid)>)> {
    let total = working.last().context("时间线还没有片段")?.clip.end_frame();
    let mut points = frames.to_vec();
    points.sort_unstable();
    points.dedup();
    for &f in &points {
        anyhow::ensure!(0 < f && f < total, "分割点 {f} 须在时间线内部（1..{total}）");
    }
    let mut current = working.to_vec();
    let mut splits = Vec::new();
    for frame in points {
        refresh_starts(&mut current);
        let mut next = Vec::with_capacity(current.len() + 1);
        let mut did_split = false;
        for item in current {
            let clip = &item.clip;
            if clip.start_frame < frame && frame < clip.end_frame() {
                let offset = (((frame - clip.start_frame) as f64) * f64::from(clip.speed)).round() as i64;
                let mid = (clip.in_frame + offset).clamp(clip.in_frame + 1, clip.out_frame - 1);
                let right_id = Uuid::new_v4();
                splits.push((clip.id, right_id));
                did_split = true;
                next.push(WorkingClip {
                    clip: Clip { out_frame: mid, ..clip.clone() },
                    origin: item.origin,
                });
                next.push(WorkingClip {
                    clip: Clip {
                        id: right_id,
                        in_frame: mid,
                        transition_in: None,
                        ..clip.clone()
                    },
                    origin: item.origin,
                });
            } else {
                next.push(item);
            }
        }
        anyhow::ensure!(did_split, "分割点 {frame} 正好落在已有切点上，无需重复分割");
        current = next;
    }
    Ok((current, splits))
}

fn normalize_spans(spans: &[FrameSpan], total: i64) -> anyhow::Result<Vec<(i64, i64)>> {
    let mut sorted: Vec<(i64, i64)> = Vec::with_capacity(spans.len());
    for sp in spans {
        validate_range(sp.start_frame, sp.end_frame, total)?;
        sorted.push((sp.start_frame, sp.end_frame));
    }
    sorted.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(sorted.len());
    for (s, e) in sorted {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }
    Ok(merged)
}

fn cut_working_ranges(
    working: &[WorkingClip],
    ranges: &[FrameSpan],
    keep: bool,
) -> anyhow::Result<(Vec<WorkingClip>, Vec<(Uuid, Uuid)>)> {
    let total = working.last().context("时间线还没有片段")?.clip.end_frame();
    let merged = normalize_spans(ranges, total)?;
    let kept_windows: Vec<(i64, i64)> = if keep {
        merged
    } else {
        let mut windows = Vec::new();
        let mut cursor = 0;
        for (s, e) in merged {
            if cursor < s {
                windows.push((cursor, s));
            }
            cursor = e;
        }
        if cursor < total {
            windows.push((cursor, total));
        }
        windows
    };
    anyhow::ensure!(!kept_windows.is_empty(), "不能删除整条时间线的全部画面");

    let mut result: Vec<WorkingClip> = Vec::new();
    let mut splits = Vec::new();
    let mut used_ids = HashSet::new();

    for (win_start, win_end) in kept_windows {
        for item in working {
            let clip = &item.clip;
            let from = win_start.max(clip.start_frame);
            let to = win_end.min(clip.end_frame());
            if from >= to {
                continue;
            }
            let id = if used_ids.insert(clip.id) {
                clip.id
            } else {
                let fresh = Uuid::new_v4();
                splits.push((clip.id, fresh));
                fresh
            };
            let (in_frame, out_frame) = if (clip.speed - 1.0).abs() < 1e-4 {
                (clip.in_frame + (from - clip.start_frame), clip.in_frame + (to - clip.start_frame))
            } else {
                let s_in = clip.in_frame + (((from - clip.start_frame) as f64) * f64::from(clip.speed)).round() as i64;
                let s_out = clip.in_frame + (((to - clip.start_frame) as f64) * f64::from(clip.speed)).round() as i64;
                let s_in = s_in.clamp(clip.in_frame, clip.out_frame - 1);
                let s_out = s_out.clamp(s_in + 1, clip.out_frame);
                (s_in, s_out)
            };
            result.push(WorkingClip {
                clip: Clip {
                    id,
                    in_frame,
                    out_frame,
                    transition_in: if from == clip.start_frame { clip.transition_in } else { None },
                    ..clip.clone()
                },
                origin: item.origin,
            });
        }
    }
    Ok((result, splits))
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
            && old.speed == new.speed && old.gain_db == new.gain_db && old.transition_in == new.transition_in
        {
            return old.end_frame().min(new.end_frame());
        }
        return new.start_frame;
    }
    after.get(before.len()).map_or(frames, |clip| clip.start_frame)
}

/// Detect quality issues deterministically (caption collisions, PiP covering bottom subtitles) at zero LLM cost.
pub fn check_quality_warnings(revision: &Revision) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut timed: Vec<_> = revision.captions.iter().enumerate().collect();
    timed.sort_by_key(|(_, c)| c.start_frame);
    for (idx, &(i, a)) in timed.iter().enumerate() {
        for &(j, b) in &timed[idx + 1..] {
            if b.start_frame >= a.end_frame { break; }
            if a.position == b.position {
                warnings.push(format!(
                    "字幕 cap{} 与 cap{} 在帧 {}..{} 同一位置重叠",
                    i + 1, j + 1, a.start_frame.max(b.start_frame), a.end_frame.min(b.end_frame)
                ));
                if warnings.len() >= 5 {
                    return warnings;
                }
            }
        }
    }
    for (oi, ov) in revision.overlays.iter().enumerate() {
        if ov.mode == OverlayMode::Pip && ov.y >= 72 {
            let collides = revision.captions.iter().any(|c| {
                c.position == CaptionPosition::Bottom && ov.start_frame < c.end_frame && c.start_frame < ov.end_frame
            });
            if collides {
                warnings.push(format!("画中画 ov{} 位于画面底部 (y={})，可能遮挡底部字幕", oi + 1, ov.y));
            }
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_clip(asset_id: Uuid, start_frame: i64, in_frame: i64, out_frame: i64) -> Clip {
        Clip {
            id: Uuid::new_v4(), asset_id, start_frame, in_frame, out_frame,
            scale: 1.0, focus_x: 50, focus_y: 50, speed: 1.0, gain_db: 0.0, transition_in: None,
        }
    }

    fn mk_working(clips: &[Clip]) -> Vec<WorkingClip> {
        clips.iter().map(|c| WorkingClip { clip: c.clone(), origin: Some(c.id) }).collect()
    }

    #[test]
    fn every_range_preserves_exact_source_frames_and_unique_instances() {
        let asset_id = Uuid::new_v4();
        let original = [mk_clip(asset_id, 0, 10, 14), mk_clip(asset_id, 4, 25, 26), mk_clip(asset_id, 5, 10, 14)];
        let working = mk_working(&original);
        let frames = [10, 11, 12, 13, 25, 10, 11, 12, 13];
        for start in 0..9 {
            for end in start + 1..=9 {
                for keep in [false, true] {
                    if !keep && start == 0 && end == 9 {
                        assert!(cut_working_ranges(&working, &[FrameSpan { start_frame: start, end_frame: end }], keep).is_err());
                        continue;
                    }
                    let (cut, _) = cut_working_ranges(&working, &[FrameSpan { start_frame: start, end_frame: end }], keep).unwrap();
                    let actual = cut.iter().flat_map(|w| w.clip.in_frame..w.clip.out_frame).collect::<Vec<_>>();
                    let expected = frames.iter().enumerate().filter_map(|(index, &frame)| {
                        ((start..end).contains(&(index as i64)) == keep).then_some(frame)
                    }).collect::<Vec<_>>();
                    assert_eq!(actual, expected, "{start}..{end}, keep={keep}");
                    let ids = cut.iter().map(|w| w.clip.id).collect::<HashSet<_>>();
                    assert_eq!(ids.len(), cut.len());
                }
            }
        }
    }

    #[test]
    fn multi_range_remove_and_ripple_syncs_captions_and_overlays() {
        let asset_id = Uuid::new_v4();
        let original = [mk_clip(asset_id, 0, 0, 300)];
        let mut working = mk_working(&original);
        // Remove two pauses in one pass: 50..100 (50f) and 200..230 (30f) -> 220f remaining
        let (cut, _) = cut_working_ranges(
            &working,
            &[
                FrameSpan { start_frame: 200, end_frame: 230 },
                FrameSpan { start_frame: 50, end_frame: 100 },
            ],
            false,
        ).unwrap();
        working = cut;
        let total = refresh_starts(&mut working);
        assert_eq!(total, 220);

        let proj = build_projection(&original, &working);
        let captions = vec![
            Caption {
                id: Uuid::new_v4(), start_frame: 10, end_frame: 40, text: "开头".into(),
                style: CaptionStyle::Subtitle, position: CaptionPosition::Bottom, color: CaptionColor::White, size: 100, highlight: None, transcript_asset: None,
            },
            Caption {
                id: Uuid::new_v4(), start_frame: 60, end_frame: 90, text: "被删废话".into(),
                style: CaptionStyle::Subtitle, position: CaptionPosition::Bottom, color: CaptionColor::White, size: 100, highlight: None, transcript_asset: None,
            },
            Caption {
                id: Uuid::new_v4(), start_frame: 120, end_frame: 160, text: "中段".into(),
                style: CaptionStyle::Subtitle, position: CaptionPosition::Bottom, color: CaptionColor::White, size: 100, highlight: None, transcript_asset: None,
            },
            Caption {
                id: Uuid::new_v4(), start_frame: 240, end_frame: 280, text: "结尾".into(),
                style: CaptionStyle::Subtitle, position: CaptionPosition::Bottom, color: CaptionColor::White, size: 100, highlight: None, transcript_asset: None,
            },
        ];
        let synced = follow_captions(&captions, &proj, total);
        assert_eq!(synced.len(), 3);
        assert_eq!((synced[0].text.as_str(), synced[0].start_frame, synced[0].end_frame), ("开头", 10, 40));
        // Shifted earlier by 50 frames!
        assert_eq!((synced[1].text.as_str(), synced[1].start_frame, synced[1].end_frame), ("中段", 70, 110));
        // Shifted earlier by 50 + 30 = 80 frames!
        assert_eq!((synced[2].text.as_str(), synced[2].start_frame, synced[2].end_frame), ("结尾", 160, 200));

        // Simultaneous overlays on track 1 automatically separate onto track 1 and track 2
        let mut overlays = vec![
            Overlay {
                id: Uuid::new_v4(), track: 1, source: OverlaySource::Asset { id: asset_id, in_frame: 0 },
                start_frame: 10, end_frame: 60, mode: OverlayMode::Pip, x: 70, y: 10, width_pct: 25,
                opacity: 100, fade_frames: 0, scale: 1.0, focus_x: 50, focus_y: 50, speed: 1.0, gain_db: -96.0,
            },
            Overlay {
                id: Uuid::new_v4(), track: 1, source: OverlaySource::Asset { id: asset_id, in_frame: 20 },
                start_frame: 30, end_frame: 80, mode: OverlayMode::Pip, x: 10, y: 10, width_pct: 25,
                opacity: 100, fade_frames: 0, scale: 1.0, focus_x: 50, focus_y: 50, speed: 1.0, gain_db: 0.0,
            },
        ];
        pack_non_colliding_tracks(&mut overlays);
        assert_eq!(overlays[0].track, 1);
        assert_eq!(overlays[1].track, 2);
    }

    #[test]
    fn source_insertion_spans_preserve_old_ranges_and_expand_crossing_intervals() {
        let asset_id = Uuid::new_v4();
        let original = [
            mk_clip(asset_id, 0, 0, 60),
            mk_clip(asset_id, 60, 72, 120),
        ];
        let mut working = mk_working(&original);
        working.insert(
            1,
            WorkingClip {
                clip: mk_clip(asset_id, 60, 60, 72),
                origin: None,
            },
        );
        let total = refresh_starts(&mut working);
        assert_eq!(total, 120);
        assert_eq!(working[0].clip.start_frame, 0);
        assert_eq!(working[1].clip.start_frame, 60);
        assert_eq!(working[2].clip.start_frame, 72);
        // Existing clips keep their source ranges; only inserted clip has no origin.
        assert_eq!((working[0].clip.in_frame, working[0].clip.out_frame), (0, 60));
        assert_eq!((working[2].clip.in_frame, working[2].clip.out_frame), (72, 120));
        assert!(working[1].origin.is_none());

        let spans = build_projection(&original, &working);
        assert_eq!(spans.len(), 2);
        // Old->new forward spans (b = old timeline, a = new timeline).
        assert_eq!(
            (spans[0].b_start, spans[0].b_end, spans[0].a_start, spans[0].a_end),
            (0, 60, 0, 60)
        );
        assert_eq!(
            (spans[1].b_start, spans[1].b_end, spans[1].a_start, spans[1].a_end),
            (60, 108, 72, 120)
        );
        // Reverse containment: each surviving new range maps back to its old span.
        for span in &spans {
            for old_frame in [span.b_start, span.b_end - 1] {
                let new_frame = project_point(&spans, old_frame).expect("surviving frame maps");
                assert!((span.a_start..span.a_end).contains(&new_frame));
                let back = span.b_start + (new_frame - span.a_start);
                assert_eq!(back, old_frame);
            }
        }
        assert_eq!(project_point(&spans, 60), Some(72), "seam maps after insertion");

        // Intervals ending before / starting at / crossing the insertion seam.
        // With an explicit InsertSource, parent-contiguous spans bridge the gap.
        assert_eq!(project_interval(50, 60, &spans, total, true), Some((50, 60, 0)));
        assert_eq!(project_interval(60, 70, &spans, total, true), Some((72, 82, 0)));
        assert_eq!(project_interval(50, 70, &spans, total, true), Some((50, 82, 0)));
        assert_eq!(project_interval(10, 20, &spans, total, true), Some((10, 20, 0)));
        assert_eq!(project_interval(70, 80, &spans, total, true), Some((82, 92, 0)));
        // Without InsertSource (legacy Append+Move gap), the old largest-piece
        // selection is preserved rather than expanding across the gap.
        assert_eq!(project_interval(50, 70, &spans, total, false), Some((72, 82, 10)));
    }

    #[test]
    fn project_point_ratio_mapping_clamps_and_handles_invalid_extreme_spans() {
        // Unequal old/new span lengths (respeeded clip): proportional mapping
        // with half-away-from-zero rounding, matching project_interval.
        let spans = vec![
            SpanMap { b_start: 0, b_end: 100, a_start: 0, a_end: 50 },
            SpanMap { b_start: 100, b_end: 110, a_start: 60, a_end: 61 },
        ];
        assert_eq!(project_point(&spans, 0), Some(0));
        assert_eq!(project_point(&spans, 1), Some(1), "0.5 rounds away from zero");
        assert_eq!(project_point(&spans, 80), Some(40));
        assert_eq!(project_point(&spans, 99), Some(49), "clamped to a_end - 1");
        assert_eq!(project_point(&spans, 109), Some(60), "10:1 span clamps inside a_end");
        assert_eq!(project_point(&spans, 100), Some(60), "seam maps via right span");
        assert_eq!(project_point(&spans, 110), None);

        // Invalid zero-length/negative spans are skipped safely; arithmetic overflow
        // never wraps or leaks outside the result span.
        let invalid = vec![
            SpanMap { b_start: 0, b_end: 0, a_start: 0, a_end: 10 },
            SpanMap { b_start: 0, b_end: 10, a_start: 5, a_end: 5 },
            SpanMap { b_start: 0, b_end: 10, a_start: -5, a_end: -1 },
        ];
        assert_eq!(project_point(&invalid, 0), None);
        let extreme = vec![SpanMap {
            b_start: 0,
            b_end: 2,
            a_start: i64::MAX - 1,
            a_end: i64::MAX,
        }];
        assert_eq!(project_point(&extreme, 1), Some(i64::MAX - 1));
        assert_eq!(project_point(&extreme, 2), None);
        assert_eq!(map_span_offset(-1, 10, 10), None);
        assert_eq!(map_span_offset(0, 0, 10), None);
        assert_eq!(map_span_offset(0, 10, 0), None);
        assert_eq!(map_span_offset(i64::MAX, i64::MAX, i64::MAX), Some(i64::MAX));

        // Invalid spans are skipped in project_interval while valid later spans
        // still project; a ratio-mapped interval stays inside the target span.
        let mixed = vec![
            SpanMap { b_start: 0, b_end: 10, a_start: 5, a_end: 5 },
            SpanMap { b_start: 0, b_end: 100, a_start: 0, a_end: 50 },
        ];
        assert_eq!(project_interval(80, 90, &mixed, 50, true), Some((40, 45, 0)));
    }

    use crate::project::selection_fixture::fixture;
    use serde_json::json;

    #[test]
    fn turn_selection_wire_compat_and_additional_omission() {
        let f = fixture();
        let mut turn: Turn = serde_json::from_value(json!({
            "id": Uuid::new_v4(), "user": "旧", "selection": {
                "asset_id": f.asset_id, "start_frame": 1, "end_frame": 5
            }, "model": "mock", "reply": "", "status": "done", "steps": [],
            "revision": null, "notice": null
        })).unwrap();
        let wire = serde_json::to_value(&turn).unwrap();
        assert!(turn.additional_selections.is_empty() && wire.get("additional_selections").is_none());
        let extra = Selection::Source { asset_id: f.asset_id, start_frame: 10, end_frame: 20 };
        turn.additional_selections = vec![extra];
        let restored: Turn = serde_json::from_value(serde_json::to_value(&turn).unwrap()).unwrap();
        assert_eq!(restored.selections().collect::<Vec<_>>(), turn.selections().collect::<Vec<_>>());
        let empty = serde_json::to_value(Turn::new("新".into(), None, None)).unwrap();
        assert!(empty["selection"].is_null() && empty.get("additional_selections").is_none());
    }

    #[test]
    fn validate_selections_batch_rules_and_history_discussion() {
        let f = fixture();
        let p = &f.project;
        let source = |start_frame, end_frame| Selection::Source { asset_id: f.asset_id, start_frame, end_frame };
        let timeline = |revision_id, clip_id| Selection::Timeline {
            revision_id, start_frame: 0, end_frame: 50, clip_id: Some(clip_id),
        };
        let old = timeline(f.old_id, f.old_clip);
        let current = timeline(f.current_id, f.current_clip);
        let caption = Selection::Caption { revision_id: f.current_id, start_frame: 20, end_frame: 40, caption_id: f.caption_id };
        let overlay = Selection::Overlay { revision_id: f.current_id, start_frame: 10, end_frame: 30, overlay_id: f.overlay_id };
        assert!(p.validate_selections(None, &[]).is_ok());
        assert!(p.validate_selections(Some(source(0, 10)), &[old, current, caption, overlay]).is_ok());
        assert!(p.validate_selections(None, &[source(0, 10)]).unwrap_err().to_string().contains("首个选区"));
        assert!(p.validate_selections(Some(source(0, 10)), &[current, source(0, 10)]).unwrap_err().to_string().contains("重复"));
        let eight: Vec<_> = (0..8i64).map(|i| source(i * 10, i * 10 + 5)).collect();
        assert!(p.validate_selections(Some(eight[0]), &eight[1..]).is_ok());
        let nine: Vec<_> = (0..9i64).map(|i| source(i * 10, i * 10 + 5)).collect();
        assert!(p.validate_selections(Some(nine[0]), &nine[1..]).unwrap_err().to_string().contains("最多"));
        assert!(p.validate_selections(Some(source(0, 10)), &[source(10, 20), source(0, 999)]).is_err());
        let changed = Selection::Caption { revision_id: f.current_id, start_frame: 21, end_frame: 40, caption_id: f.caption_id };
        assert!(p.validate_selections(Some(caption), &[changed]).unwrap_err().to_string().contains("字幕"));
    }

    #[test]
    fn plan_rejects_any_historical_selection_when_modifying() {
        let mut f = fixture();
        f.project.rate = None; // If the history guard is skipped, the missing-rate error surfaces instead.
        let source = Selection::Source { asset_id: f.asset_id, start_frame: 0, end_frame: 10 };
        let timeline = |revision_id, clip_id| Selection::Timeline {
            revision_id, start_frame: 0, end_frame: 50, clip_id: Some(clip_id),
        };
        let current = timeline(f.current_id, f.current_clip);
        let old = timeline(f.old_id, f.old_clip);
        let edit = || Edit {
            expected_revision: Some(f.current_id.to_string()), operations: vec![], mix: None, cue_ops: vec![],
            source_gain_db: None, duck_music: None, canvas: None, overlays: None, overlay_ops: vec![],
            captions: None, caption_ops: vec![],
        };
        for (first, extra) in [(current, old), (old, current), (source, old)] {
            let mut turn = Turn::new("改".into(), Some(first), None);
            turn.additional_selections = vec![extra];
            let error = match plan(&f.project, &turn, edit()) {
                Ok(_) => panic!("historical selection must reject modification"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains("历史版本"), "{error}");
        }
    }
}

#[cfg(test)]
pub(crate) mod selection_fixture {
    use super::Project;
    use uuid::Uuid;

    pub(crate) struct Fixture {
        pub project: Project, pub asset_id: Uuid, pub current_id: Uuid, pub old_id: Uuid,
        pub current_clip: Uuid, pub old_clip: Uuid, pub caption_id: Uuid, pub overlay_id: Uuid,
    }

    pub(crate) fn fixture() -> Fixture {
        let (asset_id, current_id, old_id, current_clip, old_clip, caption_id, overlay_id) =
            (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4(),
             Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let project: Project = serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(), "name": "selections", "created_at": 0, "rate": {"num": 25, "den": 1},
            "assets": [{"id": asset_id, "name": "a", "extension": "mp4", "width": 1280, "height": 720,
                "frames": 200, "has_audio": true, "cuts": [], "samples": []}],
            "revisions": [
                {"id": old_id, "number": 1, "parent": null, "actor": "test", "turn_id": Uuid::new_v4(),
                 "clips": [{"id": old_clip, "asset_id": asset_id, "in_frame": 0, "out_frame": 100, "start_frame": 0}],
                 "rate": {"num": 25, "den": 1}, "width": 1280, "height": 720, "frames": 100, "focus_frame": 0},
                {"id": current_id, "number": 2, "parent": old_id, "actor": "test", "turn_id": Uuid::new_v4(),
                 "clips": [{"id": current_clip, "asset_id": asset_id, "in_frame": 0, "out_frame": 200, "start_frame": 0}],
                 "rate": {"num": 25, "den": 1}, "width": 1280, "height": 720, "frames": 200, "focus_frame": 0,
                 "overlays": [{"id": overlay_id, "source": {"kind": "asset", "id": asset_id}, "start_frame": 10, "end_frame": 30}],
                 "captions": [{"id": caption_id, "start_frame": 20, "end_frame": 40, "text": "字"}]}
            ],
            "current": current_id, "turns": []
        })).expect("selection fixture");
        Fixture { project, asset_id, current_id, old_id, current_clip, old_clip, caption_id, overlay_id }
    }
}
