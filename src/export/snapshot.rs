//! Read-only export snapshots shared by target exporters.
//!
//! T15-A fixed a project, an explicit revision, used materials, source and
//! timeline intervals, sound mix, captions, format information and quality
//! warnings without reading `project.current`.
//!
//! T15-B extends the same immutable snapshot with exact fractional-rate and
//! nonzero-start time mapping, normalized workspace media mappings, missing
//! source detection without proxy fallback, deterministic path collection and
//! per-object delivery statuses (`editable`, `external`, `partial_render`,
//! `undelivered`). Existing T15-A fields remain compatible; new fields carry
//! serde defaults.

use std::{
    collections::BTreeSet,
    path::PathBuf,
};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    project::{
        Asset, CaptionColor, CaptionPosition, CaptionStyle, Overlay, OverlayMode, OverlaySource,
        Project, Revision, Transition,
    },
    store::Workspace,
    time::{Rate, TICKS_PER_SECOND},
};

pub const EXPORT_SNAPSHOT_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_START_TIME_TICKS: i64 = 0;

/// Explicit build options. The default matches T15-A: sequence start at 0 ticks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotOptions {
    #[serde(default)]
    pub start_time_ticks: i64,
}

impl SnapshotOptions {
    pub fn at_start_time_ticks(start_time_ticks: i64) -> Self {
        Self { start_time_ticks }
    }
}

/// Frame interval in source media, left-closed and right-open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceInterval {
    pub in_frame: i64,
    pub out_frame: i64,
}

/// Frame interval on the sequence timeline, left-closed and right-open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineInterval {
    pub start_frame: i64,
    pub end_frame: i64,
}

/// Sequence format and the exact time information supported by the current model.
///
/// Timeline frame numbers are relative to timeline zero; `start_time_ticks` is
/// the absolute tick offset of timeline frame zero. Frame-to-tick and
/// tick-to-frame helpers use integer arithmetic only, so fractional rates such
/// as 30000/1001 never accumulate floating-point rounding drift.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotSequence {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub frames: i64,
    pub last_frame: i64,
    /// Exact sequence duration in seconds, reduced to lowest terms. When
    /// `duration_seconds_exact` is false these fields are the invalid sentinel
    /// `0/0` and must not be treated as a rational time.
    pub duration_seconds_num: i64,
    pub duration_seconds_den: u32,
    /// Whether the rational seconds duration fits the serialized integer fields.
    #[serde(default)]
    pub duration_seconds_exact: bool,
    /// Exact duration when every frame aligns to the shared tick clock.
    pub duration_ticks: Option<i64>,
    pub ticks_per_second: i64,
    /// Absolute tick offset of timeline frame 0. Defaults to 0 (T15-A behavior).
    #[serde(default)]
    pub start_time_ticks: i64,
    /// True only when rate, frame count and sequence duration can all be
    /// represented exactly on the shared integer time base. When false,
    /// time-dependent objects are marked undelivered without fabricated times.
    #[serde(default)]
    pub time_representable: bool,
}

impl SnapshotSequence {
    pub fn rate(&self) -> Rate {
        Rate { num: self.fps_num, den: self.fps_den }
    }

    /// Exact ticks for a nonnegative frame count relative to timeline/material zero.
    pub fn frame_ticks(&self, frame: i64) -> Option<i64> {
        if frame < 0 {
            return None;
        }
        self.rate().ticks(frame).ok()
    }

    /// Alias with an explicit unit name for frame → ticks conversion.
    pub fn frame_to_ticks(&self, frame: i64) -> Option<i64> {
        self.frame_ticks(frame)
    }

    /// Source intervals are 0-based media frames; nonzero sequence start time
    /// never shifts source frame timing.
    pub fn source_frame_ticks(&self, frame: i64) -> Option<i64> {
        self.frame_ticks(frame)
    }

    /// Exact absolute ticks for a timeline frame: `start_time_ticks + frame_ticks`.
    pub fn absolute_frame_ticks(&self, frame: i64) -> Option<i64> {
        self.start_time_ticks.checked_add(self.frame_ticks(frame)?)
    }

    /// Exact inverse of [`Self::absolute_frame_ticks`]. Returns `None` when the
    /// tick value is before the sequence start or is not exactly frame-aligned.
    pub fn absolute_ticks_to_frame(&self, absolute_ticks: i64) -> Option<i64> {
        let delta = absolute_ticks.checked_sub(self.start_time_ticks)?;
        if delta < 0 {
            return None;
        }
        let rate = self.rate();
        if rate.num == 0 || rate.den == 0 {
            return None;
        }
        let numerator = i128::from(delta) * i128::from(rate.num);
        let denominator = i128::from(TICKS_PER_SECOND) * i128::from(rate.den);
        if numerator % denominator != 0 {
            return None;
        }
        i64::try_from(numerator / denominator).ok()
    }

    /// Exact absolute time of a timeline frame as reduced rational seconds.
    pub fn absolute_frame_seconds(&self, frame: i64) -> Option<(i64, i64)> {
        let ticks = i128::from(self.absolute_frame_ticks(frame)?);
        let per_second = i128::from(TICKS_PER_SECOND);
        let divisor = gcd_i128(ticks, per_second);
        let numerator = ticks / divisor;
        let denominator = per_second / divisor;
        Some((numerator.try_into().ok()?, denominator.try_into().ok()?))
    }

    /// Absolute end tick of the sequence (`start_time_ticks + duration`).
    pub fn duration_absolute_ticks(&self) -> Option<i64> {
        if self.duration_ticks.is_some() {
            self.absolute_frame_ticks(self.frames)
        } else {
            None
        }
    }

    /// Absolute ticks for a left-closed/right-open timeline interval.
    pub fn timeline_interval_ticks(&self, interval: TimelineInterval) -> Option<(i64, i64)> {
        Some((
            self.absolute_frame_ticks(interval.start_frame)?,
            self.absolute_frame_ticks(interval.end_frame)?,
        ))
    }

    /// Relative ticks for a left-closed/right-open source interval.
    pub fn source_interval_ticks(&self, interval: SourceInterval) -> Option<(i64, i64)> {
        Some((
            self.source_frame_ticks(interval.in_frame)?,
            self.source_frame_ticks(interval.out_frame)?,
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotMaterialKind {
    Video,
    Image,
    Audio,
}

impl SnapshotMaterialKind {
    fn sort_rank(self) -> u8 {
        match self {
            Self::Video => 0,
            Self::Image => 1,
            Self::Audio => 2,
        }
    }
}

/// Availability of the actual source file used for delivery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotSourceStatus {
    /// Resolved source path is an existing file.
    Available,
    /// A declared `Asset.external_path` is missing. Internal media/proxy/preview
    /// files are never substituted for the declared original.
    MissingExternal,
    /// The workspace-normalized internal file (`media/<id>.<ext>`,
    /// `sounds/<id>.flac` or `artwork/<id>.jpg`) is missing.
    MissingNormalized,
    /// Legacy/unknown state (used only when loading old serialized snapshots).
    #[default]
    Unknown,
}

impl SnapshotSourceStatus {
    pub fn is_available(self) -> bool {
        self == Self::Available
    }
}

/// Per-object delivery state shared by clips, overlays, captions, cues and materials.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotDeliveryStatus {
    /// 可编：source available and properties can be represented natively.
    Editable,
    /// 外置：needs a separate import/style pass outside the native editable object.
    External,
    /// 局部渲染：advanced properties require target adaptation or local pre-render.
    PartialRender,
    /// 未交付：missing source/reference, invalid boundary or inexact timing.
    #[default]
    Undelivered,
}

/// Delivery status plus a stable human-readable reason when not editable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotObjectDelivery {
    pub status: SnapshotDeliveryStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Default for SnapshotObjectDelivery {
    fn default() -> Self {
        Self { status: SnapshotDeliveryStatus::Undelivered, reason: None }
    }
}

impl SnapshotObjectDelivery {
    pub fn editable() -> Self {
        Self { status: SnapshotDeliveryStatus::Editable, reason: None }
    }

    pub fn external(reason: impl Into<String>) -> Self {
        Self { status: SnapshotDeliveryStatus::External, reason: Some(reason.into()) }
    }

    pub fn partial_render(reason: impl Into<String>) -> Self {
        Self { status: SnapshotDeliveryStatus::PartialRender, reason: Some(reason.into()) }
    }

    pub fn undelivered(reason: impl Into<String>) -> Self {
        Self { status: SnapshotDeliveryStatus::Undelivered, reason: Some(reason.into()) }
    }

    pub fn is_editable(&self) -> bool {
        self.status == SnapshotDeliveryStatus::Editable
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotMaterialAudio {
    pub duration_ms: u32,
    pub lufs: Option<f32>,
    pub true_peak_db: Option<f32>,
}

/// A material referenced by the fixed revision, with read-only source mappings.
///
/// `path` keeps the T15-A compatibility semantics for callers but never falls
/// back to a workspace proxy when a declared `external_path` is missing:
/// - `path`: declared external path when present, otherwise normalized path;
/// - `original_path`: logical original (external path or workspace-relative original);
/// - `normalized_path`: internal workspace copy path (may or may not exist);
/// - `resolved_path`: actual usable source file, `None` when missing;
/// - `source_status`/`missing`/`missing_reason`: explicit availability state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotMaterial {
    pub id: Uuid,
    pub kind: SnapshotMaterialKind,
    pub name: String,
    pub path: PathBuf,
    #[serde(default)]
    pub workspace_rel: Option<String>,
    #[serde(default)]
    pub duration_frames: Option<i64>,
    #[serde(default)]
    pub duration_ms: Option<u32>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub has_audio: Option<bool>,
    #[serde(default)]
    pub audio: Option<SnapshotMaterialAudio>,
    #[serde(default)]
    pub original_path: Option<PathBuf>,
    #[serde(default)]
    pub normalized_path: Option<PathBuf>,
    #[serde(default)]
    pub resolved_path: Option<PathBuf>,
    #[serde(default)]
    pub source_status: SnapshotSourceStatus,
    #[serde(default = "default_true")]
    pub missing: bool,
    #[serde(default)]
    pub missing_reason: Option<String>,
    #[serde(default)]
    pub delivery: SnapshotObjectDelivery,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotClip {
    pub clip_id: Uuid,
    pub asset_id: Uuid,
    pub source: SourceInterval,
    pub timeline: TimelineInterval,
    pub duration_frames: i64,
    pub scale: f32,
    pub focus_x: u8,
    pub focus_y: u8,
    pub speed: f32,
    pub gain_db: f32,
    #[serde(default)]
    pub transition_in: Option<Transition>,
    #[serde(default)]
    pub delivery: SnapshotObjectDelivery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotOverlayMode {
    Full,
    PictureInPicture,
    SplitLeft,
    SplitRight,
    SplitTop,
    SplitBottom,
}

impl From<OverlayMode> for SnapshotOverlayMode {
    fn from(mode: OverlayMode) -> Self {
        match mode {
            OverlayMode::Full => Self::Full,
            OverlayMode::Pip => Self::PictureInPicture,
            OverlayMode::SplitLeft => Self::SplitLeft,
            OverlayMode::SplitRight => Self::SplitRight,
            OverlayMode::SplitTop => Self::SplitTop,
            OverlayMode::SplitBottom => Self::SplitBottom,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SnapshotOverlaySource {
    /// The out point is `in_frame + required_source_frames` from the model.
    Asset { asset_id: Uuid, source: SourceInterval },
    Image { artwork_id: Uuid },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotOverlay {
    pub id: Uuid,
    /// 1-based global video track: spine is 1, the first upper overlay is 2.
    pub track: usize,
    pub source: SnapshotOverlaySource,
    pub timeline: TimelineInterval,
    pub duration_frames: i64,
    pub mode: SnapshotOverlayMode,
    pub muted: bool,
    pub gain_db: f32,
    pub x: u8,
    pub y: u8,
    pub width_pct: u8,
    pub opacity: u8,
    pub fade_frames: i64,
    pub scale: f32,
    pub focus_x: u8,
    pub focus_y: u8,
    pub speed: f32,
    #[serde(default)]
    pub delivery: SnapshotObjectDelivery,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotCaption {
    pub id: Uuid,
    pub timeline: TimelineInterval,
    pub text: String,
    pub style: CaptionStyle,
    pub position: CaptionPosition,
    pub color: CaptionColor,
    pub size: u8,
    #[serde(default)]
    pub highlight: Option<String>,
    #[serde(default)]
    pub transcript_asset: Option<Uuid>,
    #[serde(default)]
    pub delivery: SnapshotObjectDelivery,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotCue {
    pub sound_id: Uuid,
    /// Model role in snake_case: `music`, `effect` or `ambience`.
    pub role: String,
    pub at_ms: u32,
    pub in_ms: u32,
    pub sync_ms: u32,
    pub duration_ms: u32,
    pub gain_db: f32,
    pub fade_in_ms: u32,
    pub fade_out_ms: u32,
    /// Exact frame mapping; `None` when any boundary is not an integer frame.
    #[serde(default)]
    pub source_frames: Option<SourceInterval>,
    /// Exact frame mapping; `None` when any boundary is not an integer frame.
    #[serde(default)]
    pub timeline_frames: Option<TimelineInterval>,
    #[serde(default)]
    pub delivery: SnapshotObjectDelivery,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotMix {
    pub source_gain_db: f32,
    pub duck_music: bool,
    pub cues: Vec<SnapshotCue>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotMissingMaterial {
    pub material_id: Uuid,
    pub kind: SnapshotMaterialKind,
    pub path: PathBuf,
    pub reason: String,
}

/// Serializable path collection for delivery bundles. `paths` contains unique,
/// sorted, existing resolved source paths; missing materials are reported
/// separately and never replaced by proxies/previews.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotPathCollection {
    #[serde(default)]
    pub paths: Vec<PathBuf>,
    #[serde(default)]
    pub missing: Vec<SnapshotMissingMaterial>,
}

/// Read-only snapshot bound to one explicit revision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportSnapshot {
    pub schema_version: u32,
    pub project_id: Uuid,
    pub project_name: String,
    pub revision_id: Uuid,
    pub revision_number: usize,
    #[serde(default)]
    pub parent_revision_id: Option<Uuid>,
    pub actor: String,
    pub focus_frame: i64,
    pub sequence: SnapshotSequence,
    pub materials: Vec<SnapshotMaterial>,
    pub clips: Vec<SnapshotClip>,
    pub overlays: Vec<SnapshotOverlay>,
    pub captions: Vec<SnapshotCaption>,
    pub mix: SnapshotMix,
    /// `project::check_quality_warnings(revision)`, preserved verbatim for the fixed revision.
    pub warnings: Vec<String>,
    /// Reference/field/boundary gaps found while building the snapshot.
    pub snapshot_warnings: Vec<String>,
}

impl ExportSnapshot {
    /// Exact absolute ticks for a timeline frame using this snapshot's start time.
    pub fn absolute_ticks_for_frame(&self, frame: i64) -> Option<i64> {
        self.sequence.absolute_frame_ticks(frame)
    }

    /// Exact absolute tick boundaries for a timeline interval.
    pub fn absolute_timeline_ticks(&self, interval: TimelineInterval) -> Option<(i64, i64)> {
        self.sequence.timeline_interval_ticks(interval)
    }

    /// Exact relative tick boundaries for a source interval.
    pub fn source_interval_ticks(&self, interval: SourceInterval) -> Option<(i64, i64)> {
        self.sequence.source_interval_ticks(interval)
    }

    /// Sorted unique resolved material paths; missing sources are excluded.
    pub fn material_paths(&self) -> Vec<PathBuf> {
        collect_material_paths(self)
    }

    /// Serializable collection of available paths and missing material diagnostics.
    pub fn path_collection(&self) -> SnapshotPathCollection {
        let mut paths = BTreeSet::new();
        let mut missing = Vec::new();
        for material in &self.materials {
            if material.source_status.is_available() && !material.missing {
                if let Some(path) = &material.resolved_path {
                    paths.insert(path.clone());
                }
            } else {
                let path = if material.source_status == SnapshotSourceStatus::MissingExternal {
                    material.path.clone()
                } else {
                    material.normalized_path.clone().unwrap_or_else(|| material.path.clone())
                };
                missing.push(SnapshotMissingMaterial {
                    material_id: material.id,
                    kind: material.kind,
                    path,
                    reason: material
                        .missing_reason
                        .clone()
                        .unwrap_or_else(|| "素材源文件不可用".into()),
                });
            }
        }
        SnapshotPathCollection { paths: paths.into_iter().collect(), missing }
    }
}

/// Build a snapshot for an explicit revision. Never consults `project.current`
/// and never writes to the workspace or creates a revision.
pub fn build_export_snapshot(
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
) -> ExportSnapshot {
    build_export_snapshot_with_options(workspace, project, revision, SnapshotOptions::default())
}

/// Build a snapshot with an explicit absolute sequence start time (ticks).
pub fn build_export_snapshot_at(
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
    start_time_ticks: i64,
) -> ExportSnapshot {
    build_export_snapshot_with_options(
        workspace,
        project,
        revision,
        SnapshotOptions::at_start_time_ticks(start_time_ticks),
    )
}

/// Build a snapshot for an explicit revision using explicit options.
pub fn build_export_snapshot_with_options(
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
    options: SnapshotOptions,
) -> ExportSnapshot {
    let mut snapshot_warnings = Vec::new();
    let sequence = snapshot_sequence(revision, options.start_time_ticks, &mut snapshot_warnings);
    let materials = collect_materials(workspace, project, revision, &mut snapshot_warnings);

    let mut clips = Vec::with_capacity(revision.clips.len());
    for clip in &revision.clips {
        clips.push(snapshot_clip(clip, &sequence, &materials, &mut snapshot_warnings));
    }
    let mut overlays = Vec::with_capacity(revision.overlays.len());
    for overlay in &revision.overlays {
        overlays.push(snapshot_overlay(overlay, &sequence, &materials, &mut snapshot_warnings));
    }
    let mut captions = Vec::with_capacity(revision.captions.len());
    for caption in &revision.captions {
        captions.push(snapshot_caption(caption, &sequence, &mut snapshot_warnings));
    }
    let mix = snapshot_mix(revision, &sequence, &materials, &mut snapshot_warnings);
    let warnings = crate::project::check_quality_warnings(revision);

    ExportSnapshot {
        schema_version: EXPORT_SNAPSHOT_SCHEMA_VERSION,
        project_id: project.id,
        project_name: project.name.clone(),
        revision_id: revision.id,
        revision_number: revision.number,
        parent_revision_id: revision.parent,
        actor: revision.actor.clone(),
        focus_frame: revision.focus_frame,
        sequence,
        materials,
        clips,
        overlays,
        captions,
        mix,
        warnings,
        snapshot_warnings,
    }
}

/// Resolve an explicit revision ID from `project.revisions` and build its
/// snapshot. A missing ID is an error; it never falls back to `project.current`.
pub fn build_export_snapshot_for_revision(
    workspace: &Workspace,
    project: &Project,
    revision_id: Uuid,
) -> anyhow::Result<ExportSnapshot> {
    build_export_snapshot_for_revision_with_options(
        workspace,
        project,
        revision_id,
        SnapshotOptions::default(),
    )
}

/// Resolve an explicit revision ID and build its snapshot with an explicit start time.
pub fn build_export_snapshot_for_revision_at(
    workspace: &Workspace,
    project: &Project,
    revision_id: Uuid,
    start_time_ticks: i64,
) -> anyhow::Result<ExportSnapshot> {
    build_export_snapshot_for_revision_with_options(
        workspace,
        project,
        revision_id,
        SnapshotOptions::at_start_time_ticks(start_time_ticks),
    )
}

/// Resolve an explicit revision ID and build its snapshot with explicit options.
pub fn build_export_snapshot_for_revision_with_options(
    workspace: &Workspace,
    project: &Project,
    revision_id: Uuid,
    options: SnapshotOptions,
) -> anyhow::Result<ExportSnapshot> {
    let revision = project
        .revisions
        .iter()
        .find(|revision| revision.id == revision_id)
        .with_context(|| format!("找不到要导出的剪辑版本 {revision_id}"))?;
    Ok(build_export_snapshot_with_options(workspace, project, revision, options))
}

/// Sorted unique resolved paths of available snapshot materials.
pub fn collect_material_paths(snapshot: &ExportSnapshot) -> Vec<PathBuf> {
    snapshot.path_collection().paths
}

/// Missing material diagnostics in deterministic material order.
pub fn collect_missing_materials(snapshot: &ExportSnapshot) -> Vec<SnapshotMissingMaterial> {
    snapshot.path_collection().missing
}

fn snapshot_sequence(
    revision: &Revision,
    start_time_ticks: i64,
    snapshot_warnings: &mut Vec<String>,
) -> SnapshotSequence {
    let rate = revision.rate;
    let valid_rate = rate.num > 0 && rate.den > 0;
    if !valid_rate {
        snapshot_warnings.push(format!(
            "序列帧率无效：{}/{}；毫秒时间不换算为精确帧区间",
            rate.num, rate.den
        ));
    }
    if revision.frames < 0 {
        snapshot_warnings.push(format!(
            "非法序列帧数：帧数为负（{}）；不生成时间线时间映射",
            revision.frames
        ));
    }
    let frame_aligned = valid_rate && rate.ticks(1).ok().is_some();
    if valid_rate && !frame_aligned {
        snapshot_warnings.push(format!(
            "序列帧率 {}/{} 无法对齐到整数时间刻度（单帧 ticks 非整数或超出范围）；依赖绝对时间的对象标记为未交付",
            rate.num, rate.den
        ));
    }
    let duration_ticks = if valid_rate && revision.frames >= 0 {
        rate.ticks(revision.frames).ok()
    } else {
        None
    };

    let mut duration_seconds_exact = false;
    let (duration_seconds_num, duration_seconds_den) = if valid_rate && revision.frames > 0 {
        let numerator = i128::from(revision.frames) * i128::from(rate.den);
        let denominator = i128::from(rate.num);
        let divisor = gcd_i128(numerator, denominator);
        let num = numerator / divisor;
        let den = denominator / divisor;
        match (i64::try_from(num), u32::try_from(den)) {
            (Ok(num), Ok(den)) => {
                duration_seconds_exact = true;
                (num, den)
            }
            _ => {
                snapshot_warnings.push(format!(
                    "序列时长秒数超出可精确表示范围：帧数 {}，帧率 {}/{}；不生成近似有理数，依赖绝对时间的对象标记为未交付",
                    revision.frames, rate.num, rate.den
                ));
                (0, 0)
            }
        }
    } else if valid_rate && revision.frames == 0 {
        duration_seconds_exact = true;
        (0, 1)
    } else {
        (0, 0)
    };

    if valid_rate && revision.frames >= 0 && frame_aligned && duration_ticks.is_none() {
        snapshot_warnings.push(format!(
            "序列绝对时长超出 tick 可表示范围：帧数 {}，帧率 {}/{}；依赖绝对时间的对象标记为未交付",
            revision.frames, rate.num, rate.den
        ));
    }
    let absolute_end_representable = duration_ticks
        .is_some_and(|duration| start_time_ticks.checked_add(duration).is_some());
    if valid_rate
        && revision.frames >= 0
        && frame_aligned
        && duration_ticks.is_some()
        && !absolute_end_representable
    {
        snapshot_warnings.push(format!(
            "序列起始时间与时长相加超出 tick 可表示范围：start_time_ticks={start_time_ticks}，帧数 {}；依赖绝对时间的对象标记为未交付",
            revision.frames
        ));
    }
    let time_representable = valid_rate
        && revision.frames >= 0
        && frame_aligned
        && duration_seconds_exact
        && duration_ticks.is_some()
        && absolute_end_representable;

    SnapshotSequence {
        width: revision.width,
        height: revision.height,
        fps_num: rate.num,
        fps_den: rate.den,
        frames: revision.frames,
        last_frame: revision.frames.saturating_sub(1),
        duration_seconds_num,
        duration_seconds_den,
        duration_seconds_exact,
        duration_ticks,
        ticks_per_second: TICKS_PER_SECOND,
        start_time_ticks,
        time_representable,
    }
}

fn sequence_time_blocker(sequence: &SnapshotSequence) -> Option<SnapshotObjectDelivery> {
    if sequence.time_representable {
        return None;
    }
    let reason = if sequence.fps_num == 0 || sequence.fps_den == 0 {
        format!("序列帧率无效：{}/{}", sequence.fps_num, sequence.fps_den)
    } else if sequence.frames < 0 {
        format!("非法序列帧数：{}", sequence.frames)
    } else if sequence.frame_ticks(1).is_none() {
        format!(
            "序列帧率 {}/{} 无法对齐到整数时间刻度",
            sequence.fps_num, sequence.fps_den
        )
    } else if !sequence.duration_seconds_exact {
        format!("序列时长秒数无法精确表示（帧数 {}）", sequence.frames)
    } else {
        format!("序列绝对时长超出 tick 可表示范围（帧数 {}）", sequence.frames)
    };
    Some(SnapshotObjectDelivery::undelivered(reason))
}

fn gcd_i128(mut a: i128, mut b: i128) -> i128 {
    a = a.abs();
    b = b.abs();
    while b != 0 {
        let rest = a % b;
        a = b;
        b = rest;
    }
    if a == 0 { 1 } else { a }
}

fn workspace_original_path(project: &Project, workspace_rel: &Option<String>) -> Option<PathBuf> {
    let dir = project.workspace_dir.as_ref()?;
    let rel = workspace_rel.as_ref()?;
    Some(dir.join(rel))
}

struct MaterialPathState {
    path: PathBuf,
    original_path: Option<PathBuf>,
    normalized_path: PathBuf,
    resolved_path: Option<PathBuf>,
    source_status: SnapshotSourceStatus,
    missing_reason: Option<String>,
}

fn resolve_asset_source(workspace: &Workspace, project: &Project, asset: &Asset) -> MaterialPathState {
    let normalized_path = workspace.dir.join("media").join(format!("{}.{}", asset.id, asset.extension));
    let original_path = asset
        .external_path
        .clone()
        .or_else(|| workspace_original_path(project, &asset.workspace_rel));
    let (resolved_path, source_status, missing_reason) = if let Some(external) = &asset.external_path {
        if !external.is_absolute() {
            (
                None,
                SnapshotSourceStatus::MissingExternal,
                Some(format!(
                    "声明的 external_path 是相对路径（relative_path）：{}；要求绝对路径，不按进程当前目录解析",
                    external.display()
                )),
            )
        } else if external.is_file() {
            (Some(external.clone()), SnapshotSourceStatus::Available, None)
        } else {
            (
                None,
                SnapshotSourceStatus::MissingExternal,
                Some(format!(
                    "声明的原始/外部文件缺失：{}（不采用规范化副本、代理或预览文件回退）",
                    external.display()
                )),
            )
        }
    } else if normalized_path.is_file() {
        (Some(normalized_path.clone()), SnapshotSourceStatus::Available, None)
    } else {
        (
            None,
            SnapshotSourceStatus::MissingNormalized,
            Some(format!("规范化素材文件缺失：{}", normalized_path.display())),
        )
    };
    MaterialPathState {
        path: asset.external_path.clone().unwrap_or_else(|| normalized_path.clone()),
        original_path,
        normalized_path,
        resolved_path,
        source_status,
        missing_reason,
    }
}

fn resolve_normalized_source(
    project: &Project,
    normalized_path: PathBuf,
    workspace_rel: &Option<String>,
    missing_label: &str,
) -> MaterialPathState {
    let original_path = workspace_original_path(project, workspace_rel);
    let (resolved_path, source_status, missing_reason) = if normalized_path.is_file() {
        (Some(normalized_path.clone()), SnapshotSourceStatus::Available, None)
    } else {
        (
            None,
            SnapshotSourceStatus::MissingNormalized,
            Some(format!("{missing_label}：{}", normalized_path.display())),
        )
    };
    MaterialPathState {
        path: normalized_path.clone(),
        original_path,
        normalized_path,
        resolved_path,
        source_status,
        missing_reason,
    }
}

fn material_delivery(state: &MaterialPathState) -> SnapshotObjectDelivery {
    if state.source_status.is_available() {
        SnapshotObjectDelivery::editable()
    } else {
        SnapshotObjectDelivery::undelivered(
            state
                .missing_reason
                .clone()
                .unwrap_or_else(|| "素材源文件不可用".into()),
        )
    }
}

fn collect_materials(
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
    snapshot_warnings: &mut Vec<String>,
) -> Vec<SnapshotMaterial> {
    let mut asset_ids = BTreeSet::new();
    for clip in &revision.clips {
        if project.asset(clip.asset_id).is_ok() {
            asset_ids.insert(clip.asset_id);
        } else {
            snapshot_warnings.push(format!(
                "片段 {} 引用的素材 {} 不在项目中",
                clip.id, clip.asset_id
            ));
        }
    }

    let mut artwork_ids = BTreeSet::new();
    for overlay in &revision.overlays {
        match &overlay.source {
            OverlaySource::Asset { id, .. } => {
                if project.asset(*id).is_ok() {
                    asset_ids.insert(*id);
                } else {
                    snapshot_warnings.push(format!(
                        "叠画 {} 引用的素材 {} 不在项目中",
                        overlay.id, id
                    ));
                }
            }
            OverlaySource::Image { id } => {
                if project.artwork.iter().any(|artwork| artwork.id == *id) {
                    artwork_ids.insert(*id);
                } else {
                    snapshot_warnings.push(format!(
                        "叠画 {} 引用的图片素材 {} 不在项目中",
                        overlay.id, id
                    ));
                }
            }
        }
    }

    let mut sound_ids = BTreeSet::new();
    for (index, cue) in revision.mix.cues.iter().enumerate() {
        if project.sound(cue.sound_id).is_ok() {
            sound_ids.insert(cue.sound_id);
        } else {
            snapshot_warnings.push(format!(
                "声音 cue {} 引用的声音素材 {} 不在项目中",
                index + 1,
                cue.sound_id
            ));
        }
    }
    for (index, caption) in revision.captions.iter().enumerate() {
        if let Some(asset_id) = caption.transcript_asset
            && project.asset(asset_id).is_err()
        {
            snapshot_warnings.push(format!(
                "字幕 cap{} 的转写来源素材 {} 不在项目中",
                index + 1,
                asset_id
            ));
        }
    }

    let mut materials = Vec::with_capacity(asset_ids.len() + artwork_ids.len() + sound_ids.len());
    for id in asset_ids {
        let asset = project.asset(id).expect("checked above");
        materials.push(video_material(workspace, project, asset));
    }
    for id in artwork_ids {
        let artwork = project
            .artwork
            .iter()
            .find(|artwork| artwork.id == id)
            .expect("checked above");
        let normalized = workspace.dir.join("artwork").join(format!("{}.jpg", artwork.id));
        let state = resolve_normalized_source(
            project,
            normalized,
            &artwork.workspace_rel,
            "规范化图片文件缺失",
        );
        let missing = !state.source_status.is_available();
        let delivery = material_delivery(&state);
        materials.push(SnapshotMaterial {
            id: artwork.id,
            kind: SnapshotMaterialKind::Image,
            name: artwork.name.clone(),
            path: state.path,
            workspace_rel: artwork.workspace_rel.clone(),
            duration_frames: None,
            duration_ms: None,
            width: Some(artwork.width),
            height: Some(artwork.height),
            has_audio: Some(false),
            audio: None,
            original_path: state.original_path,
            normalized_path: Some(state.normalized_path),
            resolved_path: state.resolved_path,
            source_status: state.source_status,
            missing,
            missing_reason: state.missing_reason,
            delivery,
        });
    }
    for id in sound_ids {
        let sound = project.sound(id).expect("checked above");
        let duration_ms = sound.analysis.duration_ms;
        let normalized = workspace.sound_path(sound.id);
        let state = resolve_normalized_source(
            project,
            normalized,
            &sound.workspace_rel,
            "规范化声音文件缺失",
        );
        let missing = !state.source_status.is_available();
        let delivery = material_delivery(&state);
        materials.push(SnapshotMaterial {
            id: sound.id,
            kind: SnapshotMaterialKind::Audio,
            name: sound.name.clone(),
            path: state.path,
            workspace_rel: sound.workspace_rel.clone(),
            duration_frames: None,
            duration_ms: Some(duration_ms),
            width: None,
            height: None,
            has_audio: Some(true),
            audio: Some(SnapshotMaterialAudio {
                duration_ms,
                lufs: sound.analysis.lufs,
                true_peak_db: sound.analysis.true_peak_db,
            }),
            original_path: state.original_path,
            normalized_path: Some(state.normalized_path),
            resolved_path: state.resolved_path,
            source_status: state.source_status,
            missing,
            missing_reason: state.missing_reason,
            delivery,
        });
    }

    materials.sort_by(|left, right| {
        left.kind
            .sort_rank()
            .cmp(&right.kind.sort_rank())
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.id.cmp(&right.id))
    });

    // Declared missing sources are always warned. Undeclared internal paths are
    // still marked missing/undelivered on the material and its objects; the
    // synthetic T15-A fixture has no files and no declared source, so it keeps
    // its historically empty snapshot_warnings while reporting truthful status.
    for material in &materials {
        if !material.missing {
            continue;
        }
        let declared = material.workspace_rel.is_some() || project.workspace_dir.is_some();
        let should_warn = match material.source_status {
            SnapshotSourceStatus::MissingExternal => true,
            SnapshotSourceStatus::MissingNormalized => declared,
            SnapshotSourceStatus::Available | SnapshotSourceStatus::Unknown => false,
        };
        if should_warn {
            let detail = material
                .missing_reason
                .clone()
                .unwrap_or_else(|| "源文件缺失".into());
            snapshot_warnings.push(format!(
                "素材「{}」({})：{}",
                material.name, material.id, detail
            ));
        }
    }
    materials
}

fn video_material(workspace: &Workspace, project: &Project, asset: &Asset) -> SnapshotMaterial {
    let state = resolve_asset_source(workspace, project, asset);
    let missing = !state.source_status.is_available();
    let delivery = material_delivery(&state);
    SnapshotMaterial {
        id: asset.id,
        kind: SnapshotMaterialKind::Video,
        name: asset.name.clone(),
        path: state.path,
        workspace_rel: asset.workspace_rel.clone(),
        duration_frames: Some(asset.frames),
        duration_ms: None,
        width: Some(asset.width),
        height: Some(asset.height),
        has_audio: Some(asset.has_audio),
        audio: None,
        original_path: state.original_path,
        normalized_path: Some(state.normalized_path),
        resolved_path: state.resolved_path,
        source_status: state.source_status,
        missing,
        missing_reason: state.missing_reason,
        delivery,
    }
}

fn find_material<'a>(
    materials: &'a [SnapshotMaterial],
    id: Uuid,
    kind: SnapshotMaterialKind,
) -> Option<&'a SnapshotMaterial> {
    materials.iter().find(|material| material.id == id && material.kind == kind)
}

fn source_delivery_blocker(
    materials: &[SnapshotMaterial],
    id: Uuid,
    kind: SnapshotMaterialKind,
    label: &str,
) -> Option<SnapshotObjectDelivery> {
    match find_material(materials, id, kind) {
        Some(material)
            if material.source_status.is_available()
                && !material.missing
                && material.resolved_path.is_some() =>
        {
            None
        }
        Some(material) => Some(SnapshotObjectDelivery::undelivered(
            material
                .missing_reason
                .clone()
                .unwrap_or_else(|| format!("{label} 的素材源文件不可用：{id}")),
        )),
        None => Some(SnapshotObjectDelivery::undelivered(format!(
            "{label} 引用的素材 {id} 不存在或不在本次快照中"
        ))),
    }
}

fn invalid_timeline_reason(
    interval: TimelineInterval,
    sequence: &SnapshotSequence,
    label: &str,
) -> Option<String> {
    if sequence.frames < 0 {
        return None;
    }
    if interval.start_frame < 0
        || interval.end_frame <= interval.start_frame
        || interval.end_frame > sequence.frames
    {
        Some(format!(
            "{label} 的时间线区间 {}..{} 无效或超出序列范围 0..{}",
            interval.start_frame, interval.end_frame, sequence.frames
        ))
    } else {
        None
    }
}

fn invalid_source_reason(
    interval: SourceInterval,
    material: &SnapshotMaterial,
    label: &str,
) -> Option<String> {
    let out_of_material = material
        .duration_frames
        .is_some_and(|frames| interval.out_frame > frames);
    if interval.in_frame < 0 || interval.out_frame <= interval.in_frame || out_of_material {
        Some(match material.duration_frames {
            Some(frames) => format!(
                "{label} 的源区间 {}..{} 无效或超出素材长度 {} 帧",
                interval.in_frame, interval.out_frame, frames
            ),
            None => format!(
                "{label} 的源区间 {}..{} 无效",
                interval.in_frame, interval.out_frame
            ),
        })
    } else {
        None
    }
}

fn apply_undelivered_if_editable(
    delivery: &mut SnapshotObjectDelivery,
    reason: String,
    snapshot_warnings: &mut Vec<String>,
) {
    snapshot_warnings.push(format!("{reason}；区间保持原值不截断"));
    if delivery.is_editable() {
        *delivery = SnapshotObjectDelivery::undelivered(reason);
    }
}

fn mark_undelivered(
    delivery: &mut SnapshotObjectDelivery,
    reason: String,
    snapshot_warnings: &mut Vec<String>,
) {
    snapshot_warnings.push(reason.clone());
    if delivery.is_editable() {
        *delivery = SnapshotObjectDelivery::undelivered(reason);
    }
}

fn valid_positive_f32(value: f32) -> bool {
    value.is_finite() && value > 0.0
}

fn safe_scaled_frames(value: f64) -> Option<i64> {
    if !value.is_finite() {
        return None;
    }
    let rounded = value.round();
    // `i64::MAX as f64` rounds up to 2^63; reject it so the cast stays exact.
    if !rounded.is_finite() || rounded >= i64::MAX as f64 {
        return None;
    }
    if rounded < 1.0 { Some(1) } else { Some(rounded as i64) }
}

fn clip_duration_frames(source_frames: i64, speed: f32) -> Option<i64> {
    if source_frames <= 0 || !valid_positive_f32(speed) {
        return None;
    }
    if (speed - 1.0).abs() < 1e-4 {
        return Some(source_frames);
    }
    safe_scaled_frames(source_frames as f64 / f64::from(speed))
}

fn overlay_required_source_frames(duration_frames: i64, speed: f32) -> Option<i64> {
    if duration_frames <= 0 || !valid_positive_f32(speed) {
        return None;
    }
    if (speed - 1.0).abs() < 1e-4 {
        return Some(duration_frames);
    }
    safe_scaled_frames(duration_frames as f64 * f64::from(speed))
}

fn snapshot_clip(
    clip: &crate::project::Clip,
    sequence: &SnapshotSequence,
    materials: &[SnapshotMaterial],
    snapshot_warnings: &mut Vec<String>,
) -> SnapshotClip {
    let source = SourceInterval { in_frame: clip.in_frame, out_frame: clip.out_frame };
    let label = format!("片段 {}", clip.id);
    let material = find_material(materials, clip.asset_id, SnapshotMaterialKind::Video);
    let mut delivery = source_delivery_blocker(
        materials,
        clip.asset_id,
        SnapshotMaterialKind::Video,
        &label,
    )
    .or_else(|| sequence_time_blocker(sequence))
    .unwrap_or_else(SnapshotObjectDelivery::editable);

    let source_frames = clip.out_frame.checked_sub(clip.in_frame).filter(|&frames| frames > 0);
    let speed_valid = valid_positive_f32(clip.speed);
    let scale_valid = valid_positive_f32(clip.scale);
    if !speed_valid {
        mark_undelivered(
            &mut delivery,
            format!("{label} 的速度无效：{}；标记为未交付", clip.speed),
            snapshot_warnings,
        );
    }
    if !scale_valid {
        mark_undelivered(
            &mut delivery,
            format!("{label} 的缩放无效：{}；标记为未交付", clip.scale),
            snapshot_warnings,
        );
    }

    let mut duration_frames = 0i64;
    let mut end_frame = clip.start_frame;
    let mut time_computed = false;
    match source_frames {
        None => mark_undelivered(
            &mut delivery,
            format!(
                "{label} 的源区间 {}..{} 无效或源长度溢出；标记为未交付",
                clip.in_frame, clip.out_frame
            ),
            snapshot_warnings,
        ),
        Some(source_frames) if speed_valid => match clip_duration_frames(source_frames, clip.speed) {
            Some(duration) => match clip.start_frame.checked_add(duration) {
                Some(end) => {
                    duration_frames = duration;
                    end_frame = end;
                    time_computed = true;
                }
                None => mark_undelivered(
                    &mut delivery,
                    format!(
                        "{label} 的时间线结束帧溢出（start_frame={}, duration_frames={}）；不伪造正常区间，标记为未交付",
                        clip.start_frame, duration
                    ),
                    snapshot_warnings,
                ),
            },
            None => mark_undelivered(
                &mut delivery,
                format!(
                    "{label} 的时长计算溢出或无效（source_frames={}, speed={}）；不伪造正常区间，标记为未交付",
                    source_frames, clip.speed
                ),
                snapshot_warnings,
            ),
        },
        Some(_) => {}
    }
    let timeline = TimelineInterval { start_frame: clip.start_frame, end_frame };

    if time_computed
        && let Some(reason) = invalid_timeline_reason(timeline, sequence, &label)
    {
        apply_undelivered_if_editable(&mut delivery, reason, snapshot_warnings);
    }
    if source_frames.is_some()
        && let Some(material) = material
        && let Some(reason) = invalid_source_reason(source, material, &label)
    {
        apply_undelivered_if_editable(&mut delivery, reason, snapshot_warnings);
    }

    if delivery.is_editable() && source_frames.is_some() && time_computed {
        let mut advanced = Vec::new();
        if (clip.speed - 1.0).abs() >= 1e-4 {
            advanced.push(format!("变速 {}", clip.speed));
        }
        if clip.transition_in.is_some() {
            advanced.push("转场".to_owned());
        }
        if clip.focus_x != 50 || clip.focus_y != 50 {
            advanced.push("焦点裁切".to_owned());
        }
        if !advanced.is_empty() {
            delivery = SnapshotObjectDelivery::partial_render(format!(
                "{label} 的{}需目标适配或局部渲染",
                advanced.join("、")
            ));
        }
    }

    SnapshotClip {
        clip_id: clip.id,
        asset_id: clip.asset_id,
        source,
        timeline,
        duration_frames,
        scale: clip.scale,
        focus_x: clip.focus_x,
        focus_y: clip.focus_y,
        speed: clip.speed,
        gain_db: clip.gain_db,
        transition_in: clip.transition_in,
        delivery,
    }
}

fn snapshot_overlay(
    overlay: &Overlay,
    sequence: &SnapshotSequence,
    materials: &[SnapshotMaterial],
    snapshot_warnings: &mut Vec<String>,
) -> SnapshotOverlay {
    let timeline = TimelineInterval { start_frame: overlay.start_frame, end_frame: overlay.end_frame };
    let label = format!("叠画 {}", overlay.id);
    let (material_id, material_kind) = match &overlay.source {
        OverlaySource::Asset { id, .. } => (*id, SnapshotMaterialKind::Video),
        OverlaySource::Image { id } => (*id, SnapshotMaterialKind::Image),
    };
    let material = find_material(materials, material_id, material_kind);
    let mut delivery = source_delivery_blocker(materials, material_id, material_kind, &label)
        .or_else(|| sequence_time_blocker(sequence))
        .unwrap_or_else(SnapshotObjectDelivery::editable);

    let speed_valid = valid_positive_f32(overlay.speed);
    let scale_valid = valid_positive_f32(overlay.scale);
    if !speed_valid {
        mark_undelivered(
            &mut delivery,
            format!("{label} 的速度无效：{}；标记为未交付", overlay.speed),
            snapshot_warnings,
        );
    }
    if !scale_valid {
        mark_undelivered(
            &mut delivery,
            format!("{label} 的缩放无效：{}；标记为未交付", overlay.scale),
            snapshot_warnings,
        );
    }
    let duration = overlay.end_frame.checked_sub(overlay.start_frame).filter(|&duration| duration > 0);
    if duration.is_none() {
        let reason = if overlay.end_frame <= overlay.start_frame {
            format!(
                "{label} 的时间线区间 {}..{} 无效（结束帧不大于起始帧）；不伪造正常区间，标记为未交付",
                overlay.start_frame, overlay.end_frame
            )
        } else {
            format!(
                "{label} 的时间线持续时间溢出（start_frame={}, end_frame={}）；不伪造正常区间，标记为未交付",
                overlay.start_frame, overlay.end_frame
            )
        };
        mark_undelivered(&mut delivery, reason, snapshot_warnings);
    }

    let (source, checked_source_interval) = match &overlay.source {
        OverlaySource::Asset { id, in_frame } => {
            let checked = match (duration, speed_valid) {
                (Some(duration), true) => match overlay_required_source_frames(duration, overlay.speed) {
                    Some(required) => match in_frame.checked_add(required) {
                        Some(out_frame) => Some(SourceInterval { in_frame: *in_frame, out_frame }),
                        None => {
                            mark_undelivered(
                                &mut delivery,
                                format!(
                                    "{label} 的源结束帧溢出（in_frame={}, required_source_frames={}）；不伪造正常区间，标记为未交付",
                                    in_frame, required
                                ),
                                snapshot_warnings,
                            );
                            None
                        }
                    },
                    None => {
                        mark_undelivered(
                            &mut delivery,
                            format!(
                                "{label} 的源长度计算溢出或无效（duration_frames={}, speed={}）；不伪造正常区间，标记为未交付",
                                duration, overlay.speed
                            ),
                            snapshot_warnings,
                        );
                        None
                    }
                },
                _ => None,
            };
            let interval = checked.unwrap_or(SourceInterval {
                in_frame: *in_frame,
                out_frame: *in_frame,
            });
            (
                SnapshotOverlaySource::Asset { asset_id: *id, source: interval },
                checked,
            )
        }
        OverlaySource::Image { id } => (
            SnapshotOverlaySource::Image { artwork_id: *id },
            None,
        ),
    };

    if duration.is_some()
        && let Some(reason) = invalid_timeline_reason(timeline, sequence, &label)
    {
        apply_undelivered_if_editable(&mut delivery, reason, snapshot_warnings);
    }
    if let (Some(interval), Some(material)) = (checked_source_interval, material)
        && let Some(reason) = invalid_source_reason(interval, material, &label)
    {
        apply_undelivered_if_editable(&mut delivery, reason, snapshot_warnings);
    }

    if delivery.is_editable() && duration.is_some() {
        let mut advanced = Vec::new();
        if (overlay.speed - 1.0).abs() >= 1e-4 {
            advanced.push("变速");
        }
        if overlay.opacity < 100 {
            advanced.push("透明度");
        }
        if overlay.fade_frames > 0 {
            advanced.push("淡化");
        }
        if (overlay.scale - 1.0).abs() >= 1e-4 {
            advanced.push("缩放");
        }
        if overlay.focus_x != 50 || overlay.focus_y != 50 {
            advanced.push("焦点裁切");
        }
        if !advanced.is_empty() {
            delivery = SnapshotObjectDelivery::partial_render(format!(
                "{label} 的{}需目标适配或局部渲染",
                advanced.join("、")
            ));
        }
    }

    SnapshotOverlay {
        id: overlay.id,
        track: overlay.track.saturating_add(1),
        source,
        timeline,
        duration_frames: duration.unwrap_or(0),
        mode: overlay.mode.into(),
        muted: overlay.gain_db <= -95.9,
        gain_db: overlay.gain_db,
        x: overlay.x,
        y: overlay.y,
        width_pct: overlay.width_pct,
        opacity: overlay.opacity,
        fade_frames: overlay.fade_frames,
        scale: overlay.scale,
        focus_x: overlay.focus_x,
        focus_y: overlay.focus_y,
        speed: overlay.speed,
        delivery,
    }
}

fn snapshot_caption(
    caption: &crate::project::Caption,
    sequence: &SnapshotSequence,
    snapshot_warnings: &mut Vec<String>,
) -> SnapshotCaption {
    let timeline = TimelineInterval { start_frame: caption.start_frame, end_frame: caption.end_frame };
    let mut delivery = sequence_time_blocker(sequence).unwrap_or_else(SnapshotObjectDelivery::editable);
    if let Some(reason) =
        invalid_timeline_reason(timeline, sequence, &format!("字幕 cap{}", caption.id))
    {
        apply_undelivered_if_editable(&mut delivery, reason, snapshot_warnings);
    }
    if delivery.is_editable() && caption.highlight.is_some() {
        delivery = SnapshotObjectDelivery::external(format!(
            "字幕 {} 含高亮片段，需目标另行设置样式或另行导入",
            caption.id
        ));
    }
    SnapshotCaption {
        id: caption.id,
        timeline,
        text: caption.text.clone(),
        style: caption.style,
        position: caption.position,
        color: caption.color,
        size: caption.size,
        highlight: caption.highlight.clone(),
        transcript_asset: caption.transcript_asset,
        delivery,
    }
}

fn snapshot_mix(
    revision: &Revision,
    sequence: &SnapshotSequence,
    materials: &[SnapshotMaterial],
    snapshot_warnings: &mut Vec<String>,
) -> SnapshotMix {
    let rate = revision.rate;
    let mut cues = Vec::with_capacity(revision.mix.cues.len());
    for (index, cue) in revision.mix.cues.iter().enumerate() {
        let source_frames = exact_interval(
            ms_to_frames_exact(rate, u64::from(cue.in_ms)),
            ms_to_frames_exact(rate, u64::from(cue.in_ms) + u64::from(cue.duration_ms)),
        )
        .map(|(in_frame, out_frame)| SourceInterval { in_frame, out_frame });
        let timeline_frames = exact_interval(
            ms_to_frames_exact(rate, u64::from(cue.at_ms)),
            ms_to_frames_exact(rate, u64::from(cue.at_ms) + u64::from(cue.duration_ms)),
        )
        .map(|(start_frame, end_frame)| TimelineInterval { start_frame, end_frame });

        if source_frames.is_none() || timeline_frames.is_none() {
            snapshot_warnings.push(format!(
                "声音 cue {} 的毫秒时间无法在帧率 {}/{} 下精确换算为整数帧，对应帧区间留空",
                index + 1,
                rate.num,
                rate.den
            ));
        }

        let label = format!("声音 cue {}", index + 1);
        let mut delivery = source_delivery_blocker(
            materials,
            cue.sound_id,
            SnapshotMaterialKind::Audio,
            &label,
        )
        .or_else(|| sequence_time_blocker(sequence))
        .unwrap_or_else(SnapshotObjectDelivery::editable);

        if cue.duration_ms == 0 {
            let reason = format!("{label} 时长为 0；不生成有效区间，标记为未交付");
            snapshot_warnings.push(reason);
            if delivery.is_editable() {
                delivery = SnapshotObjectDelivery::undelivered("声音 cue 时长为 0");
            }
        } else {
            let mut boundary_reasons = Vec::new();
            if sequence.frames >= 0
                && let Some(interval) = timeline_frames
                && (interval.start_frame < 0
                    || interval.end_frame <= interval.start_frame
                    || interval.end_frame > sequence.frames)
            {
                let reason = format!(
                    "{} 的时间线帧区间 {}..{} 无效或超出序列范围 0..{}",
                    label, interval.start_frame, interval.end_frame, sequence.frames
                );
                snapshot_warnings.push(format!("{reason}；不截断区间"));
                boundary_reasons.push(reason);
            }
            if let (Some(interval), Some(duration_ms)) = (
                source_frames,
                find_material(materials, cue.sound_id, SnapshotMaterialKind::Audio)
                    .and_then(|material| material.duration_ms),
            ) {
                let end_ms = u64::from(cue.in_ms) + u64::from(cue.duration_ms);
                if interval.in_frame < 0
                    || interval.out_frame <= interval.in_frame
                    || end_ms > u64::from(duration_ms)
                {
                    let reason = format!(
                        "{} 的源区间 {}..{} 超出声音素材长度 {}ms（in_ms={}+duration_ms={}）",
                        label,
                        interval.in_frame,
                        interval.out_frame,
                        duration_ms,
                        cue.in_ms,
                        cue.duration_ms
                    );
                    snapshot_warnings.push(format!("{reason}；不截断区间"));
                    boundary_reasons.push(reason);
                }
            }

            if delivery.is_editable() {
                if source_frames.is_none() || timeline_frames.is_none() {
                    delivery = SnapshotObjectDelivery::undelivered("毫秒时间不能精确换算为整数帧");
                } else if let Some(reason) = boundary_reasons.into_iter().next() {
                    delivery = SnapshotObjectDelivery::undelivered(reason);
                }
            }
        }

        cues.push(SnapshotCue {
            sound_id: cue.sound_id,
            role: cue_role(&cue.role),
            at_ms: cue.at_ms,
            in_ms: cue.in_ms,
            sync_ms: cue.sync_ms,
            duration_ms: cue.duration_ms,
            gain_db: cue.gain_db,
            fade_in_ms: cue.fade_in_ms,
            fade_out_ms: cue.fade_out_ms,
            source_frames,
            timeline_frames,
            delivery,
        });
    }

    SnapshotMix {
        source_gain_db: revision.mix.source_gain_db,
        duck_music: revision.mix.duck_music,
        cues,
    }
}

fn exact_interval(start: Option<i64>, end: Option<i64>) -> Option<(i64, i64)> {
    Some((start?, end?))
}

fn ms_to_frames_exact(rate: Rate, milliseconds: u64) -> Option<i64> {
    if rate.num == 0 || rate.den == 0 {
        return None;
    }
    let numerator = i128::from(milliseconds) * i128::from(rate.num);
    let denominator = 1000i128 * i128::from(rate.den);
    if numerator % denominator != 0 {
        return None;
    }
    i64::try_from(numerator / denominator).ok()
}

fn cue_role(role: &impl Serialize) -> String {
    serde_json::to_value(role)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}
