//! C05：口播接缝审片、剪前剪后试听与版本绑定的本机审片服务。
//!
//! 本模块在现有 T14-A 纯函数报告层（[`seam_report`]）之上增加：
//! - 从已提交的 C02/C04 接缝记录与固定版本派生接缝审片输入；
//! - 默认最高风险三处、按 ID 取其余、分页/上限/稳定排序与空报告；
//! - 版本绑定、不可变且带输入指纹的约 6 秒 A/B 试听（[`audition`]）；
//! - 只读风险报告（不增版、不自动标记认可）与人工判断分列；
//! - 最多一次、已批准范围内的安全修正试验（恢复被删源区间），失败/无改善/
//!   预算不足/保护锁冲突均零版本写入并保持原版本；
//! - 版本绑定的预览重试（只走 B02 worker，不新增版本）。
//!
//! 所有返回给客户端的错误只包含稳定代码、逻辑路径与白名单安全字段；不包含
//! 工作区绝对路径、会话令牌或原始自由文本。

pub mod audition;
pub mod seam_report;

pub use audition::*;
pub use seam_report::*;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, OnceLock},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::{
    application::speech::{
        self,
        index::{self, SpeechIndexDegradationReason, SpeechIndexDocument},
        load_revision_speech_records,
        natural::{self, NaturalExecutionKind},
        protection::{
            self, ProtectionError, ProtectionErrorCode, RevisionProtectionState,
        },
        SpeechApplicationError, SpeechApplicationErrorCode,
    },
    media::Engines,
    preview_tasks::worker::{
        self as preview_worker, PreviewReport, PreviewRunOutcome,
    },
    project::{
        self, Edit, Operation, PreviewState, Project, Revision, Turn,
    },
    session::{self, CommitError, CommitPrecheck, CommitRequest},
    speech::SpeechFrameRange,
    store::Workspace,
};

pub const REVIEW_SEAMS_SCHEMA_VERSION: &str = "cutline.review_seams.v1";
pub const REVIEW_PREVIEW_RETRY_SCHEMA_VERSION: &str = "cutline.preview_retry.v1";
pub const SAFE_CORRECTION_SCHEMA_VERSION: &str = "cutline.review_trial.v1";
pub const SAFE_CORRECTION_RECORD_SCHEMA_VERSION: u32 = 1;
pub const REVIEW_PAGE_DEFAULT_LIMIT: usize = 3;
pub const REVIEW_PAGE_MAX_LIMIT: usize = 100;
pub const REVIEW_EVIDENCE_PAGE_MAX_LIMIT: usize = 200;
pub const REVIEW_FRAME_LIMIT: i64 = i64::MAX / 4;

const REVIEW_TRIAL_DIR: &str = "review/trials";
const REVIEW_TRIAL_FILE_PREFIX: &str = ".tmp-review-trial-";
const MAX_TRIAL_RECORD_BYTES: u64 = 2 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Structured review errors (safe, no absolute paths / tokens / free text)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewErrorCode {
    InvalidRequest,
    ProjectMismatch,
    ProjectNotFound,
    RevisionNotFound,
    SeamNotFound,
    ParentRevisionMissing,
    CorruptRecord,
    CorruptProtection,
    Conflict,
    RequestConflict,
    StaleRevision,
    ParentConflict,
    LockedRegion,
    #[serde(rename = "audition_no_audio")]
    NoAudio,
    #[serde(rename = "audition_media_missing")]
    MediaMissing,
    PreviewFailed,
    TrialNotHighRisk,
    TrialScopeRejected,
    TrialNoMargin,
    TrialNotRestorable,
    TrialBudgetExhausted,
    Storage,
}

impl ReviewErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::ProjectMismatch => "project_mismatch",
            Self::ProjectNotFound => "project_not_found",
            Self::RevisionNotFound => "revision_not_found",
            Self::SeamNotFound => "seam_not_found",
            Self::ParentRevisionMissing => "parent_revision_missing",
            Self::CorruptRecord => "corrupt_record",
            Self::CorruptProtection => "corrupt_protection",
            Self::Conflict => "conflict",
            Self::RequestConflict => "request_conflict",
            Self::StaleRevision => "stale_revision",
            Self::ParentConflict => "parent_conflict",
            Self::LockedRegion => "locked_region",
            Self::NoAudio => "audition_no_audio",
            Self::MediaMissing => "audition_media_missing",
            Self::PreviewFailed => "preview_failed",
            Self::TrialNotHighRisk => "trial_not_high_risk",
            Self::TrialScopeRejected => "trial_scope_rejected",
            Self::TrialNoMargin => "trial_no_margin",
            Self::TrialNotRestorable => "trial_not_restorable",
            Self::TrialBudgetExhausted => "trial_budget_exhausted",
            Self::Storage => "storage",
        }
    }

    pub const fn safe_message(self) -> &'static str {
        match self {
            Self::InvalidRequest => "审片请求无效",
            Self::ProjectMismatch => "项目身份不匹配",
            Self::ProjectNotFound => "找不到该项目",
            Self::RevisionNotFound => "找不到指定剪辑版本",
            Self::SeamNotFound => "找不到指定接缝",
            Self::ParentRevisionMissing => "接缝的父版本不存在",
            Self::CorruptRecord => "审片相关记录损坏，已拒绝处理",
            Self::CorruptProtection => "保护记录损坏或不一致，已拒绝修改",
            Self::Conflict => "审片状态冲突",
            Self::RequestConflict => "请求号已用于不同内容",
            Self::StaleRevision => "版本已变化，请重新读取固定版本",
            Self::ParentConflict => "提交时父版本已变化",
            Self::LockedRegion => "目标位于锁定或人工保护区域",
            Self::NoAudio => "目标版本没有可用音轨",
            Self::MediaMissing => "目标版本缺少可读媒体文件",
            Self::PreviewFailed => "预览生成失败",
            Self::TrialNotHighRisk => "当前接缝不是高风险，未执行安全修正试验",
            Self::TrialScopeRejected => "候选或批准范围不满足安全修正试验要求",
            Self::TrialNoMargin => "目标接缝没有可恢复余量",
            Self::TrialNotRestorable => "目标接缝无法按批准范围恢复",
            Self::TrialBudgetExhausted => "安全修正试验预算已用尽",
            Self::Storage => "无法访问本机审片存储",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewError {
    pub code: ReviewErrorCode,
    pub path: String,
    pub message: String,
    pub context: Value,
    pub retryable: bool,
}

impl ReviewError {
    pub fn new(
        code: ReviewErrorCode,
        path: impl Into<String>,
        message: impl Into<String>,
        context: Value,
    ) -> Self {
        Self {
            code,
            path: path.into(),
            message: message.into(),
            context,
            retryable: false,
        }
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn canonical(code: ReviewErrorCode, path: impl Into<String>, context: Value) -> Self {
        Self::new(code, path, code.safe_message(), context)
    }

    pub fn invalid(reason: &'static str, path: impl Into<String>) -> Self {
        Self::canonical(
            ReviewErrorCode::InvalidRequest,
            path,
            json!({"reason": reason, "retryable": false}),
        )
    }
}

impl std::fmt::Display for ReviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} at {}: {}", self.code.as_str(), self.path, self.message)
    }
}

impl std::error::Error for ReviewError {}

// ---------------------------------------------------------------------------
// Fixed revision and safe identifiers
// ---------------------------------------------------------------------------

pub fn resolve_fixed_revision(project: &Project, raw: &str) -> Result<Uuid, ReviewError> {
    if raw.trim().is_empty() || raw != raw.trim() || raw.chars().any(char::is_control) {
        return Err(ReviewError::canonical(
            ReviewErrorCode::InvalidRequest,
            "$.version",
            json!({"reason": "invalid_revision_identifier", "retryable": false}),
        ));
    }
    let lower = raw.to_ascii_lowercase();
    if matches!(lower.as_str(), "current" | "latest" | "null" | "none" | "empty") {
        return Err(ReviewError::canonical(
            ReviewErrorCode::InvalidRequest,
            "$.version",
            json!({"reason": "unstable_revision_alias", "retryable": false}),
        ));
    }
    project.resolve_revision_id(raw).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::RevisionNotFound,
            "$.version",
            json!({"reason": "revision_not_found", "retryable": false}),
        )
    })
}

fn validate_identifier(value: &str, path: &str, kind: &str) -> Result<(), ReviewError> {
    if value.is_empty()
        || value.trim() != value
        || value.chars().count() > 128
        || value.chars().any(|ch| {
            ch.is_control()
                || matches!(ch as u32, 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x2069 | 0xFEFF)
        })
    {
        return Err(ReviewError::canonical(
            ReviewErrorCode::InvalidRequest,
            path,
            json!({"reason": "invalid_identifier", "kind": kind, "retryable": false}),
        ));
    }
    Ok(())
}

fn validate_request_id(value: &str) -> Result<(), ReviewError> {
    session::validate_request_id(value).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::InvalidRequest,
            "$.request_id",
            json!({"reason": "invalid_request_id", "retryable": false}),
        )
    })
}

// ---------------------------------------------------------------------------
// Revision seam derivation (C02/C04 records -> T14-A explicit input)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct CollectedSeam {
    pub id: String,
    pub base_id: String,
    pub kind: SeamKind,
    pub record_revision_id: Uuid,
    pub parent_revision_id: Uuid,
    pub parent_seam_frame: i64,
    pub child_seam_frame: i64,
    pub removed_source_range: Option<SpeechFrameRange>,
    pub removed_timeline_range_parent: Option<SpeechFrameRange>,
    pub recoverable_source_range: Option<SpeechFrameRange>,
    pub restored_source_range: Option<SpeechFrameRange>,
    pub source_id: Option<String>,
    pub asset_id: Option<Uuid>,
    pub speed: Option<f32>,
    pub breath_available: Option<bool>,
    pub left_clip_id: Option<Uuid>,
    pub right_clip_id: Option<Uuid>,
    pub evidence_code: &'static str,
}

#[derive(Clone, Debug)]
pub struct SeamReviewOptions {
    pub audio: Option<SeamAudioInput>,
    pub prior_review: Option<SeamPriorReviewInput>,
    /// C05 content binding for `prior_review`: must equal the report's
    /// `content_fingerprint` for the same fixed revision and inputs. Missing
    /// or mismatched fingerprints keep manual confirmation stale/unconfirmed.
    pub prior_review_fingerprint: Option<String>,
    pub generated_for: Option<String>,
}

impl Default for SeamReviewOptions {
    fn default() -> Self {
        Self {
            audio: None,
            prior_review: None,
            prior_review_fingerprint: None,
            generated_for: None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RevisionSeamData {
    pub project_id: Uuid,
    pub revision_id: Uuid,
    pub revision_number: usize,
    pub revision_fingerprint: String,
    pub content_fingerprint: String,
    pub prior_fingerprint_status: String,
    pub snapshot_id: Option<String>,
    pub generated_for: Option<String>,
    pub report: SeamReviewReport,
    pub collected: Vec<CollectedSeam>,
    pub evidence_gaps: Vec<SeamEvidenceGap>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamEvidenceGap {
    pub gap_id: String,
    pub clip_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sentence_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub word_id: Option<String>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_range: Option<SeamFrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline_range: Option<SeamFrameRange>,
}

fn frame_range(range: SpeechFrameRange) -> SeamFrameRange {
    SeamFrameRange::new(range.start_frame, range.end_frame)
}

fn degradation_reason_code(reason: SpeechIndexDegradationReason) -> &'static str {
    match reason {
        SpeechIndexDegradationReason::MissingWordTiming => "missing_word_timing",
        SpeechIndexDegradationReason::InvalidWordTiming => "invalid_word_timing",
        SpeechIndexDegradationReason::CrossCutWord => "cross_cut_word",
        SpeechIndexDegradationReason::SentenceCrossesCut => "sentence_crosses_cut",
        SpeechIndexDegradationReason::TransitionOverlap => "transition_overlap",
        SpeechIndexDegradationReason::SpeedBoundaryDegenerate => "speed_boundary_degenerate",
        SpeechIndexDegradationReason::NoSourceMargin => "no_source_margin",
        SpeechIndexDegradationReason::NonIntegralBoundary => "non_integral_boundary",
        SpeechIndexDegradationReason::GapContainsRemovedWords => "gap_contains_removed_words",
    }
}

pub(crate) fn canonical_json(value: &Value) -> Vec<u8> {
    fn walk(value: &Value, out: &mut String) {
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Value::Number(value) => out.push_str(&value.to_string()),
            Value::String(value) => out.push_str(&serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())),
            Value::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    walk(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                out.push('{');
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for (index, key) in keys.into_iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into()));
                    out.push(':');
                    walk(&map[key], out);
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    walk(value, &mut out);
    out.into_bytes()
}

pub fn revision_content_fingerprint(revision: &Revision) -> String {
    let value = serde_json::to_value(revision).unwrap_or(Value::Null);
    session::publish::sha256_hex(&canonical_json(&value))
}

pub fn mix_fingerprint(revision: &Revision) -> String {
    let value = serde_json::to_value(&revision.mix).unwrap_or(Value::Null);
    session::publish::sha256_hex(&canonical_json(&value))
}

pub(crate) fn adjacent_content_fingerprint(
    project: &Project,
    revision: &Revision,
    marker_frame: i64,
    window_start_frame: i64,
    window_end_frame: i64,
) -> String {
    let mut selected: Vec<Value> = Vec::new();
    let mut seen: HashSet<Uuid> = HashSet::new();
    for (index, clip) in revision.clips.iter().enumerate() {
        let start = clip.start_frame;
        let end = clip.start_frame + clip.duration().max(0);
        let intersects_window = start < window_end_frame && window_start_frame < end;
        let near_marker = (index > 0 && revision.clips[index - 1].start_frame < window_end_frame
            && window_start_frame < revision.clips[index - 1].start_frame + revision.clips[index - 1].duration().max(0))
            || (index + 1 < revision.clips.len()
                && revision.clips[index + 1].start_frame < window_end_frame
                && window_start_frame < revision.clips[index + 1].start_frame + revision.clips[index + 1].duration().max(0));
        let touches_marker_side = (start <= marker_frame && marker_frame <= end)
            || end == marker_frame
            || start == marker_frame;
        if intersects_window || near_marker || touches_marker_side {
            if seen.insert(clip.id) {
                let asset = project.asset(clip.asset_id).ok().map(|asset| {
                    json!({
                        "id": asset.id,
                        "frames": asset.frames,
                        "has_audio": asset.has_audio,
                    })
                });
                selected.push(json!({
                    "index": index,
                    "clip": clip,
                    "asset": asset,
                }));
            }
        }
    }
    session::publish::sha256_hex(&canonical_json(&json!({
        "revision_id": revision.id,
        "rate": revision.rate,
        "frames": revision.frames,
        "clips": selected,
    })))
}

fn resolve_record_asset(
    project: &Project,
    asset_map: &BTreeMap<String, Uuid>,
    source: &str,
) -> Option<Uuid> {
    if let Some(id) = asset_map.get(source)
        && project.asset(*id).is_ok()
    {
        return Some(*id);
    }
    if let Ok(id) = source.parse::<Uuid>()
        && project.asset(id).is_ok()
    {
        return Some(id);
    }
    if let Ok(id) = project.resolve_asset_id(source)
        && project.asset(id).is_ok()
    {
        return Some(id);
    }
    None
}

#[derive(Clone, Debug)]
struct ResolvedRemovedGap {
    seam_id: String,
    left_clip_id: Option<Uuid>,
    right_clip_id: Option<Uuid>,
    child_seam_frame: i64,
    residual_source_range: SpeechFrameRange,
}

fn clip_end_frame(clip: &crate::project::Clip) -> i64 {
    clip.start_frame + clip.duration()
}

fn parent_clip_uuid_for_record(
    project: &Project,
    parent_revision_id: Uuid,
    clip_id: &str,
) -> Option<Uuid> {
    let parent = project.revision(parent_revision_id).ok()?;
    project::resolve_clip_id(&parent.clips, clip_id).ok()
}

fn find_record_anchor_ids(
    revision: &Revision,
    asset_id: Uuid,
    removed: SpeechFrameRange,
    parent_clip_uuid: Option<Uuid>,
    record_frame: i64,
) -> Result<(Option<usize>, Option<usize>), ReviewError> {
    let mut left_candidates: Vec<usize> = Vec::new();
    for (index, clip) in revision.clips.iter().enumerate() {
        if clip.asset_id == asset_id
            && clip_end_frame(clip) == record_frame
            && clip.out_frame == removed.start_frame
        {
            left_candidates.push(index);
        }
    }
    if left_candidates.is_empty()
        && let Some(parent_uuid) = parent_clip_uuid
    {
        for (index, clip) in revision.clips.iter().enumerate() {
            if clip.asset_id == asset_id
                && clip.id == parent_uuid
                && clip.out_frame <= removed.start_frame
                && clip.in_frame < removed.start_frame
            {
                left_candidates.push(index);
            }
        }
    }
    let mut right_candidates: Vec<usize> = Vec::new();
    for (index, clip) in revision.clips.iter().enumerate() {
        if clip.asset_id == asset_id
            && clip.start_frame == record_frame
            && clip.in_frame == removed.end_frame
        {
            right_candidates.push(index);
        }
    }
    if right_candidates.is_empty()
        && let Some(parent_uuid) = parent_clip_uuid
    {
        for (index, clip) in revision.clips.iter().enumerate() {
            if clip.asset_id == asset_id
                && clip.id == parent_uuid
                && clip.in_frame >= removed.end_frame
                && clip.out_frame > removed.end_frame
            {
                right_candidates.push(index);
            }
        }
    }
    left_candidates.sort_unstable();
    left_candidates.dedup();
    right_candidates.sort_unstable();
    right_candidates.dedup();
    if left_candidates.len() > 1 || right_candidates.len() > 1 {
        return Err(ReviewError::canonical(
            ReviewErrorCode::CorruptRecord,
            "review.seams",
            json!({
                "reason": "seam_anchor_ambiguous",
                "revision_id": revision.id,
                "left_candidates": left_candidates.len(),
                "right_candidates": right_candidates.len(),
                "retryable": false,
            }),
        ));
    }
    Ok((
        left_candidates.first().copied(),
        right_candidates.first().copied(),
    ))
}

#[derive(Clone, Debug)]
struct SourceInstanceBlock {
    indices: Vec<usize>,
}

fn source_instance_blocks(revision: &Revision, asset_id: Uuid) -> Vec<SourceInstanceBlock> {
    let clips = &revision.clips;
    let mut blocks: Vec<SourceInstanceBlock> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    for (index, clip) in clips.iter().enumerate() {
        if clip.asset_id != asset_id {
            continue;
        }
        let starts_new_block = match current.last() {
            None => true,
            Some(&previous_index) => {
                let previous = &clips[previous_index];
                // Different-asset clips inserted between same-source pieces do
                // not create a new source instance. Only a source reset/overlap
                // (reused instance) starts a new block; clip timeline gaps are
                // represented inside the same block and checked for flushness.
                clip.in_frame < previous.out_frame
            }
        };
        if starts_new_block {
            if !current.is_empty() {
                blocks.push(SourceInstanceBlock {
                    indices: std::mem::take(&mut current),
                });
            }
            current.push(index);
        } else {
            current.push(index);
        }
    }
    if !current.is_empty() {
        blocks.push(SourceInstanceBlock { indices: current });
    }
    blocks
}

#[derive(Clone, Debug)]
struct SourceGapCandidate {
    left_idx: Option<usize>,
    right_idx: Option<usize>,
    timeline_frame: i64,
    source_range: SpeechFrameRange,
    block_clip_ids: Vec<Uuid>,
}

fn source_gap_candidates(
    revision: &Revision,
    asset_id: Uuid,
    removed: SpeechFrameRange,
) -> Vec<SourceGapCandidate> {
    let clips = &revision.clips;
    if removed.end_frame <= removed.start_frame {
        return Vec::new();
    }
    let blocks = source_instance_blocks(revision, asset_id);
    if blocks.is_empty() {
        return Vec::new();
    }
    // Gaps touching the original removed boundary are also kept: a later
    // edit may have expanded/merged the cut on either side, and restoring only
    // the original interior range must still expose the residual seam.
    let overlaps_removed = |start: i64, end: i64| {
        start <= removed.end_frame && removed.start_frame <= end && start < end
    };
    let mut candidates = Vec::new();
    for block in blocks {
        let block_clip_ids: Vec<Uuid> = block.indices.iter().map(|&index| clips[index].id).collect();
        // Current source gaps between flush same-asset clips in this instance
        // block (including a piece inserted inside an old gap).
        for pair in block.indices.windows(2) {
            let (left_index, right_index) = (pair[0], pair[1]);
            let left = &clips[left_index];
            let right = &clips[right_index];
            if left.out_frame >= right.in_frame {
                continue;
            }
            if !overlaps_removed(left.out_frame, right.in_frame) {
                continue;
            }
            // Same-source clips may be separated in the timeline by an
            // inserted different-asset clip. Keep exactly one logical residual
            // gap anchored at the left A boundary; restore will explicitly
            // reject non-flush left/right geometry instead of duplicating the
            // full removed range across block edges.
            candidates.push(SourceGapCandidate {
                left_idx: Some(left_index),
                right_idx: Some(right_index),
                timeline_frame: clip_end_frame(left),
                source_range: SpeechFrameRange::new(left.out_frame, right.in_frame),
                block_clip_ids: block_clip_ids.clone(),
            });
        }
        // Prefix gap at the start of this instance block (no left clip remains
        // for this instance, even if earlier timeline instances exist).
        let first_index = block.indices[0];
        let first = &clips[first_index];
        let prefix_start = removed.start_frame;
        let prefix_end = first.in_frame.min(removed.end_frame);
        if first.in_frame > removed.start_frame
            && prefix_end > prefix_start
            && overlaps_removed(prefix_start, prefix_end)
        {
            candidates.push(SourceGapCandidate {
                left_idx: None,
                right_idx: Some(first_index),
                timeline_frame: first.start_frame,
                source_range: SpeechFrameRange::new(prefix_start, prefix_end),
                block_clip_ids: block_clip_ids.clone(),
            });
        }
        // Suffix gap at the end of this instance block (no right clip remains
        // for this instance, even if later timeline instances exist).
        let last_index = *block.indices.last().expect("non-empty block");
        let last = &clips[last_index];
        let suffix_start = last.out_frame.max(removed.start_frame);
        let suffix_end = removed.end_frame;
        if last.out_frame < removed.end_frame
            && suffix_end > suffix_start
            && overlaps_removed(suffix_start, suffix_end)
        {
            candidates.push(SourceGapCandidate {
                left_idx: Some(last_index),
                right_idx: None,
                timeline_frame: clip_end_frame(last),
                source_range: SpeechFrameRange::new(suffix_start, suffix_end),
                block_clip_ids,
            });
        }
    }
    candidates.sort_by(|left, right| {
        left.source_range
            .start_frame
            .cmp(&right.source_range.start_frame)
            .then_with(|| left.timeline_frame.cmp(&right.timeline_frame))
            .then_with(|| left.left_idx.cmp(&right.left_idx))
            .then_with(|| left.right_idx.cmp(&right.right_idx))
    });
    candidates.dedup_by(|left, right| {
        left.left_idx == right.left_idx
            && left.right_idx == right.right_idx
            && left.timeline_frame == right.timeline_frame
            && left.source_range == right.source_range
    });
    candidates
}

fn resolve_removed_gaps_on_revision(
    revision: &Revision,
    asset_id: Uuid,
    removed: SpeechFrameRange,
    record_frame: i64,
    preferred_left_id: Option<Uuid>,
    preferred_right_id: Option<Uuid>,
    direct_record: bool,
    base_seam_id: &str,
) -> Result<Vec<ResolvedRemovedGap>, ReviewError> {
    if removed.end_frame <= removed.start_frame {
        return Ok(Vec::new());
    }
    let missing_anchor = || {
        ReviewError::canonical(
            ReviewErrorCode::CorruptRecord,
            "review.seams",
            json!({
                "reason": "seam_anchor_missing",
                "revision_id": revision.id,
                "retryable": false,
            }),
        )
    };
    let candidates = source_gap_candidates(revision, asset_id, removed);
    if candidates.is_empty() {
        return if direct_record {
            Err(missing_anchor())
        } else {
            Ok(Vec::new())
        };
    }
    let hint_ids: Vec<Uuid> = [preferred_left_id, preferred_right_id]
        .into_iter()
        .flatten()
        .collect();
    let hints_present_in_target = hint_ids
        .iter()
        .any(|hint| revision.clips.iter().any(|clip| clip.id == *hint));
    let mut selected: Vec<SourceGapCandidate> = if !hint_ids.is_empty() {
        if !hints_present_in_target {
            // The record's historical clip/instance lineage is gone in the
            // target revision. Never fall back to a new single gap in another
            // same-source instance or a later unrelated ordinary cut.
            return if direct_record {
                Err(missing_anchor())
            } else {
                Ok(Vec::new())
            };
        }
        let matching: Vec<SourceGapCandidate> = candidates
            .iter()
            .filter(|candidate| {
                hint_ids
                    .iter()
                    .any(|hint| candidate.block_clip_ids.contains(hint))
            })
            .cloned()
            .collect();
        if matching.is_empty() {
            // The known instance block still exists but has no remaining gap
            // for this record (fully restored or changed away).
            return if direct_record {
                Err(missing_anchor())
            } else {
                Ok(Vec::new())
            };
        }
        matching
    } else if candidates.len() == 1 {
        candidates
    } else {
        let exact: Vec<SourceGapCandidate> = candidates
            .iter()
            .filter(|candidate| candidate.timeline_frame == record_frame)
            .cloned()
            .collect();
        if exact.len() == 1 {
            exact
        } else {
            return Err(ReviewError::canonical(
                ReviewErrorCode::CorruptRecord,
                "review.seams",
                json!({
                    "reason": "seam_anchor_ambiguous",
                    "revision_id": revision.id,
                    "candidate_count": candidates.len(),
                    "retryable": false,
                }),
            ));
        }
    };
    selected.sort_by(|left, right| {
        left.source_range
            .start_frame
            .cmp(&right.source_range.start_frame)
            .then_with(|| left.timeline_frame.cmp(&right.timeline_frame))
            .then_with(|| left.left_idx.cmp(&right.left_idx))
            .then_with(|| left.right_idx.cmp(&right.right_idx))
    });
    selected.dedup_by(|left, right| {
        left.left_idx == right.left_idx
            && left.right_idx == right.right_idx
            && left.timeline_frame == right.timeline_frame
            && left.source_range == right.source_range
    });
    let mut used_ids = HashSet::new();
    let mut resolved = Vec::with_capacity(selected.len());
    for candidate in selected {
        let touches_start = candidate.source_range.start_frame <= removed.start_frame
            && removed.start_frame <= candidate.source_range.end_frame;
        let touches_end = candidate.source_range.start_frame <= removed.end_frame
            && removed.end_frame <= candidate.source_range.end_frame;
        let mut seam_id = if touches_start {
            base_seam_id.to_owned()
        } else if touches_end {
            format!("{base_seam_id}-tail")
        } else {
            // Stable interior suffix relative to the original removed start;
            // inserting/restoring other residuals does not renumber it.
            let offset = (candidate.source_range.start_frame - removed.start_frame).max(1);
            format!("{base_seam_id}-mid-{offset}")
        };
        if !used_ids.insert(seam_id.clone()) {
            let mut ordinal = 2usize;
            loop {
                let candidate_id = format!("{seam_id}-{ordinal}");
                if used_ids.insert(candidate_id.clone()) {
                    seam_id = candidate_id;
                    break;
                }
                ordinal += 1;
            }
        }
        resolved.push(ResolvedRemovedGap {
            seam_id,
            left_clip_id: candidate.left_idx.map(|index| revision.clips[index].id),
            right_clip_id: candidate.right_idx.map(|index| revision.clips[index].id),
            child_seam_frame: candidate.timeline_frame,
            residual_source_range: candidate.source_range,
        });
    }
    Ok(resolved)
}

fn project_source_range_to_parent_timeline(
    parent_revision: Option<&Revision>,
    parent_clip_uuid: Option<Uuid>,
    range: SpeechFrameRange,
    fallback: SpeechFrameRange,
) -> SpeechFrameRange {
    let Some(parent) = parent_revision else {
        return fallback;
    };
    let Some(clip) = parent_clip_uuid
        .and_then(|id| parent.clips.iter().find(|clip| clip.id == id))
        .or_else(|| {
            parent.clips.iter().find(|clip| {
                clip.in_frame <= range.start_frame && range.end_frame <= clip.out_frame
            })
        })
    else {
        return fallback;
    };
    let map = |source: i64| -> Option<i64> {
        let offset = source.checked_sub(clip.in_frame)?;
        if offset < 0 {
            return None;
        }
        let timeline_offset = if (clip.speed - 1.0).abs() < 1e-4 {
            offset
        } else {
            (offset as f64 / f64::from(clip.speed)).round() as i64
        };
        clip.start_frame.checked_add(timeline_offset)
    };
    match (map(range.start_frame), map(range.end_frame)) {
        (Some(start), Some(end)) if end > start => SpeechFrameRange::new(start, end),
        (Some(start), _) => SpeechFrameRange::new(start, start + fallback.len().max(1)),
        _ => fallback,
    }
}

fn clip_speed_in_revision(revision: &Revision, left: Option<Uuid>, right: Option<Uuid>) -> f32 {
    left.and_then(|id| revision.clips.iter().find(|clip| clip.id == id))
        .or_else(|| right.and_then(|id| revision.clips.iter().find(|clip| clip.id == id)))
        .map(|clip| clip.speed)
        .unwrap_or(1.0)
}

fn anchor_ids_for_other_revision(
    project: &Project,
    record_revision_id: Uuid,
    _target_revision_id: Uuid,
    asset_id: Uuid,
    removed: SpeechFrameRange,
    parent_clip_uuid: Option<Uuid>,
    record_frame: i64,
) -> Result<(Option<Uuid>, Option<Uuid>), ReviewError> {
    let Some(record_revision) = project.revision(record_revision_id).ok() else {
        return Ok((None, None));
    };
    let (left_index, right_index) = find_record_anchor_ids(
        record_revision,
        asset_id,
        removed,
        parent_clip_uuid,
        record_frame,
    )?;
    Ok((
        left_index.map(|index| record_revision.clips[index].id),
        right_index.map(|index| record_revision.clips[index].id),
    ))
}

fn collect_chain(project: &Project, revision_id: Uuid) -> Result<Vec<Uuid>, ReviewError> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor = Some(revision_id);
    while let Some(id) = cursor {
        if !seen.insert(id) {
            return Err(ReviewError::canonical(
                ReviewErrorCode::CorruptRecord,
                "review.revision_chain",
                json!({"reason": "revision_cycle", "revision_id": id, "retryable": false}),
            ));
        }
        let revision = project.revision(id).map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::RevisionNotFound,
                "$.version",
                json!({"reason": "revision_chain_missing", "revision_id": id, "retryable": false}),
            )
        })?;
        chain.push(id);
        cursor = revision.parent;
    }
    Ok(chain)
}

fn removed_gap_persists_before_target(
    project: &Project,
    chain: &[Uuid],
    record_chain_index: usize,
    asset_id: Uuid,
    removed: SpeechFrameRange,
    record_frame: i64,
    preferred_left_id: Option<Uuid>,
    preferred_right_id: Option<Uuid>,
    base_seam_id: &str,
) -> Result<bool, ReviewError> {
    // A record is retired once any intermediate descendant revision on the
    // path to the target had no corresponding residual gap. Later unrelated
    // cuts (even in the same instance/source range) must not resurrect it.
    for index in (1..record_chain_index).rev() {
        let Some(revision) = project.revision(chain[index]).ok() else {
            return Ok(false);
        };
        let gaps = resolve_removed_gaps_on_revision(
            revision,
            asset_id,
            removed,
            record_frame,
            preferred_left_id,
            preferred_right_id,
            false,
            base_seam_id,
        )?;
        if gaps.is_empty() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn collect_seams_in_chain(
    workspace: &Workspace,
    project: &Project,
    target_revision: &Revision,
) -> Result<Vec<CollectedSeam>, ReviewError> {
    let chain = collect_chain(project, target_revision.id)?;
    let mut collected_by_id: HashMap<String, CollectedSeam> = HashMap::new();
    let mut insert_seam = |seam: CollectedSeam| -> Result<(), ReviewError> {
        if let Some(existing) = collected_by_id.get(&seam.id) {
            if existing.child_seam_frame != seam.child_seam_frame
                || existing.left_clip_id != seam.left_clip_id
                || existing.right_clip_id != seam.right_clip_id
                || existing.removed_source_range != seam.removed_source_range
            {
                return Err(ReviewError::canonical(
                    ReviewErrorCode::CorruptRecord,
                    "review.seams",
                    json!({
                        "reason": "duplicate_seam_id_geometry",
                        "seam_id": seam.id,
                        "retryable": false,
                    }),
                ));
            }
            return Ok(());
        }
        collected_by_id.insert(seam.id.clone(), seam);
        Ok(())
    };
    for (chain_index, ancestor) in chain.iter().copied().enumerate() {
        // Speech revision records (C02/C04 strict speech commits/restores).
        if let Some(record) = load_revision_speech_records(workspace, ancestor)
            .map_err(map_speech_error)?
        {
            for seam in &record.seam_records {
                let asset = resolve_record_asset(project, &record.asset_map, &seam.left_source)
                    .or_else(|| resolve_record_asset(project, &record.asset_map, &seam.right_source));
                let Some(asset_id) = asset else { continue };
                let parent_clip_uuid = parent_clip_uuid_for_record(
                    project,
                    record.parent_revision_id,
                    &seam.clip_id,
                );
                let record_frame = seam.resulting_seam_timeline_frame;
                let direct_record = record.revision_id == target_revision.id;
                let (preferred_left, preferred_right) = anchor_ids_for_other_revision(
                    project,
                    record.revision_id,
                    target_revision.id,
                    asset_id,
                    seam.removed_source_range,
                    parent_clip_uuid,
                    record_frame,
                )?;
                let base_id = format!("sr-{}-{}", record.revision_id, seam.edit_index);
                if !removed_gap_persists_before_target(
                    project,
                    &chain,
                    chain_index,
                    asset_id,
                    seam.removed_source_range,
                    record_frame,
                    preferred_left,
                    preferred_right,
                    &base_id,
                )? {
                    continue;
                }
                let gaps = resolve_removed_gaps_on_revision(
                    target_revision,
                    asset_id,
                    seam.removed_source_range,
                    record_frame,
                    preferred_left,
                    preferred_right,
                    direct_record,
                    &base_id,
                )?;
                for gap in gaps {
                    let speed = clip_speed_in_revision(target_revision, gap.left_clip_id, gap.right_clip_id);
                    let parent_revision = project.revision(record.parent_revision_id).ok();
                    let parent_range = project_source_range_to_parent_timeline(
                        parent_revision,
                        parent_clip_uuid,
                        gap.residual_source_range,
                        seam.removed_timeline_range,
                    );
                    let parent_seam_frame = parent_range.start_frame;
                    insert_seam(CollectedSeam {
                        id: gap.seam_id,
                        base_id: base_id.clone(),
                        kind: SeamKind::RemoveWords,
                        record_revision_id: record.revision_id,
                        parent_revision_id: record.parent_revision_id,
                        parent_seam_frame,
                        child_seam_frame: gap.child_seam_frame,
                        removed_source_range: Some(gap.residual_source_range),
                        removed_timeline_range_parent: Some(parent_range),
                        recoverable_source_range: Some(seam.recoverable_source_range),
                        restored_source_range: None,
                        source_id: Some(asset_id.to_string()),
                        asset_id: Some(asset_id),
                        speed: Some(speed),
                        breath_available: None,
                        left_clip_id: gap.left_clip_id,
                        right_clip_id: gap.right_clip_id,
                        evidence_code: "speech_remove_words",
                    })?;
                }
            }
            for join in &record.join_records {
                let asset = resolve_record_asset(project, &record.asset_map, &join.left_source)
                    .or_else(|| resolve_record_asset(project, &record.asset_map, &join.right_source));
                let Some(asset_id) = asset else { continue };
                let direct_record = record.revision_id == target_revision.id;
                let Some(record_child) = project.revision(record.revision_id).ok() else {
                    continue;
                };
                let inserted_in_record = record_child.clips.iter().find(|clip| {
                    clip.asset_id == asset_id
                        && clip.start_frame == join.timeline_insert_frame
                        && clip.in_frame <= join.restored_source_range.start_frame
                        && clip.out_frame >= join.restored_source_range.end_frame
                });
                let Some(inserted_in_record) = inserted_in_record else {
                    if direct_record {
                        return Err(ReviewError::canonical(
                            ReviewErrorCode::CorruptRecord,
                            "review.seams",
                            json!({
                                "reason": "join_anchor_missing",
                                "join_id": join.join_id,
                                "retryable": false,
                            }),
                        ));
                    }
                    continue;
                };
                let inserted_id = inserted_in_record.id;
                let Some((inserted_index, inserted)) = target_revision
                    .clips
                    .iter()
                    .enumerate()
                    .find(|(_, clip)| clip.id == inserted_id)
                else {
                    continue;
                };
                if inserted.asset_id != asset_id {
                    continue;
                }
                let left_id = inserted_index
                    .checked_sub(1)
                    .map(|prev| target_revision.clips[prev].id);
                let child_frame = inserted.start_frame;
                let speed = inserted.speed;
                let join_base_id = format!("jr-{}-{}", record.revision_id, join.edit_index);
                insert_seam(CollectedSeam {
                    id: join_base_id.clone(),
                    base_id: join_base_id,
                    kind: SeamKind::Manual,
                    record_revision_id: record.revision_id,
                    parent_revision_id: record.parent_revision_id,
                    parent_seam_frame: join.parent_timeline_frame,
                    child_seam_frame: child_frame,
                    removed_source_range: None,
                    removed_timeline_range_parent: None,
                    recoverable_source_range: Some(join.recoverable_source_range),
                    restored_source_range: Some(join.restored_source_range),
                    source_id: Some(asset_id.to_string()),
                    asset_id: Some(asset_id),
                    speed: Some(speed),
                    breath_available: Some(true),
                    left_clip_id: left_id,
                    right_clip_id: Some(inserted_id),
                    evidence_code: "speech_restore_pause",
                })?;
            }
        }
        // C04 natural pause trim execution records (pause sidecar only).
        if let Some(record) = natural::load_natural_execution_record(workspace, ancestor)
            .map_err(map_speech_error)?
        {
            if record.kind != NaturalExecutionKind::PauseTrim {
                continue;
            }
            let Some(seam) = record.pause_seam.as_ref() else {
                continue;
            };
            let parent_clip_uuid = Some(seam.parent_clip_uuid);
            let record_frame = seam.timeline_frame;
            let direct_record = record.revision_id == target_revision.id;
            let (preferred_left, preferred_right) = anchor_ids_for_other_revision(
                project,
                record.revision_id,
                target_revision.id,
                seam.asset_id,
                seam.removed_source_range,
                parent_clip_uuid,
                record_frame,
            )?;
            let base_id = format!("nr-{}", record.revision_id);
            let natural_preferred_left = preferred_left.or(Some(seam.left_clip_uuid));
            let natural_preferred_right = preferred_right.or(Some(seam.right_clip_uuid));
            if !removed_gap_persists_before_target(
                project,
                &chain,
                chain_index,
                seam.asset_id,
                seam.removed_source_range,
                record_frame,
                natural_preferred_left,
                natural_preferred_right,
                &base_id,
            )? {
                continue;
            }
            let gaps = resolve_removed_gaps_on_revision(
                target_revision,
                seam.asset_id,
                seam.removed_source_range,
                record_frame,
                natural_preferred_left,
                natural_preferred_right,
                direct_record,
                &base_id,
            )?;
            for gap in gaps {
                let speed = gap
                    .left_clip_id
                    .and_then(|id| target_revision.clips.iter().find(|clip| clip.id == id))
                    .or_else(|| {
                        gap.right_clip_id
                            .and_then(|id| target_revision.clips.iter().find(|clip| clip.id == id))
                    })
                    .map(|clip| clip.speed)
                    .unwrap_or(seam.speed);
                let parent_revision = project.revision(record.parent_revision_id).ok();
                let parent_range = project_source_range_to_parent_timeline(
                    parent_revision,
                    parent_clip_uuid,
                    gap.residual_source_range,
                    seam.removed_timeline_range_parent,
                );
                insert_seam(CollectedSeam {
                    id: gap.seam_id,
                    base_id: base_id.clone(),
                    kind: SeamKind::PauseTrim,
                    record_revision_id: record.revision_id,
                    parent_revision_id: record.parent_revision_id,
                    parent_seam_frame: parent_range.start_frame,
                    child_seam_frame: gap.child_seam_frame,
                    removed_source_range: Some(gap.residual_source_range),
                    removed_timeline_range_parent: Some(parent_range),
                    recoverable_source_range: Some(seam.recoverable_source_range),
                    restored_source_range: None,
                    source_id: Some(seam.asset_id.to_string()),
                    asset_id: Some(seam.asset_id),
                    speed: Some(speed),
                    breath_available: None,
                    left_clip_id: gap.left_clip_id,
                    right_clip_id: gap.right_clip_id,
                    evidence_code: "natural_pause_trim",
                })?;
            }
        }
    }
    let mut collected: Vec<CollectedSeam> = collected_by_id.into_values().collect();
    collected.sort_by(|left, right| {
        left.child_seam_frame
            .cmp(&right.child_seam_frame)
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok(collected)
}

fn natural_analysis_gaps(
    workspace: &Workspace,
    project_id: Uuid,
    revision_id: Uuid,
) -> Result<Vec<SeamEvidenceGap>, ReviewError> {
    let analyses = natural::list_natural_analyses(workspace).map_err(map_speech_error)?;
    let mut gaps = Vec::new();
    for record in analyses {
        if record.project_id != project_id || record.revision_id != revision_id {
            continue;
        }
        let digest = session::publish::sha256_hex(record.analysis_id.as_bytes());
        for (index, gap) in record.evidence_gaps.iter().enumerate() {
            let reason = serde_json::to_value(gap.reason)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_else(|| "natural_evidence_gap".to_owned());
            gaps.push(SeamEvidenceGap {
                gap_id: format!("na-{}-{index}", &digest[..12]),
                clip_id: gap.clip_id.clone().unwrap_or_default(),
                sentence_id: gap.sentence_id.clone(),
                word_id: gap.word_id.clone(),
                reason,
                source_range: None,
                timeline_range: None,
            });
        }
    }
    Ok(gaps)
}

fn find_index_document_for_revision(
    workspace: &Workspace,
    project_id: Uuid,
    revision_id: Uuid,
) -> Result<Option<SpeechIndexDocument>, ReviewError> {
    let indexes_dir = workspace.dir.join("speech").join("indexes");
    let metadata = match fs::symlink_metadata(&indexes_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(ReviewError::canonical(
                ReviewErrorCode::Storage,
                "speech/indexes",
                json!({"reason": "index_directory_unreadable", "retryable": false}),
            )) ;
        }
    };
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return Err(ReviewError::canonical(
            ReviewErrorCode::CorruptRecord,
            "speech/indexes",
            json!({"reason": "index_directory_untrusted", "retryable": false}),
        ));
    }
    let entries = fs::read_dir(&indexes_dir).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            "speech/indexes",
            json!({"reason": "index_directory_unreadable", "retryable": false}),
        )
    })?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::Storage,
                "speech/indexes",
                json!({"reason": "index_directory_unreadable", "retryable": false}),
            )
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if !name.ends_with(".json") {
            return Err(ReviewError::canonical(
                ReviewErrorCode::CorruptRecord,
                "speech/indexes",
                json!({"reason": "unexpected_index_entry", "retryable": false}),
            ));
        }
        names.push(name);
    }
    names.sort();
    let mut matching: Vec<String> = Vec::new();
    for name in names {
        let path = indexes_dir.join(&name);
        let metadata = fs::symlink_metadata(&path).map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::CorruptRecord,
                format!("speech/indexes/{name}"),
                json!({"reason": "index_entry_unreadable", "retryable": false}),
            )
        })?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
            return Err(ReviewError::canonical(
                ReviewErrorCode::CorruptRecord,
                format!("speech/indexes/{name}"),
                json!({"reason": "index_entry_untrusted", "retryable": false}),
            ));
        }
        let bytes = fs::read(&path).map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::Storage,
                format!("speech/indexes/{name}"),
                json!({"reason": "index_entry_unreadable", "retryable": false}),
            )
        })?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::CorruptRecord,
                format!("speech/indexes/{name}"),
                json!({"reason": "index_entry_invalid_json", "retryable": false}),
            )
        })?;
        let Some(snapshot_id) = value.get("snapshot_id").and_then(Value::as_str) else {
            continue;
        };
        let record = speech::load_speech_index(workspace, snapshot_id).map_err(map_speech_error)?;
        let Some(record) = record else { continue };
        if record.resolved_revision_id == revision_id && record.project_id == project_id.to_string() {
            matching.push(snapshot_id.to_owned());
        }
    }
    matching.sort();
    if let Some(snapshot_id) = matching.first() {
        match index::load_speech_index_document(workspace, snapshot_id) {
            Ok(document) => Ok(Some(document)),
            Err(error)
                if error.code == SpeechApplicationErrorCode::CorruptRecord
                    && error.context.get("reason").and_then(Value::as_str)
                        == Some("missing_document") =>
            {
                // Legacy/manual index registrations have no C02 document; the
                // report remains valid without word-boundary evidence.
                Ok(None)
            }
            Err(error) => Err(map_speech_error(error)),
        }
    } else {
        Ok(None)
    }
}

fn attach_protection_to_clips(
    workspace: &Workspace,
    revision_id: Uuid,
    clips: &mut [SeamClipInput],
) -> Result<(), ReviewError> {
    let state: Option<RevisionProtectionState> =
        protection::protection_state_for_revision(workspace, revision_id)
            .map_err(map_protection_error)?;
    let Some(state) = state else { return Ok(()) };
    for clip in clips.iter_mut() {
        for lock in &state.locks {
            for target in &lock.targets {
                if target.clip_id.to_string() != clip.id {
                    continue;
                }
                let target_timeline = SeamFrameRange::new(
                    target.timeline_range.start_frame,
                    target.timeline_range.end_frame,
                );
                let target_source = SeamFrameRange::new(
                    target.source_range.start_frame,
                    target.source_range.end_frame,
                );
                if target.kind == protection::ProtectionTargetKind::Clip
                    && target.source_range.start_frame == clip.source_range.start_frame
                    && target.source_range.end_frame == clip.source_range.end_frame
                {
                    clip.locked = true;
                } else if clip.timeline_range.start_frame < target_timeline.end_frame
                    && target_timeline.start_frame < clip.timeline_range.end_frame
                {
                    clip.protected = true;
                    if !clip.protected_ranges.contains(&target_timeline) {
                        clip.protected_ranges.push(target_timeline);
                    }
                }
                for word in clips_word_mut(clip) {
                    let word_source = word.source.unwrap_or_default();
                    let word_timeline = word.timeline.unwrap_or_default();
                    if target.kind == protection::ProtectionTargetKind::Word
                        && target.word_ids.iter().any(|id| id == &word.id)
                    {
                        word.locked = true;
                    } else if word_source.start_frame < target_source.end_frame
                        && target_source.start_frame < word_source.end_frame
                        || word_timeline.start_frame < target_timeline.end_frame
                            && target_timeline.start_frame < word_timeline.end_frame
                    {
                        word.protected = true;
                    }
                }
            }
        }
        for edit in &state.manual_caption_edits {
            let protected = SeamFrameRange::new(
                edit.timeline_range.start_frame,
                edit.timeline_range.end_frame,
            );
            if clip.timeline_range.start_frame < protected.end_frame
                && protected.start_frame < clip.timeline_range.end_frame
            {
                clip.protected = true;
                if !clip.protected_ranges.contains(&protected) {
                    clip.protected_ranges.push(protected);
                }
            }
        }
        clip.protected_ranges.sort_by_key(|range| (range.start_frame, range.end_frame));
        clip.protected_ranges.dedup();
    }
    Ok(())
}

fn clips_word_mut(clip: &mut SeamClipInput) -> &mut [SeamWordInput] {
    &mut clip.words
}

fn clip_inputs_from_revision(
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
    document: Option<&SpeechIndexDocument>,
) -> Vec<SeamClipInput> {
    let doc_clips: HashMap<String, &index::SpeechIndexClipDocument> = document
        .map(|doc| {
            doc.clips
                .iter()
                .map(|clip| (clip.clip_uuid.to_string(), clip))
                .collect()
        })
        .unwrap_or_default();
    let mut clips = Vec::with_capacity(revision.clips.len());
    for clip in &revision.clips {
        let timeline_start = clip.start_frame;
        let timeline_end = clip.start_frame + clip.duration();
        let mut words = Vec::new();
        if let Some(doc) = document {
            let matched = doc_clips
                .get(&clip.id.to_string())
                .copied()
                .or_else(|| {
                    doc.clips.iter().find(|doc_clip| {
                        doc_clip.asset_id == clip.asset_id
                            && doc_clip.source_in_frame == clip.in_frame
                            && doc_clip.source_out_frame == clip.out_frame
                            && doc_clip.timeline_start_frame == clip.start_frame
                            && doc_clip.timeline_end_frame == timeline_end
                    })
                });
            if let Some(doc_clip) = matched {
                for sentence in &doc_clip.sentences {
                    for word in &sentence.words {
                        if word.source_range.start_frame < clip.in_frame
                            || word.source_range.end_frame > clip.out_frame
                        {
                            continue;
                        }
                        let start = word
                            .source_range
                            .start_frame
                            .checked_sub(clip.in_frame)
                            .and_then(|offset| {
                                let mapped = if (clip.speed - 1.0).abs() < 1e-4 {
                                    offset
                                } else {
                                    (offset as f64 / f64::from(clip.speed)).round() as i64
                                };
                                clip.start_frame.checked_add(mapped)
                            });
                        let end = word
                            .source_range
                            .end_frame
                            .checked_sub(clip.in_frame)
                            .and_then(|offset| {
                                let mapped = if (clip.speed - 1.0).abs() < 1e-4 {
                                    offset
                                } else {
                                    (offset as f64 / f64::from(clip.speed)).round() as i64
                                };
                                clip.start_frame.checked_add(mapped)
                            });
                        words.push(SeamWordInput {
                            id: word.word_id.clone(),
                            text: word.text.clone(),
                            source: Some(frame_range(word.source_range)),
                            timeline: match (start, end) {
                                (Some(start), Some(end)) if end > start => {
                                    Some(SeamFrameRange::new(start, end))
                                }
                                _ => None,
                            },
                            confidence: None,
                            locked: word.degraded,
                            protected: false,
                        });
                    }
                }
            }
        }
        clips.push(SeamClipInput {
            id: clip.id.to_string(),
            source_id: clip.asset_id.to_string(),
            source_range: SeamFrameRange::new(clip.in_frame, clip.out_frame),
            timeline_range: SeamFrameRange::new(timeline_start, timeline_end),
            speed: clip.speed,
            locked: false,
            protected: false,
            protected_ranges: Vec::new(),
            words,
        });
    }
    let _ = (workspace, project);
    clips
}

fn seam_inputs_from_collected(
    collected: &[CollectedSeam],
    clips: &[SeamClipInput],
) -> Vec<SeamInput> {
    let clip_ids: HashSet<&str> = clips.iter().map(|clip| clip.id.as_str()).collect();
    collected
        .iter()
        .map(|seam| {
            let left_clip = seam
                .left_clip_id
                .filter(|id| clip_ids.contains(id.to_string().as_str()))
                .map(|id| id.to_string());
            let right_clip = seam
                .right_clip_id
                .filter(|id| clip_ids.contains(id.to_string().as_str()))
                .map(|id| id.to_string());
            let source = seam.source_id.clone();
            let (left_source_frame, right_source_frame) = match seam.kind {
                SeamKind::RemoveWords | SeamKind::PauseTrim => seam
                    .removed_source_range
                    .map(|range| {
                        (
                            left_clip.as_ref().map(|_| range.start_frame),
                            right_clip.as_ref().map(|_| range.end_frame),
                        )
                    })
                    .unwrap_or((None, None)),
                _ => (None, None),
            };
            SeamInput {
                id: seam.id.clone(),
                kind: seam.kind,
                timeline_frame: seam.child_seam_frame,
                left_clip,
                right_clip,
                left_source: source.clone(),
                right_source: source,
                left_source_frame,
                right_source_frame,
                removed_source_range: seam.removed_source_range.map(frame_range),
                restored_source_range: seam.restored_source_range.map(frame_range),
                recoverable_source_range: seam.recoverable_source_range.map(frame_range),
                recovered: seam.restored_source_range.map(|_| true),
                breath_available: seam.breath_available,
                restore_speed: seam.speed,
                related_seam_ids: Vec::new(),
                locked: false,
                protected: false,
                protected_ranges: Vec::new(),
                evidence: Some(match seam.evidence_code {
                    "speech_remove_words" => "source=speech_remove_words".to_owned(),
                    "natural_pause_trim" => "source=natural_pause_trim".to_owned(),
                    "speech_restore_pause" => "source=speech_restore_pause".to_owned(),
                    _ => "source=review_record".to_owned(),
                }),
            }
        })
        .collect()
}

fn normalize_fixed_alias(project: &Project, raw: &str) -> Option<Uuid> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    if matches!(
        raw.to_ascii_lowercase().as_str(),
        "current" | "latest" | "null" | "none" | "empty"
    ) {
        return None;
    }
    project.resolve_revision_id(raw).ok()
}

fn serialized_review_input_digest<T: Serialize>(value: Option<&T>) -> Value {
    match value {
        None => Value::Null,
        Some(value) => match serde_json::to_value(value) {
            Ok(value) => json!({
                "present": true,
                "sha256": session::publish::sha256_hex(&canonical_json(&value)),
            }),
            Err(_) => json!({"present": true, "sha256": "unserializable"}),
        },
    }
}

fn compute_review_content_fingerprint(
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
    document: Option<&index::SpeechIndexDocument>,
    collected: &[CollectedSeam],
    snapshot_id: Option<&str>,
    audio: Option<&SeamAudioInput>,
) -> Result<String, ReviewError> {
    let revision_fp = revision_content_fingerprint(revision);
    let revision_mix_fp = mix_fingerprint(revision);
    let protection_state = protection::protection_state_for_revision(workspace, revision.id)
        .map_err(map_protection_error)?;
    let speech_revision_record = load_revision_speech_records(workspace, revision.id)
        .map_err(map_speech_error)?;
    let natural_execution_record =
        natural::load_natural_execution_record(workspace, revision.id).map_err(map_speech_error)?;
    let mut natural_analysis_records =
        natural::list_natural_analyses(workspace).map_err(map_speech_error)?;
    natural_analysis_records.retain(|record| {
        record.project_id == project.id && record.revision_id == revision.id
    });
    natural_analysis_records.sort_by(|left, right| left.analysis_id.cmp(&right.analysis_id));
    let protection_digest = serialized_review_input_digest(protection_state.as_ref());
    let index_document_digest = serialized_review_input_digest(document);
    let speech_record_digest = serialized_review_input_digest(speech_revision_record.as_ref());
    let natural_record_digest = serialized_review_input_digest(natural_execution_record.as_ref());
    let natural_analysis_digest = if natural_analysis_records.is_empty() {
        Value::Null
    } else {
        serialized_review_input_digest(Some(&natural_analysis_records))
    };
    let mut parent_fingerprints: BTreeMap<String, Value> = BTreeMap::new();
    let mut seam_values: Vec<Value> = Vec::new();
    for seam in collected {
        let parent = project.revision(seam.parent_revision_id).ok();
        let parent_fp = parent.map(revision_content_fingerprint);
        if let (Some(parent_revision), Some(fp)) = (parent, parent_fp.as_ref()) {
            parent_fingerprints.insert(
                parent_revision.id.to_string(),
                json!({
                    "revision_number": parent_revision.number,
                    "fingerprint": fp,
                    "mix_fingerprint": mix_fingerprint(parent_revision),
                }),
            );
        }
        let audition_fp = match parent {
            Some(parent_revision) => crate::review::audition::audition_input_fingerprint(
                project,
                parent_revision,
                revision,
                seam,
                3_000,
            )
            .unwrap_or_else(|_| "unavailable".to_owned()),
            None => "parent_missing".to_owned(),
        };
        let adjacent_fps = match parent {
            Some(parent_revision) => {
                let parent_window = (seam.parent_seam_frame - 75).max(0);
                let parent_window_end = (seam.parent_seam_frame + 75).min(parent_revision.frames);
                let child_window = (seam.child_seam_frame - 75).max(0);
                let child_window_end = (seam.child_seam_frame + 75).min(revision.frames);
                json!({
                    "parent": adjacent_content_fingerprint(
                        project,
                        parent_revision,
                        seam.parent_seam_frame,
                        parent_window,
                        parent_window_end,
                    ),
                    "child": adjacent_content_fingerprint(
                        project,
                        revision,
                        seam.child_seam_frame,
                        child_window,
                        child_window_end,
                    ),
                })
            }
            None => Value::Null,
        };
        seam_values.push(json!({
            "id": seam.id,
            "kind": seam.kind,
            "record_revision_id": seam.record_revision_id,
            "parent_revision_id": seam.parent_revision_id,
            "parent_seam_frame": seam.parent_seam_frame,
            "child_seam_frame": seam.child_seam_frame,
            "removed_source_range": seam.removed_source_range.map(frame_range),
            "removed_timeline_range_parent": seam.removed_timeline_range_parent.map(frame_range),
            "recoverable_source_range": seam.recoverable_source_range.map(frame_range),
            "restored_source_range": seam.restored_source_range.map(frame_range),
            "source_id": seam.source_id,
            "asset_id": seam.asset_id,
            "speed": seam.speed,
            "breath_available": seam.breath_available,
            "left_clip_id": seam.left_clip_id,
            "right_clip_id": seam.right_clip_id,
            "evidence_code": seam.evidence_code,
            "audition_input_fingerprint": audition_fp,
            "adjacent_content_fingerprint": adjacent_fps,
        }));
    }
    let audio_value = audio
        .map(serde_json::to_value)
        .transpose()
        .ok()
        .flatten()
        .unwrap_or(Value::Null);
    Ok(session::publish::sha256_hex(&canonical_json(&json!({
        "schema": "cutline.review_content.v1",
        "project_id": project.id,
        "revision_id": revision.id,
        "revision_number": revision.number,
        "revision_fingerprint": revision_fp,
        "mix_fingerprint": revision_mix_fp,
        "snapshot_id": snapshot_id,
        "index_document": index_document_digest,
        "protection_state": protection_digest,
        "speech_revision_record": speech_record_digest,
        "natural_execution_record": natural_record_digest,
        "natural_analysis_records": natural_analysis_digest,
        "audio": audio_value,
        "parent_revisions": parent_fingerprints,
        "seams": seam_values,
    }))))
}

fn bind_prior_review(
    project: &Project,
    revision_id: Uuid,
    options: &SeamReviewOptions,
    content_fingerprint: &str,
) -> (Option<SeamPriorReviewInput>, String) {
    let Some(prior) = options.prior_review.as_ref() else {
        return (None, "no_prior_review".to_owned());
    };
    let revision_matches = prior
        .reviewed_revision
        .as_deref()
        .and_then(|raw| normalize_fixed_alias(project, raw))
        .is_some_and(|id| id == revision_id);
    if !revision_matches {
        let mut stale = prior.clone();
        stale.reviewed_revision = None;
        return (Some(stale), "revision_mismatch".to_owned());
    }
    let Some(fingerprint) = options.prior_review_fingerprint.as_deref() else {
        let mut stale = prior.clone();
        stale.reviewed_revision = None;
        return (Some(stale), "missing_fingerprint".to_owned());
    };
    if fingerprint != content_fingerprint {
        let mut stale = prior.clone();
        stale.reviewed_revision = None;
        return (Some(stale), "fingerprint_mismatch".to_owned());
    }
    let mut normalized = prior.clone();
    normalized.reviewed_revision = Some(revision_id.to_string());
    (Some(normalized), "matched".to_owned())
}

pub(crate) fn build_revision_seam_data_with_project(
    workspace: &Workspace,
    project: &Project,
    revision_id: Uuid,
    options: &SeamReviewOptions,
) -> Result<RevisionSeamData, ReviewError> {
    let revision = project.revision(revision_id).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::RevisionNotFound,
            "$.version",
            json!({"reason": "revision_not_found", "retryable": false}),
        )
    })?;
    let document = find_index_document_for_revision(workspace, project.id, revision_id)?;
    let mut clips = clip_inputs_from_revision(workspace, project, revision, document.as_ref());
    attach_protection_to_clips(workspace, revision_id, &mut clips)?;
    let collected = collect_seams_in_chain(workspace, project, revision)?;
    let seams = seam_inputs_from_collected(&collected, &clips);
    let snapshot_id = document.as_ref().map(|doc| doc.snapshot_id.clone());
    let content_fingerprint = compute_review_content_fingerprint(
        workspace,
        project,
        revision,
        document.as_ref(),
        &collected,
        snapshot_id.as_deref(),
        options.audio.as_ref(),
    )?;
    let (effective_prior_review, prior_fingerprint_status) =
        bind_prior_review(project, revision_id, options, &content_fingerprint);
    let rate = Some(SeamRate::new(revision.rate.num, revision.rate.den));
    let input = SeamReviewInput {
        revision_id: revision_id.to_string(),
        snapshot_id: snapshot_id.clone(),
        generated_for: options.generated_for.clone(),
        rate,
        clips,
        seams,
        audio: options.audio.clone(),
        prior_review: effective_prior_review,
    };
    let mut report = build_seam_report(&input).map_err(|error| {
        ReviewError::canonical(
            ReviewErrorCode::InvalidRequest,
            "$.review_input",
            json!({
                "reason": "seam_report_input_invalid",
                "report_code": error.code.as_str(),
                "retryable": false,
            }),
        )
    })?;
    if options.prior_review.is_some() && prior_fingerprint_status != "matched" {
        let status_note = match prior_fingerprint_status.as_str() {
            "missing_fingerprint" => "既有复核缺少内容指纹绑定",
            "fingerprint_mismatch" => "既有复核内容指纹与当前版本/接缝/混音/相邻输入不一致",
            "revision_mismatch" => "既有复核版本与当前固定版本不一致",
            _ => "既有复核内容绑定无效",
        };
        report.confirmation.confirmed_by_human = false;
        report.confirmation.human_verified = false;
        report.confirmation.listened = false;
        report.confirmation.has_real_votes = false;
        report.confirmation.stale = true;
        report.confirmation.status = ConfirmationStatus::StaleReview;
        report.confirmation.note = format!(
            "C05 内容指纹绑定失效（{prior_fingerprint_status}）：{status_note}，旧确认/试听/投票不可沿用；{}",
            report.confirmation.note
        );
        for seam in &mut report.seams {
            seam.confirmed_by_human = false;
        }
        report.summary.confirmed_by_human = false;
        report.summary.requires_listening = true;
    }
    let mut evidence_gaps: Vec<SeamEvidenceGap> = document
        .as_ref()
        .map(|doc| {
            doc.gaps
                .iter()
                .map(|gap| SeamEvidenceGap {
                    gap_id: gap.gap_id.clone(),
                    clip_id: gap.clip_id.clone(),
                    sentence_id: gap.sentence_id.clone(),
                    word_id: gap.word_id.clone(),
                    reason: degradation_reason_code(gap.reason).to_owned(),
                    source_range: gap.source_range.map(frame_range),
                    timeline_range: gap.timeline_range.map(frame_range),
                })
                .collect()
        })
        .unwrap_or_default();
    evidence_gaps.extend(natural_analysis_gaps(workspace, project.id, revision_id)?);
    Ok(RevisionSeamData {
        project_id: project.id,
        revision_id,
        revision_number: revision.number,
        revision_fingerprint: revision_content_fingerprint(revision),
        content_fingerprint,
        prior_fingerprint_status,
        snapshot_id,
        generated_for: options.generated_for.clone(),
        report,
        collected,
        evidence_gaps,
    })
}

pub(crate) fn build_revision_seam_data(
    workspace: &Workspace,
    project: &Project,
    revision_id: Uuid,
    options: &SeamReviewOptions,
) -> Result<RevisionSeamData, ReviewError> {
    build_revision_seam_data_with_project(workspace, project, revision_id, options)
}

// ---------------------------------------------------------------------------
// Public API view (automatic detection / missing / fixes / manual separate)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamFixGroup {
    pub seam_id: String,
    pub fixes: Vec<FeasibleFix>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamManualJudgment {
    pub revision_id: String,
    pub status: ConfirmationStatus,
    pub confirmed_by_human: bool,
    pub human_verified: bool,
    pub listened: bool,
    pub declared_confirmed_by_human: bool,
    pub declared_human_verified: bool,
    pub real_vote_count: u32,
    pub has_real_votes: bool,
    pub stale: bool,
    pub note: String,
    pub approval_separate_from_risk: bool,
    pub auto_approved: bool,
    pub content_fingerprint: String,
    pub fingerprint_status: String,
    pub fingerprint_bound: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamPagination {
    pub offset: usize,
    pub limit: usize,
    pub total_seams: usize,
    pub returned: usize,
    pub next_offset: Option<usize>,
    pub sort_order: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_seam_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamAutomaticDetection {
    pub summary: SeamReviewSummary,
    pub seams: Vec<SeamRisk>,
    pub top_risks: Vec<TopRiskRef>,
    pub ordered_seam_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_seam_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevisionSeamReview {
    pub schema_version: String,
    pub project_id: Uuid,
    pub revision_id: Uuid,
    pub revision_number: usize,
    pub revision_fingerprint: String,
    pub content_fingerprint: String,
    pub snapshot_id: Option<String>,
    pub generated_for: Option<String>,
    pub rate: Option<SeamRate>,
    pub automatic_detection: SeamAutomaticDetection,
    pub missing_inputs: Vec<MissingItem>,
    pub automatic_fixes: Vec<SeamFixGroup>,
    pub manual_judgment: SeamManualJudgment,
    pub evidence_gaps: Vec<SeamEvidenceGap>,
    pub pagination: SeamPagination,
    pub text_evidence: String,
}

fn manual_judgment(data: &RevisionSeamData, report: &SeamReviewReport) -> SeamManualJudgment {
    let confirmation = &report.confirmation;
    SeamManualJudgment {
        revision_id: data.revision_id.to_string(),
        status: confirmation.status,
        confirmed_by_human: confirmation.confirmed_by_human,
        human_verified: confirmation.human_verified,
        listened: confirmation.listened,
        declared_confirmed_by_human: confirmation.declared_confirmed_by_human,
        declared_human_verified: confirmation.declared_human_verified,
        real_vote_count: confirmation.real_vote_count,
        has_real_votes: confirmation.has_real_votes,
        stale: confirmation.stale,
        note: confirmation.note.clone(),
        approval_separate_from_risk: true,
        auto_approved: false,
        content_fingerprint: data.content_fingerprint.clone(),
        fingerprint_status: data.prior_fingerprint_status.clone(),
        fingerprint_bound: data.prior_fingerprint_status == "matched",
    }
}

fn automatic_fixes(report: &SeamReviewReport) -> Vec<SeamFixGroup> {
    let mut fixes = Vec::new();
    for seam in report.ordered_seams() {
        if seam.feasible_fixes.is_empty() {
            continue;
        }
        fixes.push(SeamFixGroup {
            seam_id: seam.seam_id.clone(),
            fixes: seam.feasible_fixes.clone(),
        });
    }
    fixes
}

fn review_view(
    data: &RevisionSeamData,
    options: &SeamReviewOptions,
    offset: usize,
    limit: usize,
    selected_seam_id: Option<String>,
) -> Result<RevisionSeamReview, ReviewError> {
    let report = &data.report;
    let ordered = report.ordered_seams();
    let total = ordered.len();
    let ordered_ids: Vec<String> = ordered.iter().map(|seam| seam.seam_id.clone()).collect();
    let (seams, pagination) = if let Some(selected) = selected_seam_id.as_deref() {
        let Some(risk) = report.seam_by_id(selected) else {
            return Err(ReviewError::canonical(
                ReviewErrorCode::SeamNotFound,
                "$.seam_id",
                json!({"reason": "seam_not_found", "retryable": false}),
            ));
        };
        (
            vec![risk.clone()],
            SeamPagination {
                offset: 0,
                limit: 1,
                total_seams: total,
                returned: 1,
                next_offset: None,
                sort_order: "risk_desc_score_desc_timeline_asc_seam_id_asc".to_owned(),
                selected_seam_id: Some(selected.to_owned()),
            },
        )
    } else {
        let page: Vec<SeamRisk> = ordered
            .iter()
            .skip(offset)
            .take(limit)
            .map(|seam| (*seam).clone())
            .collect();
        let returned = page.len();
        let next_offset = offset
            .checked_add(returned)
            .filter(|next| *next < total);
        (
            page,
            SeamPagination {
                offset,
                limit,
                total_seams: total,
                returned,
                next_offset,
                sort_order: "risk_desc_score_desc_timeline_asc_seam_id_asc".to_owned(),
                selected_seam_id: None,
            },
        )
    };
    let manual = manual_judgment(data, report);
    let _ = options;
    let mut text_evidence = format!(
        "Cutline seam review revision={} ({}) snapshot={}\n{}",
        data.revision_number,
        data.revision_id,
        data.snapshot_id.as_deref().unwrap_or("-"),
        report.text_summary()
    );
    if let Some(selected) = pagination.selected_seam_id.as_deref() {
        text_evidence.push_str(&format!("selected_seam={selected}\n"));
    }
    Ok(RevisionSeamReview {
        schema_version: REVIEW_SEAMS_SCHEMA_VERSION.to_owned(),
        project_id: data.project_id,
        revision_id: data.revision_id,
        revision_number: data.revision_number,
        revision_fingerprint: data.revision_fingerprint.clone(),
        content_fingerprint: data.content_fingerprint.clone(),
        snapshot_id: data.snapshot_id.clone(),
        generated_for: data.generated_for.clone(),
        rate: report.rate,
        automatic_detection: SeamAutomaticDetection {
            summary: report.summary.clone(),
            seams,
            top_risks: report.top_risks.clone(),
            ordered_seam_ids: ordered_ids,
            selected_seam_id: pagination.selected_seam_id.clone(),
        },
        missing_inputs: report.missing_inputs.clone(),
        automatic_fixes: automatic_fixes(report),
        manual_judgment: manual,
        evidence_gaps: data.evidence_gaps.clone(),
        pagination,
        text_evidence,
    })
}

pub(crate) fn review_document(
    data: &RevisionSeamData,
    options: &SeamReviewOptions,
    offset: usize,
    limit: usize,
) -> Result<RevisionSeamReview, ReviewError> {
    if limit == 0 || limit > REVIEW_PAGE_MAX_LIMIT {
        return Err(ReviewError::canonical(
            ReviewErrorCode::InvalidRequest,
            "$.limit",
            json!({
                "reason": "invalid_page_limit",
                "max": REVIEW_PAGE_MAX_LIMIT,
                "retryable": false,
            }),
        ));
    }
    review_view(data, options, offset, limit, None)
}

pub(crate) fn review_document_for_seam(
    data: &RevisionSeamData,
    options: &SeamReviewOptions,
    seam_id: &str,
) -> Result<RevisionSeamReview, ReviewError> {
    validate_identifier(seam_id, "$.seam_id", "seam")?;
    review_view(data, options, 0, 1, Some(seam_id.to_owned()))
}

pub fn build_revision_seam_review(
    workspace: &Workspace,
    project: &Project,
    revision_id: Uuid,
    options: &SeamReviewOptions,
    offset: usize,
    limit: usize,
) -> Result<RevisionSeamReview, ReviewError> {
    let data = build_revision_seam_data(workspace, project, revision_id, options)?;
    review_document(&data, options, offset, limit)
}

pub fn build_revision_seam_review_for_id(
    workspace: &Workspace,
    project: &Project,
    revision_id: Uuid,
    seam_id: &str,
    options: &SeamReviewOptions,
) -> Result<RevisionSeamReview, ReviewError> {
    let data = build_revision_seam_data(workspace, project, revision_id, options)?;
    review_document_for_seam(&data, options, seam_id)
}

// ---------------------------------------------------------------------------
// Error mapping (safe fields only)
// ---------------------------------------------------------------------------

fn safe_speech_context(error: &SpeechApplicationError) -> Value {
    let mut out = Map::new();
    if let Some(object) = error.context.as_object() {
        for key in [
            "reason",
            "protection_code",
            "object",
            "lock_id",
            "caption_id",
            "edit_id",
            "repairable",
            "retryable",
            "kind",
            "id",
            "candidate_id",
            "analysis_id",
            "source_range",
            "timeline_range",
        ] {
            if let Some(value) = object.get(key) {
                let safe = match value {
                    Value::String(text) => text.chars().count() <= 160
                        && !text.chars().any(|ch| ch.is_control()),
                    _ => true,
                };
                if safe {
                    out.insert(key.to_owned(), value.clone());
                }
            }
        }
    }
    if !out.contains_key("reason") {
        out.insert("reason".into(), json!(error.code.as_str()));
    }
    Value::Object(out)
}

pub(crate) fn map_speech_error(error: SpeechApplicationError) -> ReviewError {
    let code = match error.code {
        SpeechApplicationErrorCode::ProjectMismatch => ReviewErrorCode::ProjectMismatch,
        SpeechApplicationErrorCode::RevisionNotFound => ReviewErrorCode::RevisionNotFound,
        SpeechApplicationErrorCode::CorruptRecord => ReviewErrorCode::CorruptRecord,
        SpeechApplicationErrorCode::Storage => ReviewErrorCode::Storage,
        SpeechApplicationErrorCode::LockedRegion => ReviewErrorCode::LockedRegion,
        SpeechApplicationErrorCode::Conflict | SpeechApplicationErrorCode::SnapshotConflict => {
            ReviewErrorCode::Conflict
        }
        SpeechApplicationErrorCode::StoreLocked => ReviewErrorCode::Conflict,
        SpeechApplicationErrorCode::StaleRevision | SpeechApplicationErrorCode::StaleSnapshot => {
            ReviewErrorCode::StaleRevision
        }
        SpeechApplicationErrorCode::InvalidRequest
        | SpeechApplicationErrorCode::InvalidSnapshot
        | SpeechApplicationErrorCode::UnknownSnapshot
        | SpeechApplicationErrorCode::InvalidTiming
        | SpeechApplicationErrorCode::AssetMappingMissing
        | SpeechApplicationErrorCode::AssetMappingInvalid
        | SpeechApplicationErrorCode::InvalidPlan => ReviewErrorCode::InvalidRequest,
    };
    let mut context = safe_speech_context(&error);
    if let Some(object) = context.as_object_mut() {
        object.insert("speech_code".into(), json!(error.code.as_str()));
    }
    ReviewError {
        code,
        path: "$".to_owned(),
        message: code.safe_message().to_owned(),
        context,
        retryable: false,
    }
}

fn map_protection_error(error: ProtectionError) -> ReviewError {
    let code = match error.code {
        ProtectionErrorCode::LockedRegion => ReviewErrorCode::LockedRegion,
        ProtectionErrorCode::CorruptProtection
        | ProtectionErrorCode::ProtectionInconsistent
        | ProtectionErrorCode::UnrepairableProtection => ReviewErrorCode::CorruptProtection,
        ProtectionErrorCode::ProjectMismatch => ReviewErrorCode::ProjectMismatch,
        ProtectionErrorCode::RevisionNotFound => ReviewErrorCode::RevisionNotFound,
        ProtectionErrorCode::StaleRevision => ReviewErrorCode::StaleRevision,
        ProtectionErrorCode::RequestConflict | ProtectionErrorCode::AlreadyLocked
        | ProtectionErrorCode::NotLocked => ReviewErrorCode::Conflict,
        ProtectionErrorCode::StoreLocked => ReviewErrorCode::Conflict,
        ProtectionErrorCode::InvalidRequest => ReviewErrorCode::InvalidRequest,
        ProtectionErrorCode::Storage => ReviewErrorCode::Storage,
    };
    let raw = protection::speech_error_context(&error);
    let mut context = Map::new();
    if let Some(object) = raw.as_object() {
        for key in [
            "reason",
            "protection_code",
            "object",
            "lock_id",
            "caption_id",
            "edit_id",
            "repairable",
            "repair_action",
            "retryable",
        ] {
            if let Some(value) = object.get(key) {
                context.insert(key.to_owned(), value.clone());
            }
        }
    }
    context
        .entry("protection_code")
        .or_insert_with(|| json!(error.code.as_str()));
    context.insert("retryable".into(), json!(error.retryable));
    ReviewError {
        code,
        path: "$".to_owned(),
        message: code.safe_message().to_owned(),
        context: Value::Object(context),
        retryable: error.retryable,
    }
}

fn map_commit_error(error: CommitError) -> ReviewError {
    match error {
        CommitError::Protection(error) => map_protection_error(error),
        CommitError::ParentConflict { expected, current } => ReviewError {
            code: ReviewErrorCode::ParentConflict,
            path: "$.expected_revision".into(),
            message: ReviewErrorCode::ParentConflict.safe_message().into(),
            context: json!({
                "reason": "parent_conflict",
                "expected_parent": expected,
                "current_parent": current,
                "retryable": false,
            }),
            retryable: false,
        },
        CommitError::RequestConflict { .. } => ReviewError::canonical(
            ReviewErrorCode::RequestConflict,
            "$.request_id",
            json!({"reason": "request_conflict", "retryable": false}),
        ),
        CommitError::WriterBusy => ReviewError::canonical(
            ReviewErrorCode::Conflict,
            "$",
            json!({"reason": "workspace_busy", "retryable": true}),
        )
        .retryable(true),
        CommitError::CorruptLedger(_) => ReviewError::canonical(
            ReviewErrorCode::CorruptRecord,
            "commits.json",
            json!({"reason": "corrupt_ledger", "retryable": false}),
        ),
        CommitError::InvalidRequest(_) => ReviewError::canonical(
            ReviewErrorCode::InvalidRequest,
            "$.request_id",
            json!({"reason": "invalid_request", "retryable": false}),
        ),
        CommitError::Storage(_) => ReviewError::canonical(
            ReviewErrorCode::Storage,
            "$",
            json!({"reason": "storage_error", "retryable": true}),
        )
        .retryable(true),
    }
}

// ---------------------------------------------------------------------------
// Preview retry (fixed revision, B02 worker only, no new version)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewRetryIssue {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewRetryOutcome {
    pub schema_version: String,
    pub project_id: Uuid,
    pub revision_id: Uuid,
    pub revision_number: usize,
    pub state: PreviewState,
    pub outcome: String,
    pub preview_changed: bool,
    pub new_version: bool,
    pub current_revision_id: Option<Uuid>,
    pub version_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<PreviewRetryIssue>,
    pub errors_are_structured: bool,
}

fn preview_issue(code: &str) -> PreviewRetryIssue {
    let message = match code {
        "render_failed" => "渲染失败",
        "preview_output_missing" => "预览产物缺失",
        "preview_install_failed" => "预览安装失败",
        "preview_cancelled" => "预览已取消",
        "preview_missing" => "预览文件缺失",
        "preview_worker_terminated" => "预览任务曾中断，可重试",
        "preview_failed" => "预览生成失败",
        _ => "预览生成失败",
    };
    PreviewRetryIssue {
        code: code.to_owned(),
        message: message.to_owned(),
    }
}

fn preview_outcome_str(outcome: PreviewRunOutcome) -> &'static str {
    match outcome {
        PreviewRunOutcome::Generated => "generated",
        PreviewRunOutcome::Retried => "retried",
        PreviewRunOutcome::Cached => "cached",
        PreviewRunOutcome::Active => "active",
        PreviewRunOutcome::Failed => "failed",
        PreviewRunOutcome::Cancelled => "cancelled",
        PreviewRunOutcome::Observed => "observed",
    }
}

fn preview_retry_outcome(
    project: &Project,
    revision_id: Uuid,
    report: PreviewReport,
    force_changed: Option<bool>,
) -> PreviewRetryOutcome {
    let revision_number = project
        .revision(revision_id)
        .map(|revision| revision.number)
        .unwrap_or(report.revision_number);
    let playable = report.state == PreviewState::Playable && report.error.is_none();
    let changed = force_changed.unwrap_or(matches!(
        report.outcome,
        PreviewRunOutcome::Generated | PreviewRunOutcome::Retried
    ));
    PreviewRetryOutcome {
        schema_version: REVIEW_PREVIEW_RETRY_SCHEMA_VERSION.to_owned(),
        project_id: project.id,
        revision_id,
        revision_number,
        state: report.state,
        outcome: preview_outcome_str(report.outcome).to_owned(),
        preview_changed: changed,
        new_version: false,
        current_revision_id: project.current,
        version_count: project.revisions.len(),
        preview_url: playable.then(|| {
            format!("/api/projects/{}/versions/{}/video", project.id, revision_id)
        }),
        task_id: report.task_id,
        generation: report.generation,
        size_bytes: report.size_bytes,
        preview_elapsed_ms: report.preview_elapsed_ms,
        error: report
            .error
            .as_ref()
            .map(|error| preview_issue(&error.code)),
        errors_are_structured: true,
    }
}

/// Retry/generate preview for one fixed committed revision via B02 worker.
/// Never creates a version, never changes `current`, and never returns paths.
pub async fn retry_revision_preview(
    engines: &Engines,
    workspace: &Arc<Workspace>,
    project_id: Uuid,
    revision_id: Uuid,
) -> Result<PreviewRetryOutcome, ReviewError> {
    let project = workspace.snapshot().await;
    if project.id != project_id {
        return Err(ReviewError::canonical(
            ReviewErrorCode::ProjectMismatch,
            "$.project_id",
            json!({"reason": "project_id_mismatch", "retryable": false}),
        ));
    }
    if project.revision(revision_id).is_err() {
        return Err(ReviewError::canonical(
            ReviewErrorCode::RevisionNotFound,
            "$.version",
            json!({"reason": "revision_not_found", "retryable": false}),
        ));
    }
    let initial = preview_worker::inspect_preview(workspace, revision_id)
        .await
        .map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::PreviewFailed,
                "$.version",
                json!({"reason": "preview_inspect_failed", "revision_id": revision_id, "retryable": true}),
            )
            .retryable(true)
        })?;
    if initial.is_playable() {
        let outcome = preview_retry_outcome(&project, revision_id, initial, Some(false));
        return Ok(outcome);
    }
    let report = match initial.state {
        PreviewState::Failed => {
            preview_worker::retry_preview(engines, workspace.clone(), revision_id).await
        }
        PreviewState::Saved | PreviewState::Pending | PreviewState::Generating => {
            preview_worker::generate_preview(engines, workspace.clone(), revision_id).await
        }
        PreviewState::Playable => {
            // Playable state without a usable file: explicit retry.
            preview_worker::retry_preview(engines, workspace.clone(), revision_id).await
        }
    }
    .map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::PreviewFailed,
            "$.revision_id",
            json!({
                "reason": "preview_retry_failed",
                "revision_id": revision_id,
                "new_version": false,
                "retryable": true,
            }),
        )
        .retryable(true)
    })?;
    let project_after = workspace.snapshot().await;
    let outcome = preview_retry_outcome(&project_after, revision_id, report, None);
    if outcome.state == PreviewState::Failed {
        let preview_code = outcome
            .error
            .as_ref()
            .map(|issue| issue.code.clone())
            .unwrap_or_else(|| "preview_failed".to_owned());
        return Err(ReviewError {
            code: ReviewErrorCode::PreviewFailed,
            path: "$.revision_id".into(),
            message: ReviewErrorCode::PreviewFailed.safe_message().into(),
            context: json!({
                "reason": "preview_failed",
                "revision_id": revision_id,
                "preview_state": "failed",
                "preview_error_code": preview_code,
                "outcome": outcome.outcome,
                "new_version": false,
                "version_count": outcome.version_count,
                "current_revision_id": outcome.current_revision_id,
                "retryable": true,
            }),
            retryable: true,
        });
    }
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// Safe correction trial (at most one per fixed revision+seam, zero-write failures)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafeCorrectionCandidateKind {
    RestoreRemovedRange,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafeCorrectionCandidate {
    pub candidate_id: String,
    pub kind: SafeCorrectionCandidateKind,
    /// Optional approved subset of the seam's removed source range. Defaults to
    /// the seam's full removed range when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_range: Option<SeamFrameRange>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafeCorrectionScope {
    pub approved: bool,
    pub allowed_candidate_ids: Vec<String>,
    pub max_attempts: u32,
    pub max_changed_frames: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafeCorrectionTrialRequest {
    pub project_id: Uuid,
    pub expected_revision: String,
    pub seam_id: String,
    pub request_id: String,
    pub candidate: SafeCorrectionCandidate,
    pub scope: SafeCorrectionScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<SeamAudioInput>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafeCorrectionRiskSnapshot {
    pub revision_id: Uuid,
    pub revision_number: usize,
    pub revision_fingerprint: String,
    pub target_seam_present: bool,
    pub target_risk_level: Option<RiskLevel>,
    pub target_score: Option<i32>,
    pub high_risk_count: usize,
    pub medium_risk_count: usize,
    pub unknown_risk_count: usize,
    pub total_seams: usize,
    pub max_score: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafeCorrectionOutcomeKind {
    AppliedImproved,
    RejectedNoImprovement,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafeCorrectionRestorePlan {
    pub asset_id: Uuid,
    pub source_range: SpeechFrameRange,
    pub timeline_frame: i64,
    pub speed: f32,
    pub changed_frames: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafeCorrectionTrialRecord {
    pub schema_version: u32,
    pub trial_id: String,
    pub request_id: String,
    pub request_fingerprint: String,
    pub project_id: Uuid,
    pub parent_revision_id: Uuid,
    pub parent_revision_number: usize,
    pub parent_revision_fingerprint: String,
    pub seam_id: String,
    pub candidate: SafeCorrectionCandidate,
    pub scope: SafeCorrectionScope,
    pub restore: SafeCorrectionRestorePlan,
    pub before: SafeCorrectionRiskSnapshot,
    pub after: SafeCorrectionRiskSnapshot,
    pub outcome: SafeCorrectionOutcomeKind,
    pub committed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_revision_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_revision_number: Option<usize>,
    pub checksum: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafeCorrectionTrialOutcome {
    pub schema_version: String,
    pub replayed: bool,
    pub trial_id: String,
    pub request_id: String,
    pub project_id: Uuid,
    pub seam_id: String,
    pub candidate_id: String,
    pub outcome: SafeCorrectionOutcomeKind,
    pub committed: bool,
    pub new_version: bool,
    pub rolled_back: bool,
    pub child_revision_id: Option<Uuid>,
    pub child_revision_number: Option<usize>,
    pub current_revision_id: Option<Uuid>,
    pub version_count: usize,
    pub before: SafeCorrectionRiskSnapshot,
    pub after: SafeCorrectionRiskSnapshot,
    pub restore: SafeCorrectionRestorePlan,
    pub record: SafeCorrectionTrialRecord,
}

static SAFE_CORRECTION_GATE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn risk_snapshot_for_target(
    data: &RevisionSeamData,
    target_seam_id: &str,
    target_source_range: Option<SpeechFrameRange>,
    target_base_seam_id: Option<&str>,
) -> SafeCorrectionRiskSnapshot {
    let target = data.report.seam_by_id(target_seam_id).or_else(|| {
        let target_range = target_source_range?;
        let target_base = target_base_seam_id?;
        data.report.seams.iter().find(|seam| {
            let same_record = data
                .collected
                .iter()
                .find(|collected| collected.id == seam.seam_id)
                .is_some_and(|collected| collected.base_id == target_base);
            same_record
                && seam.evidence.removed_source_range.is_some_and(|range| {
                    range.start_frame <= target_range.end_frame
                        && target_range.start_frame <= range.end_frame
                })
        })
    });
    let max_score = data
        .report
        .seams
        .iter()
        .map(|seam| seam.score)
        .max()
        .unwrap_or(0);
    SafeCorrectionRiskSnapshot {
        revision_id: data.revision_id,
        revision_number: data.revision_number,
        revision_fingerprint: data.revision_fingerprint.clone(),
        target_seam_present: target.is_some(),
        target_risk_level: target.map(|seam| seam.risk_level),
        target_score: target.map(|seam| seam.score),
        high_risk_count: data.report.summary.high_risk,
        medium_risk_count: data.report.summary.medium_risk,
        unknown_risk_count: data.report.summary.unknown_risk,
        total_seams: data.report.summary.total_seams,
        max_score,
    }
}

fn risk_snapshot(
    data: &RevisionSeamData,
    target_seam_id: &str,
) -> SafeCorrectionRiskSnapshot {
    risk_snapshot_for_target(data, target_seam_id, None, None)
}

fn request_fingerprint(request: &SafeCorrectionTrialRequest, parent_id: Uuid) -> String {
    let mut value = serde_json::to_value(request).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        // Fixed aliases and canonical UUIDs are the same business intent.
        object.insert("expected_revision".into(), json!(parent_id.to_string()));
    }
    session::publish::sha256_hex(&canonical_json(&json!({
        "parent_revision_id": parent_id,
        "request": value,
    })))
}

fn trial_improved(
    before: &SafeCorrectionRiskSnapshot,
    after: &SafeCorrectionRiskSnapshot,
) -> bool {
    !after.target_seam_present && after.high_risk_count < before.high_risk_count
}

fn restore_present_in_revision(revision: &Revision, preparation: &RestorePreparation) -> bool {
    revision.clips.iter().any(|clip| {
        clip.asset_id == preparation.plan.asset_id
            && clip.in_frame == preparation.plan.source_range.start_frame
            && clip.out_frame == preparation.plan.source_range.end_frame
            && clip.start_frame == preparation.plan.timeline_frame
            && (clip.speed - preparation.plan.speed).abs() < 1e-6
    })
}

fn trial_commit_request(
    request: &SafeCorrectionTrialRequest,
    project_id: Uuid,
    parent_id: Uuid,
    preparation: &RestorePreparation,
    request_fp: &str,
) -> CommitRequest {
    let execution_request_id = format!(
        "c05-trial-{}",
        &session::publish::sha256_hex(request.request_id.as_bytes())[..32]
    );
    let commit_content = json!({
        "kind": "c05_safe_correction_trial",
        "project_id": project_id.to_string(),
        "parent_revision_id": parent_id.to_string(),
        "seam_id": request.seam_id,
        "candidate_id": request.candidate.candidate_id,
        "candidate_kind": request.candidate.kind,
        "request_fingerprint": request_fp,
        "restore": {
            "asset_id": preparation.plan.asset_id.to_string(),
            "source_range": {
                "start_frame": preparation.plan.source_range.start_frame,
                "end_frame": preparation.plan.source_range.end_frame,
            },
            "timeline_frame": preparation.plan.timeline_frame,
            "speed": preparation.plan.speed,
        },
    });
    CommitRequest::new(execution_request_id, Some(parent_id), commit_content)
}

fn trial_record_write_error(
    error: ReviewError,
    child_revision_id: Uuid,
    child_revision_number: usize,
) -> ReviewError {
    let mut context = error.context.clone();
    if let Some(object) = context.as_object_mut() {
        object.insert("committed".into(), json!(true));
        object.insert("child_revision_id".into(), json!(child_revision_id));
        object.insert("child_revision_number".into(), json!(child_revision_number));
        object.insert("retryable".into(), json!(true));
    }
    ReviewError {
        code: error.code,
        path: error.path,
        message: error.message,
        context,
        retryable: true,
    }
}

fn trial_checksum(record: &SafeCorrectionTrialRecord) -> String {
    let mut value = serde_json::to_value(record).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut() {
        object.remove("checksum");
    }
    session::publish::sha256_hex(&canonical_json(&value))
}

fn ensure_private_directory(root: &Path, components: &[&str], create: bool) -> Result<Option<PathBuf>, ReviewError> {
    let mut current = root.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        let logical = components[..=index].join("/");
        let next = current.join(component);
        match fs::symlink_metadata(&next) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !create {
                    return Ok(None);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    fs::DirBuilder::new()
                        .mode(0o700)
                        .create(&next)
                        .map_err(|_| {
                            ReviewError::canonical(
                                ReviewErrorCode::Storage,
                                &logical,
                                json!({"reason": "directory_create_failed", "retryable": false}),
                            )
                        })?;
                }
                #[cfg(not(unix))]
                {
                    fs::create_dir(&next).map_err(|_| {
                        ReviewError::canonical(
                            ReviewErrorCode::Storage,
                            &logical,
                            json!({"reason": "directory_create_failed", "retryable": false}),
                        )
                    })?;
                }
                let metadata = fs::symlink_metadata(&next).map_err(|_| {
                    ReviewError::canonical(
                        ReviewErrorCode::Storage,
                        &logical,
                        json!({"reason": "directory_check_failed", "retryable": false}),
                    )
                })?;
                if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                    return Err(ReviewError::canonical(
                        ReviewErrorCode::Storage,
                        &logical,
                        json!({"reason": "untrusted_directory", "retryable": false}),
                    ));
                }
            }
            Err(_) => {
                return Err(ReviewError::canonical(
                    ReviewErrorCode::Storage,
                    &logical,
                    json!({"reason": "directory_check_failed", "retryable": false}),
                ));
            }
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                    return Err(ReviewError::canonical(
                        ReviewErrorCode::Storage,
                        &logical,
                        json!({"reason": "untrusted_directory", "retryable": false}),
                    ));
                }
            }
        }
        current = next;
    }
    Ok(Some(current))
}

#[cfg(all(unix, target_os = "linux"))]
const REVIEW_LOCK_O_NOFOLLOW: i32 = 0o400000;
#[cfg(all(unix, target_os = "macos"))]
const REVIEW_LOCK_O_NOFOLLOW: i32 = 0x0100;

fn trial_lock_untrusted(reason: &'static str) -> ReviewError {
    ReviewError::canonical(
        ReviewErrorCode::CorruptRecord,
        "review/.trial-operation.lock",
        json!({"reason": reason, "retryable": false}),
    )
}

fn open_trial_operation_lock(workspace_dir: &Path) -> Result<fs::File, ReviewError> {
    let review_dir = ensure_private_directory(workspace_dir, &["review"], true)?
        .ok_or_else(|| {
            ReviewError::canonical(
                ReviewErrorCode::Storage,
                "review",
                json!({"reason": "trial_lock_directory_unavailable", "retryable": true}),
            )
            .retryable(true)
        })?;
    let directory_metadata = fs::symlink_metadata(&review_dir).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            "review",
            json!({"reason": "trial_lock_directory_check_failed", "retryable": true}),
        )
        .retryable(true)
    })?;
    if directory_metadata.file_type().is_symlink() || !directory_metadata.file_type().is_dir() {
        return Err(ReviewError::canonical(
            ReviewErrorCode::Storage,
            "review",
            json!({"reason": "trial_lock_directory_untrusted", "retryable": false}),
        ));
    }
    let lock_path = review_dir.join(".trial-operation.lock");
    let validate_handle_metadata = |metadata: &fs::Metadata, require_mode: bool| -> Result<(), ReviewError> {
        if !metadata.file_type().is_file() {
            return Err(trial_lock_untrusted("trial_lock_untrusted"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.uid() != directory_metadata.uid() || metadata.nlink() != 1 {
                return Err(trial_lock_untrusted("trial_lock_untrusted"));
            }
            if require_mode && metadata.mode() & 0o777 != 0o600 {
                return Err(trial_lock_untrusted("trial_lock_untrusted"));
            }
        }
        let _ = require_mode;
        Ok(())
    };
    let path_matches_handle = |file: &fs::File, handle: &fs::Metadata| -> Result<bool, ReviewError> {
        let path_metadata = match fs::symlink_metadata(&lock_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Ok(false),
        };
        if path_metadata.file_type().is_symlink() || !path_metadata.file_type().is_file() {
            return Err(trial_lock_untrusted("trial_lock_untrusted"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let _ = file;
            if path_metadata.dev() != handle.dev() || path_metadata.ino() != handle.ino() {
                return Ok(false);
            }
        }
        #[cfg(not(unix))]
        let _ = (file, handle);
        Ok(true)
    };
    for _attempt in 0..4 {
        let mut create_options = fs::OpenOptions::new();
        create_options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            create_options.mode(0o600);
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            create_options.custom_flags(REVIEW_LOCK_O_NOFOLLOW);
        }
        let (file, created) = match create_options.open(&lock_path) {
            Ok(file) => {
                let handle = file.metadata().map_err(|_| {
                    ReviewError::canonical(
                        ReviewErrorCode::Storage,
                        "review/.trial-operation.lock",
                        json!({"reason": "trial_lock_check_failed", "retryable": true}),
                    )
                    .retryable(true)
                })?;
                validate_handle_metadata(&handle, false)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    file.set_permissions(fs::Permissions::from_mode(0o600))
                        .map_err(|_| {
                            ReviewError::canonical(
                                ReviewErrorCode::Storage,
                                "review/.trial-operation.lock",
                                json!({"reason": "trial_lock_permissions_failed", "retryable": true}),
                            )
                            .retryable(true)
                        })?;
                }
                (file, true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let mut open_options = fs::OpenOptions::new();
                open_options.read(true).write(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    open_options.custom_flags(REVIEW_LOCK_O_NOFOLLOW);
                }
                match open_options.open(&lock_path) {
                    Ok(file) => (file, false),
                    Err(open_error) if open_error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(_) => return Err(trial_lock_untrusted("trial_lock_untrusted")),
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                return Err(ReviewError::canonical(
                    ReviewErrorCode::Storage,
                    "review/.trial-operation.lock",
                    json!({"reason": "trial_lock_open_failed", "retryable": true}),
                )
                .retryable(true));
            }
        };
        let handle_metadata = file.metadata().map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::Storage,
                "review/.trial-operation.lock",
                json!({"reason": "trial_lock_check_failed", "retryable": true}),
            )
            .retryable(true)
        })?;
        validate_handle_metadata(&handle_metadata, !created)?;
        if created {
            validate_handle_metadata(&handle_metadata, true)?;
        }
        if !path_matches_handle(&file, &handle_metadata)? {
            drop(file);
            continue;
        }
        file.lock().map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::Storage,
                "review/.trial-operation.lock",
                json!({"reason": "trial_lock_failed", "retryable": true}),
            )
            .retryable(true)
        })?;
        // The path may have been unlinked/replaced while this process waited
        // for the OS lock; never proceed on a stale inode.
        if !path_matches_handle(&file, &handle_metadata)? {
            let _ = file.unlock();
            continue;
        }
        return Ok(file);
    }
    Err(trial_lock_untrusted("trial_lock_replaced"))
}
async fn acquire_trial_operation_lock(workspace: &Workspace) -> Result<fs::File, ReviewError> {
    let workspace_dir = workspace.dir.clone();
    match tokio::task::spawn_blocking(move || open_trial_operation_lock(&workspace_dir)).await {
        Ok(result) => result,
        Err(_) => Err(ReviewError::canonical(
            ReviewErrorCode::Storage,
            "review/.trial-operation.lock",
            json!({"reason": "trial_lock_task_failed", "retryable": true}),
        )
        .retryable(true)),
    }
}

fn trial_record_filename(request_id: &str) -> String {
    format!("{}.json", session::publish::sha256_hex(request_id.as_bytes()))
}

fn validate_trial_record(
    mut record: SafeCorrectionTrialRecord,
    expected_request_id: Option<&str>,
) -> Result<SafeCorrectionTrialRecord, ReviewError> {
    let expected_checksum = trial_checksum(&record);
    if record.checksum != expected_checksum {
        return Err(ReviewError::canonical(
            ReviewErrorCode::CorruptRecord,
            REVIEW_TRIAL_DIR,
            json!({"reason": "trial_checksum_mismatch", "retryable": false}),
        ));
    }
    if record.schema_version != SAFE_CORRECTION_RECORD_SCHEMA_VERSION {
        return Err(ReviewError::canonical(
            ReviewErrorCode::CorruptRecord,
            REVIEW_TRIAL_DIR,
            json!({"reason": "trial_schema_unsupported", "retryable": false}),
        ));
    }
    if let Some(request_id) = expected_request_id {
        if record.request_id != request_id {
            return Err(ReviewError::canonical(
                ReviewErrorCode::CorruptRecord,
                REVIEW_TRIAL_DIR,
                json!({"reason": "trial_request_id_mismatch", "retryable": false}),
            ));
        }
        let expected_trial_id = format!(
            "trial-{}",
            &session::publish::sha256_hex(request_id.as_bytes())[..32]
        );
        if record.trial_id != expected_trial_id {
            return Err(ReviewError::canonical(
                ReviewErrorCode::CorruptRecord,
                REVIEW_TRIAL_DIR,
                json!({"reason": "trial_id_mismatch", "retryable": false}),
            ));
        }
    }
    record.checksum = expected_checksum;
    Ok(record)
}

fn load_trial_record_path(
    path: &Path,
    logical: &str,
    expected_request_id: Option<&str>,
) -> Result<Option<SafeCorrectionTrialRecord>, ReviewError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(ReviewError::canonical(
                ReviewErrorCode::Storage,
                logical,
                json!({"reason": "trial_read_failed", "retryable": false}),
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(ReviewError::canonical(
            ReviewErrorCode::CorruptRecord,
            logical,
            json!({"reason": "trial_untrusted_file", "retryable": false}),
        ));
    }
    if metadata.len() > MAX_TRIAL_RECORD_BYTES {
        return Err(ReviewError::canonical(
            ReviewErrorCode::CorruptRecord,
            logical,
            json!({"reason": "trial_record_too_large", "retryable": false}),
        ));
    }
    let bytes = fs::read(path).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            logical,
            json!({"reason": "trial_read_failed", "retryable": false}),
        )
    })?;
    let record: SafeCorrectionTrialRecord = serde_json::from_slice(&bytes).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::CorruptRecord,
            logical,
            json!({"reason": "trial_invalid_json", "retryable": false}),
        )
    })?;
    Ok(Some(validate_trial_record(record, expected_request_id)?))
}

fn list_trial_records(workspace: &Workspace) -> Result<Vec<SafeCorrectionTrialRecord>, ReviewError> {
    let Some(directory) = ensure_private_directory(&workspace.dir, &["review", "trials"], false)?
    else {
        return Ok(Vec::new());
    };
    let entries = fs::read_dir(&directory).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            REVIEW_TRIAL_DIR,
            json!({"reason": "trial_directory_unreadable", "retryable": false}),
        )
    })?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::Storage,
                REVIEW_TRIAL_DIR,
                json!({"reason": "trial_directory_unreadable", "retryable": false}),
            )
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if !name.ends_with(".json") {
            return Err(ReviewError::canonical(
                ReviewErrorCode::CorruptRecord,
                REVIEW_TRIAL_DIR,
                json!({"reason": "unexpected_trial_entry", "retryable": false}),
            ));
        }
        names.push(name);
    }
    names.sort();
    let mut records = Vec::with_capacity(names.len());
    for name in names {
        let logical = format!("{REVIEW_TRIAL_DIR}/{name}");
        let Some(record) = load_trial_record_path(&directory.join(&name), &logical, None)? else {
            continue;
        };
        if trial_record_filename(&record.request_id) != name {
            return Err(ReviewError::canonical(
                ReviewErrorCode::CorruptRecord,
                logical,
                json!({"reason": "trial_filename_mismatch", "retryable": false}),
            ));
        }
        records.push(record);
    }
    Ok(records)
}

fn write_trial_record(
    workspace: &Workspace,
    record: &SafeCorrectionTrialRecord,
) -> Result<(), ReviewError> {
    let directory = ensure_private_directory(&workspace.dir, &["review", "trials"], true)?
        .ok_or_else(|| {
            ReviewError::canonical(
                ReviewErrorCode::Storage,
                REVIEW_TRIAL_DIR,
                json!({"reason": "trial_directory_unavailable", "retryable": false}),
            )
        })?;
    let filename = trial_record_filename(&record.request_id);
    let path = directory.join(&filename);
    let logical = format!("{REVIEW_TRIAL_DIR}/{filename}");
    if let Some(existing) = load_trial_record_path(&path, &logical, Some(&record.request_id))? {
        if existing == *record {
            return Ok(());
        }
        return Err(ReviewError::canonical(
            ReviewErrorCode::Conflict,
            "$.request_id",
            json!({"reason": "trial_record_conflict", "retryable": false}),
        ));
    }
    let bytes = serde_json::to_vec(record).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            logical.clone(),
            json!({"reason": "trial_serialize_failed", "retryable": false}),
        )
    })?;
    let mut temp = tempfile::Builder::new()
        .prefix(REVIEW_TRIAL_FILE_PREFIX)
        .tempfile_in(&directory)
        .map_err(|_| {
            ReviewError::canonical(
                ReviewErrorCode::Storage,
                logical.clone(),
                json!({"reason": "trial_temp_create_failed", "retryable": true}),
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
    temp.write_all(&bytes).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            logical.clone(),
            json!({"reason": "trial_write_failed", "retryable": true}),
        )
        .retryable(true)
    })?;
    temp.as_file().sync_all().map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::Storage,
            logical.clone(),
            json!({"reason": "trial_sync_failed", "retryable": true}),
        )
        .retryable(true)
    })?;
    match temp.persist_noclobber(&path) {
        Ok(_) => Ok(()),
        Err(error) => {
            if error.error.kind() == std::io::ErrorKind::AlreadyExists {
                if let Some(existing) = load_trial_record_path(&path, &logical, Some(&record.request_id))? {
                    if existing == *record {
                        return Ok(());
                    }
                }
            }
            Err(ReviewError::canonical(
                ReviewErrorCode::Storage,
                logical,
                json!({"reason": "trial_persist_failed", "retryable": true}),
            )
            .retryable(true))
        }
    }
}

fn validate_scope_and_candidate(
    request: &SafeCorrectionTrialRequest,
) -> Result<(), ReviewError> {
    validate_request_id(&request.request_id)?;
    validate_identifier(&request.seam_id, "$.seam_id", "seam")?;
    validate_identifier(&request.candidate.candidate_id, "$.candidate.candidate_id", "candidate")?;
    if !request.scope.approved {
        return Err(ReviewError::canonical(
            ReviewErrorCode::TrialScopeRejected,
            "$.scope.approved",
            json!({"reason": "scope_not_approved", "retryable": false}),
        ));
    }
    if !request
        .scope
        .allowed_candidate_ids
        .iter()
        .any(|id| id == &request.candidate.candidate_id)
    {
        return Err(ReviewError::canonical(
            ReviewErrorCode::TrialScopeRejected,
            "$.candidate.candidate_id",
            json!({"reason": "candidate_not_in_approved_scope", "retryable": false}),
        ));
    }
    if request.scope.max_attempts != 1 {
        return Err(ReviewError::canonical(
            ReviewErrorCode::TrialScopeRejected,
            "$.scope.max_attempts",
            json!({"reason": "max_attempts_must_be_one", "retryable": false}),
        ));
    }
    if request.scope.max_changed_frames <= 0 {
        return Err(ReviewError::canonical(
            ReviewErrorCode::TrialBudgetExhausted,
            "$.scope.max_changed_frames",
            json!({"reason": "no_change_budget", "retryable": false}),
        ));
    }
    Ok(())
}

#[derive(Clone)]
struct RestorePreparation {
    plan: SafeCorrectionRestorePlan,
    operation: RestoreOperationSpec,
    target_source_range: Option<SpeechFrameRange>,
    target_base_seam_id: String,
}

#[derive(Clone)]
struct RestoreOperationSpec {
    asset_id: Uuid,
    in_frame: i64,
    out_frame: i64,
    timeline_frame: i64,
    scale: f32,
    focus_x: u8,
    focus_y: u8,
    speed: f32,
    gain_db: f32,
}

impl RestorePreparation {
    fn build_operation(&self) -> Operation {
        Operation::InsertSource {
            asset_id: self.operation.asset_id.to_string(),
            in_frame: self.operation.in_frame,
            out_frame: self.operation.out_frame,
            timeline_frame: self.operation.timeline_frame,
            scale: self.operation.scale,
            focus_x: self.operation.focus_x,
            focus_y: self.operation.focus_y,
            speed: self.operation.speed,
            gain_db: self.operation.gain_db,
            transition_in: None,
        }
    }
}

fn prepare_restore(
    project: &Project,
    parent_revision: &Revision,
    seam: &CollectedSeam,
    request: &SafeCorrectionTrialRequest,
) -> Result<RestorePreparation, ReviewError> {
    if seam.kind != SeamKind::RemoveWords && seam.kind != SeamKind::PauseTrim {
        return Err(ReviewError::canonical(
            ReviewErrorCode::TrialNotRestorable,
            "$.seam_id",
            json!({"reason": "seam_kind_not_restorable", "kind": seam.kind.as_str(), "retryable": false}),
        ));
    }
    let Some(removed) = seam.removed_source_range else {
        return Err(ReviewError::canonical(
            ReviewErrorCode::TrialNotRestorable,
            "$.seam_id",
            json!({"reason": "removed_source_range_missing", "retryable": false}),
        ));
    };
    let Some(asset_id) = seam.asset_id else {
        return Err(ReviewError::canonical(
            ReviewErrorCode::TrialNotRestorable,
            "$.seam_id",
            json!({"reason": "seam_asset_missing", "retryable": false}),
        ));
    };
    let asset = project.asset(asset_id).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::TrialNotRestorable,
            "$.seam_id",
            json!({"reason": "asset_missing", "retryable": false}),
        )
    })?;
    let candidate_range = match request.candidate.source_range {
        Some(range) => SpeechFrameRange::new(range.start_frame, range.end_frame),
        None => removed,
    };
    if candidate_range.start_frame < removed.start_frame
        || candidate_range.end_frame > removed.end_frame
        || candidate_range.end_frame <= candidate_range.start_frame
    {
        return Err(ReviewError::canonical(
            ReviewErrorCode::TrialNoMargin,
            "$.candidate.source_range",
            json!({"reason": "restore_range_outside_removed_range", "retryable": false}),
        ));
    }
    if let Some(recoverable) = seam.recoverable_source_range
        && (candidate_range.start_frame < recoverable.start_frame
            || candidate_range.end_frame > recoverable.end_frame)
    {
        return Err(ReviewError::canonical(
            ReviewErrorCode::TrialNoMargin,
            "$.candidate.source_range",
            json!({"reason": "restore_range_without_recoverable_margin", "retryable": false}),
        ));
    }
    if candidate_range.start_frame < 0 || candidate_range.end_frame > asset.frames {
        return Err(ReviewError::canonical(
            ReviewErrorCode::TrialNoMargin,
            "$.candidate.source_range",
            json!({"reason": "restore_range_outside_asset", "retryable": false}),
        ));
    }
    let left_clip = seam
        .left_clip_id
        .and_then(|id| parent_revision.clips.iter().find(|clip| clip.id == id));
    let right_clip = seam
        .right_clip_id
        .and_then(|id| parent_revision.clips.iter().find(|clip| clip.id == id));
    let (timeline_frame, template) = match (left_clip, right_clip) {
        (Some(left), Some(right)) => {
            if left.start_frame + left.duration() != right.start_frame {
                return Err(ReviewError::canonical(
                    ReviewErrorCode::TrialNotRestorable,
                    "$.seam_id",
                    json!({"reason": "adjacent_clips_not_flush", "retryable": false}),
                ));
            }
            if left.scale != right.scale
                || left.focus_x != right.focus_x
                || left.focus_y != right.focus_y
                || left.gain_db != right.gain_db
                || (left.speed - right.speed).abs() > 1e-6
            {
                return Err(ReviewError::canonical(
                    ReviewErrorCode::TrialNotRestorable,
                    "$.seam_id",
                    json!({"reason": "restore_clip_attributes_mismatch", "retryable": false}),
                ));
            }
            (right.start_frame, left)
        }
        (Some(left), None) => (left.start_frame + left.duration(), left),
        (None, Some(right)) => (right.start_frame, right),
        (None, None) => {
            return Err(ReviewError::canonical(
                ReviewErrorCode::TrialNotRestorable,
                "$.seam_id",
                json!({"reason": "seam_clips_missing", "retryable": false}),
            ));
        }
    };
    let source_frames = candidate_range.end_frame - candidate_range.start_frame;
    let speed = template.speed;
    if !speed.is_finite() || !(0.25..=4.0).contains(&speed) {
        return Err(ReviewError::canonical(
            ReviewErrorCode::TrialNotRestorable,
            "$.seam_id",
            json!({"reason": "invalid_speed", "retryable": false}),
        ));
    }
    let changed_frames = if (speed - 1.0).abs() < 1e-4 {
        source_frames
    } else {
        ((source_frames as f64 / f64::from(speed)).round() as i64).max(1)
    };
    if changed_frames <= 0 || changed_frames > request.scope.max_changed_frames {
        return Err(ReviewError::canonical(
            ReviewErrorCode::TrialBudgetExhausted,
            "$.scope.max_changed_frames",
            json!({
                "reason": "restore_exceeds_budget",
                "changed_frames": changed_frames,
                "max_changed_frames": request.scope.max_changed_frames,
                "retryable": false,
            }),
        ));
    }
    Ok(RestorePreparation {
        plan: SafeCorrectionRestorePlan {
            asset_id,
            source_range: candidate_range,
            timeline_frame,
            speed,
            changed_frames,
        },
        target_source_range: Some(removed),
        target_base_seam_id: seam.base_id.clone(),
        operation: RestoreOperationSpec {
            asset_id,
            in_frame: candidate_range.start_frame,
            out_frame: candidate_range.end_frame,
            timeline_frame,
            scale: template.scale,
            focus_x: template.focus_x,
            focus_y: template.focus_y,
            speed,
            gain_db: template.gain_db,
        },
    })
}

fn plan_restore_revision(
    project: &Project,
    parent_id: Uuid,
    preparation: &RestorePreparation,
) -> Result<Revision, anyhow::Error> {
    let mut view = project.clone();
    view.current = Some(parent_id);
    let turn = Turn::new("审片安全修正试验".into(), None, Some("safe-correction".into()));
    let edit = Edit {
        expected_revision: Some(parent_id.to_string()),
        operations: vec![preparation.build_operation()],
        mix: None,
        cue_ops: Vec::new(),
        source_gain_db: None,
        duck_music: None,
        canvas: None,
        overlays: None,
        overlay_ops: Vec::new(),
        captions: None,
        caption_ops: Vec::new(),
    };
    project::plan(&view, &turn, edit)
}

fn trial_outcome_from_record(
    workspace: &Workspace,
    record: &SafeCorrectionTrialRecord,
    replayed: bool,
) -> SafeCorrectionTrialOutcome {
    // Synchronous snapshot is not available; the caller fills current/version via workspace in async fn.
    let _ = workspace;
    SafeCorrectionTrialOutcome {
        schema_version: SAFE_CORRECTION_SCHEMA_VERSION.to_owned(),
        replayed,
        trial_id: record.trial_id.clone(),
        request_id: record.request_id.clone(),
        project_id: record.project_id,
        seam_id: record.seam_id.clone(),
        candidate_id: record.candidate.candidate_id.clone(),
        outcome: record.outcome,
        committed: record.committed,
        new_version: record.committed,
        rolled_back: false,
        child_revision_id: record.child_revision_id,
        child_revision_number: record.child_revision_number,
        current_revision_id: None,
        version_count: 0,
        before: record.before.clone(),
        after: record.after.clone(),
        restore: record.restore.clone(),
        record: record.clone(),
    }
}

fn fill_outcome_project_state(
    workspace_snapshot: &Project,
    mut outcome: SafeCorrectionTrialOutcome,
) -> SafeCorrectionTrialOutcome {
    outcome.current_revision_id = workspace_snapshot.current;
    outcome.version_count = workspace_snapshot.revisions.len();
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn recover_committed_trial(
    workspace: &Workspace,
    project_id: Uuid,
    parent_id: Uuid,
    parent_revision_number: usize,
    before_data: &RevisionSeamData,
    options: &SeamReviewOptions,
    request: &SafeCorrectionTrialRequest,
    preparation: &RestorePreparation,
    request_fp: &str,
    trial_id: &str,
    before: &SafeCorrectionRiskSnapshot,
    outcome: session::CommitOutcome,
) -> Result<SafeCorrectionTrialOutcome, ReviewError> {
    let latest = workspace.snapshot().await;
    let actual_data = build_revision_seam_data(
        workspace,
        &latest,
        outcome.revision_id,
        options,
    )?;
    let actual_after = risk_snapshot_for_target(
        &actual_data,
        &request.seam_id,
        preparation.target_source_range,
        Some(&preparation.target_base_seam_id),
    );
    let child_revision = latest.revision(outcome.revision_id).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::CorruptRecord,
            "$.expected_revision",
            json!({
                "reason": "trial_child_revision_missing",
                "child_revision_id": outcome.revision_id,
                "retryable": false,
            }),
        )
    })?;
    let actual_improved =
        restore_present_in_revision(child_revision, preparation) && trial_improved(before, &actual_after);
    let mut rolled_back = false;
    if !actual_improved && latest.current == Some(outcome.revision_id) {
        let _ = workspace
            .update(|project| {
                if project.revisions.iter().any(|revision| revision.id == parent_id) {
                    project.current = Some(parent_id);
                }
                Ok(())
            })
            .await;
        rolled_back = true;
    }
    let mut record = SafeCorrectionTrialRecord {
        schema_version: SAFE_CORRECTION_RECORD_SCHEMA_VERSION,
        trial_id: trial_id.to_owned(),
        request_id: request.request_id.clone(),
        request_fingerprint: request_fp.to_owned(),
        project_id,
        parent_revision_id: parent_id,
        parent_revision_number,
        parent_revision_fingerprint: before_data.revision_fingerprint.clone(),
        seam_id: request.seam_id.clone(),
        candidate: request.candidate.clone(),
        scope: request.scope.clone(),
        restore: preparation.plan.clone(),
        before: before.clone(),
        after: actual_after.clone(),
        outcome: if actual_improved {
            SafeCorrectionOutcomeKind::AppliedImproved
        } else {
            SafeCorrectionOutcomeKind::RejectedNoImprovement
        },
        committed: actual_improved,
        child_revision_id: Some(outcome.revision_id),
        child_revision_number: Some(outcome.revision_number),
        checksum: String::new(),
    };
    record.checksum = trial_checksum(&record);
    if let Err(error) = write_trial_record(workspace, &record) {
        return Err(trial_record_write_error(
            error,
            outcome.revision_id,
            outcome.revision_number,
        ));
    }
    let latest = workspace.snapshot().await;
    let mut result = fill_outcome_project_state(
        &latest,
        trial_outcome_from_record(workspace, &record, true),
    );
    result.rolled_back = rolled_back;
    Ok(result)
}

pub async fn run_safe_correction_trial(
    workspace: &Workspace,
    request: SafeCorrectionTrialRequest,
) -> Result<SafeCorrectionTrialOutcome, ReviewError> {
    let gate = SAFE_CORRECTION_GATE.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = gate.lock().await;

    validate_scope_and_candidate(&request)?;
    // Serialize trial budget/commit/sidecar across processes before taking the
    // preflight snapshot, so a process that waited on the lock re-reads the
    // current revision/protection/seam state instead of using a stale snapshot.
    let _trial_operation_lock = acquire_trial_operation_lock(workspace).await?;
    let project = workspace.snapshot().await;
    if project.id != request.project_id {
        return Err(ReviewError::canonical(
            ReviewErrorCode::ProjectMismatch,
            "$.project_id",
            json!({"reason": "project_id_mismatch", "retryable": false}),
        ));
    }
    let parent_id = resolve_fixed_revision(&project, &request.expected_revision)?;
    let parent_revision = project.revision(parent_id).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::RevisionNotFound,
            "$.expected_revision",
            json!({"reason": "revision_not_found", "retryable": false}),
        )
    })?;
    let request_fp = request_fingerprint(&request, parent_id);
    let trial_id = format!(
        "trial-{}",
        &session::publish::sha256_hex(request.request_id.as_bytes())[..32]
    );

    // 1) Existing trial record for this request id => exact replay or conflict.
    let filename = trial_record_filename(&request.request_id);
    let logical = format!("{REVIEW_TRIAL_DIR}/{filename}");
    let trial_dir = ensure_private_directory(&workspace.dir, &["review", "trials"], false)?;
    if let Some(dir) = &trial_dir
        && let Some(existing) = load_trial_record_path(&dir.join(&filename), &logical, Some(&request.request_id))?
    {
        if existing.request_fingerprint != request_fp {
            return Err(ReviewError::canonical(
                ReviewErrorCode::RequestConflict,
                "$.request_id",
                json!({"reason": "request_id_reused_with_different_content", "retryable": false}),
            ));
        }
        let latest = workspace.snapshot().await;
        let outcome = fill_outcome_project_state(
            &latest,
            trial_outcome_from_record(workspace, &existing, true),
        );
        return Ok(outcome);
    }

    let options = SeamReviewOptions {
        audio: request.audio.clone(),
        ..Default::default()
    };
    let before_data = build_revision_seam_data(workspace, &project, parent_id, &options)?;
    let Some(seam) = before_data
        .collected
        .iter()
        .find(|seam| seam.id == request.seam_id)
    else {
        return Err(ReviewError::canonical(
            ReviewErrorCode::SeamNotFound,
            "$.seam_id",
            json!({"reason": "seam_not_found", "retryable": false}),
        ));
    };
    let preparation = prepare_restore(&project, parent_revision, seam, &request)?;
    let commit_request = trial_commit_request(
        &request,
        project.id,
        parent_id,
        &preparation,
        &request_fp,
    );
    let before = risk_snapshot(&before_data, &request.seam_id);

    // 2) Ledger replay BEFORE stale/budget/protection checks: a committed trial
    // whose sidecar write failed must remain recoverable by the same request id
    // even after the current cursor moved or restarted.
    let existing_commit = session::lookup_commit(workspace, &commit_request.request_id)
        .await
        .map_err(map_commit_error)?;
    if existing_commit.is_some() {
        match session::preflight_commit(workspace, &commit_request)
            .await
            .map_err(map_commit_error)?
        {
            CommitPrecheck::Replayed(outcome) => {
                return recover_committed_trial(
                    workspace,
                    project.id,
                    parent_id,
                    parent_revision.number,
                    &before_data,
                    &options,
                    &request,
                    &preparation,
                    &request_fp,
                    &trial_id,
                    &before,
                    outcome,
                )
                .await;
            }
            CommitPrecheck::New => {}
        }
    }

    // 3) At most one trial per project + physical seam across revisions.
    let existing_trials = list_trial_records(workspace)?;
    for record in &existing_trials {
        if record.request_id == request.request_id {
            return Err(ReviewError::canonical(
                ReviewErrorCode::RequestConflict,
                "$.request_id",
                json!({"reason": "request_id_reused_with_different_content", "retryable": false}),
            ));
        }
        if record.project_id == request.project_id && record.seam_id == request.seam_id {
            return Err(ReviewError::canonical(
                ReviewErrorCode::TrialBudgetExhausted,
                "$.seam_id",
                json!({
                    "reason": "trial_already_attempted_for_seam",
                    "existing_trial_id": record.trial_id,
                    "budget_scope": "project_seam",
                    "retryable": false,
                }),
            ));
        }
    }
    if project.current != Some(parent_id) {
        return Err(ReviewError {
            code: ReviewErrorCode::StaleRevision,
            path: "$.expected_revision".into(),
            message: ReviewErrorCode::StaleRevision.safe_message().into(),
            context: json!({
                "reason": "parent_conflict",
                "expected_parent": parent_id,
                "current_parent": project.current,
                "retryable": false,
            }),
            retryable: false,
        });
    }
    let Some(target_risk) = before_data.report.seam_by_id(&request.seam_id) else {
        return Err(ReviewError::canonical(
            ReviewErrorCode::SeamNotFound,
            "$.seam_id",
            json!({"reason": "seam_not_found", "retryable": false}),
        ));
    };
    if target_risk.risk_level != RiskLevel::High {
        return Err(ReviewError::canonical(
            ReviewErrorCode::TrialNotHighRisk,
            "$.seam_id",
            json!({
                "reason": "target_not_high_risk",
                "risk_level": target_risk.risk_level.as_str(),
                "retryable": false,
            }),
        ));
    }
    let planned_child = plan_restore_revision(&project, parent_id, &preparation).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::TrialNotRestorable,
            "$.candidate",
            json!({"reason": "restore_plan_failed", "retryable": false}),
        )
    })?;
    protection::validate_planned_child(workspace, &project, &planned_child)
        .map_err(map_protection_error)?;

    let mut planned_project = project.clone();
    planned_project.current = Some(planned_child.id);
    planned_project.revisions.push(planned_child.clone());
    let planned_data = build_revision_seam_data_with_project(
        workspace,
        &planned_project,
        planned_child.id,
        &options,
    )?;
    let planned_after = risk_snapshot_for_target(
        &planned_data,
        &request.seam_id,
        preparation.target_source_range,
        Some(&preparation.target_base_seam_id),
    );
    let improved = restore_present_in_revision(&planned_child, &preparation)
        && trial_improved(&before, &planned_after);
    if !improved {
        let mut record = SafeCorrectionTrialRecord {
            schema_version: SAFE_CORRECTION_RECORD_SCHEMA_VERSION,
            trial_id: trial_id.clone(),
            request_id: request.request_id.clone(),
            request_fingerprint: request_fp,
            project_id: project.id,
            parent_revision_id: parent_id,
            parent_revision_number: parent_revision.number,
            parent_revision_fingerprint: before_data.revision_fingerprint.clone(),
            seam_id: request.seam_id.clone(),
            candidate: request.candidate.clone(),
            scope: request.scope.clone(),
            restore: preparation.plan.clone(),
            before: before.clone(),
            after: planned_after.clone(),
            outcome: SafeCorrectionOutcomeKind::RejectedNoImprovement,
            committed: false,
            child_revision_id: None,
            child_revision_number: None,
            checksum: String::new(),
        };
        record.checksum = trial_checksum(&record);
        write_trial_record(workspace, &record)?;
        let latest = workspace.snapshot().await;
        let outcome = fill_outcome_project_state(
            &latest,
            trial_outcome_from_record(workspace, &record, false),
        );
        return Ok(outcome);
    }

    // 4) Durable T07/C03 commit with deterministic execution request id.
    let preparation_for_build = preparation.clone();
    let build_error_slot: Arc<StdMutex<Option<ReviewError>>> = Arc::new(StdMutex::new(None));
    let slot = build_error_slot.clone();
    let commit_outcome = session::commit_revision(
        workspace,
        commit_request,
        move |disk_project| {
            match plan_restore_revision(disk_project, parent_id, &preparation_for_build) {
                Ok(revision) => Ok(revision),
                Err(_) => {
                    if let Ok(mut guard) = slot.lock() {
                        *guard = Some(ReviewError::canonical(
                            ReviewErrorCode::TrialNotRestorable,
                            "$.candidate",
                            json!({"reason": "restore_plan_failed_at_commit", "retryable": false}),
                        ));
                    }
                    Err(anyhow::anyhow!("safe correction restore plan failed"))
                }
            }
        },
    )
    .await
    .map_err(|error| {
        if let Ok(guard) = build_error_slot.lock()
            && let Some(error) = guard.clone()
        {
            return error;
        }
        map_commit_error(error)
    })?;
    if commit_outcome.replayed {
        return recover_committed_trial(
            workspace,
            project.id,
            parent_id,
            parent_revision.number,
            &before_data,
            &options,
            &request,
            &preparation,
            &request_fp,
            &trial_id,
            &before,
            commit_outcome,
        )
        .await;
    }

    let latest = workspace.snapshot().await;
    let actual_data = build_revision_seam_data(
        workspace,
        &latest,
        commit_outcome.revision_id,
        &options,
    )?;
    let actual_after = risk_snapshot_for_target(
        &actual_data,
        &request.seam_id,
        preparation.target_source_range,
        Some(&preparation.target_base_seam_id),
    );
    let child_revision = latest.revision(commit_outcome.revision_id).map_err(|_| {
        ReviewError::canonical(
            ReviewErrorCode::CorruptRecord,
            "$.expected_revision",
            json!({
                "reason": "trial_child_revision_missing",
                "child_revision_id": commit_outcome.revision_id,
                "retryable": false,
            }),
        )
    })?;
    let actual_improved = restore_present_in_revision(child_revision, &preparation)
        && trial_improved(&before, &actual_after);
    let mut rolled_back = false;
    if !actual_improved {
        // Unexpected post-commit divergence: restore the current cursor to the
        // original revision while keeping all immutable versions intact.
        let _ = workspace
            .update(|project| {
                if project.revisions.iter().any(|revision| revision.id == parent_id) {
                    project.current = Some(parent_id);
                }
                Ok(())
            })
            .await;
        rolled_back = true;
    }
    let record = SafeCorrectionTrialRecord {
        schema_version: SAFE_CORRECTION_RECORD_SCHEMA_VERSION,
        trial_id: trial_id.clone(),
        request_id: request.request_id.clone(),
        request_fingerprint: request_fp,
        project_id: project.id,
        parent_revision_id: parent_id,
        parent_revision_number: parent_revision.number,
        parent_revision_fingerprint: before_data.revision_fingerprint.clone(),
        seam_id: request.seam_id.clone(),
        candidate: request.candidate.clone(),
        scope: request.scope.clone(),
        restore: preparation.plan.clone(),
        before: before.clone(),
        after: actual_after.clone(),
        outcome: if actual_improved {
            SafeCorrectionOutcomeKind::AppliedImproved
        } else {
            SafeCorrectionOutcomeKind::RejectedNoImprovement
        },
        committed: actual_improved,
        child_revision_id: Some(commit_outcome.revision_id),
        child_revision_number: Some(commit_outcome.revision_number),
        checksum: String::new(),
    };
    let mut record = record;
    record.checksum = trial_checksum(&record);
    if let Err(error) = write_trial_record(workspace, &record) {
        return Err(trial_record_write_error(
            error,
            commit_outcome.revision_id,
            commit_outcome.revision_number,
        ));
    }
    let latest = workspace.snapshot().await;
    let mut outcome = fill_outcome_project_state(
        &latest,
        trial_outcome_from_record(workspace, &record, commit_outcome.replayed),
    );
    outcome.rolled_back = rolled_back;
    Ok(outcome)
}
