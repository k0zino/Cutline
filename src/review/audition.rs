//! C05：同一接缝的剪前（A）与剪后（B）约 6 秒试听生成、缓存与核验。
//!
//! 每次试听都绑定固定父/子版本 UUID、接缝几何、混音与相邻内容指纹；A/B
//! 各截取接缝两侧约 3 秒（共约 6 秒），首尾不足时按真实时间线边界截短，
//! 不填充静音、不伪造声轨。音频使用真实 FFmpeg 从该版本可播放预览的
//! 最终混音音轨裁切并完整解码验证；缓存目录为工作区内部
//! `review/auditions/<cache_key>/`，写入使用临时目录与原子 rename，
//! 清单损坏、身份不匹配、文件缺失或哈希不符时自动重建。
//!
//! 试听生成/读取只可能写入内部试听缓存或（预览缺失时）由 B02 worker
//! 生成该固定版本预览；绝不新增版本、不移动 `current`、不写人工认可。

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    audio::{self},
    media::{self, Engines},
    preview_tasks::{is_regular_file, worker as preview_worker},
    project::{PreviewState, Project, Revision},
    process,
    store::Workspace,
};

use super::{
    adjacent_content_fingerprint, build_revision_seam_data, canonical_json,
    ensure_private_directory, frame_range, mix_fingerprint,
    revision_content_fingerprint, CollectedSeam, ReviewError, ReviewErrorCode, SeamFrameRange,
    SeamKind, SeamReviewOptions,
};

pub const SEAM_AUDITION_SCHEMA_VERSION: &str = "cutline.seam_audition.v1";
pub const SEAM_AUDITION_CACHE_SCHEMA_VERSION: &str = "cutline.seam_audition_cache.v1";
pub const SEAM_AUDITION_DEFAULT_CONTEXT_MS: u32 = 3_000;
pub const SEAM_AUDITION_MIN_CONTEXT_MS: u32 = 100;
pub const SEAM_AUDITION_MAX_CONTEXT_MS: u32 = 30_000;
pub const SEAM_AUDITION_DIR: &str = "review/auditions";
const MAX_MANIFEST_BYTES: u64 = 2 * 1024 * 1024;
const MAX_INTEGRITY_BYTES: u64 = 64 * 1024;
const TEMP_STAGE_PREFIX: &str = ".audition-stage-";
const AUDITION_INTEGRITY_SCHEMA_VERSION: &str = "cutline.seam_audition_integrity.v2";
const AUDITION_INTEGRITY_KEY_FILE: &str = "audition-integrity.key";
const AUDITION_INTEGRITY_MAC_DOMAIN: &str = "cutline.seam_audition_integrity_mac.v2";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeamAuditionSideLabel {
    A,
    B,
}

impl SeamAuditionSideLabel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "a" | "A" | "pre" => Some(Self::A),
            "b" | "B" | "post" => Some(Self::B),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeamAuditionRole {
    Pre,
    Post,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeamAuditionCacheMiss {
    Missing,
    ManifestMissing,
    ManifestCorrupt,
    ManifestChecksumMismatch,
    IdentityMismatch,
    ArtifactMissing,
    ArtifactCorrupt,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamAuditionApproval {
    pub confirmed_by_human: bool,
    pub listened: bool,
    pub auto_marked: bool,
    pub note: String,
}

impl Default for SeamAuditionApproval {
    fn default() -> Self {
        Self {
            confirmed_by_human: false,
            listened: false,
            auto_marked: false,
            note: "audition_generation_does_not_record_approval".to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamCutIdentity {
    pub seam_id: String,
    pub seam_kind: SeamKind,
    pub parent_revision_id: Uuid,
    pub child_revision_id: Uuid,
    pub parent_seam_frame: i64,
    pub child_seam_frame: i64,
    pub parent_seam_ms: u32,
    pub child_seam_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_source_range: Option<SeamFrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_source_range: Option<SeamFrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recoverable_source_range: Option<SeamFrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_asset_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamAuditionSide {
    pub side: SeamAuditionSideLabel,
    pub role: SeamAuditionRole,
    pub revision_id: Uuid,
    pub revision_number: usize,
    pub revision_fingerprint: String,
    pub mix_fingerprint: String,
    pub source_kind: String,
    pub audio_url: String,
    pub artifact_sha256: String,
    pub size_bytes: u64,
    pub codec: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub timeline_frames: i64,
    pub timeline_duration_ms: u32,
    pub window_start_ms: u32,
    pub window_end_ms: u32,
    pub window_duration_ms: u32,
    pub duration_ms: u32,
    pub truncated_start: bool,
    pub truncated_end: bool,
    pub seam_timeline_frame: i64,
    pub seam_marker_ms: u32,
    pub cut_marker_ms: u32,
    pub cut_marker_frame: i64,
    pub adjacent_clip_ids: Vec<Uuid>,
    pub source_asset_ids: Vec<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamAuditionManifest {
    pub schema_version: String,
    pub project_id: Uuid,
    pub seam_id: String,
    pub seam_kind: SeamKind,
    pub seam_fingerprint: String,
    pub boundary_fingerprint: String,
    pub adjacent_content_fingerprint: String,
    pub mix_fingerprint: String,
    pub input_fingerprint: String,
    pub cache_key: String,
    pub parent_revision_id: Uuid,
    pub child_revision_id: Uuid,
    pub parent_revision_number: usize,
    pub child_revision_number: usize,
    pub parent_revision_fingerprint: String,
    pub child_revision_fingerprint: String,
    pub context_ms: u32,
    pub cut_identity: SeamCutIdentity,
    pub a: SeamAuditionSide,
    pub b: SeamAuditionSide,
    pub approval: SeamAuditionApproval,
    pub checksum: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamAuditionCacheStatus {
    pub key: String,
    pub hit: bool,
    pub rebuilt: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub miss_reason: Option<SeamAuditionCacheMiss>,
    pub cache_namespace: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamAuditionOutcome {
    #[serde(flatten)]
    pub manifest: SeamAuditionManifest,
    pub cache: SeamAuditionCacheStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeamAuditionAudio {
    pub bytes: Vec<u8>,
    pub content_sha256: String,
    pub side: SeamAuditionSideLabel,
    pub revision_id: Uuid,
    pub seam_id: String,
    pub cut_marker_ms: u32,
    pub input_fingerprint: String,
}

fn frames_to_ms(rate: crate::time::Rate, frames: i64) -> Option<u32> {
    if frames < 0 || rate.num == 0 || rate.den == 0 {
        return None;
    }
    let n = i128::from(rate.num);
    let value = (i128::from(frames) * 1000 * i128::from(rate.den) + n / 2) / n;
    u32::try_from(value).ok()
}

fn frame_to_ms(rate: crate::time::Rate, frame: i64) -> Option<u32> {
    if frame < 0 || rate.num == 0 || rate.den == 0 {
        return None;
    }
    let value = (i128::from(frame) * 1000 * i128::from(rate.den) + i128::from(rate.num) / 2)
        / i128::from(rate.num);
    u32::try_from(value).ok()
}

fn ms_to_frame_clamped(rate: crate::time::Rate, ms: u32, total_frames: i64) -> i64 {
    if rate.num == 0 || rate.den == 0 {
        return 0;
    }
    let raw = (i128::from(ms) * i128::from(rate.num)
        / (1000 * i128::from(rate.den)))
    .try_into()
    .unwrap_or(0i64);
    raw.clamp(0, total_frames)
}

fn manifest_checksum(manifest: &SeamAuditionManifest) -> String {
    let mut value = serde_json::to_value(manifest).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.remove("checksum");
    }
    crate::session::publish::sha256_hex(&canonical_json(&value))
}

fn side_filename(side: SeamAuditionSideLabel) -> &'static str {
    match side {
        SeamAuditionSideLabel::A => "a.m4a",
        SeamAuditionSideLabel::B => "b.m4a",
    }
}

fn side_audio_url(project_id: Uuid, child_revision_id: Uuid, seam_id: &str, side: SeamAuditionSideLabel) -> String {
    format!(
        "/api/projects/{project_id}/review/revisions/{child_revision_id}/seams/{seam_id}/audition/{}",
        side.as_str()
    )
}

fn validate_context_ms(context_ms: Option<u32>) -> Result<u32, ReviewError> {
    let value = context_ms.unwrap_or(SEAM_AUDITION_DEFAULT_CONTEXT_MS);
    if !(SEAM_AUDITION_MIN_CONTEXT_MS..=SEAM_AUDITION_MAX_CONTEXT_MS).contains(&value) {
        return Err(ReviewError::canonical(
            ReviewErrorCode::InvalidRequest,
            "$.context_ms",
            json!({
                "reason": "invalid_context_ms",
                "min": SEAM_AUDITION_MIN_CONTEXT_MS,
                "max": SEAM_AUDITION_MAX_CONTEXT_MS,
                "retryable": false,
            }),
        ));
    }
    Ok(value)
}

struct SideWindow {
    center_ms: u32,
    start_ms: u32,
    end_ms: u32,
    duration_ms: u32,
    truncated_start: bool,
    truncated_end: bool,
    cut_marker_ms: u32,
    timeline_duration_ms: u32,
    window_start_frame: i64,
    window_end_frame: i64,
}

fn side_window(
    revision: &Revision,
    seam_frame: i64,
    context_ms: u32,
    side: SeamAuditionSideLabel,
) -> Result<SideWindow, ReviewError> {
    if seam_frame < 0 || seam_frame > revision.frames {
        return Err(ReviewError::canonical(
            ReviewErrorCode::InvalidRequest,
            "$.seam_id",
            json!({
                "reason": "seam_marker_out_of_range",
                "side": side.as_str(),
                "seam_frame": seam_frame,
                "timeline_frames": revision.frames,
                "retryable": false,
            }),
        ));
    }
    let total_ms = frames_to_ms(revision.rate, revision.frames).ok_or_else(|| {
        ReviewError::canonical(
            ReviewErrorCode::InvalidRequest,
            "$.seam_id",
            json!({"reason": "timeline_duration_invalid", "side": side.as_str(), "retryable": false}),
        )
    })?;
    if total_ms == 0 {
        return Err(ReviewError::canonical(
            ReviewErrorCode::MediaMissing,
            "$.version",
            json!({"reason": "empty_timeline", "side": side.as_str(), "retryable": false}),
        ));
    }
    let center_ms = frame_to_ms(revision.rate, seam_frame).ok_or_else(|| {
        ReviewError::canonical(
            ReviewErrorCode::InvalidRequest,
            "$.seam_id",
            json!({"reason": "seam_marker_ms_invalid", "side": side.as_str(), "retryable": false}),
        )
    })?;
    let desired_start = center_ms.saturating_sub(context_ms);
    let desired_end = center_ms.saturating_add(context_ms);
    let start_ms = desired_start;
    let end_ms = desired_end.min(total_ms);
    if end_ms <= start_ms {
        return Err(ReviewError::canonical(
            ReviewErrorCode::MediaMissing,
            "$.version",
            json!({"reason": "audition_window_empty", "side": side.as_str(), "retryable": false}),
        ));
    }
    let cut_marker_ms = center_ms.saturating_sub(start_ms).min(end_ms - start_ms);
    let window_start_frame = ms_to_frame_clamped(revision.rate, start_ms, revision.frames);
    let window_end_frame = ms_to_frame_clamped(revision.rate, end_ms, revision.frames);
    Ok(SideWindow {
        center_ms,
        start_ms,
        end_ms,
        duration_ms: end_ms - start_ms,
        truncated_start: center_ms < context_ms,
        truncated_end: total_ms.saturating_sub(center_ms) < context_ms,
        cut_marker_ms,
        timeline_duration_ms: total_ms,
        window_start_frame,
        window_end_frame,
    })
}

struct IdentityInputs {
    context_ms: u32,
    seam_fingerprint: String,
    boundary_fingerprint: String,
    adjacent_content_fingerprint: String,
    mix_fingerprint: String,
    input_fingerprint: String,
    cache_key: String,
    parent_revision_id: Uuid,
    parent_revision_number: usize,
    child_revision_number: usize,
    parent_revision_fingerprint: String,
    parent_mix_fingerprint: String,
    child_revision_fingerprint: String,
    child_mix_fingerprint: String,
    parent_timeline_frames: i64,
    child_timeline_frames: i64,
    parent_adjacent_clip_ids: Vec<Uuid>,
    child_adjacent_clip_ids: Vec<Uuid>,
    parent_source_asset_ids: Vec<Uuid>,
    child_source_asset_ids: Vec<Uuid>,
    parent_window: SideWindow,
    child_window: SideWindow,
    cut_identity: SeamCutIdentity,
}

fn compute_identity(
    project: &Project,
    parent: &Revision,
    child: &Revision,
    seam: &CollectedSeam,
    context_ms: u32,
) -> Result<IdentityInputs, ReviewError> {
    let parent_window = side_window(parent, seam.parent_seam_frame, context_ms, SeamAuditionSideLabel::A)?;
    let child_window = side_window(child, seam.child_seam_frame, context_ms, SeamAuditionSideLabel::B)?;
    let parent_rev_fp = revision_content_fingerprint(parent);
    let child_rev_fp = revision_content_fingerprint(child);
    let parent_mix_fp = mix_fingerprint(parent);
    let child_mix_fp = mix_fingerprint(child);
    let parent_adj = adjacent_content_fingerprint(
        project,
        parent,
        seam.parent_seam_frame,
        parent_window.window_start_frame,
        parent_window.window_end_frame,
    );
    let child_adj = adjacent_content_fingerprint(
        project,
        child,
        seam.child_seam_frame,
        child_window.window_start_frame,
        child_window.window_end_frame,
    );
    let adjacent = crate::session::publish::sha256_hex(&canonical_json(&json!({
        "parent": parent_adj,
        "child": child_adj,
        "parent_window": [parent_window.window_start_frame, parent_window.window_end_frame],
        "child_window": [child_window.window_start_frame, child_window.window_end_frame],
    })));
    let combined_mix = crate::session::publish::sha256_hex(&canonical_json(&json!({
        "parent": parent_mix_fp,
        "child": child_mix_fp,
    })));
    let cut_identity = SeamCutIdentity {
        seam_id: seam.id.clone(),
        seam_kind: seam.kind,
        parent_revision_id: parent.id,
        child_revision_id: child.id,
        parent_seam_frame: seam.parent_seam_frame,
        child_seam_frame: seam.child_seam_frame,
        parent_seam_ms: parent_window.center_ms,
        child_seam_ms: child_window.center_ms,
        removed_source_range: seam.removed_source_range.map(frame_range),
        restored_source_range: seam.restored_source_range.map(frame_range),
        recoverable_source_range: seam.recoverable_source_range.map(frame_range),
        source_asset_id: seam.asset_id,
    };
    let seam_fingerprint = crate::session::publish::sha256_hex(&canonical_json(&json!({
        "schema": SEAM_AUDITION_SCHEMA_VERSION,
        "project_id": project.id,
        "seam_id": seam.id,
        "seam_kind": seam.kind,
        "record_revision_id": seam.record_revision_id,
        "parent_revision_id": parent.id,
        "child_revision_id": child.id,
        "parent_seam_frame": seam.parent_seam_frame,
        "child_seam_frame": seam.child_seam_frame,
        "removed_source_range": cut_identity.removed_source_range,
        "removed_timeline_range_parent": seam.removed_timeline_range_parent.map(frame_range),
        "restored_source_range": cut_identity.restored_source_range,
        "recoverable_source_range": cut_identity.recoverable_source_range,
        "source_asset_id": cut_identity.source_asset_id,
    })));
    let boundary_fingerprint = crate::session::publish::sha256_hex(&canonical_json(&json!({
        "seam_fingerprint": seam_fingerprint,
        "parent_marker_frame": seam.parent_seam_frame,
        "child_marker_frame": seam.child_seam_frame,
        "parent_window": {
            "start_ms": parent_window.start_ms,
            "end_ms": parent_window.end_ms,
            "start_frame": parent_window.window_start_frame,
            "end_frame": parent_window.window_end_frame,
        },
        "child_window": {
            "start_ms": child_window.start_ms,
            "end_ms": child_window.end_ms,
            "start_frame": child_window.window_start_frame,
            "end_frame": child_window.window_end_frame,
        },
        "context_ms": context_ms,
    })));
    let key_value = json!({
        "schema": SEAM_AUDITION_CACHE_SCHEMA_VERSION,
        "project_id": project.id,
        "seam_fingerprint": seam_fingerprint,
        "boundary_fingerprint": boundary_fingerprint,
        "adjacent_content_fingerprint": adjacent,
        "mix_fingerprint": combined_mix,
        "parent_revision_id": parent.id,
        "parent_revision_number": parent.number,
        "parent_revision_fingerprint": parent_rev_fp,
        "child_revision_id": child.id,
        "child_revision_number": child.number,
        "child_revision_fingerprint": child_rev_fp,
        "context_ms": context_ms,
        "parent_window": [parent_window.start_ms, parent_window.end_ms],
        "child_window": [child_window.start_ms, child_window.end_ms],
    });
    let input_fingerprint = crate::session::publish::sha256_hex(&canonical_json(&key_value));
    Ok(IdentityInputs {
        context_ms,
        seam_fingerprint,
        boundary_fingerprint,
        adjacent_content_fingerprint: adjacent,
        mix_fingerprint: combined_mix,
        input_fingerprint: input_fingerprint.clone(),
        cache_key: input_fingerprint,
        parent_revision_id: parent.id,
        parent_revision_number: parent.number,
        child_revision_number: child.number,
        parent_revision_fingerprint: parent_rev_fp,
        parent_mix_fingerprint: parent_mix_fp,
        child_revision_fingerprint: child_rev_fp,
        child_mix_fingerprint: child_mix_fp,
        parent_timeline_frames: parent.frames,
        child_timeline_frames: child.frames,
        parent_adjacent_clip_ids: adjacent_clip_ids(parent, seam.parent_seam_frame),
        child_adjacent_clip_ids: adjacent_clip_ids(child, seam.child_seam_frame),
        parent_source_asset_ids: side_audio_asset_ids(project, parent),
        child_source_asset_ids: side_audio_asset_ids(project, child),
        parent_window,
        child_window,
        cut_identity,
    })
}

pub(super) fn audition_input_fingerprint(
    project: &Project,
    parent: &Revision,
    child: &Revision,
    seam: &CollectedSeam,
    context_ms: u32,
) -> Result<String, ReviewError> {
    let identity = compute_identity(project, parent, child, seam, context_ms)?;
    Ok(identity.input_fingerprint)
}

fn expected_side_from_identity(
    identity: &IdentityInputs,
    project_id: Uuid,
    seam_id: &str,
    side: SeamAuditionSideLabel,
    info: &ArtifactInfo,
) -> SeamAuditionSide {
    match side {
        SeamAuditionSideLabel::A => SeamAuditionSide {
            side,
            role: SeamAuditionRole::Pre,
            revision_id: identity.parent_revision_id,
            revision_number: identity.parent_revision_number,
            revision_fingerprint: identity.parent_revision_fingerprint.clone(),
            mix_fingerprint: identity.parent_mix_fingerprint.clone(),
            source_kind: "revision_preview_mix".to_owned(),
            audio_url: side_audio_url(
                project_id,
                identity.cut_identity.child_revision_id,
                seam_id,
                side,
            ),
            artifact_sha256: info.sha256.clone(),
            size_bytes: info.size_bytes,
            codec: info.codec.clone(),
            sample_rate: info.sample_rate,
            channels: info.channels,
            timeline_frames: identity.parent_timeline_frames,
            timeline_duration_ms: identity.parent_window.timeline_duration_ms,
            window_start_ms: identity.parent_window.start_ms,
            window_end_ms: identity.parent_window.end_ms,
            window_duration_ms: identity.parent_window.duration_ms,
            duration_ms: info.duration_ms,
            truncated_start: identity.parent_window.truncated_start,
            truncated_end: identity.parent_window.truncated_end,
            seam_timeline_frame: identity.cut_identity.parent_seam_frame,
            seam_marker_ms: identity.parent_window.center_ms,
            cut_marker_ms: identity.parent_window.cut_marker_ms,
            cut_marker_frame: identity.cut_identity.parent_seam_frame,
            adjacent_clip_ids: identity.parent_adjacent_clip_ids.clone(),
            source_asset_ids: identity.parent_source_asset_ids.clone(),
        },
        SeamAuditionSideLabel::B => SeamAuditionSide {
            side,
            role: SeamAuditionRole::Post,
            revision_id: identity.cut_identity.child_revision_id,
            revision_number: identity.child_revision_number,
            revision_fingerprint: identity.child_revision_fingerprint.clone(),
            mix_fingerprint: identity.child_mix_fingerprint.clone(),
            source_kind: "revision_preview_mix".to_owned(),
            audio_url: side_audio_url(
                project_id,
                identity.cut_identity.child_revision_id,
                seam_id,
                side,
            ),
            artifact_sha256: info.sha256.clone(),
            size_bytes: info.size_bytes,
            codec: info.codec.clone(),
            sample_rate: info.sample_rate,
            channels: info.channels,
            timeline_frames: identity.child_timeline_frames,
            timeline_duration_ms: identity.child_window.timeline_duration_ms,
            window_start_ms: identity.child_window.start_ms,
            window_end_ms: identity.child_window.end_ms,
            window_duration_ms: identity.child_window.duration_ms,
            duration_ms: info.duration_ms,
            truncated_start: identity.child_window.truncated_start,
            truncated_end: identity.child_window.truncated_end,
            seam_timeline_frame: identity.cut_identity.child_seam_frame,
            seam_marker_ms: identity.child_window.center_ms,
            cut_marker_ms: identity.child_window.cut_marker_ms,
            cut_marker_frame: identity.cut_identity.child_seam_frame,
            adjacent_clip_ids: identity.child_adjacent_clip_ids.clone(),
            source_asset_ids: identity.child_source_asset_ids.clone(),
        },
    }
}

fn expected_manifest_from_identity(
    identity: &IdentityInputs,
    project_id: Uuid,
    seam: &CollectedSeam,
    a_info: &ArtifactInfo,
    b_info: &ArtifactInfo,
) -> SeamAuditionManifest {
    SeamAuditionManifest {
        schema_version: SEAM_AUDITION_SCHEMA_VERSION.to_owned(),
        project_id,
        seam_id: seam.id.clone(),
        seam_kind: seam.kind,
        seam_fingerprint: identity.seam_fingerprint.clone(),
        boundary_fingerprint: identity.boundary_fingerprint.clone(),
        adjacent_content_fingerprint: identity.adjacent_content_fingerprint.clone(),
        mix_fingerprint: identity.mix_fingerprint.clone(),
        input_fingerprint: identity.input_fingerprint.clone(),
        cache_key: identity.cache_key.clone(),
        parent_revision_id: identity.parent_revision_id,
        child_revision_id: identity.cut_identity.child_revision_id,
        parent_revision_number: identity.parent_revision_number,
        child_revision_number: identity.child_revision_number,
        parent_revision_fingerprint: identity.parent_revision_fingerprint.clone(),
        child_revision_fingerprint: identity.child_revision_fingerprint.clone(),
        context_ms: identity.context_ms,
        cut_identity: identity.cut_identity.clone(),
        a: expected_side_from_identity(
            identity,
            project_id,
            &seam.id,
            SeamAuditionSideLabel::A,
            a_info,
        ),
        b: expected_side_from_identity(
            identity,
            project_id,
            &seam.id,
            SeamAuditionSideLabel::B,
            b_info,
        ),
        approval: SeamAuditionApproval::default(),
        checksum: String::new(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditionIntegrity {
    schema_version: String,
    cache_key: String,
    manifest_checksum: String,
    a_sha256: String,
    a_size_bytes: u64,
    b_sha256: String,
    b_size_bytes: u64,
    mac: String,
}

fn integrity_path(entry_dir: &Path) -> PathBuf {
    entry_dir.join("integrity.json")
}

fn audition_integrity_mac(key: &str, unsigned_integrity: &Value) -> String {
    let canonical = canonical_json(unsigned_integrity);
    let mut input = Vec::with_capacity(
        key.len() + AUDITION_INTEGRITY_MAC_DOMAIN.len() + canonical.len() + 2,
    );
    input.extend_from_slice(key.as_bytes());
    input.push(0);
    input.extend_from_slice(AUDITION_INTEGRITY_MAC_DOMAIN.as_bytes());
    input.push(0);
    input.extend_from_slice(&canonical);
    let inner = crate::session::publish::sha256_hex(&input);
    crate::session::publish::sha256_hex(
        format!("{AUDITION_INTEGRITY_MAC_DOMAIN}\0{inner}\0{key}").as_bytes(),
    )
}

fn integrity_for_manifest(
    manifest: &SeamAuditionManifest,
    integrity_key: &str,
) -> AuditionIntegrity {
    let mut integrity = AuditionIntegrity {
        schema_version: AUDITION_INTEGRITY_SCHEMA_VERSION.to_owned(),
        cache_key: manifest.cache_key.clone(),
        manifest_checksum: manifest.checksum.clone(),
        a_sha256: manifest.a.artifact_sha256.clone(),
        a_size_bytes: manifest.a.size_bytes,
        b_sha256: manifest.b.artifact_sha256.clone(),
        b_size_bytes: manifest.b.size_bytes,
        mac: String::new(),
    };
    let mut unsigned = serde_json::to_value(&integrity).unwrap_or(Value::Null);
    if let Some(object) = unsigned.as_object_mut() {
        object.remove("mac");
    }
    integrity.mac = audition_integrity_mac(integrity_key, &unsigned);
    integrity
}

fn read_audition_integrity_key(review_dir: &Path) -> Result<Option<String>, ()> {
    let directory_metadata = fs::symlink_metadata(review_dir).map_err(|_| ())?;
    if directory_metadata.file_type().is_symlink() || !directory_metadata.file_type().is_dir() {
        return Err(());
    }
    let path = review_dir.join(AUDITION_INTEGRITY_KEY_FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    if metadata.file_type().is_symlink()
        || !metadata.file_type().is_file()
        || metadata.len() != 64
    {
        return Err(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o777 != 0o600
            || metadata.uid() != directory_metadata.uid()
            || metadata.nlink() != 1
        {
            return Err(());
        }
    }
    let bytes = fs::read(&path).map_err(|_| ())?;
    if bytes.len() != 64
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
    {
        return Err(());
    }
    let key = String::from_utf8(bytes).map_err(|_| ())?;
    Ok(Some(key))
}

fn load_or_create_audition_integrity_key(workspace: &Workspace) -> Result<String, ReviewError> {
    let review_dir = ensure_private_directory(&workspace.dir, &["review"], true)?
        .ok_or_else(|| {
            ReviewError::canonical(
                ReviewErrorCode::Storage,
                "review",
                json!({"reason": "audition_review_directory_unavailable", "retryable": false}),
            )
        })?;
    match read_audition_integrity_key(&review_dir) {
        Ok(Some(key)) => return Ok(key),
        Ok(None) => {}
        Err(()) => {
            return Err(ReviewError::canonical(
                ReviewErrorCode::Storage,
                "review/audition-integrity.key",
                json!({"reason": "audition_integrity_key_corrupt", "retryable": false}),
            ));
        }
    }
    let key = format!(
        "{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    );
    let key_path = review_dir.join(AUDITION_INTEGRITY_KEY_FILE);
    let mut temp = tempfile::Builder::new()
        .prefix(".tmp-audition-key-")
        .tempfile_in(&review_dir)
        .map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::Storage,
                "review",
                json!({"reason": "audition_integrity_key_temp_failed", "retryable": true}),
            )
            .retryable(true)
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = temp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600));
    }
    use std::io::Write as _;
    temp.write_all(key.as_bytes()).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            "review/audition-integrity.key",
            json!({"reason": "audition_integrity_key_write_failed", "retryable": true}),
        )
        .retryable(true)
    })?;
    temp.as_file().sync_all().map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            "review/audition-integrity.key",
            json!({"reason": "audition_integrity_key_sync_failed", "retryable": true}),
        )
        .retryable(true)
    })?;
    match temp.persist_noclobber(&key_path) {
        Ok(_) => Ok(key),
        Err(_) => match read_audition_integrity_key(&review_dir) {
            Ok(Some(existing)) => Ok(existing),
            _ => Err(ReviewError::canonical(
                ReviewErrorCode::Storage,
                "review/audition-integrity.key",
                json!({"reason": "audition_integrity_key_create_failed", "retryable": true}),
            )
            .retryable(true)),
        },
    }
}

#[derive(Clone)]
struct ArtifactInfo {
    sha256: String,
    size_bytes: u64,
    codec: String,
    sample_rate: u32,
    channels: u16,
    duration_ms: u32,
}

fn validate_artifact_file(
    path: &Path,
    expected_sha: &str,
    expected_size: u64,
) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    if metadata.file_type().is_symlink()
        || !metadata.file_type().is_file()
        || metadata.len() != expected_size
    {
        return false;
    }
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    bytes.len() as u64 == expected_size
        && crate::session::publish::sha256_hex(&bytes) == expected_sha
}

fn side_audio_asset_ids(project: &Project, revision: &Revision) -> Vec<Uuid> {
    let mut ids = Vec::new();
    for clip in &revision.clips {
        if !ids.contains(&clip.asset_id) {
            ids.push(clip.asset_id);
        }
    }
    for cue in &revision.mix.cues {
        if !ids.contains(&cue.sound_id) {
            ids.push(cue.sound_id);
        }
    }
    let _ = project;
    ids.sort();
    ids
}

fn adjacent_clip_ids(revision: &Revision, seam_frame: i64) -> Vec<Uuid> {
    let mut ids = Vec::new();
    for clip in &revision.clips {
        let end = clip.start_frame + clip.duration();
        if clip.start_frame <= seam_frame && seam_frame <= end {
            if !ids.contains(&clip.id) {
                ids.push(clip.id);
            }
        }
    }
    if ids.is_empty() {
        for clip in &revision.clips {
            if clip.start_frame >= seam_frame && ids.len() < 2 {
                ids.push(clip.id);
            }
        }
    }
    ids
}

fn parse_audio_duration_ms(stream: &Value) -> Option<u32> {
    if let Some(duration) = stream.get("duration").and_then(Value::as_str)
        && let Ok(seconds) = duration.parse::<f64>()
        && seconds.is_finite()
        && seconds > 0.0
    {
        return Some((seconds * 1000.0).round() as u32);
    }
    if let Some(duration_ts) = stream.get("duration_ts").and_then(Value::as_u64)
        && let Some(time_base) = stream.get("time_base").and_then(Value::as_str)
        && let Some((num, den)) = time_base.split_once('/')
        && let (Ok(num), Ok(den)) = (num.parse::<u64>(), den.parse::<u64>())
        && num > 0
        && den > 0
    {
        let ms = (duration_ts as f64 * num as f64 * 1000.0 / den as f64).round();
        if ms > 0.0 {
            return Some(ms as u32);
        }
    }
    None
}

async fn probe_audio_stream(
    engines: &Engines,
    path: &Path,
    side: SeamAuditionSideLabel,
) -> Result<(String, u32, u16, u32), ReviewError> {
    let path_arg = media::path_arg(path).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::MediaMissing,
            "$.version",
            json!({"reason": "audio_path_invalid", "side": side.as_str(), "retryable": false}),
        )
    })?;
    let probe = process::json(
        &engines.ffprobe,
        [
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_type,codec_name,sample_rate,channels,duration,duration_ts,time_base:format=duration",
            "-of",
            "json",
            "-i",
            path_arg,
        ],
        Duration::from_secs(15),
    )
    .await
    .map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::MediaMissing,
            "$.version",
            json!({"reason": "audio_probe_failed", "side": side.as_str(), "retryable": false}),
        )
    })?;
    let streams = probe["streams"].as_array().cloned().unwrap_or_default();
    let Some(stream) = streams
        .iter()
        .find(|stream| stream["codec_type"] == "audio")
    else {
        return Err(ReviewError::canonical(
            ReviewErrorCode::NoAudio,
            "$.version",
            json!({"reason": "audition_no_audio", "side": side.as_str(), "retryable": false}),
        ));
    };
    let codec = stream["codec_name"].as_str().unwrap_or("").to_owned();
    let sample_rate = stream["sample_rate"]
        .as_str()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            ReviewError::canonical(
                ReviewErrorCode::NoAudio,
                "$.version",
                json!({"reason": "audio_sample_rate_missing", "side": side.as_str(), "retryable": false}),
            )
        })?;
    let channels = stream["channels"]
        .as_u64()
        .and_then(|value| u16::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            ReviewError::canonical(
                ReviewErrorCode::NoAudio,
                "$.version",
                json!({"reason": "audio_channels_missing", "side": side.as_str(), "retryable": false}),
            )
        })?;
    let format_duration = probe["format"]["duration"]
        .as_str()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .map(|value| (value * 1000.0).round() as u32);
    let duration_ms = parse_audio_duration_ms(stream).or(format_duration).unwrap_or(0);
    Ok((codec, sample_rate, channels, duration_ms))
}

fn media_files_for_revision(workspace: &Workspace, project: &Project, revision: &Revision) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for clip in &revision.clips {
        if let Ok(asset) = project.asset(clip.asset_id) {
            paths.push(workspace.source_path(asset));
        }
    }
    for overlay in &revision.overlays {
        if let crate::project::OverlaySource::Asset { id, .. } = overlay.source
            && let Ok(asset) = project.asset(id)
        {
            paths.push(workspace.source_path(asset));
        }
    }
    for cue in &revision.mix.cues {
        paths.push(workspace.sound_path(cue.sound_id));
    }
    paths
}

fn no_audio_error(side: SeamAuditionSideLabel, revision_id: Uuid) -> ReviewError {
    ReviewError::canonical(
        ReviewErrorCode::NoAudio,
        "$.version",
        json!({
            "reason": "audition_no_audio",
            "side": side.as_str(),
            "revision_id": revision_id,
            "retryable": false,
        }),
    )
}

async fn extract_side_audio(
    engines: &Engines,
    workspace: &Arc<Workspace>,
    project: &Project,
    revision: &Revision,
    window: &SideWindow,
    side: SeamAuditionSideLabel,
    output: &Path,
) -> Result<ArtifactInfo, ReviewError> {
    let has_audio = audio::has_timeline_audio(project, revision) || !revision.mix.cues.is_empty();
    if !has_audio {
        return Err(no_audio_error(side, revision.id));
    }
    let preview_path = preview_worker::preview_video_path(workspace, revision.id);
    let initial = preview_worker::inspect_preview(workspace, revision.id)
        .await
        .map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::PreviewFailed,
                "$.version",
                json!({
                    "reason": "audition_preview_inspect_failed",
                    "side": side.as_str(),
                    "revision_id": revision.id,
                    "retryable": true,
                }),
            )
            .retryable(true)
        })?;
    if !initial.is_playable() {
        let missing_media = media_files_for_revision(workspace, project, revision)
            .into_iter()
            .any(|path| !is_regular_file(&path));
        if missing_media {
            return Err(ReviewError::canonical(
                ReviewErrorCode::MediaMissing,
                "$.version",
                json!({
                    "reason": "audition_media_missing",
                    "side": side.as_str(),
                    "revision_id": revision.id,
                    "retryable": false,
                }),
            ));
        }
        match initial.state {
            PreviewState::Failed => {
                let code = initial
                    .error
                    .as_ref()
                    .map(|error| error.code.clone())
                    .filter(|code| {
                        code.len() <= 64
                            && code
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
                    })
                    .unwrap_or_else(|| "preview_failed".to_owned());
                return Err(ReviewError {
                    code: ReviewErrorCode::PreviewFailed,
                    path: "$.version".into(),
                    message: ReviewErrorCode::PreviewFailed.safe_message().into(),
                    context: json!({
                        "reason": "audition_preview_failed",
                        "side": side.as_str(),
                        "revision_id": revision.id,
                        "preview_error_code": code,
                        "retryable": true,
                    }),
                    retryable: true,
                });
            }
            PreviewState::Saved | PreviewState::Pending | PreviewState::Generating | PreviewState::Playable => {
                let generated = preview_worker::generate_preview(
                    engines,
                    workspace.clone(),
                    revision.id,
                )
                .await
                .map_err(|_| {
                    let missing_media = media_files_for_revision(workspace, project, revision)
                        .into_iter()
                        .any(|path| !is_regular_file(&path));
                    if missing_media {
                        ReviewError::canonical(
                            ReviewErrorCode::MediaMissing,
                            "$.version",
                            json!({
                                "reason": "audition_media_missing",
                                "side": side.as_str(),
                                "revision_id": revision.id,
                                "retryable": false,
                            }),
                        )
                    } else {
                        ReviewError::canonical(
                            ReviewErrorCode::PreviewFailed,
                            "$.version",
                            json!({
                                "reason": "audition_preview_failed",
                                "side": side.as_str(),
                                "revision_id": revision.id,
                                "retryable": true,
                            }),
                        )
                        .retryable(true)
                    }
                })?;
                if !generated.is_playable() {
                    return Err(ReviewError {
                        code: ReviewErrorCode::PreviewFailed,
                        path: "$.version".into(),
                        message: ReviewErrorCode::PreviewFailed.safe_message().into(),
                        context: json!({
                            "reason": "audition_preview_failed",
                            "side": side.as_str(),
                            "revision_id": revision.id,
                            "preview_error_code": generated
                                .error
                                .as_ref()
                                .map(|error| error.code.clone())
                                .unwrap_or_else(|| "preview_failed".to_owned()),
                            "retryable": true,
                        }),
                        retryable: true,
                    });
                }
            }
        }
    }
    if !is_regular_file(&preview_path) {
        return Err(ReviewError::canonical(
            ReviewErrorCode::MediaMissing,
            "$.version",
            json!({
                "reason": "audition_preview_file_missing",
                "side": side.as_str(),
                "revision_id": revision.id,
                "retryable": false,
            }),
        ));
    }
    let (_preview_codec, _preview_rate, _preview_channels, _preview_duration) =
        probe_audio_stream(engines, &preview_path, side).await?;

    let input_arg = media::path_arg(&preview_path).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::MediaMissing,
            "$.version",
            json!({"reason": "preview_path_invalid", "side": side.as_str(), "retryable": false}),
        )
    })?;
    let output_arg = media::path_arg(output).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            "$.cache",
            json!({"reason": "audition_output_path_invalid", "retryable": false}),
        )
    })?;
    let start_arg = format!("{}ms", window.start_ms);
    let duration_arg = format!("{}ms", window.duration_ms);
    process::run(
        &engines.ffmpeg,
        [
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-y",
            "-ss",
            &start_arg,
            "-i",
            input_arg,
            "-t",
            &duration_arg,
            "-map",
            "0:a:0",
            "-vn",
            "-sn",
            "-dn",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-movflags",
            "+faststart",
            output_arg,
        ],
        Duration::from_secs(60),
    )
    .await
    .map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::MediaMissing,
            "$.version",
            json!({
                "reason": "audition_audio_trim_failed",
                "side": side.as_str(),
                "revision_id": revision.id,
                "retryable": false,
            }),
        )
    })?;

    // Full decode validation so a non-decodable artifact is never returned.
    let output_arg2 = media::path_arg(output).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            "$.cache",
            json!({"reason": "audition_output_path_invalid", "retryable": false}),
        )
    })?;
    process::run(
        &engines.ffmpeg,
        [
            "-hide_banner",
            "-v",
            "error",
            "-xerror",
            "-nostdin",
            "-i",
            output_arg2,
            "-map",
            "0:a:0",
            "-f",
            "null",
            "-",
        ],
        Duration::from_secs(30),
    )
    .await
    .map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::MediaMissing,
            "$.version",
            json!({
                "reason": "audition_audio_decode_failed",
                "side": side.as_str(),
                "revision_id": revision.id,
                "retryable": false,
            }),
        )
    })?;

    let (codec, sample_rate, channels, duration_ms) =
        probe_audio_stream(engines, output, side).await?;
    if codec.is_empty() || duration_ms == 0 {
        return Err(ReviewError::canonical(
            ReviewErrorCode::MediaMissing,
            "$.version",
            json!({
                "reason": "audition_audio_output_invalid",
                "side": side.as_str(),
                "revision_id": revision.id,
                "retryable": false,
            }),
        ));
    }
    let bytes = fs::read(output).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            "$.cache",
            json!({"reason": "audition_audio_write_failed", "retryable": true}),
        )
        .retryable(true)
    })?;
    let sha256 = crate::session::publish::sha256_hex(&bytes);
    Ok(ArtifactInfo {
        sha256,
        size_bytes: bytes.len() as u64,
        codec,
        sample_rate,
        channels,
        duration_ms,
    })
}

fn cache_entry_paths(
    workspace: &Workspace,
    cache_key: &str,
) -> Result<(PathBuf, PathBuf), ReviewError> {
    let root = ensure_private_directory(&workspace.dir, &["review", "auditions"], true)?
        .ok_or_else(|| {
            ReviewError::canonical(
                ReviewErrorCode::Storage,
                SEAM_AUDITION_DIR,
                json!({"reason": "audition_directory_unavailable", "retryable": false}),
            )
        })?;
    Ok((root.clone(), root.join(cache_key)))
}

async fn check_cached_manifest(
    engines: &Engines,
    entry_dir: &Path,
    identity: &IdentityInputs,
    project_id: Uuid,
    seam: &CollectedSeam,
    integrity_key: &str,
) -> Result<Option<SeamAuditionManifest>, SeamAuditionCacheMiss> {
    let metadata = match fs::symlink_metadata(entry_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(SeamAuditionCacheMiss::Missing);
        }
        Err(_) => return Err(SeamAuditionCacheMiss::ArtifactCorrupt),
    };
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return Err(SeamAuditionCacheMiss::IdentityMismatch);
    }
    let manifest_path = entry_dir.join("manifest.json");
    let manifest_meta = match fs::symlink_metadata(&manifest_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(SeamAuditionCacheMiss::ManifestMissing);
        }
        Err(_) => return Err(SeamAuditionCacheMiss::ManifestCorrupt),
    };
    if manifest_meta.file_type().is_symlink()
        || !manifest_meta.file_type().is_file()
        || manifest_meta.len() > MAX_MANIFEST_BYTES
    {
        return Err(SeamAuditionCacheMiss::ManifestCorrupt);
    }
    let bytes = fs::read(&manifest_path).map_err(|_| SeamAuditionCacheMiss::ManifestCorrupt)?;
    let manifest: SeamAuditionManifest =
        serde_json::from_slice(&bytes).map_err(|_| SeamAuditionCacheMiss::ManifestCorrupt)?;
    if manifest.checksum != manifest_checksum(&manifest) {
        return Err(SeamAuditionCacheMiss::ManifestChecksumMismatch);
    }
    let expected_integrity = integrity_for_manifest(&manifest, integrity_key);
    let integrity_path = integrity_path(entry_dir);
    let integrity_meta = match fs::symlink_metadata(&integrity_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(SeamAuditionCacheMiss::ManifestMissing);
        }
        Err(_) => return Err(SeamAuditionCacheMiss::ManifestCorrupt),
    };
    if integrity_meta.file_type().is_symlink()
        || !integrity_meta.file_type().is_file()
        || integrity_meta.len() > MAX_INTEGRITY_BYTES
    {
        return Err(SeamAuditionCacheMiss::ManifestCorrupt);
    }
    let integrity_bytes = fs::read(&integrity_path)
        .map_err(|_| SeamAuditionCacheMiss::ManifestCorrupt)?;
    let integrity: AuditionIntegrity = serde_json::from_slice(&integrity_bytes)
        .map_err(|_| SeamAuditionCacheMiss::ManifestCorrupt)?;
    if integrity != expected_integrity {
        return Err(SeamAuditionCacheMiss::ManifestChecksumMismatch);
    }
    let mut probed_infos = Vec::new();
    for (side, meta) in [
        (SeamAuditionSideLabel::A, &manifest.a),
        (SeamAuditionSideLabel::B, &manifest.b),
    ] {
        let path = entry_dir.join(side_filename(side));
        if !is_regular_file(&path) {
            return Err(SeamAuditionCacheMiss::ArtifactMissing);
        }
        if !validate_artifact_file(&path, &meta.artifact_sha256, meta.size_bytes) {
            return Err(SeamAuditionCacheMiss::ArtifactCorrupt);
        }
        let (codec, sample_rate, channels, duration_ms) =
            probe_audio_stream(engines, &path, side)
                .await
                .map_err(|_| SeamAuditionCacheMiss::ArtifactCorrupt)?;
        let window = match side {
            SeamAuditionSideLabel::A => &identity.parent_window,
            SeamAuditionSideLabel::B => &identity.child_window,
        };
        if codec != "aac"
            || sample_rate != 48_000
            || channels != 2
            || duration_ms == 0
            || duration_ms.abs_diff(window.duration_ms) > 150
        {
            return Err(SeamAuditionCacheMiss::ArtifactCorrupt);
        }
        probed_infos.push(ArtifactInfo {
            sha256: meta.artifact_sha256.clone(),
            size_bytes: meta.size_bytes,
            codec,
            sample_rate,
            channels,
            duration_ms,
        });
    }
    let expected = expected_manifest_from_identity(
        identity,
        project_id,
        seam,
        &probed_infos[0],
        &probed_infos[1],
    );
    let mut normalized = manifest.clone();
    normalized.checksum = String::new();
    if normalized != expected {
        return Err(SeamAuditionCacheMiss::IdentityMismatch);
    }
    Ok(Some(manifest))
}

fn remove_cache_entry_safely(entry_dir: &Path) -> Result<(), ReviewError> {
    match fs::symlink_metadata(entry_dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                return Err(ReviewError::canonical(
                    ReviewErrorCode::Storage,
                    SEAM_AUDITION_DIR,
                    json!({"reason": "audition_cache_entry_untrusted", "retryable": false}),
                ));
            }
            fs::remove_dir_all(entry_dir).map_err(|_| {
                ReviewError::canonical(
                    ReviewErrorCode::Storage,
                    SEAM_AUDITION_DIR,
                    json!({"reason": "audition_cache_cleanup_failed", "retryable": true}),
                )
                .retryable(true)
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(ReviewError::canonical(
            ReviewErrorCode::Storage,
            SEAM_AUDITION_DIR,
            json!({"reason": "audition_cache_check_failed", "retryable": false}),
        )),
    }
}

async fn build_seam_audition_internal(
    engines: &Engines,
    workspace: &Arc<Workspace>,
    revision_id: Uuid,
    seam_id: &str,
    context_ms: Option<u32>,
) -> Result<SeamAuditionOutcome, ReviewError> {
    let context_ms = validate_context_ms(context_ms)?;
    let project = workspace.snapshot().await;
    if project.revision(revision_id).is_err() {
        return Err(ReviewError::canonical(
            ReviewErrorCode::RevisionNotFound,
            "$.version",
            json!({"reason": "revision_not_found", "retryable": false}),
        ));
    }
    let data = build_revision_seam_data(workspace, &project, revision_id, &SeamReviewOptions::default())?;
    let seam = data
        .collected
        .iter()
        .find(|seam| seam.id == seam_id)
        .cloned()
        .ok_or_else(|| {
            ReviewError::canonical(
                ReviewErrorCode::SeamNotFound,
                "$.seam_id",
                json!({"reason": "seam_not_found", "retryable": false}),
            )
        })?;
    let parent = project
        .revision(seam.parent_revision_id)
        .map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::ParentRevisionMissing,
                "$.seam_id",
                json!({
                    "reason": "parent_revision_missing",
                    "parent_revision_id": seam.parent_revision_id,
                    "retryable": false,
                }),
            )
        })?
        .clone();
    let child = project.revision(revision_id).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::RevisionNotFound,
            "$.version",
            json!({"reason": "revision_not_found", "retryable": false}),
        )
    })?.clone();
    let identity = compute_identity(&project, &parent, &child, &seam, context_ms)?;

    // Cache hit path is strictly read-only (no preview worker call/writes and
    // no creation of a missing workspace integrity key).
    let cache_root_result = ensure_private_directory(&workspace.dir, &["review", "auditions"], false);
    let mut miss_reason = SeamAuditionCacheMiss::Missing;
    if let Ok(Some(root)) = &cache_root_result {
        let review_dir = workspace.dir.join("review");
        match read_audition_integrity_key(&review_dir) {
            Ok(Some(integrity_key)) => {
                let entry_dir = root.join(&identity.cache_key);
                match check_cached_manifest(
                    engines,
                    &entry_dir,
                    &identity,
                    project.id,
                    &seam,
                    &integrity_key,
                )
                .await
                {
                    Ok(Some(manifest)) => {
                        return Ok(SeamAuditionOutcome {
                            manifest,
                            cache: SeamAuditionCacheStatus {
                                key: identity.cache_key.clone(),
                                hit: true,
                                rebuilt: false,
                                miss_reason: None,
                                cache_namespace: SEAM_AUDITION_DIR.to_owned(),
                            },
                        });
                    }
                    Ok(None) => {}
                    Err(reason) => miss_reason = reason,
                }
            }
            Ok(None) | Err(()) => miss_reason = SeamAuditionCacheMiss::IdentityMismatch,
        }
    } else if let Err(error) = cache_root_result {
        return Err(error);
    }

    // Rebuild in a private staging directory, then install atomically.
    let integrity_key = load_or_create_audition_integrity_key(workspace)?;
    let (root, entry_dir) = cache_entry_paths(workspace, &identity.cache_key)?;
    let staging = tempfile::Builder::new()
        .prefix(TEMP_STAGE_PREFIX)
        .tempdir_in(&root)
        .map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::Storage,
                SEAM_AUDITION_DIR,
                json!({"reason": "audition_stage_create_failed", "retryable": true}),
            )
            .retryable(true)
        })?;
    let staging_path = staging.path().to_path_buf();

    let a_path = staging_path.join(side_filename(SeamAuditionSideLabel::A));
    let a_info = extract_side_audio(
        engines,
        workspace,
        &project,
        &parent,
        &identity.parent_window,
        SeamAuditionSideLabel::A,
        &a_path,
    )
    .await?;
    let b_path = staging_path.join(side_filename(SeamAuditionSideLabel::B));
    let b_info = extract_side_audio(
        engines,
        workspace,
        &project,
        &child,
        &identity.child_window,
        SeamAuditionSideLabel::B,
        &b_path,
    )
    .await?;

    let a_info = ArtifactInfo {
        sha256: a_info.sha256,
        size_bytes: a_info.size_bytes,
        codec: a_info.codec,
        sample_rate: a_info.sample_rate,
        channels: a_info.channels,
        duration_ms: a_info.duration_ms,
    };
    let b_info = ArtifactInfo {
        sha256: b_info.sha256,
        size_bytes: b_info.size_bytes,
        codec: b_info.codec,
        sample_rate: b_info.sample_rate,
        channels: b_info.channels,
        duration_ms: b_info.duration_ms,
    };
    let mut manifest = expected_manifest_from_identity(
        &identity,
        project.id,
        &seam,
        &a_info,
        &b_info,
    );
    manifest.checksum = manifest_checksum(&manifest);
    let integrity_bytes =
        serde_json::to_vec(&integrity_for_manifest(&manifest, &integrity_key)).map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::Storage,
                SEAM_AUDITION_DIR,
                json!({"reason": "audition_integrity_serialize_failed", "retryable": false}),
            )
        })?;
    write_synced(&integrity_path(&staging_path), &integrity_bytes)?;
    let manifest_bytes = serde_json::to_vec(&manifest).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            SEAM_AUDITION_DIR,
            json!({"reason": "audition_manifest_serialize_failed", "retryable": false}),
        )
    })?;
    let manifest_path = staging_path.join("manifest.json");
    write_synced(&manifest_path, &manifest_bytes)?;
    for path in [&a_path, &b_path] {
        let file = fs::OpenOptions::new()
            .read(true)
            .open(path)
            .map_err(|_| {
                ReviewError::canonical(
                    ReviewErrorCode::Storage,
                    SEAM_AUDITION_DIR,
                    json!({"reason": "audition_stage_file_missing", "retryable": true}),
                )
            })?;
        let _ = file.sync_all();
    }

    // Replace any corrupt/incomplete entry directory and atomically rename.
    remove_cache_entry_safely(&entry_dir)?;
    let staged_kept = staging.keep();
    if let Err(_) = fs::rename(&staged_kept, &entry_dir) {
        let _ = fs::remove_dir_all(&staged_kept);
        // A concurrent builder may have installed a valid entry.
        if let Ok(Some(manifest)) = check_cached_manifest(
            engines,
            &entry_dir,
            &identity,
            project.id,
            &seam,
            &integrity_key,
        )
        .await
        {
            return Ok(SeamAuditionOutcome {
                manifest,
                cache: SeamAuditionCacheStatus {
                    key: identity.cache_key.clone(),
                    hit: true,
                    rebuilt: false,
                    miss_reason: Some(miss_reason),
                    cache_namespace: SEAM_AUDITION_DIR.to_owned(),
                },
            });
        }
        return Err(ReviewError::canonical(
            ReviewErrorCode::Storage,
            SEAM_AUDITION_DIR,
            json!({"reason": "audition_cache_install_failed", "retryable": true}),
        )
        .retryable(true));
    }
    Ok(SeamAuditionOutcome {
        manifest,
        cache: SeamAuditionCacheStatus {
            key: identity.cache_key,
            hit: false,
            rebuilt: true,
            miss_reason: Some(miss_reason),
            cache_namespace: SEAM_AUDITION_DIR.to_owned(),
        },
    })
}

fn write_synced(path: &Path, bytes: &[u8]) -> Result<(), ReviewError> {
    let parent = path.parent().ok_or_else(|| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            SEAM_AUDITION_DIR,
            json!({"reason": "audition_temp_parent_missing", "retryable": true}),
        )
    })?;
    let mut temp = tempfile::Builder::new()
        .prefix(".tmp-audition-")
        .tempfile_in(parent)
        .map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::Storage,
                SEAM_AUDITION_DIR,
                json!({"reason": "audition_temp_create_failed", "retryable": true}),
            )
            .retryable(true)
        })?;
    use std::io::Write as _;
    temp.write_all(bytes).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            SEAM_AUDITION_DIR,
            json!({"reason": "audition_temp_write_failed", "retryable": true}),
        )
        .retryable(true)
    })?;
    temp.as_file().sync_all().map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            SEAM_AUDITION_DIR,
            json!({"reason": "audition_temp_sync_failed", "retryable": true}),
        )
        .retryable(true)
    })?;
    temp.persist(path).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            SEAM_AUDITION_DIR,
            json!({"reason": "audition_temp_persist_failed", "retryable": true}),
        )
        .retryable(true)
    })?;
    Ok(())
}

/// Generate (or reuse) the paired A/B seam audition for a fixed revision.
pub async fn ensure_seam_audition(
    engines: &Engines,
    workspace: &Arc<Workspace>,
    revision_id: Uuid,
    seam_id: &str,
    context_ms: Option<u32>,
) -> Result<SeamAuditionOutcome, ReviewError> {
    build_seam_audition_internal(engines, workspace, revision_id, seam_id, context_ms).await
}

fn read_artifact_from_manifest(
    workspace: &Workspace,
    manifest: &SeamAuditionManifest,
    side: SeamAuditionSideLabel,
) -> Result<SeamAuditionAudio, ReviewError> {
    let root = ensure_private_directory(&workspace.dir, &["review", "auditions"], false)?
        .ok_or_else(|| {
            ReviewError::canonical(
                ReviewErrorCode::MediaMissing,
                "$.artifact",
                json!({"reason": "audition_artifact_missing", "side": side.as_str(), "retryable": false}),
            )
        })?;
    let entry_dir = root.join(&manifest.cache_key);
    let meta = match side {
        SeamAuditionSideLabel::A => &manifest.a,
        SeamAuditionSideLabel::B => &manifest.b,
    };
    let path = entry_dir.join(side_filename(side));
    let artifact_meta = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(_) => {
            return Err(ReviewError::canonical(
                ReviewErrorCode::MediaMissing,
                "$.artifact",
                json!({"reason": "audition_artifact_missing", "side": side.as_str(), "retryable": true}),
            )
            .retryable(true));
        }
    };
    if artifact_meta.file_type().is_symlink()
        || !artifact_meta.file_type().is_file()
        || artifact_meta.len() != meta.size_bytes
    {
        return Err(ReviewError::canonical(
            ReviewErrorCode::MediaMissing,
            "$.artifact",
            json!({"reason": "audition_artifact_corrupt", "side": side.as_str(), "retryable": true}),
        )
        .retryable(true));
    }
    let bytes = fs::read(&path).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            "$.artifact",
            json!({"reason": "audition_artifact_read_failed", "side": side.as_str(), "retryable": true}),
        )
        .retryable(true)
    })?;
    let sha = crate::session::publish::sha256_hex(&bytes);
    if bytes.len() as u64 != meta.size_bytes || sha != meta.artifact_sha256 {
        return Err(ReviewError::canonical(
            ReviewErrorCode::MediaMissing,
            "$.artifact",
            json!({"reason": "audition_artifact_corrupt", "side": side.as_str(), "retryable": true}),
        )
        .retryable(true));
    }
    Ok(SeamAuditionAudio {
        bytes,
        content_sha256: sha,
        side,
        revision_id: meta.revision_id,
        seam_id: manifest.seam_id.clone(),
        cut_marker_ms: meta.cut_marker_ms,
        input_fingerprint: manifest.input_fingerprint.clone(),
    })
}

/// Ensure the audition and return the requested A/B audio bytes with hash and
/// cut-marker metadata. The returned bytes are re-validated against the
/// manifest; if a concurrent corruption is detected the cache entry is rebuilt
/// once.
pub async fn load_seam_audition_audio(
    engines: &Engines,
    workspace: &Arc<Workspace>,
    revision_id: Uuid,
    seam_id: &str,
    side: SeamAuditionSideLabel,
    context_ms: Option<u32>,
) -> Result<(SeamAuditionOutcome, SeamAuditionAudio), ReviewError> {
    let outcome = ensure_seam_audition(engines, workspace, revision_id, seam_id, context_ms).await?;
    match read_artifact_from_manifest(workspace, &outcome.manifest, side) {
        Ok(audio) => Ok((outcome, audio)),
        Err(_) => {
            // Drop/rebuild invalid entry once, then retry read.
            let context = validate_context_ms(context_ms)?;
            let project = workspace.snapshot().await;
            let data = build_revision_seam_data(
                workspace,
                &project,
                revision_id,
                &SeamReviewOptions::default(),
            )?;
            let seam = data
                .collected
                .iter()
                .find(|seam| seam.id == seam_id)
                .cloned()
                .ok_or_else(|| {
                    ReviewError::canonical(
                        ReviewErrorCode::SeamNotFound,
                        "$.seam_id",
                        json!({"reason": "seam_not_found", "retryable": false}),
                    )
                })?;
            let parent = project.revision(seam.parent_revision_id).map_err(|_| {
                ReviewError::canonical(
                    ReviewErrorCode::ParentRevisionMissing,
                    "$.seam_id",
                    json!({"reason": "parent_revision_missing", "retryable": false}),
                )
            })?;
            let child = project.revision(revision_id).map_err(|_| {
                ReviewError::canonical(
                    ReviewErrorCode::RevisionNotFound,
                    "$.version",
                    json!({"reason": "revision_not_found", "retryable": false}),
                )
            })?;
            let identity = compute_identity(&project, parent, child, &seam, context)?;
            if let Some(root) = ensure_private_directory(&workspace.dir, &["review", "auditions"], false)? {
                remove_cache_entry_safely(&root.join(&identity.cache_key))?;
            }
            let rebuilt = ensure_seam_audition(engines, workspace, revision_id, seam_id, context_ms).await?;
            let audio = read_artifact_from_manifest(workspace, &rebuilt.manifest, side)?;
            Ok((rebuilt, audio))
        }
    }
}

/// Logical cache root relative to workspace data directory (no absolute path).
pub fn audition_cache_namespace() -> &'static str {
    SEAM_AUDITION_DIR
}
