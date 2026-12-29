//! C04：自然模式真实执行（语义删除 + 独立纯停顿候选）与可局部恢复版本。
//!
//! 本模块只消费 C02 已登记的可校验口播索引、全片重叠音频窗口索引和 C03
//! 持久化保护状态，复用 T13-A/T13-B 的候选生成与节奏规划；把
//! “候选生成 / 采用 / 实际执行” 分开记录：
//! - 候选生成：显式请求生成 [`NaturalAnalysisRecord`]（含候选报告与节奏规划），
//!   落盘到 `speech/natural/analyses/<sha256(analysis_id)>.json`；
//! - 采用：分析记录里的 `adopted_word_candidates` / `adopted_pause_candidates`
//!   只列出自然模式高置信、可精确执行且有本地音频证据的项；
//! - 实际执行：语义删除走严格 `cutline.speech.v1` `remove_words`（经既有
//!   [`super::submit_speech_edit_value`] 与 T07 一次性提交/C03 保护校验）；
//!   纯停顿缩短走独立受限候选入口 [`apply_pause_candidate`]（不接受客户端
//!   帧号/时间，只接受五个 ID 字段），服务端重新计算候选指纹、锁、局部音频
//!   与完整缺口；实际提交记录落盘到
//!   `speech/natural/executions/<child_uuid>.json`。
//!
//! 关键安全边界：
//! - 缺词级时间（C02 降级句）不生成词删除；(缺音频证据/低置信/冲突) 词标为
//!   `Uncertain` 保留原句，绝不把没检测到的写为已检测；不伪造逐词时间；
//! - 音频只提供停顿/置信度证据，词边界全部来自 C02 索引；重叠窗口参数与
//!   601 秒以后/第 17 个停顿均来自完整 `OverlapTranscriptIndex`，不截断摘要；
//! - `tight` / `preserve_original` 只产出纯规划分析，采用列表为空且执行入口
//!   以 `unsupported_mode` 拒绝；不宣称已实测可用；
//! - 含被删词的接缝（C02 `RemoveWords` 缺口）永远不作为纯停顿恢复；停顿
//!   缩短记录/恢复 join 只来自经过词安全、音频证据、锁/人工改字复验的无词
//!   完整缺口，恢复走严格 v1 `restore_pause` 与自然子版索引；
//! - 未通过 T07 一次性提交的路径不写任何版本；失败/不安全零写入，请求号冲突
//!   稳定，同一请求号/候选重试由 T07 重放且不增版；
//! - 本模块不调用真实模型/FFmpeg/网络；授权人声与真实听感留后续评测。

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex},
};

use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{
    audio::windows::{
        build_overlap_index, IndexedEvent, OverlapTranscriptIndex, WindowedTranscriptInput,
    },
    project::{self, Edit, Project, Revision, Turn},
    session::{self, CommitError, CommitPrecheck, CommitRequest},
    speech::{
        candidates::{
            generate_speech_candidates, SpeechCandidateAction, SpeechCandidateDecision,
            SpeechCandidateInput, SpeechCandidateKind, SpeechCandidateReport, SpeechCandidateWord,
            SpeechConfidence, SpeechEvidence, SpeechPauseWindow, SpeechProtectedRange,
            SpeechReasonCode, SpeechRhythmMode, SpeechSafeWindow, SpeechWordRole,
        },
        compile::{
            SpeechFrameRange, SpeechJoinTiming, SpeechSeamReason, SpeechTimingSnapshot,
        },
        edit_ir::{SpeechEdit, SpeechEditRequest, SpeechJoin, SpeechJoinState, SpeechSnapshot},
        rhythm::{
            generate_speech_rhythm_plan, SpeechAnchorKind, SpeechPauseContext,
            SpeechPauseContextKind, SpeechRhythmDecisionKind,
            SpeechRhythmPlan, SpeechRhythmPolicy, SpeechRhythmReasonCode, SpeechRhythmInput,
            SpeechSpeakerProfile, SpeechTimelineAnchor,
        },
        SPEECH_EDIT_SCHEMA_V1,
    },
    store::Workspace,
    time::Rate,
};

use super::{
    index::{
        self, build_speech_index_from_revision, collect_restore_candidates,
        compute_restore_safe_range, load_speech_index_document, register_built_speech_index,
        verify_speech_index_freshness_sync, BuiltSpeechIndex, SpeechIndexBinding,
        SpeechIndexBuildRequest, SpeechIndexDocument, SpeechTranscriptBinding,
        SpeechRestoreCandidate,
    },
    load_speech_index, protection, read_sidecar_bytes, read_workspace_project, sidecar_storage_error,
    strict_json_value, write_new_sidecar_json, SpeechApplicationError, SpeechApplicationErrorCode,
    SpeechIndexRecord, SpeechSubmitOutcome,
};

pub const NATURAL_ANALYSIS_SCHEMA_VERSION: u32 = 1;
pub const NATURAL_EXECUTION_SCHEMA_VERSION: u32 = 1;
pub const NATURAL_ANALYSIS_DIR: &str = "speech/natural/analyses";
pub const NATURAL_EXECUTION_DIR: &str = "speech/natural/executions";
pub const NATURAL_REMOVE_WORDS_SCHEMA: &str = "cutline.speech.v1";

const DELETE_CONFIDENCE_THRESHOLD: f32 = 0.85;
const MIN_SPEED: f32 = 0.25;
const MAX_SPEED: f32 = 4.0;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NaturalEvidenceGapReason {
    AudioEvidenceMissing,
    AudioCoverageIncomplete,
    AudioIndexConflict,
    WordAudioMissing,
    WordAudioAmbiguous,
    LowConfidence,
    MissingWordTiming,
    PauseOverlapsWord,
    PauseCrossesClip,
    PauseNonIntegralBoundary,
    PauseLowConfidence,
    PauseProjectionUnsafe,
    ObjectProjectionUnsafe,
    PauseProtected,
    DeletedWordGapNotPurePause,
    ModePlanningOnly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalEvidenceGap {
    pub reason: NaturalEvidenceGapReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sentence_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub word_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_id: Option<String>,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalAudioSourceSummary {
    pub source_id: String,
    pub asset_id: Uuid,
    pub duration_ms: u32,
    pub window_count: usize,
    pub coverage_complete: bool,
    pub coverage_gap_count: usize,
    pub conflict_count: usize,
    pub word_count: usize,
    pub pause_count: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalAudioEvidenceRef {
    pub event_id: String,
    pub window_id: String,
    pub start_ms: u32,
    pub end_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalAnalysisRequest {
    pub project_id: Uuid,
    pub expected_revision: String,
    pub index_snapshot: String,
    #[serde(default)]
    pub mode: SpeechRhythmMode,
    /// 全片重叠音频窗口证据（源毫秒坐标，窗口计划由调用方显式提供；不会把帧
    /// 坐标交给模型，也不截断摘要）。缺失/不完整时相关内容保留原样。
    #[serde(default)]
    pub audio_windows: Vec<WindowedTranscriptInput>,
    #[serde(default)]
    pub recording_demo_ranges: Vec<crate::speech::SpeechRecordingDemoRange>,
    #[serde(default)]
    pub protected_ranges: Vec<SpeechProtectedRange>,
    #[serde(default)]
    pub speaker_profiles: Vec<SpeechSpeakerProfile>,
    #[serde(default)]
    pub pause_contexts: Vec<SpeechPauseContext>,
    #[serde(default)]
    pub policy: SpeechRhythmPolicy,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalAdoptedWordCandidate {
    pub candidate_id: String,
    pub candidate_fingerprint: String,
    pub base_candidate_id: String,
    pub kind: SpeechCandidateKind,
    pub clip_id: String,
    pub sentence_id: String,
    pub word_ids: Vec<String>,
    pub first_word_id: String,
    pub last_word_id: String,
    pub source_range: SpeechFrameRange,
    pub timeline_range: SpeechFrameRange,
    pub safe_window: SpeechSafeWindow,
    pub confidence: SpeechConfidence,
    pub reason_codes: Vec<SpeechReasonCode>,
    pub explanation: String,
    pub evidence: SpeechEvidence,
    pub index_snapshot: String,
    pub binding_fingerprint: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalPauseCandidate {
    pub candidate_id: String,
    pub candidate_fingerprint: String,
    pub base_candidate_id: String,
    pub decision_id: String,
    pub pause_id: String,
    pub clip_id: String,
    pub source_id: String,
    pub asset_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sentence_id: Option<String>,
    pub speed: f32,
    pub source_range: SpeechFrameRange,
    pub timeline_range: SpeechFrameRange,
    pub removed_source_range: SpeechFrameRange,
    pub removed_timeline_range: SpeechFrameRange,
    pub recoverable_source_range: SpeechFrameRange,
    pub kept_head_frames: i64,
    pub kept_tail_frames: i64,
    pub reason_codes: Vec<SpeechRhythmReasonCode>,
    pub explanation: String,
    pub confidence: SpeechConfidence,
    pub safe_window: SpeechSafeWindow,
    pub audio_evidence: Vec<NaturalAudioEvidenceRef>,
    pub protected: bool,
    pub locked: bool,
    pub index_snapshot: String,
    pub binding_fingerprint: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalAnalysisRecord {
    pub schema_version: u32,
    pub analysis_id: String,
    pub request: NaturalAnalysisRequest,
    pub project_id: Uuid,
    pub revision_id: Uuid,
    pub snapshot_id: String,
    pub binding_fingerprint: String,
    pub protection_fingerprint: String,
    pub audio_evidence_digest: String,
    pub mode: SpeechRhythmMode,
    pub planning_only: bool,
    pub candidate_report: SpeechCandidateReport,
    pub rhythm_plan: SpeechRhythmPlan,
    pub adopted_word_candidates: Vec<NaturalAdoptedWordCandidate>,
    pub adopted_pause_candidates: Vec<NaturalPauseCandidate>,
    pub audio_sources: Vec<NaturalAudioSourceSummary>,
    pub evidence_gaps: Vec<NaturalEvidenceGap>,
    pub execution_performed: bool,
    pub checksum: String,
}

#[derive(Serialize)]
struct NaturalAnalysisChecksumView<'a> {
    schema_version: u32,
    analysis_id: &'a str,
    request: &'a NaturalAnalysisRequest,
    project_id: Uuid,
    revision_id: Uuid,
    snapshot_id: &'a str,
    binding_fingerprint: &'a str,
    protection_fingerprint: &'a str,
    audio_evidence_digest: &'a str,
    mode: SpeechRhythmMode,
    planning_only: bool,
    candidate_report: &'a SpeechCandidateReport,
    rhythm_plan: &'a SpeechRhythmPlan,
    adopted_word_candidates: &'a [NaturalAdoptedWordCandidate],
    adopted_pause_candidates: &'a [NaturalPauseCandidate],
    audio_sources: &'a [NaturalAudioSourceSummary],
    evidence_gaps: &'a [NaturalEvidenceGap],
    execution_performed: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalAnalysisOutcome {
    pub analysis_id: String,
    pub replayed: bool,
    pub record: NaturalAnalysisRecord,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PauseCandidateApplyRequest {
    pub project_id: Uuid,
    pub expected_revision: String,
    pub index_snapshot: String,
    pub request_id: String,
    pub candidate_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalSemanticExecuteRequest {
    pub project_id: Uuid,
    pub expected_revision: String,
    pub index_snapshot: String,
    pub request_id: String,
    pub candidate_ids: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NaturalExecutionKind {
    RemoveWords,
    PauseTrim,
    RestorePause,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalPauseSeam {
    pub pause_id: String,
    pub candidate_id: String,
    pub candidate_fingerprint: String,
    pub source_id: String,
    pub asset_id: Uuid,
    pub speed: f32,
    pub parent_clip_uuid: Uuid,
    pub parent_clip_source_range: SpeechFrameRange,
    pub left_clip_uuid: Uuid,
    pub left_clip_source_range: SpeechFrameRange,
    pub right_clip_uuid: Uuid,
    pub right_clip_source_range: SpeechFrameRange,
    pub removed_source_range: SpeechFrameRange,
    pub removed_timeline_range_parent: SpeechFrameRange,
    pub timeline_frame: i64,
    pub recoverable_source_range: SpeechFrameRange,
    pub original_pause_source_range: SpeechFrameRange,
    pub original_pause_timeline_range: SpeechFrameRange,
    pub kept_head_frames: i64,
    pub kept_tail_frames: i64,
    pub reason_codes: Vec<SpeechRhythmReasonCode>,
    pub explanation: String,
    pub confidence: SpeechConfidence,
    pub audio_evidence: Vec<NaturalAudioEvidenceRef>,
    pub audio_evidence_digest: String,
    pub index_snapshot: String,
    pub index_binding_fingerprint: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalExecutionRecord {
    pub schema_version: u32,
    pub project_id: Uuid,
    pub request_id: String,
    pub kind: NaturalExecutionKind,
    pub analysis_ids: Vec<String>,
    pub candidate_ids: Vec<String>,
    pub candidate_fingerprints: Vec<String>,
    pub index_snapshot: String,
    pub parent_revision: String,
    pub parent_revision_id: Uuid,
    pub revision_id: Uuid,
    pub revision_number: usize,
    pub revision_frames: i64,
    pub parent_frames: i64,
    pub removed_source_range: Option<SpeechFrameRange>,
    pub removed_timeline_range: Option<SpeechFrameRange>,
    pub restored_source_range: Option<SpeechFrameRange>,
    pub restored_timeline_range: Option<SpeechFrameRange>,
    pub restore_join_id: Option<String>,
    pub semantic_request: Option<SpeechEditRequest>,
    pub pause_seam: Option<NaturalPauseSeam>,
    pub checksum: String,
}

#[derive(Serialize)]
struct NaturalExecutionChecksumView<'a> {
    schema_version: u32,
    project_id: Uuid,
    request_id: &'a str,
    kind: NaturalExecutionKind,
    analysis_ids: &'a [String],
    candidate_ids: &'a [String],
    candidate_fingerprints: &'a [String],
    index_snapshot: &'a str,
    parent_revision: &'a str,
    parent_revision_id: Uuid,
    revision_id: Uuid,
    revision_number: usize,
    revision_frames: i64,
    parent_frames: i64,
    removed_source_range: Option<SpeechFrameRange>,
    removed_timeline_range: Option<SpeechFrameRange>,
    restored_source_range: Option<SpeechFrameRange>,
    restored_timeline_range: Option<SpeechFrameRange>,
    restore_join_id: Option<&'a str>,
    semantic_request: Option<&'a SpeechEditRequest>,
    pause_seam: Option<&'a NaturalPauseSeam>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalExecutionOutcome {
    pub project_id: Uuid,
    pub request_id: String,
    pub kind: NaturalExecutionKind,
    pub replayed: bool,
    pub seams_repaired: bool,
    pub analysis_ids: Vec<String>,
    pub candidate_ids: Vec<String>,
    pub index_snapshot: String,
    pub parent_revision: String,
    pub parent_revision_id: Uuid,
    pub revision_id: Uuid,
    pub revision_number: usize,
    pub current_revision_id: Option<Uuid>,
    pub version_count: usize,
    pub removed_source_range: Option<SpeechFrameRange>,
    pub removed_timeline_range: Option<SpeechFrameRange>,
    pub restored_source_range: Option<SpeechFrameRange>,
    pub restored_timeline_range: Option<SpeechFrameRange>,
    pub pause_seam: Option<NaturalPauseSeam>,
    pub record: NaturalExecutionRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech_submit: Option<SpeechSubmitOutcome>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalProjectionItem {
    pub kind: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_range: Option<SpeechFrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_range: Option<SpeechFrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_text: Option<String>,
    pub preserved: bool,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalProjectionReport {
    pub parent_revision_id: Uuid,
    pub child_revision_id: Uuid,
    pub parent_frames: i64,
    pub child_frames: i64,
    pub frame_delta: i64,
    pub unedited_clips: Vec<NaturalProjectionItem>,
    pub captions: Vec<NaturalProjectionItem>,
    pub overlays: Vec<NaturalProjectionItem>,
    pub audio_cues: Vec<NaturalProjectionItem>,
    pub manual_captions: Vec<NaturalProjectionItem>,
    pub locks_preserved: bool,
    pub safe: bool,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalProjectionExpectation {
    #[serde(default)]
    pub expected_removals: Vec<NaturalExpectedRemoval>,
    #[serde(default)]
    pub expected_insertions: Vec<NaturalExpectedInsertion>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalExpectedRemoval {
    pub parent_clip_uuid: Uuid,
    pub source_range: SpeechFrameRange,
    pub timeline_range: SpeechFrameRange,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalExpectedInsertion {
    pub asset_id: Uuid,
    pub source_range: SpeechFrameRange,
    pub timeline_frame: i64,
    pub parent_timeline_frame: i64,
    pub speed: f32,
}

// ---------------------------------------------------------------------------
// Paths / checksums / strict IO
// ---------------------------------------------------------------------------

fn natural_analysis_filename(analysis_id: &str) -> String {
    format!("{}.json", crate::session::publish::sha256_hex(analysis_id.as_bytes()))
}

fn natural_analysis_logical_path(analysis_id: &str) -> String {
    format!(
        "{NATURAL_ANALYSIS_DIR}/{}",
        natural_analysis_filename(analysis_id)
    )
}

pub fn natural_analysis_path(workspace: &Workspace, analysis_id: &str) -> PathBuf {
    workspace
        .dir
        .join("speech")
        .join("natural")
        .join("analyses")
        .join(natural_analysis_filename(analysis_id))
}

fn natural_execution_filename(revision_id: Uuid) -> String {
    format!("{revision_id}.json")
}

fn natural_execution_logical_path(revision_id: Uuid) -> String {
    format!(
        "{NATURAL_EXECUTION_DIR}/{}",
        natural_execution_filename(revision_id)
    )
}

pub fn natural_execution_path(workspace: &Workspace, revision_id: Uuid) -> PathBuf {
    workspace
        .dir
        .join("speech")
        .join("natural")
        .join("executions")
        .join(natural_execution_filename(revision_id))
}

fn compute_analysis_checksum(
    record: &NaturalAnalysisRecord,
) -> Result<String, SpeechApplicationError> {
    let view = NaturalAnalysisChecksumView {
        schema_version: record.schema_version,
        analysis_id: &record.analysis_id,
        request: &record.request,
        project_id: record.project_id,
        revision_id: record.revision_id,
        snapshot_id: &record.snapshot_id,
        binding_fingerprint: &record.binding_fingerprint,
        protection_fingerprint: &record.protection_fingerprint,
        audio_evidence_digest: &record.audio_evidence_digest,
        mode: record.mode,
        planning_only: record.planning_only,
        candidate_report: &record.candidate_report,
        rhythm_plan: &record.rhythm_plan,
        adopted_word_candidates: &record.adopted_word_candidates,
        adopted_pause_candidates: &record.adopted_pause_candidates,
        audio_sources: &record.audio_sources,
        evidence_gaps: &record.evidence_gaps,
        execution_performed: record.execution_performed,
    };
    let bytes = serde_json::to_vec(&view).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "natural_analysis",
            format!("无法序列化自然模式分析记录校验和：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed", "retryable": false}))
    })?;
    Ok(crate::session::publish::sha256_hex(&bytes))
}

fn compute_execution_checksum(
    record: &NaturalExecutionRecord,
) -> Result<String, SpeechApplicationError> {
    let view = NaturalExecutionChecksumView {
        schema_version: record.schema_version,
        project_id: record.project_id,
        request_id: &record.request_id,
        kind: record.kind,
        analysis_ids: &record.analysis_ids,
        candidate_ids: &record.candidate_ids,
        candidate_fingerprints: &record.candidate_fingerprints,
        index_snapshot: &record.index_snapshot,
        parent_revision: &record.parent_revision,
        parent_revision_id: record.parent_revision_id,
        revision_id: record.revision_id,
        revision_number: record.revision_number,
        revision_frames: record.revision_frames,
        parent_frames: record.parent_frames,
        removed_source_range: record.removed_source_range,
        removed_timeline_range: record.removed_timeline_range,
        restored_source_range: record.restored_source_range,
        restored_timeline_range: record.restored_timeline_range,
        restore_join_id: record.restore_join_id.as_deref(),
        semantic_request: record.semantic_request.as_ref(),
        pause_seam: record.pause_seam.as_ref(),
    };
    let bytes = serde_json::to_vec(&view).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "natural_execution",
            format!("无法序列化自然模式执行记录校验和：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed", "retryable": false}))
    })?;
    Ok(crate::session::publish::sha256_hex(&bytes))
}

fn validate_analysis_record_self(
    record: &NaturalAnalysisRecord,
    logical_path: &str,
) -> Result<(), SpeechApplicationError> {
    if record.schema_version != NATURAL_ANALYSIS_SCHEMA_VERSION {
        return Err(super::corrupt_record(
            logical_path,
            "natural_analysis",
            "unsupported_schema_version",
            json!({
                "expected": NATURAL_ANALYSIS_SCHEMA_VERSION,
                "actual": record.schema_version,
            }),
        ));
    }
    if record.execution_performed {
        return Err(super::corrupt_record(
            logical_path,
            "natural_analysis",
            "analysis_claims_execution",
            json!({}),
        ));
    }
    let expected_checksum = compute_analysis_checksum(record)?;
    if record.checksum != expected_checksum {
        return Err(super::corrupt_record(
            logical_path,
            "natural_analysis",
            "checksum_mismatch",
            json!({
                "expected_checksum": expected_checksum,
                "actual_checksum": record.checksum,
            }),
        ));
    }
    if record.analysis_id.trim().is_empty()
        || record.analysis_id != record.analysis_id.trim()
        || record.request.project_id != record.project_id
        || record.request.index_snapshot != record.snapshot_id
    {
        return Err(super::corrupt_record(
            logical_path,
            "natural_analysis",
            "envelope_mismatch",
            json!({"analysis_id": record.analysis_id}),
        ));
    }
    let mut word_ids = HashSet::new();
    for candidate in &record.adopted_word_candidates {
        if !word_ids.insert(candidate.candidate_id.as_str()) {
            return Err(super::corrupt_record(
                logical_path,
                "natural_analysis",
                "duplicate_adopted_word_candidate",
                json!({"candidate_id": candidate.candidate_id}),
            ));
        }
    }
    let mut pause_ids = HashSet::new();
    for candidate in &record.adopted_pause_candidates {
        if !pause_ids.insert(candidate.candidate_id.as_str()) {
            return Err(super::corrupt_record(
                logical_path,
                "natural_analysis",
                "duplicate_adopted_pause_candidate",
                json!({"candidate_id": candidate.candidate_id}),
            ));
        }
    }
    Ok(())
}

pub fn load_natural_analysis_record(
    workspace: &Workspace,
    analysis_id: &str,
) -> Result<NaturalAnalysisRecord, SpeechApplicationError> {
    let logical_path = natural_analysis_logical_path(analysis_id);
    let Some(bytes) = read_sidecar_bytes(
        workspace,
        &["speech", "natural", "analyses"],
        &natural_analysis_filename(analysis_id),
        &logical_path,
        "natural_analysis",
    )?
    else {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "analysis_id",
            format!("找不到自然模式分析记录 {analysis_id}"),
        )
        .with_context(json!({"reason": "analysis_not_found", "analysis_id": analysis_id})));
    };
    let value = strict_json_value(&bytes, &logical_path, "natural_analysis")?;
    let record: NaturalAnalysisRecord = serde_json::from_value(value).map_err(|error| {
        super::corrupt_record(
            &logical_path,
            "natural_analysis",
            "invalid_structure",
            json!({"detail": error.to_string()}),
        )
    })?;
    validate_analysis_record_self(&record, &logical_path)?;
    if record.analysis_id != analysis_id {
        return Err(super::corrupt_record(
            &logical_path,
            "natural_analysis",
            "analysis_id_mismatch",
            json!({
                "expected": analysis_id,
                "actual": record.analysis_id,
            }),
        ));
    }
    Ok(record)
}

fn validate_execution_record_self(
    record: &NaturalExecutionRecord,
    logical_path: &str,
    expected_revision: Option<Uuid>,
) -> Result<(), SpeechApplicationError> {
    if record.schema_version != NATURAL_EXECUTION_SCHEMA_VERSION {
        return Err(super::corrupt_record(
            logical_path,
            "natural_execution",
            "unsupported_schema_version",
            json!({
                "expected": NATURAL_EXECUTION_SCHEMA_VERSION,
                "actual": record.schema_version,
            }),
        ));
    }
    if let Some(expected) = expected_revision
        && record.revision_id != expected
    {
        return Err(super::corrupt_record(
            logical_path,
            "natural_execution",
            "revision_id_mismatch",
            json!({
                "expected": expected,
                "actual": record.revision_id,
            }),
        ));
    }
    let expected_checksum = compute_execution_checksum(record)?;
    if record.checksum != expected_checksum {
        return Err(super::corrupt_record(
            logical_path,
            "natural_execution",
            "checksum_mismatch",
            json!({
                "expected_checksum": expected_checksum,
                "actual_checksum": record.checksum,
            }),
        ));
    }
    Ok(())
}

pub fn load_natural_execution_record(
    workspace: &Workspace,
    revision_id: Uuid,
) -> Result<Option<NaturalExecutionRecord>, SpeechApplicationError> {
    let logical_path = natural_execution_logical_path(revision_id);
    let Some(bytes) = read_sidecar_bytes(
        workspace,
        &["speech", "natural", "executions"],
        &natural_execution_filename(revision_id),
        &logical_path,
        "natural_execution",
    )?
    else {
        return Ok(None);
    };
    let value = strict_json_value(&bytes, &logical_path, "natural_execution")?;
    let record: NaturalExecutionRecord = serde_json::from_value(value).map_err(|error| {
        super::corrupt_record(
            &logical_path,
            "natural_execution",
            "invalid_structure",
            json!({"detail": error.to_string()}),
        )
    })?;
    validate_execution_record_self(&record, &logical_path, Some(revision_id))?;
    Ok(Some(record))
}

fn write_or_verify_execution_record(
    workspace: &Workspace,
    record: &NaturalExecutionRecord,
) -> Result<bool, SpeechApplicationError> {
    if let Some(existing) = load_natural_execution_record(workspace, record.revision_id)? {
        if existing == *record {
            return Ok(false);
        }
        return Err(super::corrupt_record(
            &natural_execution_logical_path(record.revision_id),
            "natural_execution",
            "record_mismatch",
            json!({
                "revision_id": record.revision_id,
                "existing_request_id": existing.request_id,
                "incoming_request_id": record.request_id,
                "existing_checksum": existing.checksum,
                "incoming_checksum": record.checksum,
            }),
        ));
    }
    let logical_path = natural_execution_logical_path(record.revision_id);
    let created = write_new_sidecar_json(
        workspace,
        &["speech", "natural", "executions"],
        &natural_execution_filename(record.revision_id),
        &logical_path,
        record,
        "natural_execution",
    )?;
    if !created {
        let existing = load_natural_execution_record(workspace, record.revision_id)?
            .ok_or_else(|| {
                sidecar_storage_error(
                    "读取并发的自然模式执行记录",
                    &logical_path,
                    "missing_after_race",
                    "并发的自然模式执行记录在读取前消失",
                    json!({}),
                    false,
                )
            })?;
        if existing == *record {
            return Ok(false);
        }
        return Err(super::corrupt_record(
            &logical_path,
            "natural_execution",
            "record_mismatch",
            json!({
                "revision_id": record.revision_id,
                "existing_checksum": existing.checksum,
                "incoming_checksum": record.checksum,
            }),
        ));
    }
    Ok(true)
}

fn scan_analysis_records(
    workspace: &Workspace,
) -> Result<Vec<NaturalAnalysisRecord>, SpeechApplicationError> {
    let Some(directory) =
        super::validate_sidecar_components(&workspace.dir, &["speech", "natural", "analyses"], false, false)?
    else {
        return Ok(Vec::new());
    };
    let mut names = Vec::new();
    let entries = fs::read_dir(&directory).map_err(|error| {
        sidecar_storage_error(
            "读取自然模式分析目录",
            NATURAL_ANALYSIS_DIR,
            "io_read_failed",
            format!("读取自然模式分析目录失败：{error}"),
            json!({"io_kind": format!("{:?}", error.kind())}),
            false,
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            sidecar_storage_error(
                "遍历自然模式分析目录",
                NATURAL_ANALYSIS_DIR,
                "io_read_failed",
                format!("遍历自然模式分析目录失败：{error}"),
                json!({"io_kind": format!("{:?}", error.kind())}),
                false,
            )
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if !name.ends_with(".json") {
            return Err(super::corrupt_record(
                &format!("{NATURAL_ANALYSIS_DIR}/{name}"),
                "natural_analysis",
                "unexpected_sidecar_entry",
                json!({"name": name}),
            ));
        }
        names.push(name);
    }
    names.sort();
    let mut records = Vec::with_capacity(names.len());
    for name in names {
        let logical = format!("{NATURAL_ANALYSIS_DIR}/{name}");
        let Some(bytes) = read_sidecar_bytes(
            workspace,
            &["speech", "natural", "analyses"],
            &name,
            &logical,
            "natural_analysis",
        )?
        else {
            continue;
        };
        let value = strict_json_value(&bytes, &logical, "natural_analysis")?;
        let record: NaturalAnalysisRecord = serde_json::from_value(value).map_err(|error| {
            super::corrupt_record(
                &logical,
                "natural_analysis",
                "invalid_structure",
                json!({"detail": error.to_string()}),
            )
        })?;
        validate_analysis_record_self(&record, &logical)?;
        if natural_analysis_filename(&record.analysis_id) != name {
            return Err(super::corrupt_record(
                &logical,
                "natural_analysis",
                "analysis_filename_mismatch",
                json!({"analysis_id": record.analysis_id, "filename": name}),
            ));
        }
        records.push(record);
    }
    Ok(records)
}

/// Read-only listing of persisted natural analysis records (for C05/C06/C08
/// read-only query/audition tooling). Corrupt records fail closed.
pub fn list_natural_analyses(
    workspace: &Workspace,
) -> Result<Vec<NaturalAnalysisRecord>, SpeechApplicationError> {
    scan_analysis_records(workspace)
}

// ---------------------------------------------------------------------------
// Geometry / protection / evidence helpers
// ---------------------------------------------------------------------------

fn speed_is_treated_as_one(speed: f32) -> bool {
    (speed - 1.0).abs() < 1e-4
}

fn checked_round(value: f64) -> Option<i64> {
    if !value.is_finite() {
        return None;
    }
    let rounded = value.round();
    if !rounded.is_finite()
        || rounded < -9_223_372_036_854_775_808.0
        || rounded >= 9_223_372_036_854_775_808.0
    {
        return None;
    }
    Some(rounded as i64)
}

fn source_to_timeline_offset(offset: i64, speed: f32) -> Option<i64> {
    if offset < 0 || !speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&speed) {
        return None;
    }
    if speed_is_treated_as_one(speed) {
        Some(offset)
    } else {
        checked_round(offset as f64 / f64::from(speed))
    }
}

fn timeline_to_source_offset(offset: i64, speed: f32) -> Option<i64> {
    if offset < 0 || !speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&speed) {
        return None;
    }
    if speed_is_treated_as_one(speed) {
        Some(offset)
    } else {
        checked_round(offset as f64 * f64::from(speed))
    }
}

fn ms_to_frame(ms: u32, rate: Rate) -> Option<i64> {
    if rate.num == 0 || rate.den == 0 {
        return None;
    }
    checked_round(f64::from(ms) / 1000.0 * f64::from(rate.num) / f64::from(rate.den))
}

/// Same millisecond rounding as `project::ms` / `audio::Mix` total calculations.
fn frames_to_ms(frame: i64, rate: Rate) -> Option<u32> {
    if rate.num == 0 || rate.den == 0 || frame < 0 {
        return None;
    }
    let n = i128::from(rate.num);
    let value = (i128::from(frame) * 1000 * i128::from(rate.den) + n / 2) / n;
    u32::try_from(value).ok()
}

fn rates_equal_local(left: Rate, right: Rate) -> bool {
    u64::from(left.num) * u64::from(right.den)
        == u64::from(right.num) * u64::from(left.den)
}

fn ranges_overlap(left: SpeechFrameRange, right: SpeechFrameRange) -> bool {
    left.start_frame < right.end_frame && right.start_frame < left.end_frame
}

fn map_span_offset_local(offset: i64, source_len: i64, target_len: i64) -> Option<i64> {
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

/// Same projection semantics as `project::project_interval`: returns
/// `(new_start, new_end, trimmed_front_old_frames)` when at least one frame
/// survives.
fn project_interval_local(
    start: i64,
    end: i64,
    spans: &[(SpeechFrameRange, SpeechFrameRange)],
    total: i64,
    bridge_insertions: bool,
) -> Option<(i64, i64, i64)> {
    if spans.is_empty() || start >= end || total <= 0 {
        return None;
    }
    let mut pieces: Vec<(i64, i64, i64)> = Vec::new();
    let mut prev_overlap: Option<(usize, i64)> = None;
    for (span_index, (parent, result)) in spans.iter().enumerate() {
        let ov_s = start.max(parent.start_frame);
        let ov_e = end.min(parent.end_frame);
        if ov_s >= ov_e {
            continue;
        }
        let Some(b_len) = parent.checked_len().filter(|&len| len > 0) else {
            continue;
        };
        let Some(a_len) = result.checked_len().filter(|&len| len > 0) else {
            continue;
        };
        let Some(m_s_offset) = ov_s
            .checked_sub(parent.start_frame)
            .and_then(|offset| map_span_offset_local(offset, b_len, a_len))
        else {
            continue;
        };
        let Some(last_a_offset) = a_len.checked_sub(1) else {
            continue;
        };
        let Some(m_s) = result.start_frame.checked_add(m_s_offset.min(last_a_offset)) else {
            continue;
        };
        let Some(m_e_offset) = ov_e
            .checked_sub(parent.start_frame)
            .and_then(|offset| map_span_offset_local(offset, b_len, a_len))
        else {
            continue;
        };
        let Some(a_end) = result.start_frame.checked_add(a_len) else {
            continue;
        };
        let Some(min_m_e) = m_s.checked_add(1) else {
            continue;
        };
        let Some(m_e) = result
            .start_frame
            .checked_add(m_e_offset)
            .map(|end| end.min(a_end).max(min_m_e))
        else {
            continue;
        };
        let front_trim = (ov_s - start).max(0);
        let parent_contiguous = bridge_insertions
            && prev_overlap.is_some_and(|(prev_index, prev_end)| {
                prev_index + 1 == span_index && ov_s <= prev_end
            });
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

/// Spans for a single removal range on a parent revision (used to pre-check
/// semantic word deletions and pause candidates against caption/overlay
/// projection rules).
fn single_removal_spans(
    revision: &Revision,
    removed_timeline: SpeechFrameRange,
) -> Option<(Vec<(SpeechFrameRange, SpeechFrameRange)>, i64)> {
    if removed_timeline.is_empty()
        || removed_timeline.start_frame < 0
        || removed_timeline.end_frame > revision.frames
    {
        return None;
    }
    let removed_len = removed_timeline.len();
    let child_frames = revision.frames - removed_len;
    if child_frames <= 0 {
        return None;
    }
    let mut spans: Vec<(SpeechFrameRange, SpeechFrameRange)> = Vec::new();
    for clip in &revision.clips {
        let clip_end = clip.start_frame + clip.duration();
        if clip_end <= removed_timeline.start_frame {
            spans.push((
                SpeechFrameRange::new(clip.start_frame, clip_end),
                SpeechFrameRange::new(clip.start_frame, clip_end),
            ));
        } else if clip.start_frame >= removed_timeline.end_frame {
            spans.push((
                SpeechFrameRange::new(clip.start_frame, clip_end),
                SpeechFrameRange::new(clip.start_frame - removed_len, clip_end - removed_len),
            ));
        } else if clip.start_frame <= removed_timeline.start_frame
            && clip_end >= removed_timeline.end_frame
        {
            let left_frames = removed_timeline.start_frame - clip.start_frame;
            let right_frames = clip_end - removed_timeline.end_frame;
            if left_frames > 0 {
                spans.push((
                    SpeechFrameRange::new(clip.start_frame, removed_timeline.start_frame),
                    SpeechFrameRange::new(clip.start_frame, removed_timeline.start_frame),
                ));
            }
            if right_frames > 0 {
                spans.push((
                    SpeechFrameRange::new(removed_timeline.end_frame, clip_end),
                    SpeechFrameRange::new(
                        removed_timeline.start_frame,
                        removed_timeline.start_frame + right_frames,
                    ),
                ));
            }
        } else {
            return None;
        }
    }
    Some((spans, child_frames))
}

fn single_removal_caption_overlay_issue(
    revision: &Revision,
    removed_timeline: SpeechFrameRange,
) -> Option<String> {
    let Some((spans, child_frames)) = single_removal_spans(revision, removed_timeline) else {
        return Some("无法构造单段移除的时间线投影".to_string());
    };
    for caption in &revision.captions {
        if project_interval_local(
            caption.start_frame,
            caption.end_frame,
            &spans,
            child_frames,
            false,
        )
        .is_none()
        {
            return Some(format!("字幕 {} 会被移除区间吞没/丢弃", caption.id));
        }
    }
    for overlay in &revision.overlays {
        if project_interval_local(
            overlay.start_frame,
            overlay.end_frame,
            &spans,
            child_frames,
            false,
        )
        .is_none()
        {
            return Some(format!("叠画 {} 会被移除区间吞没/丢弃", overlay.id));
        }
    }
    None
}

fn cue_anchor_frame_ms(rate: Rate, at_ms: u32) -> Option<i64> {
    cue_ms_frame(rate, at_ms)
}

fn cue_role_is_effect(cue: &crate::audio::Cue) -> bool {
    matches!(
        serde_json::to_value(&cue.role),
        Ok(serde_json::Value::String(role)) if role == "effect"
    )
}

fn audio_cue_projection_issue(
    revision: &Revision,
    rate: Rate,
    removed_timeline: SpeechFrameRange,
    removed_source: SpeechFrameRange,
    removed_clip_index: usize,
) -> Option<String> {
    if removed_timeline.is_empty() || removed_clip_index >= revision.clips.len() {
        return Some("移除区间无效".to_string());
    }
    let removed_len = removed_timeline.len();
    let child_frames = revision.frames - removed_len;
    if child_frames <= 0 {
        return Some("移除后时间线无画面".to_string());
    }
    let Some(removed_ms_start) = frames_to_ms(removed_timeline.start_frame, rate) else {
        return Some("移除起点毫秒换算失败".to_string());
    };
    let Some(removed_ms_end) = frames_to_ms(removed_timeline.end_frame, rate) else {
        return Some("移除终点毫秒换算失败".to_string());
    };
    let Some(child_total_ms) = frames_to_ms(child_frames, rate) else {
        return Some("子版总时长毫秒换算失败".to_string());
    };
    let removed_clip = &revision.clips[removed_clip_index];
    for (index, cue) in revision.mix.cues.iter().enumerate() {
        let cue_end_ms = cue.at_ms.saturating_add(cue.duration_ms);
        // Conservative inclusive boundary check: any cue anchored/crossing the
        // removed pause interval is not adopted.
        if cue.at_ms <= removed_ms_end && removed_ms_start <= cue_end_ms {
            return Some(format!(
                "音频 cue #{index}（{:?}）锚定/跨越移除区间 {}..{}ms",
                cue.role, removed_ms_start, removed_ms_end
            ));
        }
        if cue_role_is_effect(cue) {
            let anchor_ms = cue.at_ms.saturating_add(cue.sync_ms);
            if anchor_ms >= removed_ms_start && anchor_ms <= removed_ms_end {
                return Some(format!(
                    "效果 cue #{index} 的同步锚点 {anchor_ms}ms 位于移除区间 {}..{}ms",
                    removed_ms_start, removed_ms_end
                ));
            }
            let Some(anchor_frame) = cue_anchor_frame_ms(rate, anchor_ms) else {
                return Some(format!("效果 cue #{index} 同步锚点帧换算失败"));
            };
            let Some(old_clip) = revision.clips.iter().find(|clip| {
                clip.start_frame <= anchor_frame
                    && anchor_frame < clip.start_frame + clip.duration()
            }) else {
                return Some(format!("效果 cue #{index} 锚点不在任何原片段内"));
            };
            let Some(src_off) = checked_round(
                (anchor_frame - old_clip.start_frame) as f64 * f64::from(old_clip.speed),
            ) else {
                return Some(format!("效果 cue #{index} 源偏移换算失败"));
            };
            let source = old_clip.in_frame + src_off;
            let affected = old_clip.id == removed_clip.id;
            if affected && source >= removed_source.start_frame && source <= removed_source.end_frame {
                return Some(format!(
                    "效果 cue #{index} 源锚点 {source} 落在移除源区间 {}..{}",
                    removed_source.start_frame, removed_source.end_frame
                ));
            }
            let new_clip_start = if affected {
                if source < removed_source.start_frame {
                    old_clip.start_frame
                } else if source > removed_source.end_frame {
                    removed_timeline.start_frame
                } else {
                    return Some(format!("效果 cue #{index} 源锚点位于移除源区间边界"));
                }
            } else if old_clip.start_frame >= removed_timeline.end_frame {
                old_clip.start_frame - removed_len
            } else if old_clip.start_frame < removed_timeline.start_frame {
                old_clip.start_frame
            } else {
                return Some(format!("效果 cue #{index} 所在片段与移除区间关系不明"));
            };
            let new_clip_in = if affected {
                if source < removed_source.start_frame {
                    old_clip.in_frame
                } else {
                    removed_source.end_frame
                }
            } else {
                old_clip.in_frame
            };
            let Some(new_off) = checked_round(
                (source - new_clip_in) as f64 / f64::from(old_clip.speed),
            ) else {
                return Some(format!("效果 cue #{index} 新偏移换算失败"));
            };
            let new_frame = new_clip_start + new_off;
            if new_frame < 0 || new_frame >= child_frames {
                return Some(format!("效果 cue #{index} 新锚点帧 {new_frame} 越界"));
            }
            let Some(old_frame_ms) = frames_to_ms(anchor_frame, rate) else {
                return Some(format!("效果 cue #{index} 原帧毫秒换算失败"));
            };
            let Some(new_frame_ms) = frames_to_ms(new_frame, rate) else {
                return Some(format!("效果 cue #{index} 新帧毫秒换算失败"));
            };
            let Some(next_frame_ms) = frames_to_ms(new_frame + 1, rate) else {
                return Some(format!("效果 cue #{index} 下一帧毫秒换算失败"));
            };
            let repositioned = (i64::from(new_frame_ms) + i64::from(anchor_ms)
                - i64::from(old_frame_ms))
            .clamp(0, i64::from(next_frame_ms.saturating_sub(1))) as u32;
            let trimmed = cue.sync_ms.saturating_sub(repositioned);
            if trimmed > 0 || trimmed >= cue.duration_ms {
                return Some(format!(
                    "效果 cue #{index} 投影会被裁剪（trimmed={trimmed}ms）"
                ));
            }
            let Some(new_at_ms) = repositioned.checked_sub(cue.sync_ms) else {
                return Some(format!("效果 cue #{index} 新 at_ms 溢出"));
            };
            if new_at_ms >= child_total_ms
                || new_at_ms.saturating_add(cue.duration_ms) > child_total_ms
            {
                return Some(format!(
                    "效果 cue #{index} 新位置 {new_at_ms}ms 超出子版时长 {child_total_ms}ms 会被裁剪/丢弃"
                ));
            }
        } else if cue.at_ms >= child_total_ms
            || cue.at_ms.saturating_add(cue.duration_ms) > child_total_ms
        {
            return Some(format!(
                "音频 cue #{index}（{:?}）在子版总时长 {child_total_ms}ms 内会被裁剪/丢弃",
                cue.role
            ));
        }
    }
    None
}

fn anchors_for_revision(
    revision: &Revision,
    rate: Rate,
) -> Vec<SpeechTimelineAnchor> {
    let mut anchors: Vec<SpeechTimelineAnchor> = Vec::new();
    for caption in &revision.captions {
        if caption.start_frame < caption.end_frame
            && caption.start_frame >= 0
            && caption.end_frame <= revision.frames
        {
            anchors.push(SpeechTimelineAnchor {
                id: format!("caption-{}", caption.id),
                kind: SpeechAnchorKind::Caption,
                timeline_range: Some(SpeechFrameRange::new(
                    caption.start_frame,
                    caption.end_frame,
                )),
                at_ms: None,
            });
        }
    }
    for overlay in &revision.overlays {
        if overlay.start_frame < overlay.end_frame
            && overlay.start_frame >= 0
            && overlay.end_frame <= revision.frames
        {
            anchors.push(SpeechTimelineAnchor {
                id: format!("overlay-{}", overlay.id),
                kind: SpeechAnchorKind::Overlay,
                timeline_range: Some(SpeechFrameRange::new(
                    overlay.start_frame,
                    overlay.end_frame,
                )),
                at_ms: None,
            });
        }
    }
    for (index, cue) in revision.mix.cues.iter().enumerate() {
        if let Some(frame) = cue_ms_frame(rate, cue.at_ms)
            && frame >= 0
            && frame < revision.frames
        {
            anchors.push(SpeechTimelineAnchor {
                id: format!("audio-{index}-{}", cue.sound_id),
                kind: SpeechAnchorKind::Audio,
                timeline_range: None,
                at_ms: Some(cue.at_ms),
            });
        }
        let start_frame = cue_ms_frame(rate, cue.at_ms).unwrap_or(0).max(0);
        let end_at_ms = cue.at_ms.saturating_add(cue.duration_ms);
        let end_frame = cue_ms_frame(rate, end_at_ms)
            .unwrap_or(revision.frames)
            .min(revision.frames);
        if start_frame < end_frame && end_frame <= revision.frames {
            anchors.push(SpeechTimelineAnchor {
                id: format!("audio-range-{index}-{}", cue.sound_id),
                kind: SpeechAnchorKind::Audio,
                timeline_range: Some(SpeechFrameRange::new(start_frame, end_frame)),
                at_ms: None,
            });
        }
    }
    anchors
}

fn anchor_overlaps_candidate(
    anchor: &SpeechTimelineAnchor,
    rate: Rate,
    removed: SpeechFrameRange,
) -> bool {
    if let Some(range) = anchor.timeline_range {
        // Conservative inclusive touch check.
        range.start_frame <= removed.end_frame && removed.start_frame <= range.end_frame
    } else if let Some(at_ms) = anchor.at_ms {
        cue_ms_frame(rate, at_ms).is_some_and(|frame| {
            frame >= removed.start_frame && frame <= removed.end_frame
        })
    } else {
        false
    }
}

fn normalize_request(mut request: NaturalAnalysisRequest) -> NaturalAnalysisRequest {
    request.audio_windows.sort_by(|a, b| a.source_id.cmp(&b.source_id));
    for windows in &mut request.audio_windows {
        windows.windows.sort_by(|a, b| {
            a.span
                .start_ms
                .cmp(&b.span.start_ms)
                .then(a.span.end_ms.cmp(&b.span.end_ms))
                .then(a.window_id.cmp(&b.window_id))
        });
    }
    request.recording_demo_ranges.sort_by(|a, b| a.id.cmp(&b.id));
    request.protected_ranges.sort_by(|a, b| a.id.cmp(&b.id));
    request
        .speaker_profiles
        .sort_by(|a, b| a.speaker_id.cmp(&b.speaker_id));
    request
        .pause_contexts
        .sort_by(|a, b| a.pause_id.cmp(&b.pause_id));
    request
}

fn audio_evidence_digest(
    audio_windows: &[WindowedTranscriptInput],
) -> Result<String, SpeechApplicationError> {
    let bytes = serde_json::to_vec(audio_windows).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "audio_evidence",
            format!("无法序列化音频证据摘要：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed", "retryable": false}))
    })?;
    Ok(crate::session::publish::sha256_hex(&bytes))
}

fn analysis_id_for(
    request: &NaturalAnalysisRequest,
    protection_fingerprint: &str,
) -> Result<String, SpeechApplicationError> {
    #[derive(Serialize)]
    struct View<'a> {
        schema_version: u32,
        request: &'a NaturalAnalysisRequest,
        protection_fingerprint: &'a str,
    }
    let bytes = serde_json::to_vec(&View {
        schema_version: NATURAL_ANALYSIS_SCHEMA_VERSION,
        request,
        protection_fingerprint,
    })
    .map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "natural_analysis",
            format!("无法序列化自然模式分析 ID：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed", "retryable": false}))
    })?;
    let digest = crate::session::publish::sha256_hex(&bytes);
    Ok(format!("na-{}", &digest[..32]))
}

fn resolve_fixed_revision(
    project: &Project,
    raw: &str,
    path: &str,
) -> Result<Uuid, SpeechApplicationError> {
    if matches!(raw.to_ascii_lowercase().as_str(), "current" | "latest") {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            path,
            format!("期望版本必须是固定父版本，不能使用浮动别名「{raw}」"),
        )
        .with_context(json!({
            "reason": "unstable_expected_revision",
            "expected_revision": raw,
        })));
    }
    project.resolve_revision_id(raw).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::RevisionNotFound,
            path,
            format!("找不到请求指定的固定版本「{raw}」"),
        )
        .with_context(json!({
            "reason": "revision_not_found",
            "expected_revision": raw,
            "detail": error.to_string(),
        }))
    })
}

fn map_protection_error(
    workspace: &Workspace,
    error: protection::ProtectionError,
) -> SpeechApplicationError {
    super::from_commit_error(CommitError::Protection(error), &workspace.dir)
}

fn protection_ranges_for_revision(
    workspace: &Workspace,
    revision_id: Uuid,
) -> Result<(Vec<SpeechProtectedRange>, String), SpeechApplicationError> {
    use protection::{ProtectionTargetKind, RevisionProtectionState};
    let state: Option<RevisionProtectionState> =
        protection::protection_state_for_revision(workspace, revision_id)
            .map_err(|error| map_protection_error(workspace, error))?;
    let mut ranges = Vec::new();
    if let Some(state) = state {
        for lock in &state.locks {
            for (target_index, target) in lock.targets.iter().enumerate() {
                let range = target.timeline_range;
                if !range.is_non_empty() {
                    continue;
                }
                let mut sentence_ids = Vec::new();
                if target.kind == ProtectionTargetKind::Sentence
                    && let Some(sentence_id) = target.sentence_id.as_ref()
                {
                    sentence_ids.push(sentence_id.clone());
                }
                ranges.push(SpeechProtectedRange {
                    id: format!("c03-lock-{}-{target_index}", lock.lock_id),
                    locked: true,
                    reason: Some(format!("lock:{}", lock.lock_id)),
                    word_ids: target.word_ids.clone(),
                    sentence_ids,
                    timeline_start_frame: Some(range.start_frame),
                    timeline_end_frame: Some(range.end_frame),
                });
            }
        }
        for edit in &state.manual_caption_edits {
            let range = edit.timeline_range;
            if !range.is_non_empty() {
                continue;
            }
            ranges.push(SpeechProtectedRange {
                id: format!("c03-manual-caption-{}", edit.edit_id),
                locked: false,
                reason: Some("manual_caption".to_string()),
                word_ids: Vec::new(),
                sentence_ids: Vec::new(),
                timeline_start_frame: Some(range.start_frame),
                timeline_end_frame: Some(range.end_frame),
            });
        }
    }
    ranges.sort_by(|a, b| a.id.cmp(&b.id));
    let bytes = serde_json::to_vec(&ranges).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "protection",
            format!("无法序列化保护范围摘要：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed", "retryable": false}))
    })?;
    let fingerprint = crate::session::publish::sha256_hex(&bytes);
    Ok((ranges, fingerprint))
}

fn candidate_lock_overlap(
    candidate_range: SpeechFrameRange,
    protection_ranges: &[SpeechProtectedRange],
) -> Option<SpeechProtectedRange> {
    protection_ranges.iter().find_map(|range| {
        match (range.timeline_start_frame, range.timeline_end_frame) {
            (Some(start), Some(end)) => {
                let blocked = SpeechFrameRange::new(start, end);
                if ranges_overlap(candidate_range, blocked) {
                    Some(range.clone())
                } else {
                    None
                }
            }
            _ => None,
        }
    })
}

fn locked_candidate_error(
    workspace: &Workspace,
    path: &str,
    candidate_id: &str,
    range: SpeechFrameRange,
    blocker: &SpeechProtectedRange,
) -> SpeechApplicationError {
    let error = protection::ProtectionError::new(
        protection::ProtectionErrorCode::LockedRegion,
        path,
        "自然模式候选命中当前锁定/保护区或人工改字，拒绝执行",
    )
    .with_context(json!({
        "reason": "locked_region",
        "candidate_id": candidate_id,
        "timeline_range": [range.start_frame, range.end_frame],
        "blocker_id": blocker.id,
        "lock_id": blocker.reason,
        "retryable": false,
    }));
    map_protection_error(workspace, error)
}

fn word_safety_fingerprint(
    index_binding: &str,
    audio_digest: &str,
    candidate: &NaturalAdoptedWordCandidate,
) -> Result<String, SpeechApplicationError> {
    #[derive(Serialize)]
    struct View<'a> {
        schema_version: u32,
        index_snapshot: &'a str,
        binding_fingerprint: &'a str,
        audio_evidence_digest: &'a str,
        kind: SpeechCandidateKind,
        clip_id: &'a str,
        sentence_id: &'a str,
        first_word_id: &'a str,
        last_word_id: &'a str,
        source_range: SpeechFrameRange,
        timeline_range: SpeechFrameRange,
        safe_window: &'a SpeechSafeWindow,
        reason_codes: &'a [SpeechReasonCode],
    }
    let bytes = serde_json::to_vec(&View {
        schema_version: 1,
        index_snapshot: &candidate.index_snapshot,
        binding_fingerprint: index_binding,
        audio_evidence_digest: audio_digest,
        kind: candidate.kind,
        clip_id: &candidate.clip_id,
        sentence_id: &candidate.sentence_id,
        first_word_id: &candidate.first_word_id,
        last_word_id: &candidate.last_word_id,
        source_range: candidate.source_range,
        timeline_range: candidate.timeline_range,
        safe_window: &candidate.safe_window,
        reason_codes: &candidate.reason_codes,
    })
    .map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "natural_analysis",
            format!("无法序列化词候选指纹：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed", "retryable": false}))
    })?;
    Ok(crate::session::publish::sha256_hex(&bytes))
}

fn pause_fingerprint(
    index_binding: &str,
    audio_digest: &str,
    candidate: &NaturalPauseCandidate,
) -> Result<String, SpeechApplicationError> {
    #[derive(Serialize)]
    struct View<'a> {
        schema_version: u32,
        index_snapshot: &'a str,
        binding_fingerprint: &'a str,
        audio_evidence_digest: &'a str,
        pause_id: &'a str,
        clip_id: &'a str,
        source_id: &'a str,
        asset_id: Uuid,
        sentence_id: Option<&'a str>,
        speed: f32,
        source_range: SpeechFrameRange,
        timeline_range: SpeechFrameRange,
        removed_source_range: SpeechFrameRange,
        removed_timeline_range: SpeechFrameRange,
        recoverable_source_range: SpeechFrameRange,
        kept_head_frames: i64,
        kept_tail_frames: i64,
        reason_codes: &'a [SpeechRhythmReasonCode],
        explanation: &'a str,
        safe_window: &'a SpeechSafeWindow,
        audio_evidence: &'a [NaturalAudioEvidenceRef],
        protected: bool,
        locked: bool,
    }
    let bytes = serde_json::to_vec(&View {
        schema_version: 1,
        index_snapshot: &candidate.index_snapshot,
        binding_fingerprint: index_binding,
        audio_evidence_digest: audio_digest,
        pause_id: &candidate.pause_id,
        clip_id: &candidate.clip_id,
        source_id: &candidate.source_id,
        asset_id: candidate.asset_id,
        sentence_id: candidate.sentence_id.as_deref(),
        speed: candidate.speed,
        source_range: candidate.source_range,
        timeline_range: candidate.timeline_range,
        removed_source_range: candidate.removed_source_range,
        removed_timeline_range: candidate.removed_timeline_range,
        recoverable_source_range: candidate.recoverable_source_range,
        kept_head_frames: candidate.kept_head_frames,
        kept_tail_frames: candidate.kept_tail_frames,
        reason_codes: &candidate.reason_codes,
        explanation: &candidate.explanation,
        safe_window: &candidate.safe_window,
        audio_evidence: &candidate.audio_evidence,
        protected: candidate.protected,
        locked: candidate.locked,
    })
    .map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "natural_analysis",
            format!("无法序列化停顿候选指纹：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed", "retryable": false}))
    })?;
    Ok(crate::session::publish::sha256_hex(&bytes))
}

// ---------------------------------------------------------------------------
// Analysis core
// ---------------------------------------------------------------------------

struct AudioSourceBuilt {
    conflict_item_ids: HashSet<String>,
    index: OverlapTranscriptIndex,
}

fn map_window_error(error: crate::audio::windows::WindowIndexError) -> SpeechApplicationError {
    SpeechApplicationError::new(
        SpeechApplicationErrorCode::InvalidRequest,
        error.path.clone(),
        format!("音频窗口证据无效：{}", error.message),
    )
    .with_context(json!({
        "reason": "audio_evidence_invalid",
        "window_code": error.code,
        "path": error.path,
        "message": error.message,
        "stage": "natural_analysis",
    }))
}

fn doc_word_map(
    document: &SpeechIndexDocument,
) -> HashMap<String, (String, SpeechFrameRange, String, String, Uuid, String)> {
    let mut map = HashMap::new();
    for clip in &document.clips {
        for sentence in &clip.sentences {
            for word in &sentence.words {
                map.insert(
                    word.word_id.clone(),
                    (
                        word.text.clone(),
                        word.source_range,
                        clip.clip_id.clone(),
                        clip.source_id.clone(),
                        clip.asset_id,
                        sentence.sentence_id.clone(),
                    ),
                );
            }
        }
    }
    map
}

struct PauseEvidenceBuild {
    refs: Vec<NaturalAudioEvidenceRef>,
    confidence: Option<f32>,
}

fn analyze_internal(
    workspace: &Workspace,
    project: &Project,
    index_record: &SpeechIndexRecord,
    document: &SpeechIndexDocument,
    request: &NaturalAnalysisRequest,
    protection_ranges: Vec<SpeechProtectedRange>,
    protection_fingerprint: String,
) -> Result<NaturalAnalysisRecord, SpeechApplicationError> {
    let revision_id = index_record.resolved_revision_id;
    let revision = project.revision(revision_id).map_err(|_| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::RevisionNotFound,
            "revision_id",
            format!("找不到分析对应版本 {revision_id}"),
        )
        .with_context(json!({"reason": "revision_not_found", "revision_id": revision_id}))
    })?;
    let binding = index_record.binding.as_ref().ok_or_else(|| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::StaleSnapshot,
            "index_snapshot",
            "自然模式只支持已绑定可信转写的 schema 2 索引快照",
        )
        .with_context(json!({
            "reason": "unbound_legacy_snapshot",
            "snapshot_id": index_record.snapshot_id,
        }))
    })?;
    let rate = index_record
        .timing
        .rate
        .or(project.rate)
        .or(Some(revision.rate))
        .ok_or_else(|| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidTiming,
                "timing.rate",
                "缺少帧率，无法分析自然模式",
            )
        })?;
    let audio_digest = audio_evidence_digest(&request.audio_windows)?;

    let mut evidence_gaps: Vec<NaturalEvidenceGap> = Vec::new();
    let mut audio_by_source: BTreeMap<String, AudioSourceBuilt> = BTreeMap::new();
    let mut audio_sources_summaries: Vec<NaturalAudioSourceSummary> = Vec::new();
    let mut seen_sources = HashSet::new();
    for input in &request.audio_windows {
        if !seen_sources.insert(input.source_id.clone()) {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidRequest,
                "audio_windows",
                format!("音频证据重复来源 {}", input.source_id),
            )
            .with_context(json!({
                "reason": "duplicate_audio_source",
                "source_id": input.source_id,
            })));
        }
        let asset_id = input.source_id.parse::<Uuid>().map_err(|_| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidRequest,
                "audio_windows.source_id",
                format!("音频证据来源 {} 不是素材 UUID", input.source_id),
            )
            .with_context(json!({
                "reason": "invalid_audio_source_id",
                "source_id": input.source_id,
            }))
        })?;
        if !index_record.asset_map.values().any(|id| *id == asset_id) {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidRequest,
                "audio_windows.source_id",
                format!("音频证据来源 {} 不属于该索引素材映射", input.source_id),
            )
            .with_context(json!({
                "reason": "unknown_audio_source",
                "source_id": input.source_id,
                "asset_id": asset_id,
            })));
        }
        // Independently validate declared duration/coverage against the real
        // project asset geometry and C02 transcript binding. Never trust a
        // caller-supplied shorter `duration_ms` as proof of full coverage.
        let asset = project.asset(asset_id).map_err(|_| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidRequest,
                "audio_windows.source_id",
                format!("音频证据素材 {asset_id} 不在当前项目"),
            )
            .with_context(json!({
                "reason": "unknown_audio_asset",
                "source_id": input.source_id,
                "asset_id": asset_id,
            }))
        })?;
        let expected_duration_ms = frames_to_ms(asset.frames, rate).ok_or_else(|| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidTiming,
                "audio_windows.duration_ms",
                "无法从素材帧数与帧率计算期望音频时长",
            )
            .with_context(json!({"reason": "expected_duration_overflow"}))
        })?;
        let transcript_binding = binding
            .transcripts
            .iter()
            .find(|entry| entry.source_id == input.source_id && entry.asset_id == asset_id);
        let binding_matches = transcript_binding.is_some_and(|entry| {
            entry.asset_frames == asset.frames
                && entry.asset_frames > 0
                && rates_equal_local(entry.rate, rate)
                && rates_equal_local(binding.rate, rate)
        });
        let overlap_index = build_overlap_index(input).map_err(map_window_error)?;
        let conflict_item_ids: HashSet<String> = overlap_index
            .conflicts
            .iter()
            .flat_map(|conflict| conflict.item_ids.iter().cloned())
            .collect();
        let conflict_count = overlap_index.conflicts.len();
        let window_coverage_complete = overlap_index.report.coverage_complete;
        let declared_duration_matches = input.duration_ms == expected_duration_ms;
        let coverage_complete = window_coverage_complete && declared_duration_matches && binding_matches;
        let mut coverage_gap_count = overlap_index.report.gaps.len();
        if !declared_duration_matches || !binding_matches {
            coverage_gap_count = coverage_gap_count.saturating_add(1);
        }
        let pause_count = overlap_index.pauses().len();
        let word_count = overlap_index.words.len();
        audio_sources_summaries.push(NaturalAudioSourceSummary {
            source_id: input.source_id.clone(),
            asset_id,
            duration_ms: input.duration_ms,
            window_count: input.windows.len(),
            coverage_complete,
            coverage_gap_count,
            conflict_count,
            word_count,
            pause_count,
        });
        if !coverage_complete {
            let detail = if !declared_duration_matches {
                format!(
                    "调用方音频窗口声明时长 {}ms 与素材真实时长 {}ms（{} 帧 @ {}/{}）不一致，不信任该覆盖证据，词句/停顿保留",
                    input.duration_ms, expected_duration_ms, asset.frames, rate.num, rate.den
                )
            } else if !binding_matches {
                format!(
                    "音频证据来源 {} 与项目素材/C02 转写绑定帧数/帧率不一致，词句/停顿保留",
                    input.source_id
                )
            } else {
                format!(
                    "音频窗口未完整覆盖源时长（缺口 {} 段），相关停顿不自动裁剪、词证据保留",
                    coverage_gap_count
                )
            };
            evidence_gaps.push(NaturalEvidenceGap {
                reason: NaturalEvidenceGapReason::AudioCoverageIncomplete,
                source_id: Some(input.source_id.clone()),
                clip_id: None,
                sentence_id: None,
                word_id: None,
                pause_id: None,
                detail,
            });
        } else {
            audio_by_source.insert(
                input.source_id.clone(),
                AudioSourceBuilt {
                    conflict_item_ids,
                    index: overlap_index,
                },
            );
        }
    }

    // Record source-level missing audio evidence (e.g. model/transcript
    // unavailable or audio windows not supplied) so callers never mistake
    // silence in the report for "detected clean speech".
    let mut document_sources: Vec<(String, Uuid)> = Vec::new();
    for clip in &document.clips {
        if !document_sources
            .iter()
            .any(|(source_id, _)| source_id == &clip.source_id)
        {
            document_sources.push((clip.source_id.clone(), clip.asset_id));
        }
    }
    for (source_id, _asset_id) in &document_sources {
        if !request
            .audio_windows
            .iter()
            .any(|input| &input.source_id == source_id)
        {
            evidence_gaps.push(NaturalEvidenceGap {
                reason: NaturalEvidenceGapReason::AudioEvidenceMissing,
                source_id: Some(source_id.clone()),
                clip_id: None,
                sentence_id: None,
                word_id: None,
                pause_id: None,
                detail: "缺少该素材的完整重叠音频窗口/模型证据，词与停顿保留，不写为已检测"
                    .to_string(),
            });
        }
    }

    let document_word_info = doc_word_map(document);

    // Build explicit word evidence for candidate generation.
    let mut candidate_words: Vec<SpeechCandidateWord> = Vec::new();
    for clip in &document.clips {
        for sentence in &clip.sentences {
            if sentence.degraded {
                if sentence
                    .degradation_reasons
                    .iter()
                    .any(|reason| {
                        matches!(
                            reason,
                            index::SpeechIndexDegradationReason::MissingWordTiming
                        )
                    })
                {
                    evidence_gaps.push(NaturalEvidenceGap {
                        reason: NaturalEvidenceGapReason::MissingWordTiming,
                        source_id: Some(clip.source_id.clone()),
                        clip_id: Some(clip.clip_id.clone()),
                        sentence_id: Some(sentence.sentence_id.clone()),
                        word_id: None,
                        pause_id: None,
                        detail: "C02 索引因缺词级时间降级整句，不执行逐词删除，保留原句".to_string(),
                    });
                }
                continue;
            }
            for word in &sentence.words {
                let text = word.text.trim().to_owned();
                if text.is_empty() {
                    evidence_gaps.push(NaturalEvidenceGap {
                        reason: NaturalEvidenceGapReason::WordAudioMissing,
                        source_id: Some(clip.source_id.clone()),
                        clip_id: Some(clip.clip_id.clone()),
                        sentence_id: Some(sentence.sentence_id.clone()),
                        word_id: Some(word.word_id.clone()),
                        pause_id: None,
                        detail: "词文本为空，保留原句".to_string(),
                    });
                    candidate_words.push(SpeechCandidateWord {
                        id: word.word_id.clone(),
                        text: "?".to_string(),
                        confidence: None,
                        roles: vec![SpeechWordRole::Uncertain],
                        delete_hint: None,
                        keep_hint: None,
                    });
                    continue;
                }
                let mut roles = Vec::new();
                let mut confidence = None;
                let Some(audio) = audio_by_source.get(&clip.source_id) else {
                    roles.push(SpeechWordRole::Uncertain);
                    candidate_words.push(SpeechCandidateWord {
                        id: word.word_id.clone(),
                        text,
                        confidence,
                        roles,
                        delete_hint: None,
                        keep_hint: None,
                    });
                    continue;
                };
                let mut matches: Vec<&crate::audio::windows::IndexedWord> = audio
                    .index
                    .words
                    .iter()
                    .filter(|audio_word| {
                        if audio_word.text != word.text.trim() || audio_word.needs_review {
                            return false;
                        }
                        if audio.conflict_item_ids.contains(&audio_word.id) {
                            return false;
                        }
                        let (Some(start), Some(end)) = (
                            ms_to_frame(audio_word.span.start_ms, rate),
                            ms_to_frame(audio_word.span.end_ms, rate),
                        ) else {
                            return false;
                        };
                        let audio_range = SpeechFrameRange::new(start, end.max(start + 1));
                        ranges_overlap(audio_range, word.source_range)
                    })
                    .collect();
                matches.sort_by_key(|word| {
                    (
                        word.span.start_ms,
                        word.span.end_ms,
                        word.id.clone(),
                    )
                });
                if matches.len() == 1 {
                    let audio_word = matches[0];
                    match audio_word.confidence {
                        Some(value) if (0.0..=1.0).contains(&value) => {
                            confidence = Some(value);
                            if value < 0.65 {
                                evidence_gaps.push(NaturalEvidenceGap {
                                    reason: NaturalEvidenceGapReason::LowConfidence,
                                    source_id: Some(clip.source_id.clone()),
                                    clip_id: Some(clip.clip_id.clone()),
                                    sentence_id: Some(sentence.sentence_id.clone()),
                                    word_id: Some(word.word_id.clone()),
                                    pause_id: None,
                                    detail: format!(
                                        "词音频置信度 {value:.2} 低于保留阈值，保留原句"
                                    ),
                                });
                            }
                        }
                        _ => {
                            roles.push(SpeechWordRole::Uncertain);
                            evidence_gaps.push(NaturalEvidenceGap {
                                reason: NaturalEvidenceGapReason::WordAudioMissing,
                                source_id: Some(clip.source_id.clone()),
                                clip_id: Some(clip.clip_id.clone()),
                                sentence_id: Some(sentence.sentence_id.clone()),
                                word_id: Some(word.word_id.clone()),
                                pause_id: None,
                                detail: "音频窗口缺少该词置信度，保留原句".to_string(),
                            });
                        }
                    }
                } else if matches.is_empty() {
                    roles.push(SpeechWordRole::Uncertain);
                    evidence_gaps.push(NaturalEvidenceGap {
                        reason: NaturalEvidenceGapReason::WordAudioMissing,
                        source_id: Some(clip.source_id.clone()),
                        clip_id: Some(clip.clip_id.clone()),
                        sentence_id: Some(sentence.sentence_id.clone()),
                        word_id: Some(word.word_id.clone()),
                        pause_id: None,
                        detail: "音频窗口没有与该词匹配的证据，保留原句".to_string(),
                    });
                } else {
                    roles.push(SpeechWordRole::Uncertain);
                    evidence_gaps.push(NaturalEvidenceGap {
                        reason: NaturalEvidenceGapReason::WordAudioAmbiguous,
                        source_id: Some(clip.source_id.clone()),
                        clip_id: Some(clip.clip_id.clone()),
                        sentence_id: Some(sentence.sentence_id.clone()),
                        word_id: Some(word.word_id.clone()),
                        pause_id: None,
                        detail: format!("音频窗口有 {} 条歧义匹配，保留原句", matches.len()),
                    });
                }
                candidate_words.push(SpeechCandidateWord {
                    id: word.word_id.clone(),
                    text,
                    confidence,
                    roles,
                    delete_hint: None,
                    keep_hint: None,
                });
            }
        }
    }
    // Ensure every snapshot word has explicit text evidence; fall back to document map.
    let mut known_word_ids: HashSet<String> = candidate_words.iter().map(|w| w.id.clone()).collect();
    for clip in &index_record.snapshot.clips {
        for sentence in &clip.sentences {
            for word in &sentence.words {
                if known_word_ids.insert(word.id.clone()) {
                    let text = document_word_info
                        .get(&word.id)
                        .map(|(text, ..)| text.clone())
                        .filter(|text| !text.trim().is_empty())
                        .unwrap_or_else(|| "?".to_string());
                    candidate_words.push(SpeechCandidateWord {
                        id: word.id.clone(),
                        text,
                        confidence: None,
                        roles: vec![SpeechWordRole::Uncertain],
                        delete_hint: None,
                        keep_hint: None,
                    });
                }
            }
        }
    }

    // Derive pure-pause windows from the complete overlapping audio index.
    let mut pauses: Vec<SpeechPauseWindow> = Vec::new();
    let mut pause_evidence: HashMap<String, PauseEvidenceBuild> = HashMap::new();
    let mut chosen_pauses_by_clip: HashMap<String, Vec<SpeechFrameRange>> = HashMap::new();
    let mut words_by_source: HashMap<String, Vec<SpeechFrameRange>> = HashMap::new();
    for clip in &document.clips {
        for sentence in &clip.sentences {
            for word in &sentence.words {
                words_by_source
                    .entry(clip.source_id.clone())
                    .or_default()
                    .push(word.source_range);
            }
        }
    }
    let mut pause_events: Vec<(String, &IndexedEvent, &AudioSourceBuilt)> = Vec::new();
    for (source_id, audio) in &audio_by_source {
        for event in &audio.index.events {
            if !event.kind.is_pause()
                || event.needs_review
                || audio.conflict_item_ids.contains(&event.id)
            {
                continue;
            }
            pause_events.push((source_id.clone(), event, audio));
        }
    }
    pause_events.sort_by_key(|(source_id, event, _)| {
        (
            event.span.start_ms,
            event.span.end_ms,
            event.id.clone(),
            source_id.clone(),
        )
    });
    for (source_id, event, _audio) in pause_events {
        let Some(fs) = ms_to_frame(event.span.start_ms, rate) else {
            continue;
        };
        let Some(fe) = ms_to_frame(event.span.end_ms, rate) else {
            continue;
        };
        if fs < 0 || fe <= fs {
            continue;
        }
        let event_range = SpeechFrameRange::new(fs, fe);
        if words_by_source
            .get(&source_id)
            .is_some_and(|words| words.iter().any(|word| ranges_overlap(*word, event_range)))
        {
            evidence_gaps.push(NaturalEvidenceGap {
                reason: NaturalEvidenceGapReason::PauseOverlapsWord,
                source_id: Some(source_id.clone()),
                clip_id: None,
                sentence_id: None,
                word_id: None,
                pause_id: None,
                detail: format!(
                    "音频停顿事件 {} 与转写词源区间重叠，不当作纯停顿",
                    event.id
                ),
            });
            continue;
        }
        let matching_clips: Vec<&index::SpeechIndexClipDocument> = document
            .clips
            .iter()
            .filter(|clip| {
                clip.source_id == source_id
                    && clip.source_in_frame <= fs
                    && fe <= clip.source_out_frame
            })
            .collect();
        if matching_clips.is_empty() {
            evidence_gaps.push(NaturalEvidenceGap {
                reason: NaturalEvidenceGapReason::PauseCrossesClip,
                source_id: Some(source_id.clone()),
                clip_id: None,
                sentence_id: None,
                word_id: None,
                pause_id: None,
                detail: format!("音频停顿事件 {} 不在任何单个片段源区间内", event.id),
            });
            continue;
        }
        for clip in matching_clips {
            let for_clip = chosen_pauses_by_clip.entry(clip.clip_id.clone()).or_default();
            if for_clip.iter().any(|range| ranges_overlap(*range, event_range)) {
                continue;
            }
            let Some(timeline_start) = (event_range
                .start_frame
                .checked_sub(clip.source_in_frame))
                .and_then(|offset| source_to_timeline_offset(offset, clip.speed))
                .and_then(|offset| clip.timeline_start_frame.checked_add(offset))
            else {
                continue;
            };
            let Some(timeline_end) = (event_range
                .end_frame
                .checked_sub(clip.source_in_frame))
                .and_then(|offset| source_to_timeline_offset(offset, clip.speed))
                .and_then(|offset| clip.timeline_start_frame.checked_add(offset))
            else {
                continue;
            };
            let timeline_range = SpeechFrameRange::new(timeline_start, timeline_end);
            if timeline_range.is_empty()
                || timeline_start < clip.timeline_start_frame
                || timeline_end > clip.timeline_end_frame
            {
                continue;
            }
            let roundtrip_start = timeline_start
                .checked_sub(clip.timeline_start_frame)
                .and_then(|offset| timeline_to_source_offset(offset, clip.speed))
                .and_then(|offset| clip.source_in_frame.checked_add(offset));
            let roundtrip_end = timeline_end
                .checked_sub(clip.timeline_start_frame)
                .and_then(|offset| timeline_to_source_offset(offset, clip.speed))
                .and_then(|offset| clip.source_in_frame.checked_add(offset));
            if roundtrip_start != Some(event_range.start_frame)
                || roundtrip_end != Some(event_range.end_frame)
            {
                evidence_gaps.push(NaturalEvidenceGap {
                    reason: NaturalEvidenceGapReason::PauseNonIntegralBoundary,
                    source_id: Some(source_id.clone()),
                    clip_id: Some(clip.clip_id.clone()),
                    sentence_id: None,
                    word_id: None,
                    pause_id: None,
                    detail: format!(
                        "音频停顿事件 {} 在 {} 倍速下无法精确往返帧边界",
                        event.id, clip.speed
                    ),
                });
                continue;
            }
            let pause_id = format!(
                "p-{}-{}-{}",
                clip.clip_id, event_range.start_frame, event_range.end_frame
            );
            let sentence_id = clip
                .sentences
                .iter()
                .min_by_key(|sentence| {
                    let range = sentence.timeline_range;
                    let distance = if range.end_frame <= timeline_start {
                        timeline_start - range.end_frame
                    } else if timeline_end <= range.start_frame {
                        range.start_frame - timeline_end
                    } else {
                        0
                    };
                    (distance, sentence.sentence_id.clone())
                })
                .map(|sentence| sentence.sentence_id.clone());
            let mut refs: Vec<NaturalAudioEvidenceRef> = event
                .evidence
                .iter()
                .map(|evidence| NaturalAudioEvidenceRef {
                    event_id: event.id.clone(),
                    window_id: evidence.window_id.clone(),
                    start_ms: evidence.span.start_ms,
                    end_ms: evidence.span.end_ms,
                    confidence: evidence.confidence.or(event.confidence),
                })
                .collect();
            if refs.is_empty() {
                refs.push(NaturalAudioEvidenceRef {
                    event_id: event.id.clone(),
                    window_id: "unknown".to_string(),
                    start_ms: event.span.start_ms,
                    end_ms: event.span.end_ms,
                    confidence: event.confidence,
                });
            }
            if event.confidence.is_none_or(|value| value < DELETE_CONFIDENCE_THRESHOLD) {
                evidence_gaps.push(NaturalEvidenceGap {
                    reason: NaturalEvidenceGapReason::PauseLowConfidence,
                    source_id: Some(source_id.clone()),
                    clip_id: Some(clip.clip_id.clone()),
                    sentence_id: None,
                    word_id: None,
                    pause_id: Some(pause_id.clone()),
                    detail: format!(
                        "音频停顿事件 {} 置信度 {:?} 低于自动裁剪阈值，保留原停顿",
                        event.id, event.confidence
                    ),
                });
            }
            for_clip.push(event_range);
            pauses.push(SpeechPauseWindow {
                id: pause_id.clone(),
                timeline_start_frame: timeline_start,
                timeline_end_frame: timeline_end,
                source_start_frame: Some(event_range.start_frame),
                source_end_frame: Some(event_range.end_frame),
                confidence: event.confidence,
                protected: false,
                demo: false,
                sentence_id,
            });
            pause_evidence.insert(
                pause_id.clone(),
                PauseEvidenceBuild {
                    refs,
                    confidence: event.confidence,
                },
            );
        }
    }
    pauses.sort_by_key(|pause| {
        (
            pause.timeline_start_frame,
            pause.timeline_end_frame,
            pause.id.clone(),
        )
    });

    // Combine C03 live protection ranges with explicit request protection.
    let mut combined_protection = protection_ranges;
    let mut seen_protection_ids: HashSet<String> = combined_protection
        .iter()
        .map(|range| range.id.clone())
        .collect();
    for range in &request.protected_ranges {
        if !seen_protection_ids.insert(range.id.clone()) {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidRequest,
                "protected_ranges",
                format!("保护区 ID 重复：{}", range.id),
            )
            .with_context(json!({
                "reason": "duplicate_protected_range_id",
                "id": range.id,
            })));
        }
        combined_protection.push(range.clone());
    }

    // Add demo pause contexts when explicit context list omitted them.
    let mut pause_contexts = request.pause_contexts.clone();
    for pause in &pauses {
        let pause_timeline = SpeechFrameRange::new(
            pause.timeline_start_frame,
            pause.timeline_end_frame,
        );
        let overlaps_demo = request.recording_demo_ranges.iter().any(|demo| {
            ranges_overlap(
                pause_timeline,
                SpeechFrameRange::new(demo.timeline_start_frame, demo.timeline_end_frame),
            )
        });
        if overlaps_demo
            && !pause_contexts.iter().any(|ctx| ctx.pause_id == pause.id)
        {
            pause_contexts.push(SpeechPauseContext {
                pause_id: pause.id.clone(),
                speaker_id: None,
                kind: SpeechPauseContextKind::Demo,
                confidence: None,
            });
        }
    }

    let candidate_input = SpeechCandidateInput {
        snapshot: index_record.snapshot.clone(),
        timing: index_record.timing.clone(),
        words: candidate_words,
        pauses: pauses.clone(),
        recording_demo_ranges: request.recording_demo_ranges.clone(),
        protected_ranges: combined_protection.clone(),
        mode: SpeechRhythmMode::Natural,
    };
    let candidate_report = generate_speech_candidates(&candidate_input).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            error.path.clone(),
            format!("自然模式候选生成失败：{}", error.message),
        )
        .with_context(json!({
            "reason": "candidate_input_invalid",
            "candidate_code": error.code.as_str(),
            "candidate_path": error.path,
            "candidate_context": error.context,
        }))
    })?;

    // Anchors from parent revision (captions/overlays/cue points and cue active
    // ranges) are explicit read-only context for planning and projection checks.
    let anchors = anchors_for_revision(revision, rate);

    let rhythm_input = SpeechRhythmInput {
        candidate_input: SpeechCandidateInput {
            mode: request.mode,
            ..candidate_input.clone()
        },
        speakers: request.speaker_profiles.clone(),
        pause_contexts: pause_contexts.clone(),
        policy: request.policy.clone(),
        anchors: anchors.clone(),
    };
    let rhythm_plan = generate_speech_rhythm_plan(&rhythm_input).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            error.path.clone(),
            format!("自然模式节奏规划失败：{}", error.message),
        )
        .with_context(json!({
            "reason": "rhythm_input_invalid",
            "rhythm_code": error.code.as_str(),
            "rhythm_path": error.path,
            "rhythm_context": error.context,
        }))
    })?;

    let binding_fingerprint = binding.fingerprint.clone();
    let mut adopted_word_candidates = Vec::new();
    let mut adopted_pause_candidates = Vec::new();
    let planning_only = request.mode != SpeechRhythmMode::Natural;
    if planning_only {
        evidence_gaps.push(NaturalEvidenceGap {
            reason: NaturalEvidenceGapReason::ModePlanningOnly,
            source_id: None,
            clip_id: None,
            sentence_id: None,
            word_id: None,
            pause_id: None,
            detail: format!(
                "策略 {} 仅做纯规划，本分析不采用/执行任何操作",
                request.mode.as_str()
            ),
        });
    } else {
        for candidate in &candidate_report.candidates {
            if candidate.decision != SpeechCandidateDecision::Delete
                || candidate.action != SpeechCandidateAction::RemoveWords
                || candidate.protected
                || !matches!(
                    candidate.kind,
                    SpeechCandidateKind::Restatement | SpeechCandidateKind::Filler
                )
                || candidate.confidence.score < DELETE_CONFIDENCE_THRESHOLD
            {
                continue;
            }
            let Some(safe_window) = candidate.safe_window.as_ref() else {
                continue;
            };
            if !safe_window.executable || !safe_window.roundtrip_exact || safe_window.zero_margin {
                continue;
            }
            let (
                Some(clip_id),
                Some(sentence_id),
                Some(first_word_id),
                Some(last_word_id),
                Some(source_range),
                Some(timeline_range),
            ) = (
                candidate.clip_id.clone(),
                candidate.sentence_id.clone(),
                candidate.first_word_id.clone(),
                candidate.last_word_id.clone(),
                candidate.source_range,
                candidate.timeline_range,
            )
            else {
                continue;
            };
            let Some(clip_index) = document
                .clips
                .iter()
                .position(|clip| clip.clip_id == clip_id)
            else {
                continue;
            };
            if let Some(issue) = single_removal_caption_overlay_issue(revision, timeline_range) {
                evidence_gaps.push(NaturalEvidenceGap {
                    reason: NaturalEvidenceGapReason::ObjectProjectionUnsafe,
                    source_id: Some(document.clips[clip_index].source_id.clone()),
                    clip_id: Some(clip_id.clone()),
                    sentence_id: Some(sentence_id.clone()),
                    word_id: Some(first_word_id.clone()),
                    pause_id: None,
                    detail: format!("语义删除投影不安全，保留原句：{issue}"),
                });
                continue;
            }
            if let Some(issue) = audio_cue_projection_issue(
                revision,
                rate,
                timeline_range,
                source_range,
                clip_index,
            ) {
                evidence_gaps.push(NaturalEvidenceGap {
                    reason: NaturalEvidenceGapReason::ObjectProjectionUnsafe,
                    source_id: Some(document.clips[clip_index].source_id.clone()),
                    clip_id: Some(clip_id.clone()),
                    sentence_id: Some(sentence_id.clone()),
                    word_id: Some(first_word_id.clone()),
                    pause_id: None,
                    detail: format!("语义删除会破坏/移丢音频 cue，保留原句：{issue}"),
                });
                continue;
            }
            let mut adopted = NaturalAdoptedWordCandidate {
                candidate_id: String::new(),
                candidate_fingerprint: String::new(),
                base_candidate_id: candidate.candidate_id.clone(),
                kind: candidate.kind,
                clip_id,
                sentence_id,
                word_ids: candidate.word_ids.clone(),
                first_word_id,
                last_word_id,
                source_range,
                timeline_range,
                safe_window: safe_window.clone(),
                confidence: candidate.confidence,
                reason_codes: candidate.reason_codes.clone(),
                explanation: candidate.explanation.clone(),
                evidence: candidate.evidence.clone(),
                index_snapshot: index_record.snapshot_id.clone(),
                binding_fingerprint: binding_fingerprint.clone(),
            };
            let fingerprint =
                word_safety_fingerprint(&binding_fingerprint, &audio_digest, &adopted)?;
            adopted.candidate_fingerprint = fingerprint.clone();
            adopted.candidate_id = format!("wc-{}", &fingerprint[..16]);
            adopted_word_candidates.push(adopted);
        }

        // Deleted-word seams are never pure pause restoration candidates.
        let deleted_word_gaps: Vec<SpeechFrameRange> = collect_restore_candidates(
            workspace,
            project,
            revision_id,
        )
        .map(|set| {
            set.candidates
                .into_iter()
                .map(|candidate| candidate.gap_source_range)
                .collect()
        })
        .unwrap_or_default();

        for decision in &rhythm_plan.decisions {
            if planning_only
                || decision.strategy != SpeechRhythmMode::Natural
                || decision.decision != SpeechRhythmDecisionKind::Trim
                || !decision.executable
                || decision.protected
                || decision.locked
                || decision.kind != SpeechCandidateKind::Pause
                || decision.confidence.score < DELETE_CONFIDENCE_THRESHOLD
            {
                continue;
            }
            let (
                Some(safe_window),
                Some(removed_source_range),
                Some(removed_timeline_range),
            ) = (
                decision.safe_window.clone(),
                decision.removed_source_range,
                decision.removed_timeline_range,
            )
            else {
                continue;
            };
            if !safe_window.executable || !safe_window.roundtrip_exact || safe_window.zero_margin {
                continue;
            }
            let Some(evidence_build) = pause_evidence.get(&decision.pause_id) else {
                continue;
            };
            let Some(clip_doc) = document
                .clips
                .iter()
                .find(|clip| clip.clip_id == decision.clip_id)
            else {
                continue;
            };
            let Some(revision_clip) = revision.clips.get(
                document
                    .clips
                    .iter()
                    .position(|clip| clip.clip_id == decision.clip_id)
                    .unwrap_or(usize::MAX),
            ) else {
                continue;
            };
            let Some(clip_index) = document
                .clips
                .iter()
                .position(|clip| clip.clip_id == decision.clip_id)
            else {
                continue;
            };
            if revision_clip.transition_in.is_some() {
                evidence_gaps.push(NaturalEvidenceGap {
                    reason: NaturalEvidenceGapReason::PauseProjectionUnsafe,
                    source_id: Some(clip_doc.source_id.clone()),
                    clip_id: Some(decision.clip_id.clone()),
                    sentence_id: decision.sentence_id.clone(),
                    word_id: None,
                    pause_id: Some(decision.pause_id.clone()),
                    detail: "片段带转场，无法证明停顿裁剪投影安全，保留原内容".to_string(),
                });
                continue;
            }
            if decision.source_range.is_empty()
                || !safe_window.source_range.contains_range(removed_source_range)
                || !decision.source_range.contains_range(removed_source_range)
            {
                evidence_gaps.push(NaturalEvidenceGap {
                    reason: NaturalEvidenceGapReason::PauseProjectionUnsafe,
                    source_id: Some(clip_doc.source_id.clone()),
                    clip_id: Some(decision.clip_id.clone()),
                    sentence_id: decision.sentence_id.clone(),
                    word_id: None,
                    pause_id: Some(decision.pause_id.clone()),
                    detail: "裁剪区间未完整落入已确认停顿安全区间，保留原内容".to_string(),
                });
                continue;
            }
            if !decision.timeline_range.contains_range(removed_timeline_range) {
                evidence_gaps.push(NaturalEvidenceGap {
                    reason: NaturalEvidenceGapReason::PauseProjectionUnsafe,
                    source_id: Some(clip_doc.source_id.clone()),
                    clip_id: Some(decision.clip_id.clone()),
                    sentence_id: decision.sentence_id.clone(),
                    word_id: None,
                    pause_id: Some(decision.pause_id.clone()),
                    detail: "裁剪时间线区间未完整落入已确认停顿区间，保留原内容".to_string(),
                });
                continue;
            }
            // No document word may overlap the removed source interval.
            let word_overlap = document
                .clips
                .iter()
                .filter(|clip| clip.source_id == clip_doc.source_id)
                .flat_map(|clip| clip.sentences.iter())
                .flat_map(|sentence| sentence.words.iter())
                .any(|word| ranges_overlap(word.source_range, removed_source_range));
            if word_overlap {
                evidence_gaps.push(NaturalEvidenceGap {
                    reason: NaturalEvidenceGapReason::PauseOverlapsWord,
                    source_id: Some(clip_doc.source_id.clone()),
                    clip_id: Some(decision.clip_id.clone()),
                    sentence_id: decision.sentence_id.clone(),
                    word_id: None,
                    pause_id: Some(decision.pause_id.clone()),
                    detail: "裁剪区间与词源区间重叠，禁止作为纯停顿裁剪".to_string(),
                });
                continue;
            }
            if deleted_word_gaps
                .iter()
                .any(|gap| ranges_overlap(*gap, removed_source_range))
            {
                evidence_gaps.push(NaturalEvidenceGap {
                    reason: NaturalEvidenceGapReason::DeletedWordGapNotPurePause,
                    source_id: Some(clip_doc.source_id.clone()),
                    clip_id: Some(decision.clip_id.clone()),
                    sentence_id: decision.sentence_id.clone(),
                    word_id: None,
                    pause_id: Some(decision.pause_id.clone()),
                    detail: "裁剪区间与含被删词的缺口重叠，禁止当作纯停顿恢复".to_string(),
                });
                continue;
            }
            // Conservative caption/overlay safety: if the removed pause interval
            // intersects a caption or overlay, project::plan might trim/drop it;
            // keep original content instead of silently changing meaning.
            let unsafe_caption = revision.captions.iter().any(|caption| {
                ranges_overlap(
                    removed_timeline_range,
                    SpeechFrameRange::new(caption.start_frame, caption.end_frame),
                )
            });
            let unsafe_overlay = revision.overlays.iter().any(|overlay| {
                ranges_overlap(
                    removed_timeline_range,
                    SpeechFrameRange::new(overlay.start_frame, overlay.end_frame),
                )
            });
            if unsafe_caption || unsafe_overlay {
                evidence_gaps.push(NaturalEvidenceGap {
                    reason: NaturalEvidenceGapReason::PauseProjectionUnsafe,
                    source_id: Some(clip_doc.source_id.clone()),
                    clip_id: Some(decision.clip_id.clone()),
                    sentence_id: decision.sentence_id.clone(),
                    word_id: None,
                    pause_id: Some(decision.pause_id.clone()),
                    detail: "停顿裁剪区间与字幕/叠画重叠，投影无法证明安全，保留原内容"
                        .to_string(),
                });
                continue;
            }
            if let Some(issue) = single_removal_caption_overlay_issue(revision, removed_timeline_range)
            {
                evidence_gaps.push(NaturalEvidenceGap {
                    reason: NaturalEvidenceGapReason::PauseProjectionUnsafe,
                    source_id: Some(clip_doc.source_id.clone()),
                    clip_id: Some(decision.clip_id.clone()),
                    sentence_id: decision.sentence_id.clone(),
                    word_id: None,
                    pause_id: Some(decision.pause_id.clone()),
                    detail: format!("字幕/叠画投影无法证明安全，保留原内容：{issue}"),
                });
                continue;
            }
            if let Some(issue) = audio_cue_projection_issue(
                revision,
                rate,
                removed_timeline_range,
                removed_source_range,
                clip_index,
            ) {
                evidence_gaps.push(NaturalEvidenceGap {
                    reason: NaturalEvidenceGapReason::PauseProjectionUnsafe,
                    source_id: Some(clip_doc.source_id.clone()),
                    clip_id: Some(decision.clip_id.clone()),
                    sentence_id: decision.sentence_id.clone(),
                    word_id: None,
                    pause_id: Some(decision.pause_id.clone()),
                    detail: format!("音频 cue/音乐锚点投影不安全，保留原内容：{issue}"),
                });
                continue;
            }
            // Use rhythm_plan.anchor_projections for every anchor overlapping
            // this candidate's removed range (captions/overlays/cue points and
            // cue active ranges). Any dropped/shrunk/anchor crossing rejects.
            let mut anchor_issue: Option<String> = None;
            for (anchor, projection) in anchors.iter().zip(rhythm_plan.anchor_projections.iter()) {
                if anchor_overlaps_candidate(anchor, rate, removed_timeline_range)
                    && (projection.dropped
                        || projection.removed_overlap_frames > 0
                        || projection.duration_shift_frames > 0)
                {
                    anchor_issue = Some(format!(
                        "锚点 {}（{:?}）与移除区间重叠，投影 dropped={} removed_overlap={}",
                        anchor.id,
                        anchor.kind,
                        projection.dropped,
                        projection.removed_overlap_frames
                    ));
                    break;
                }
            }
            if let Some(issue) = anchor_issue {
                evidence_gaps.push(NaturalEvidenceGap {
                    reason: NaturalEvidenceGapReason::PauseProjectionUnsafe,
                    source_id: Some(clip_doc.source_id.clone()),
                    clip_id: Some(decision.clip_id.clone()),
                    sentence_id: decision.sentence_id.clone(),
                    word_id: None,
                    pause_id: Some(decision.pause_id.clone()),
                    detail: format!("锚点投影不安全，保留原内容：{issue}"),
                });
                continue;
            }
            if evidence_build.refs.is_empty()
                || evidence_build
                    .confidence
                    .is_none_or(|value| value < DELETE_CONFIDENCE_THRESHOLD)
            {
                evidence_gaps.push(NaturalEvidenceGap {
                    reason: NaturalEvidenceGapReason::PauseLowConfidence,
                    source_id: Some(clip_doc.source_id.clone()),
                    clip_id: Some(decision.clip_id.clone()),
                    sentence_id: decision.sentence_id.clone(),
                    word_id: None,
                    pause_id: Some(decision.pause_id.clone()),
                    detail: "缺少高置信局部音频证据，保留原停顿".to_string(),
                });
                continue;
            }
            let recoverable_source_range = decision.source_range;
            let mut adopted = NaturalPauseCandidate {
                candidate_id: String::new(),
                candidate_fingerprint: String::new(),
                base_candidate_id: decision.base_candidate_id.clone(),
                decision_id: decision.decision_id.clone(),
                pause_id: decision.pause_id.clone(),
                clip_id: decision.clip_id.clone(),
                source_id: clip_doc.source_id.clone(),
                asset_id: clip_doc.asset_id,
                sentence_id: decision.sentence_id.clone(),
                speed: clip_doc.speed,
                source_range: decision.source_range,
                timeline_range: decision.timeline_range,
                removed_source_range,
                removed_timeline_range,
                recoverable_source_range,
                kept_head_frames: decision.kept_head_frames,
                kept_tail_frames: decision.kept_tail_frames,
                reason_codes: decision.reason_codes.clone(),
                explanation: decision.explanation.clone(),
                confidence: decision.confidence,
                safe_window,
                audio_evidence: evidence_build.refs.clone(),
                protected: decision.protected,
                locked: decision.locked,
                index_snapshot: index_record.snapshot_id.clone(),
                binding_fingerprint: binding_fingerprint.clone(),
            };
            let fingerprint =
                pause_fingerprint(&binding_fingerprint, &audio_digest, &adopted)?;
            adopted.candidate_fingerprint = fingerprint.clone();
            adopted.candidate_id = format!("pc-{}", &fingerprint[..16]);
            adopted_pause_candidates.push(adopted);
        }
    }

    let audio_sources = audio_sources_summaries;

    let request_normalized = request.clone();
    let analysis_id = analysis_id_for(&request_normalized, &protection_fingerprint)?;
    let mut record = NaturalAnalysisRecord {
        schema_version: NATURAL_ANALYSIS_SCHEMA_VERSION,
        analysis_id,
        request: request_normalized,
        project_id: project.id,
        revision_id,
        snapshot_id: index_record.snapshot_id.clone(),
        binding_fingerprint,
        protection_fingerprint,
        audio_evidence_digest: audio_digest,
        mode: request.mode,
        planning_only,
        candidate_report,
        rhythm_plan,
        adopted_word_candidates,
        adopted_pause_candidates,
        audio_sources,
        evidence_gaps,
        execution_performed: false,
        checksum: String::new(),
    };
    record.checksum = compute_analysis_checksum(&record)?;
    Ok(record)
}

fn cue_ms_frame(rate: Rate, at_ms: u32) -> Option<i64> {
    if rate.num == 0 || rate.den == 0 {
        return None;
    }
    let numerator = (2i128 * i128::from(at_ms) + 1) * i128::from(rate.num) - 1;
    let denominator = 2000i128 * i128::from(rate.den);
    i64::try_from(numerator / denominator).ok()
}

/// Analyze explicit C02 index + full overlapping audio windows + C03 protection
/// state. Returns candidate-generation/adoption records; never executes edits.
pub async fn analyze_natural_speech(
    workspace: &Workspace,
    request: NaturalAnalysisRequest,
) -> Result<NaturalAnalysisOutcome, SpeechApplicationError> {
    let request = normalize_request(request);
    if request.expected_revision.trim().is_empty()
        || request.expected_revision != request.expected_revision.trim()
    {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "expected_revision",
            "expected_revision 不能为空或包含首尾空白",
        )
        .with_context(json!({"reason": "invalid_expected_revision"})));
    }
    if request.index_snapshot.trim().is_empty()
        || request.index_snapshot != request.index_snapshot.trim()
    {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "index_snapshot",
            "index_snapshot 不能为空或包含首尾空白",
        )
        .with_context(json!({"reason": "invalid_index_snapshot"})));
    }
    let project = read_workspace_project(workspace)?;
    if project.id != request.project_id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::ProjectMismatch,
            "project_id",
            format!(
                "请求项目 {} 与工作区项目 {} 不一致",
                request.project_id, project.id
            ),
        )
        .with_context(json!({
            "reason": "project_mismatch",
            "requested_project_id": request.project_id,
            "workspace_project_id": project.id,
        })));
    }
    let index_record = load_speech_index(workspace, &request.index_snapshot)?
        .ok_or_else(|| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::UnknownSnapshot,
                "index_snapshot",
                format!("找不到已注册的口播索引快照：{}", request.index_snapshot),
            )
            .with_context(json!({
                "reason": "unknown_snapshot",
                "requested": request.index_snapshot,
            }))
        })?;
    if index_record.project_id != project.id.to_string() {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::ProjectMismatch,
            "index_snapshot",
            "索引项目与工作区项目不一致",
        )
        .with_context(json!({"reason": "index_project_mismatch"})));
    }
    let requested_revision = resolve_fixed_revision(
        &project,
        &request.expected_revision,
        "expected_revision",
    )?;
    if requested_revision != index_record.resolved_revision_id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::StaleRevision,
            "expected_revision",
            format!(
                "请求版本解析为 {requested_revision}，与索引登记版本 {} 不一致",
                index_record.resolved_revision_id
            ),
        )
        .with_context(json!({
            "reason": "resolved_parent_mismatch",
            "expected_revision": request.expected_revision,
            "resolved_revision_id": requested_revision,
            "snapshot_resolved_revision_id": index_record.resolved_revision_id,
        })));
    }
    if index_record.binding.is_none() {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::StaleSnapshot,
            "index_snapshot",
            "自然模式只支持已绑定可信转写的 schema 2 索引快照",
        )
        .with_context(json!({
            "reason": "unbound_legacy_snapshot",
            "snapshot_id": index_record.snapshot_id,
        })));
    }
    index::validate_speech_index_freshness(workspace, &project, &index_record)?;
    let document = load_speech_index_document(workspace, &request.index_snapshot)?;
    let (protection_ranges, protection_fingerprint) =
        protection_ranges_for_revision(workspace, index_record.resolved_revision_id)?;
    let record = analyze_internal(
        workspace,
        &project,
        &index_record,
        &document,
        &request,
        protection_ranges,
        protection_fingerprint,
    )?;
    let logical_path = natural_analysis_logical_path(&record.analysis_id);
    let created = write_new_sidecar_json(
        workspace,
        &["speech", "natural", "analyses"],
        &natural_analysis_filename(&record.analysis_id),
        &logical_path,
        &record,
        "natural_analysis",
    )?;
    if created {
        return Ok(NaturalAnalysisOutcome {
            analysis_id: record.analysis_id.clone(),
            replayed: false,
            record,
        });
    }
    let existing = load_natural_analysis_record(workspace, &record.analysis_id)?;
    if existing == record {
        Ok(NaturalAnalysisOutcome {
            analysis_id: existing.analysis_id.clone(),
            replayed: true,
            record: existing,
        })
    } else {
        Err(super::corrupt_record(
            &logical_path,
            "natural_analysis",
            "analysis_record_mismatch",
            json!({
                "analysis_id": record.analysis_id,
                "existing_checksum": existing.checksum,
                "incoming_checksum": record.checksum,
            }),
        ))
    }
}

// ---------------------------------------------------------------------------
// Candidate lookup and live revalidation
// ---------------------------------------------------------------------------

fn find_adopted_word_candidate(
    analyses: &[NaturalAnalysisRecord],
    candidate_id: &str,
) -> Result<(NaturalAnalysisRecord, NaturalAdoptedWordCandidate), SpeechApplicationError> {
    let mut matches = Vec::new();
    for record in analyses {
        for candidate in &record.adopted_word_candidates {
            if candidate.candidate_id == candidate_id {
                matches.push((record.clone(), candidate.clone()));
            }
        }
    }
    let Some((first_record, first_candidate)) = matches.first().cloned() else {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "candidate_id",
            format!("找不到自然模式采用词候选 {candidate_id}"),
        )
        .with_context(json!({
            "reason": "candidate_not_found",
            "candidate_id": candidate_id,
        })));
    };
    for (record, candidate) in &matches[1..] {
        if candidate.candidate_fingerprint != first_candidate.candidate_fingerprint
            || record.snapshot_id != first_record.snapshot_id
            || record.revision_id != first_record.revision_id
        {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::Conflict,
                "candidate_id",
                format!("候选 {candidate_id} 在多个分析记录中指纹冲突"),
            )
            .with_context(json!({
                "reason": "candidate_analysis_conflict",
                "candidate_id": candidate_id,
            })));
        }
    }
    Ok((first_record, first_candidate))
}

fn find_adopted_pause_candidate(
    analyses: &[NaturalAnalysisRecord],
    candidate_id: &str,
) -> Result<(NaturalAnalysisRecord, NaturalPauseCandidate), SpeechApplicationError> {
    let mut matches = Vec::new();
    for record in analyses {
        for candidate in &record.adopted_pause_candidates {
            if candidate.candidate_id == candidate_id {
                matches.push((record.clone(), candidate.clone()));
            }
        }
    }
    let Some((first_record, first_candidate)) = matches.first().cloned() else {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "candidate_id",
            format!("找不到自然模式采用停顿候选 {candidate_id}"),
        )
        .with_context(json!({
            "reason": "candidate_not_found",
            "candidate_id": candidate_id,
        })));
    };
    for (record, candidate) in &matches[1..] {
        if candidate.candidate_fingerprint != first_candidate.candidate_fingerprint
            || record.snapshot_id != first_record.snapshot_id
            || record.revision_id != first_record.revision_id
        {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::Conflict,
                "candidate_id",
                format!("候选 {candidate_id} 在多个分析记录中指纹冲突"),
            )
            .with_context(json!({
                "reason": "candidate_analysis_conflict",
                "candidate_id": candidate_id,
            })));
        }
    }
    Ok((first_record, first_candidate))
}

fn revalidate_analysis_for_request(
    workspace: &Workspace,
    project: &Project,
    index_record: &SpeechIndexRecord,
    source_record: &NaturalAnalysisRecord,
) -> Result<NaturalAnalysisRecord, SpeechApplicationError> {
    if source_record.planning_only || source_record.mode != SpeechRhythmMode::Natural {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "mode",
            format!(
                "策略 {} 只做纯规划，不执行任何编辑",
                source_record.mode.as_str()
            ),
        )
        .with_context(json!({
            "reason": "planning_only_mode",
            "mode": source_record.mode.as_str(),
        })));
    }
    if source_record.request.project_id != project.id
        || source_record.request.index_snapshot != index_record.snapshot_id
        || source_record.project_id != project.id
        || source_record.revision_id != index_record.resolved_revision_id
    {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::StaleSnapshot,
            "analysis_id",
            "分析记录与当前项目/索引/版本不一致",
        )
        .with_context(json!({
            "reason": "analysis_binding_mismatch",
            "analysis_id": source_record.analysis_id,
        })));
    }
    index::validate_speech_index_freshness(workspace, project, index_record)?;
    let document = load_speech_index_document(workspace, &index_record.snapshot_id)?;
    let (protection_ranges, protection_fingerprint) =
        protection_ranges_for_revision(workspace, index_record.resolved_revision_id)?;
    let recomputed = analyze_internal(
        workspace,
        project,
        index_record,
        &document,
        &source_record.request,
        protection_ranges,
        protection_fingerprint,
    )?;
    Ok(recomputed)
}

// ---------------------------------------------------------------------------
// Pause candidate apply (K5 restricted candidate-id path)
// ---------------------------------------------------------------------------

fn load_project_revision(
    project: &Project,
    revision_id: Uuid,
) -> Result<&Revision, SpeechApplicationError> {
    project.revision(revision_id).map_err(|_| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::RevisionNotFound,
            "revision_id",
            format!("找不到版本 {revision_id}"),
        )
        .with_context(json!({"reason": "revision_not_found", "revision_id": revision_id}))
    })
}

fn build_pause_edit(removed_timeline_range: SpeechFrameRange, parent_id: Uuid) -> Result<Edit, SpeechApplicationError> {
    serde_json::from_value(json!({
        "expected_revision": parent_id.to_string(),
        "operations": [{
            "op": "remove_ranges",
            "ranges": [{
                "start_frame": removed_timeline_range.start_frame,
                "end_frame": removed_timeline_range.end_frame,
            }]
        }]
    }))
    .map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidPlan,
            "$",
            format!("无法构造停顿裁剪项目编辑：{error}"),
        )
        .with_context(json!({"reason": "build_pause_edit_failed"}))
    })
}

fn derive_pause_seam(
    parent_revision: &Revision,
    child_revision: &Revision,
    document: &SpeechIndexDocument,
    analysis_id: &str,
    candidate: &NaturalPauseCandidate,
    audio_digest: &str,
) -> Result<NaturalPauseSeam, SpeechApplicationError> {
    let _ = analysis_id;
    let parent_clip_index = document
        .clips
        .iter()
        .position(|clip| clip.clip_id == candidate.clip_id)
        .ok_or_else(|| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidPlan,
                "clip_id",
                format!("找不到候选片段 {}", candidate.clip_id),
            )
            .with_context(json!({"reason": "candidate_clip_missing"}))
        })?;
    let parent_clip = parent_revision.clips.get(parent_clip_index).ok_or_else(|| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidPlan,
            "clip_id",
            format!("父版本缺少片段下标 {parent_clip_index}"),
        )
        .with_context(json!({"reason": "parent_clip_missing"}))
    })?;
    let Some(left_index) = child_revision
        .clips
        .iter()
        .position(|clip| clip.id == parent_clip.id)
    else {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "revision_id",
            "子版本缺少裁剪后的左侧片段",
        )
        .with_context(json!({
            "reason": "pause_left_clip_missing",
            "parent_clip": parent_clip.id,
        })));
    };
    let left = child_revision.clips.get(left_index).ok_or_else(|| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "revision_id",
            "子版本缺少左侧片段",
        )
    })?;
    let right = child_revision.clips.get(left_index + 1).ok_or_else(|| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "revision_id",
            "子版本缺少裁剪后的右侧片段",
        )
        .with_context(json!({
            "reason": "pause_right_clip_missing",
            "parent_clip": parent_clip.id,
        }))
    })?;
    let left_end = left.start_frame + left.duration();
    if left.id != parent_clip.id
        || left.asset_id != candidate.asset_id
        || right.asset_id != candidate.asset_id
        || left_end != right.start_frame
        || left.out_frame != candidate.removed_source_range.start_frame
        || right.in_frame != candidate.removed_source_range.end_frame
        || left.in_frame != parent_clip.in_frame
        || right.out_frame != parent_clip.out_frame
        || left.speed != parent_clip.speed
        || right.speed != parent_clip.speed
        || left.start_frame != parent_clip.start_frame
    {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "revision_id",
            "子版本剪点与停顿候选两侧源边界不一致",
        )
        .with_context(json!({
            "reason": "pause_seam_mismatch",
            "candidate_removed_source": candidate.removed_source_range,
            "left_out": left.out_frame,
            "right_in": right.in_frame,
        })));
    }
    Ok(NaturalPauseSeam {
        pause_id: candidate.pause_id.clone(),
        candidate_id: candidate.candidate_id.clone(),
        candidate_fingerprint: candidate.candidate_fingerprint.clone(),
        source_id: candidate.source_id.clone(),
        asset_id: candidate.asset_id,
        speed: left.speed,
        parent_clip_uuid: parent_clip.id,
        parent_clip_source_range: SpeechFrameRange::new(
            parent_clip.in_frame,
            parent_clip.out_frame,
        ),
        left_clip_uuid: left.id,
        left_clip_source_range: SpeechFrameRange::new(left.in_frame, left.out_frame),
        right_clip_uuid: right.id,
        right_clip_source_range: SpeechFrameRange::new(right.in_frame, right.out_frame),
        removed_source_range: candidate.removed_source_range,
        removed_timeline_range_parent: candidate.removed_timeline_range,
        timeline_frame: right.start_frame,
        recoverable_source_range: candidate.recoverable_source_range,
        original_pause_source_range: candidate.source_range,
        original_pause_timeline_range: candidate.timeline_range,
        kept_head_frames: candidate.kept_head_frames,
        kept_tail_frames: candidate.kept_tail_frames,
        reason_codes: candidate.reason_codes.clone(),
        explanation: candidate.explanation.clone(),
        confidence: candidate.confidence,
        audio_evidence: candidate.audio_evidence.clone(),
        audio_evidence_digest: audio_digest.to_string(),
        index_snapshot: candidate.index_snapshot.clone(),
        index_binding_fingerprint: candidate.binding_fingerprint.clone(),
    })
}

#[allow(clippy::too_many_arguments)]
fn pause_execution_record_with_document(
    workspace: &Workspace,
    project: &Project,
    source_record: &NaturalAnalysisRecord,
    candidate: &NaturalPauseCandidate,
    parent_id: Uuid,
    parent_revision: &Revision,
    child_revision_id: Uuid,
    child_revision_number: usize,
    request_id: &str,
) -> Result<NaturalExecutionRecord, SpeechApplicationError> {
    let child_revision = load_project_revision(project, child_revision_id)?;
    let document = load_speech_index_document(workspace, &source_record.snapshot_id)?;
    let seam = derive_pause_seam(
        parent_revision,
        child_revision,
        &document,
        &source_record.analysis_id,
        candidate,
        &source_record.audio_evidence_digest,
    )?;
    let mut record = NaturalExecutionRecord {
        schema_version: NATURAL_EXECUTION_SCHEMA_VERSION,
        project_id: project.id,
        request_id: request_id.to_string(),
        kind: NaturalExecutionKind::PauseTrim,
        analysis_ids: vec![source_record.analysis_id.clone()],
        candidate_ids: vec![candidate.candidate_id.clone()],
        candidate_fingerprints: vec![candidate.candidate_fingerprint.clone()],
        index_snapshot: source_record.snapshot_id.clone(),
        parent_revision: parent_id.to_string(),
        parent_revision_id: parent_id,
        revision_id: child_revision_id,
        revision_number: child_revision_number,
        revision_frames: child_revision.frames,
        parent_frames: parent_revision.frames,
        removed_source_range: Some(candidate.removed_source_range),
        removed_timeline_range: Some(candidate.removed_timeline_range),
        restored_source_range: None,
        restored_timeline_range: None,
        restore_join_id: None,
        semantic_request: None,
        pause_seam: Some(seam),
        checksum: String::new(),
    };
    record.checksum = compute_execution_checksum(&record)?;
    Ok(record)
}

/// K5 restricted pause candidate commit: input only project/revision/snapshot/
/// request/candidate IDs; the server re-verifies candidate fingerprint, lock,
/// local audio evidence and the complete word-free gap before one T07 commit.
pub async fn apply_pause_candidate(
    workspace: &Workspace,
    request: PauseCandidateApplyRequest,
) -> Result<NaturalExecutionOutcome, SpeechApplicationError> {
    session::validate_request_id(&request.request_id)
        .map_err(|error| super::from_commit_error(error, &workspace.dir))?;
    if request.index_snapshot.trim().is_empty()
        || request.index_snapshot != request.index_snapshot.trim()
    {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "index_snapshot",
            "index_snapshot 不能为空或包含首尾空白",
        )
        .with_context(json!({"reason": "invalid_index_snapshot"})));
    }
    if request.candidate_id.trim().is_empty()
        || request.candidate_id != request.candidate_id.trim()
    {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "candidate_id",
            "candidate_id 不能为空或包含首尾空白",
        )
        .with_context(json!({"reason": "invalid_candidate_id"})));
    }
    let project = read_workspace_project(workspace)?;
    if project.id != request.project_id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::ProjectMismatch,
            "project_id",
            format!(
                "请求项目 {} 与工作区项目 {} 不一致",
                request.project_id, project.id
            ),
        )
        .with_context(json!({
            "reason": "project_mismatch",
            "requested_project_id": request.project_id,
            "workspace_project_id": project.id,
        })));
    }
    let index_record = load_speech_index(workspace, &request.index_snapshot)?
        .ok_or_else(|| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::UnknownSnapshot,
                "index_snapshot",
                format!("找不到已注册的口播索引快照：{}", request.index_snapshot),
            )
            .with_context(json!({
                "reason": "unknown_snapshot",
                "requested": request.index_snapshot,
            }))
        })?;
    if index_record.project_id != project.id.to_string() {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::ProjectMismatch,
            "index_snapshot",
            "索引项目与工作区项目不一致",
        )
        .with_context(json!({"reason": "index_project_mismatch"})));
    }
    let parent_id = resolve_fixed_revision(
        &project,
        &request.expected_revision,
        "expected_revision",
    )?;
    if parent_id != index_record.resolved_revision_id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::StaleRevision,
            "expected_revision",
            format!(
                "请求父版本解析为 {parent_id}，与索引快照登记版本 {} 不一致",
                index_record.resolved_revision_id
            ),
        )
        .with_context(json!({
            "reason": "resolved_parent_mismatch",
            "expected_revision": request.expected_revision,
            "resolved_revision_id": parent_id,
            "snapshot_resolved_revision_id": index_record.resolved_revision_id,
        })));
    }
    // Exact replay should not depend on the mutable analysis sidecar: if the
    // request_id already committed a durable natural pause execution record,
    // return that original outcome after verifying identity/provenance.
    if let Some(committed) = session::lookup_commit(workspace, &request.request_id)
        .await
        .map_err(|error| super::from_commit_error(error, &workspace.dir))?
    {
        if let Some(record) = load_natural_execution_record(workspace, committed.revision_id)? {
            let same_identity = record.kind == NaturalExecutionKind::PauseTrim
                && record.request_id == request.request_id
                && record.project_id == project.id
                && record.index_snapshot == request.index_snapshot
                && record.parent_revision_id == parent_id
                && record.candidate_ids == vec![request.candidate_id.clone()]
                && record.revision_id == committed.revision_id
                && record.revision_number == committed.revision_number;
            if !same_identity {
                return Err(SpeechApplicationError::new(
                    SpeechApplicationErrorCode::Conflict,
                    "$.request_id",
                    format!("request_id「{}」已用于不同的自然停顿请求内容", request.request_id),
                )
                .with_context(json!({
                    "reason": "request_id_reused_with_different_content",
                    "request_id": request.request_id,
                    "existing_revision_id": committed.revision_id,
                    "existing_kind": record.kind,
                })));
            }
            let project_after = read_workspace_project(workspace)?;
            let _child = load_project_revision(&project_after, record.revision_id)?;
            return Ok(NaturalExecutionOutcome {
                project_id: project_after.id,
                request_id: request.request_id,
                kind: NaturalExecutionKind::PauseTrim,
                replayed: true,
                seams_repaired: false,
                analysis_ids: record.analysis_ids.clone(),
                candidate_ids: record.candidate_ids.clone(),
                index_snapshot: record.index_snapshot.clone(),
                parent_revision: record.parent_revision.clone(),
                parent_revision_id: record.parent_revision_id,
                revision_id: record.revision_id,
                revision_number: record.revision_number,
                current_revision_id: project_after.current,
                version_count: project_after.revisions.len(),
                removed_source_range: record.removed_source_range,
                removed_timeline_range: record.removed_timeline_range,
                restored_source_range: record.restored_source_range,
                restored_timeline_range: record.restored_timeline_range,
                pause_seam: record.pause_seam.clone(),
                record,
                speech_submit: None,
            });
        }
    }
    let analyses = scan_analysis_records(workspace)?;
    let (source_record, candidate) =
        find_adopted_pause_candidate(&analyses, &request.candidate_id)?;
    if source_record.project_id != project.id
        || source_record.request.index_snapshot != request.index_snapshot
        || source_record.revision_id != parent_id
        || candidate.index_snapshot != request.index_snapshot
        || candidate.binding_fingerprint != source_record.binding_fingerprint
        || source_record.binding_fingerprint
            != index_record
                .binding
                .as_ref()
                .map(|binding| binding.fingerprint.clone())
                .unwrap_or_default()
    {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::StaleSnapshot,
            "candidate_id",
            "候选分析记录与请求项目/索引/版本不一致",
        )
        .with_context(json!({
            "reason": "candidate_binding_mismatch",
            "candidate_id": request.candidate_id,
            "analysis_id": source_record.analysis_id,
        })));
    }
    let commit_content = json!({
        "kind": "natural_pause_candidate",
        "project_id": project.id.to_string(),
        "index_snapshot": request.index_snapshot,
        "candidate_id": candidate.candidate_id,
        "candidate_fingerprint": candidate.candidate_fingerprint,
        "parent_revision_id": parent_id.to_string(),
        "removed_source_range": candidate.removed_source_range,
        "removed_timeline_range": candidate.removed_timeline_range,
    });
    let commit_request = CommitRequest::new(
        request.request_id.clone(),
        Some(parent_id),
        commit_content,
    );
    let precheck = session::preflight_commit(workspace, &commit_request)
        .await
        .map_err(|error| super::from_commit_error(error, &workspace.dir))?;
    if let CommitPrecheck::Replayed(outcome) = precheck {
        let project_after = read_workspace_project(workspace)?;
        let parent_revision = load_project_revision(&project_after, parent_id)?;
        let record = pause_execution_record_with_document(
            workspace,
            &project_after,
            &source_record,
            &candidate,
            parent_id,
            parent_revision,
            outcome.revision_id,
            outcome.revision_number,
            &request.request_id,
        )?;
        let created = write_or_verify_execution_record(workspace, &record)?;
        let _child_revision = load_project_revision(&project_after, outcome.revision_id)?;
        return Ok(NaturalExecutionOutcome {
            project_id: project_after.id,
            request_id: request.request_id,
            kind: NaturalExecutionKind::PauseTrim,
            replayed: true,
            seams_repaired: created,
            analysis_ids: record.analysis_ids.clone(),
            candidate_ids: record.candidate_ids.clone(),
            index_snapshot: record.index_snapshot.clone(),
            parent_revision: parent_id.to_string(),
            parent_revision_id: parent_id,
            revision_id: outcome.revision_id,
            revision_number: outcome.revision_number,
            current_revision_id: project_after.current,
            version_count: project_after.revisions.len(),
            removed_source_range: record.removed_source_range,
            removed_timeline_range: record.removed_timeline_range,
            restored_source_range: None,
            restored_timeline_range: None,
            pause_seam: record.pause_seam.clone(),
            record,
            speech_submit: None,
        });
    }

    // Live revalidation before a new commit: freshness, protection/lock ranges,
    // candidate fingerprint, local audio evidence and complete word-free gap.
    let recomputed = revalidate_analysis_for_request(
        workspace,
        &project,
        &index_record,
        &source_record,
    )?;
    let Some(recomputed_candidate) = recomputed
        .adopted_pause_candidates
        .iter()
        .find(|item| item.candidate_id == candidate.candidate_id)
    else {
        let (protection_ranges, _) =
            protection_ranges_for_revision(workspace, parent_id)?;
        if let Some(blocker) = candidate_lock_overlap(candidate.timeline_range, &protection_ranges) {
            return Err(locked_candidate_error(
                workspace,
                "candidate_id",
                &candidate.candidate_id,
                candidate.timeline_range,
                &blocker,
            ));
        }
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "candidate_id",
            "候选在当前保护/音频/索引状态下不再满足自然模式高置信执行条件",
        )
        .with_context(json!({
            "reason": "candidate_not_adopted_after_revalidation",
            "candidate_id": candidate.candidate_id,
        })));
    };
    if recomputed_candidate.candidate_fingerprint != candidate.candidate_fingerprint
        || recomputed_candidate.candidate_id != candidate.candidate_id
        || recomputed_candidate.removed_source_range != candidate.removed_source_range
        || recomputed_candidate.removed_timeline_range != candidate.removed_timeline_range
    {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::StaleSnapshot,
            "candidate_id",
            "候选指纹在服务端复验中发生变化",
        )
        .with_context(json!({
            "reason": "candidate_fingerprint_mismatch",
            "candidate_id": candidate.candidate_id,
            "expected_fingerprint": candidate.candidate_fingerprint,
            "actual_fingerprint": recomputed_candidate.candidate_fingerprint,
        })));
    }
    // Explicitly verify the complete removed gap is contained in a single
    // confirmed audio pause event and word-free in the current document.
    let document = load_speech_index_document(workspace, &request.index_snapshot)?;
    verify_pause_gap_complete(&source_record, &candidate, &document)?;
    let parent_revision_live = load_project_revision(&project, parent_id)?;
    if let Some(clip_index) = document
        .clips
        .iter()
        .position(|clip| clip.clip_id == candidate.clip_id)
        && let Some(issue) = audio_cue_projection_issue(
            parent_revision_live,
            index_record.timing.rate.or(project.rate).unwrap_or(parent_revision_live.rate),
            candidate.removed_timeline_range,
            candidate.removed_source_range,
            clip_index,
        )
    {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "candidate_id",
            format!("音频 cue/音乐锚点投影不安全，拒绝执行：{issue}"),
        )
        .with_context(json!({
            "reason": "audio_cue_projection_unsafe",
            "candidate_id": candidate.candidate_id,
            "removed_timeline_range": candidate.removed_timeline_range,
            "detail": issue,
        })));
    }

    let edit = build_pause_edit(candidate.removed_timeline_range, parent_id)?;
    let build_error_slot: Arc<StdMutex<Option<SpeechApplicationError>>> =
        Arc::new(StdMutex::new(None));
    let slot_for_build = build_error_slot.clone();
    let index_for_build = index_record.clone();
    let workspace_dir_for_build = workspace.dir.clone();
    let parent_id_for_build = parent_id;
    let turn_text = format!("natural pause candidate {}", candidate.candidate_id);
    let outcome = session::commit_revision(workspace, commit_request, move |disk_project| {
        if disk_project.id != project.id || disk_project.current != Some(parent_id_for_build) {
            let error = SpeechApplicationError::new(
                SpeechApplicationErrorCode::StaleRevision,
                "expected_revision",
                "提交前父版本已变化",
            )
            .with_context(json!({
                "reason": "parent_conflict",
                "expected_parent": parent_id_for_build,
                "current_parent": disk_project.current,
            }));
            if let Ok(mut slot) = slot_for_build.lock() {
                *slot = Some(error);
            }
            return Err(anyhow::anyhow!("自然模式停顿候选父版本冲突"));
        }
        if let Err(error) = verify_speech_index_freshness_sync(
            &workspace_dir_for_build,
            disk_project,
            &index_for_build,
        ) {
            if let Ok(mut slot) = slot_for_build.lock() {
                *slot = Some(error);
            }
            return Err(anyhow::anyhow!("自然模式停顿候选索引新鲜度复验失败"));
        }
        let turn = Turn::new(turn_text, None, Some("speech-natural".into()));
        match project::plan(disk_project, &turn, edit) {
            Ok(revision) => Ok(revision),
            Err(error) => {
                let detail = format!("{error:#}");
                if let Ok(mut slot) = slot_for_build.lock() {
                    *slot = Some(
                        SpeechApplicationError::new(
                            SpeechApplicationErrorCode::InvalidPlan,
                            "$",
                            format!("无法在项目上执行停顿候选裁剪：{detail}"),
                        )
                        .with_context(json!({
                            "reason": "project_plan_rejected",
                            "project_unchanged": true,
                            "detail": detail,
                        })),
                    );
                }
                Err(error)
            }
        }
    })
    .await
    .map_err(|error| {
        let structured = build_error_slot
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().cloned());
        match structured {
            Some(error) => error,
            None => super::from_commit_error(error, &workspace.dir),
        }
    })?;

    let mut project_after = workspace.snapshot().await;
    if !project_after
        .revisions
        .iter()
        .any(|revision| revision.id == outcome.revision_id)
    {
        project_after = read_workspace_project(workspace)?;
    }
    let child_revision = load_project_revision(&project_after, outcome.revision_id)?;
    if child_revision.number != outcome.revision_number || child_revision.parent != Some(parent_id) {
        return Err(super::attach_context(
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::Storage,
                "$",
                format!("已提交停顿版本 {} 的编号/父版本与提交结果不一致", outcome.revision_id),
            ),
            json!({
                "committed": true,
                "revision_id": outcome.revision_id,
                "revision_number": outcome.revision_number,
                "request_id": request.request_id,
                "retryable": false,
            }),
        ));
    }
    let parent_revision = load_project_revision(&project_after, parent_id)?;
    let mut record = pause_execution_record_with_document(
        workspace,
        &project_after,
        &source_record,
        &candidate,
        parent_id,
        parent_revision,
        outcome.revision_id,
        outcome.revision_number,
        &request.request_id,
    )
    .map_err(|error| {
        super::attach_context(
            error,
            json!({
                "committed": true,
                "revision_id": outcome.revision_id,
                "revision_number": outcome.revision_number,
                "request_id": request.request_id,
                "retryable": false,
            }),
        )
    })?;
    let created = match write_or_verify_execution_record(workspace, &record) {
        Ok(created) => created,
        Err(mut error) => {
            let retryable = error.code == SpeechApplicationErrorCode::Storage
                && error.context_bool("retryable").unwrap_or(false);
            error.message = format!(
                "版本 {} 已提交，但自然模式执行记录写入失败（可用同一 request_id 重试恢复）：{}",
                outcome.revision_id, error.message
            );
            return Err(super::attach_context(
                error,
                json!({
                    "committed": true,
                    "revision_id": outcome.revision_id,
                    "revision_number": outcome.revision_number,
                    "request_id": request.request_id,
                    "retryable": retryable,
                    "state": "revision_committed_natural_record_write_failed",
                }),
            ));
        }
    };
    let _ = &mut record;
    Ok(NaturalExecutionOutcome {
        project_id: project_after.id,
        request_id: request.request_id,
        kind: NaturalExecutionKind::PauseTrim,
        replayed: outcome.replayed,
        seams_repaired: outcome.replayed && created,
        analysis_ids: record.analysis_ids.clone(),
        candidate_ids: record.candidate_ids.clone(),
        index_snapshot: record.index_snapshot.clone(),
        parent_revision: parent_id.to_string(),
        parent_revision_id: parent_id,
        revision_id: outcome.revision_id,
        revision_number: outcome.revision_number,
        current_revision_id: project_after.current,
        version_count: project_after.revisions.len(),
        removed_source_range: record.removed_source_range,
        removed_timeline_range: record.removed_timeline_range,
        restored_source_range: None,
        restored_timeline_range: None,
        pause_seam: record.pause_seam.clone(),
        record,
        speech_submit: None,
    })
}

fn verify_pause_gap_complete(
    source_record: &NaturalAnalysisRecord,
    candidate: &NaturalPauseCandidate,
    document: &SpeechIndexDocument,
) -> Result<(), SpeechApplicationError> {
    let removed = candidate.removed_source_range;
    if removed.is_empty() || !candidate.source_range.contains_range(removed) {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "candidate_id",
            "停顿候选的完整缺口不在已确认停顿区间内",
        )
        .with_context(json!({
            "reason": "pause_gap_incomplete",
            "candidate_id": candidate.candidate_id,
            "removed_source_range": removed,
            "pause_source_range": candidate.source_range,
        })));
    }
    if candidate.audio_evidence.is_empty() {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "candidate_id",
            "停顿候选缺少局部音频证据",
        )
        .with_context(json!({
            "reason": "local_audio_evidence_missing",
            "candidate_id": candidate.candidate_id,
        })));
    }
    let word_overlap = document
        .clips
        .iter()
        .filter(|clip| clip.source_id == candidate.source_id)
        .flat_map(|clip| clip.sentences.iter())
        .flat_map(|sentence| sentence.words.iter())
        .any(|word| ranges_overlap(word.source_range, removed));
    if word_overlap {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "candidate_id",
            "停顿缺口与词源区间重叠，禁止当作纯停顿裁剪",
        )
        .with_context(json!({
            "reason": "pause_gap_overlaps_word",
            "candidate_id": candidate.candidate_id,
            "removed_source_range": removed,
        })));
    }
    if candidate.confidence.score < DELETE_CONFIDENCE_THRESHOLD
        || source_record.audio_evidence_digest.is_empty()
    {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "candidate_id",
            "停顿候选置信度或音频证据摘要不足",
        )
        .with_context(json!({
            "reason": "pause_evidence_insufficient",
            "candidate_id": candidate.candidate_id,
        })));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Semantic remove_words execution (strict cutline.speech.v1)
// ---------------------------------------------------------------------------

fn build_semantic_request_from_candidates(
    project_id: Uuid,
    index_record: &SpeechIndexRecord,
    request_id: &str,
    selected: &[(NaturalAnalysisRecord, NaturalAdoptedWordCandidate)],
) -> Result<SpeechEditRequest, SpeechApplicationError> {
    let mut edits = Vec::with_capacity(selected.len());
    for (_, candidate) in selected {
        edits.push(SpeechEdit::RemoveWords {
            clip: candidate.clip_id.clone(),
            first: candidate.first_word_id.clone(),
            last_inclusive: candidate.last_word_id.clone(),
        });
    }
    if edits.is_empty() {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "candidate_ids",
            "语义执行至少需要一个已采用的高置信词候选",
        )
        .with_context(json!({"reason": "empty_candidate_ids"})));
    }
    Ok(SpeechEditRequest {
        schema: SPEECH_EDIT_SCHEMA_V1.to_string(),
        project_id: project_id.to_string(),
        expected_revision: index_record.snapshot.revision_id.clone(),
        index_snapshot: index_record.snapshot_id.clone(),
        request_id: request_id.to_string(),
        edits,
    })
}

/// Execute natural-mode adopted semantic deletion through the strict
/// `cutline.speech.v1` `remove_words` path. One request may include multiple
/// high-confidence adopted `remove_words` edits; no extra ops or manual timing
/// can be introduced because the typed strict request is built server-side.
pub async fn execute_natural_semantic_edit(
    workspace: &Workspace,
    request: NaturalSemanticExecuteRequest,
) -> Result<NaturalExecutionOutcome, SpeechApplicationError> {
    session::validate_request_id(&request.request_id)
        .map_err(|error| super::from_commit_error(error, &workspace.dir))?;
    if request.index_snapshot.trim().is_empty()
        || request.index_snapshot != request.index_snapshot.trim()
    {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "index_snapshot",
            "index_snapshot 不能为空或包含首尾空白",
        )
        .with_context(json!({"reason": "invalid_index_snapshot"})));
    }
    if request.candidate_ids.is_empty() {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "candidate_ids",
            "candidate_ids 至少需要一个候选 ID",
        )
        .with_context(json!({"reason": "empty_candidate_ids"})));
    }
    let mut seen_candidates = HashSet::new();
    for candidate_id in &request.candidate_ids {
        if candidate_id.trim().is_empty() || candidate_id != candidate_id.trim() {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidRequest,
                "candidate_ids",
                "candidate_id 不能为空或包含首尾空白",
            )
            .with_context(json!({"reason": "invalid_candidate_id"})));
        }
        if !seen_candidates.insert(candidate_id.as_str()) {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidRequest,
                "candidate_ids",
                format!("候选 ID 重复：{candidate_id}"),
            )
            .with_context(json!({"reason": "duplicate_candidate_id", "candidate_id": candidate_id})));
        }
    }
    let project = read_workspace_project(workspace)?;
    if project.id != request.project_id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::ProjectMismatch,
            "project_id",
            format!(
                "请求项目 {} 与工作区项目 {} 不一致",
                request.project_id, project.id
            ),
        )
        .with_context(json!({
            "reason": "project_mismatch",
            "requested_project_id": request.project_id,
            "workspace_project_id": project.id,
        })));
    }
    let index_record = load_speech_index(workspace, &request.index_snapshot)?
        .ok_or_else(|| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::UnknownSnapshot,
                "index_snapshot",
                format!("找不到已注册的口播索引快照：{}", request.index_snapshot),
            )
            .with_context(json!({
                "reason": "unknown_snapshot",
                "requested": request.index_snapshot,
            }))
        })?;
    if index_record.project_id != project.id.to_string() {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::ProjectMismatch,
            "index_snapshot",
            "索引项目与工作区项目不一致",
        )
        .with_context(json!({"reason": "index_project_mismatch"})));
    }
    let parent_id = resolve_fixed_revision(
        &project,
        &request.expected_revision,
        "expected_revision",
    )?;
    if parent_id != index_record.resolved_revision_id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::StaleRevision,
            "expected_revision",
            format!(
                "请求父版本解析为 {parent_id}，与索引快照登记版本 {} 不一致",
                index_record.resolved_revision_id
            ),
        )
        .with_context(json!({
            "reason": "resolved_parent_mismatch",
            "expected_revision": request.expected_revision,
            "resolved_revision_id": parent_id,
            "snapshot_resolved_revision_id": index_record.resolved_revision_id,
        })));
    }
    // Exact replay must not depend on the mutable analysis sidecar. Verify the
    // durable execution record identity/provenance and replay through the same
    // strict v1 + T07 metadata content.
    if let Some(committed) = session::lookup_commit(workspace, &request.request_id)
        .await
        .map_err(|error| super::from_commit_error(error, &workspace.dir))?
    {
        if let Some(record) = load_natural_execution_record(workspace, committed.revision_id)? {
            let same_identity = record.kind == NaturalExecutionKind::RemoveWords
                && record.request_id == request.request_id
                && record.project_id == project.id
                && record.index_snapshot == request.index_snapshot
                && record.parent_revision_id == parent_id
                && record.candidate_ids == request.candidate_ids
                && record.revision_id == committed.revision_id
                && record.revision_number == committed.revision_number;
            if !same_identity {
                return Err(SpeechApplicationError::new(
                    SpeechApplicationErrorCode::Conflict,
                    "$.request_id",
                    format!("request_id「{}」已用于不同的自然语义请求内容", request.request_id),
                )
                .with_context(json!({
                    "reason": "request_id_reused_with_different_content",
                    "request_id": request.request_id,
                    "existing_revision_id": committed.revision_id,
                    "existing_kind": record.kind,
                    "existing_candidate_ids": record.candidate_ids,
                    "requested_candidate_ids": request.candidate_ids,
                })));
            }
            let typed = record.semantic_request.as_ref().ok_or_else(|| {
                super::corrupt_record(
                    &natural_execution_logical_path(record.revision_id),
                    "natural_execution",
                    "missing_semantic_request",
                    json!({"revision_id": record.revision_id}),
                )
            })?;
            let request_value = serde_json::to_value(typed).map_err(|error| {
                SpeechApplicationError::new(
                    SpeechApplicationErrorCode::Storage,
                    "$",
                    format!("无法序列化持久化严格 v1 口播请求：{error}"),
                )
                .with_context(json!({"reason": "request_serialize_failed"}))
            })?;
            // Canonical provenance is content/candidate identity, not the
            // volatile analysis_id; equivalent analyses with the same candidate
            // fingerprint must replay/repair the same request.
            let provenance = json!({
                "candidate_ids": record.candidate_ids.clone(),
                "candidate_fingerprints": record.candidate_fingerprints.clone(),
            });
            let speech_submit = match super::submit_speech_edit_value_with_metadata(
                workspace,
                &request_value,
                provenance,
            )
            .await
            {
                Ok(outcome) => outcome,
                Err(first) if first.code == SpeechApplicationErrorCode::Conflict => {
                    // Backward compatibility: round-2 natural semantic commits
                    // embedded analysis_ids in provenance. If that exact legacy
                    // record still exists, replay it rather than misreporting a
                    // valid committed version as a request conflict.
                    let legacy_provenance = json!({
                        "analysis_ids": record.analysis_ids.clone(),
                        "candidate_ids": record.candidate_ids.clone(),
                        "candidate_fingerprints": record.candidate_fingerprints.clone(),
                    });
                    match super::submit_speech_edit_value_with_metadata(
                        workspace,
                        &request_value,
                        legacy_provenance,
                    )
                    .await
                    {
                        Ok(outcome) => outcome,
                        Err(_) => return Err(first),
                    }
                }
                Err(error) => return Err(error),
            };
            let project_after = read_workspace_project(workspace)?;
            return Ok(NaturalExecutionOutcome {
                project_id: project_after.id,
                request_id: request.request_id,
                kind: NaturalExecutionKind::RemoveWords,
                replayed: true,
                seams_repaired: speech_submit.seams_repaired,
                analysis_ids: record.analysis_ids.clone(),
                candidate_ids: record.candidate_ids.clone(),
                index_snapshot: record.index_snapshot.clone(),
                parent_revision: parent_id.to_string(),
                parent_revision_id: parent_id,
                revision_id: record.revision_id,
                revision_number: record.revision_number,
                current_revision_id: project_after.current,
                version_count: speech_submit.version_count,
                removed_source_range: None,
                removed_timeline_range: None,
                restored_source_range: None,
                restored_timeline_range: None,
                pause_seam: None,
                record,
                speech_submit: Some(speech_submit),
            });
        }
    }
    let analyses = scan_analysis_records(workspace)?;
    let mut selected = Vec::with_capacity(request.candidate_ids.len());
    for candidate_id in &request.candidate_ids {
        let (record, candidate) = find_adopted_word_candidate(&analyses, candidate_id)?;
        if record.planning_only || record.mode != SpeechRhythmMode::Natural {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidRequest,
                "candidate_id",
                format!("策略 {} 只做纯规划，不执行编辑", record.mode.as_str()),
            )
            .with_context(json!({
                "reason": "planning_only_candidate",
                "candidate_id": candidate_id,
                "mode": record.mode.as_str(),
            })));
        }
        if record.project_id != project.id
            || record.revision_id != parent_id
            || record.snapshot_id != request.index_snapshot
            || candidate.index_snapshot != request.index_snapshot
        {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::StaleSnapshot,
                "candidate_id",
                format!("候选 {candidate_id} 与请求项目/索引/版本不一致"),
            )
            .with_context(json!({
                "reason": "candidate_binding_mismatch",
                "candidate_id": candidate_id,
                "analysis_id": record.analysis_id,
            })));
        }
        selected.push((record, candidate));
    }
    let typed_request = build_semantic_request_from_candidates(
        project.id,
        &index_record,
        &request.request_id,
        &selected,
    )?;
    let request_value = serde_json::to_value(&typed_request).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "$",
            format!("无法序列化严格 v1 口播请求：{error}"),
        )
        .with_context(json!({"reason": "request_serialize_failed"}))
    })?;
    let candidate_ids: Vec<String> = selected
        .iter()
        .map(|(_, candidate)| candidate.candidate_id.clone())
        .collect();
    let candidate_fingerprints: Vec<String> = selected
        .iter()
        .map(|(_, candidate)| candidate.candidate_fingerprint.clone())
        .collect();
    let provenance = json!({
        "candidate_ids": candidate_ids,
        "candidate_fingerprints": candidate_fingerprints,
    });
    let commit_content = json!({
        "kind": "natural_remove_words",
        "parent_revision_id": parent_id.to_string(),
        "request": request_value.clone(),
        "provenance": provenance.clone(),
    });
    let commit_request = CommitRequest::new(
        request.request_id.clone(),
        Some(parent_id),
        commit_content,
    );
    let precheck = session::preflight_commit(workspace, &commit_request)
        .await
        .map_err(|error| super::from_commit_error(error, &workspace.dir))?;
    let mut live_revalidated = false;
    if matches!(precheck, CommitPrecheck::New) {
        // Recompute candidate adoption under current protection state/freshness.
        let mut cache: HashMap<String, NaturalAnalysisRecord> = HashMap::new();
        for (record, candidate) in &selected {
            let recomputed = if let Some(existing) = cache.get(&record.analysis_id) {
                existing.clone()
            } else {
                let recomputed = revalidate_analysis_for_request(
                    workspace,
                    &project,
                    &index_record,
                    record,
                )?;
                cache.insert(record.analysis_id.clone(), recomputed.clone());
                recomputed
            };
            let Some(recomputed_candidate) = recomputed
                .adopted_word_candidates
                .iter()
                .find(|item| item.candidate_id == candidate.candidate_id)
            else {
                let (protection_ranges, _) =
                    protection_ranges_for_revision(workspace, parent_id)?;
                if let Some(blocker) =
                    candidate_lock_overlap(candidate.timeline_range, &protection_ranges)
                {
                    return Err(locked_candidate_error(
                        workspace,
                        "candidate_id",
                        &candidate.candidate_id,
                        candidate.timeline_range,
                        &blocker,
                    ));
                }
                return Err(SpeechApplicationError::new(
                    SpeechApplicationErrorCode::InvalidRequest,
                    "candidate_id",
                    format!("候选 {} 在服务端复验后不再被采用", candidate.candidate_id),
                )
                .with_context(json!({
                    "reason": "candidate_not_adopted_after_revalidation",
                    "candidate_id": candidate.candidate_id,
                })));
            };
            if recomputed_candidate.candidate_fingerprint != candidate.candidate_fingerprint
                || recomputed_candidate.candidate_id != candidate.candidate_id
            {
                return Err(SpeechApplicationError::new(
                    SpeechApplicationErrorCode::StaleSnapshot,
                    "candidate_id",
                    format!("候选 {} 指纹在服务端复验中发生变化", candidate.candidate_id),
                )
                .with_context(json!({
                    "reason": "candidate_fingerprint_mismatch",
                    "candidate_id": candidate.candidate_id,
                })));
            }
        }
        live_revalidated = true;
    }
    let _ = live_revalidated;
    let speech_submit = super::submit_speech_edit_value_with_metadata(
        workspace,
        &request_value,
        provenance.clone(),
    )
    .await?;
    let project_after = read_workspace_project(workspace)?;
    let child_revision = load_project_revision(&project_after, speech_submit.revision_id)?;
    let parent_revision = load_project_revision(&project_after, parent_id)?;
    let mut record = NaturalExecutionRecord {
        schema_version: NATURAL_EXECUTION_SCHEMA_VERSION,
        project_id: project_after.id,
        request_id: request.request_id.clone(),
        kind: NaturalExecutionKind::RemoveWords,
        analysis_ids: selected
            .iter()
            .map(|(record, _)| record.analysis_id.clone())
            .collect(),
        candidate_ids: selected
            .iter()
            .map(|(_, candidate)| candidate.candidate_id.clone())
            .collect(),
        candidate_fingerprints: selected
            .iter()
            .map(|(_, candidate)| candidate.candidate_fingerprint.clone())
            .collect(),
        index_snapshot: request.index_snapshot.clone(),
        parent_revision: parent_id.to_string(),
        parent_revision_id: parent_id,
        revision_id: speech_submit.revision_id,
        revision_number: speech_submit.revision_number,
        revision_frames: child_revision.frames,
        parent_frames: parent_revision.frames,
        removed_source_range: None,
        removed_timeline_range: None,
        restored_source_range: None,
        restored_timeline_range: None,
        restore_join_id: None,
        semantic_request: Some(typed_request),
        pause_seam: None,
        checksum: String::new(),
    };
    record.checksum = compute_execution_checksum(&record)?;
    let created = write_or_verify_execution_record(workspace, &record).map_err(|mut error| {
        let retryable = error.code == SpeechApplicationErrorCode::Storage
            && error.context_bool("retryable").unwrap_or(false);
        error.message = format!(
            "版本 {} 已提交，但自然模式执行记录写入失败（可用同一 request_id 重试恢复）：{}",
            speech_submit.revision_id, error.message
        );
        super::attach_context(
            error,
            json!({
                "committed": true,
                "revision_id": speech_submit.revision_id,
                "revision_number": speech_submit.revision_number,
                "request_id": request.request_id,
                "retryable": retryable,
            }),
        )
    })?;
    let replayed = speech_submit.replayed;
    let seams_repaired = speech_submit.seams_repaired || (replayed && created);
    Ok(NaturalExecutionOutcome {
        project_id: project_after.id,
        request_id: request.request_id,
        kind: NaturalExecutionKind::RemoveWords,
        replayed,
        seams_repaired,
        analysis_ids: record.analysis_ids.clone(),
        candidate_ids: record.candidate_ids.clone(),
        index_snapshot: record.index_snapshot.clone(),
        parent_revision: parent_id.to_string(),
        parent_revision_id: parent_id,
        revision_id: speech_submit.revision_id,
        revision_number: speech_submit.revision_number,
        current_revision_id: project_after.current,
        version_count: speech_submit.version_count,
        removed_source_range: None,
        removed_timeline_range: None,
        restored_source_range: None,
        restored_timeline_range: None,
        pause_seam: None,
        record,
        speech_submit: Some(speech_submit),
    })
}

// ---------------------------------------------------------------------------
// Natural child index (C02 rebuild + verified pause seams + strict v1 restore)
// ---------------------------------------------------------------------------

fn compute_timeline_digest_local(
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
) -> Result<String, SpeechApplicationError> {
    #[derive(Serialize)]
    struct View<'a> {
        snapshot: &'a SpeechSnapshot,
        timing: &'a SpeechTimingSnapshot,
    }
    let bytes = serde_json::to_vec(&View { snapshot, timing }).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "natural_index",
            format!("无法序列化时间线摘要：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed"}))
    })?;
    Ok(crate::session::publish::sha256_hex(&bytes))
}

fn compute_binding_fingerprint_local(
    binding: &SpeechIndexBinding,
) -> Result<String, SpeechApplicationError> {
    #[derive(Serialize)]
    struct View<'a> {
        schema_version: u32,
        project_id: Uuid,
        resolved_revision_id: Uuid,
        revision_frames: i64,
        rate: Rate,
        asset_map_digest: &'a str,
        transcripts: &'a [SpeechTranscriptBinding],
        timeline_digest: &'a str,
    }
    let bytes = serde_json::to_vec(&View {
        schema_version: binding.schema_version,
        project_id: binding.project_id,
        resolved_revision_id: binding.resolved_revision_id,
        revision_frames: binding.revision_frames,
        rate: binding.rate,
        asset_map_digest: &binding.asset_map_digest,
        transcripts: &binding.transcripts,
        timeline_digest: &binding.timeline_digest,
    })
    .map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "natural_index",
            format!("无法序列化索引绑定指纹：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed"}))
    })?;
    Ok(crate::session::publish::sha256_hex(&bytes))
}

fn compute_document_checksum_local(
    document: &SpeechIndexDocument,
) -> Result<String, SpeechApplicationError> {
    #[derive(Serialize)]
    struct View<'a> {
        schema_version: u32,
        snapshot_id: &'a str,
        project_id: Uuid,
        revision_id: &'a str,
        resolved_revision_id: Uuid,
        rate: Rate,
        binding_fingerprint: &'a str,
        clips: &'a [index::SpeechIndexClipDocument],
        gaps: &'a [index::SpeechIndexGap],
    }
    let bytes = serde_json::to_vec(&View {
        schema_version: document.schema_version,
        snapshot_id: &document.snapshot_id,
        project_id: document.project_id,
        revision_id: &document.revision_id,
        resolved_revision_id: document.resolved_revision_id,
        rate: document.rate,
        binding_fingerprint: &document.binding_fingerprint,
        clips: &document.clips,
        gaps: &document.gaps,
    })
    .map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "natural_index",
            format!("无法序列化索引文稿校验和：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed"}))
    })?;
    Ok(crate::session::publish::sha256_hex(&bytes))
}

fn collect_natural_pause_records_for_revision(
    workspace: &Workspace,
    project: &Project,
    revision_id: Uuid,
) -> Result<Vec<NaturalExecutionRecord>, SpeechApplicationError> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor = Some(revision_id);
    while let Some(id) = cursor {
        if !seen.insert(id) {
            return Err(super::corrupt_record(
                &natural_execution_logical_path(revision_id),
                "natural_execution",
                "revision_cycle",
                json!({"revision_id": revision_id}),
            ));
        }
        let revision = project.revision(id).map_err(|_| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::RevisionNotFound,
                "revision_id",
                format!("版本父链缺少 {id}"),
            )
            .with_context(json!({"reason": "revision_chain_missing"}))
        })?;
        chain.push(id);
        cursor = revision.parent;
    }
    let mut records = Vec::new();
    for ancestor in chain {
        if let Some(record) = load_natural_execution_record(workspace, ancestor)?
            && record.kind == NaturalExecutionKind::PauseTrim
            && record.project_id == project.id
        {
            records.push(record);
        }
    }
    Ok(records)
}

/// Build/register a C02 index for a child revision and augment it with verified
/// C04 pure-pause restore joins from committed natural pause records. Restore
/// joins are only added when the exact left/right clip instances are still
/// adjacent, the complete gap is word-free, and the gap does not intersect any
/// deleted-word (RemoveWords) gap. The strict v1 `restore_pause` path then
/// restores only that exact gap.
pub async fn build_and_register_natural_index(
    workspace: &Workspace,
    request: SpeechIndexBuildRequest,
) -> Result<BuiltSpeechIndex, SpeechApplicationError> {
    let project = read_workspace_project(workspace)?;
    if request.project_id != project.id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::ProjectMismatch,
            "project_id",
            format!(
                "构建设置的项目 {} 与工作区项目 {} 不一致",
                request.project_id, project.id
            ),
        ));
    }
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut built =
        build_speech_index_from_revision(workspace, &request, None, &cancel).await?;
    let revision_id = built.binding.resolved_revision_id;
    let revision = load_project_revision(&project, revision_id)?.clone();
    let pause_records =
        collect_natural_pause_records_for_revision(workspace, &project, revision_id)?;
    let deleted_word_gaps: Vec<SpeechFrameRange> = built
        .restore_candidates
        .candidates
        .iter()
        .map(|candidate| candidate.gap_source_range)
        .collect();
    let mut next_pause_join = 1usize;
    let existing_join_ids: HashSet<String> = built
        .snapshot
        .joins
        .iter()
        .map(|join| join.id.clone())
        .collect();
    let mut added_joins = false;
    for record in &pause_records {
        let Some(seam) = record.pause_seam.as_ref() else {
            continue;
        };
        // Word-free verification against the freshly built C02 document.
        let word_overlap = built
            .document
            .clips
            .iter()
            .filter(|clip| clip.source_id == seam.source_id)
            .flat_map(|clip| clip.sentences.iter())
            .flat_map(|sentence| sentence.words.iter())
            .any(|word| ranges_overlap(word.source_range, seam.removed_source_range));
        if word_overlap
            || deleted_word_gaps
                .iter()
                .any(|gap| ranges_overlap(*gap, seam.removed_source_range))
        {
            continue;
        }
        // Find the exact left/right clip pair still adjacent in this revision.
        let mut matches = Vec::new();
        for pair in revision.clips.windows(2) {
            let (left, right) = (&pair[0], &pair[1]);
            let left_end = left.start_frame + left.duration();
            if left.id == seam.left_clip_uuid
                && right.id == seam.right_clip_uuid
                && left_end == right.start_frame
                && left.asset_id == seam.asset_id
                && right.asset_id == seam.asset_id
                && left.out_frame == seam.removed_source_range.start_frame
                && right.in_frame == seam.removed_source_range.end_frame
            {
                matches.push((left.clone(), right.clone()));
            }
        }
        if matches.len() != 1 {
            continue;
        }
        let (left, right) = matches.remove(0);
        if left.source_frames() <= 0 || right.source_frames() <= 0 {
            continue;
        }
        if !seam.recoverable_source_range.contains_range(seam.removed_source_range) {
            continue;
        }
        let mut join_id = format!("pj{next_pause_join}");
        while existing_join_ids.contains(&join_id) {
            next_pause_join += 1;
            join_id = format!("pj{next_pause_join}");
        }
        next_pause_join += 1;
        let speed = left.speed;
        if !speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&speed) {
            continue;
        }
        // Reuse C02/T29 geometry degradation rules: transitions on either side,
        // speed divergence, zero source margin or non-integral restore speed
        // must never expose a breath_available=true pure-pause restore join.
        // InsertSource cannot express arbitrary visual/audio attribute changes;
        // if the two sides disagree on scale/focus/gain we cannot safely
        // preserve both, so this pause candidate is not exposed as restorable.
        if left.scale != right.scale
            || left.focus_x != right.focus_x
            || left.focus_y != right.focus_y
            || left.gain_db != right.gain_db
        {
            continue;
        }
        let mut degraded_reasons: Vec<index::SpeechIndexDegradationReason> = Vec::new();
        if left.transition_in.is_some() || right.transition_in.is_some() {
            degraded_reasons.push(index::SpeechIndexDegradationReason::TransitionOverlap);
        }
        if (left.speed - right.speed).abs() > 1e-6
            || (left.speed - seam.speed).abs() > 1e-6
            || (right.speed - seam.speed).abs() > 1e-6
        {
            degraded_reasons.push(index::SpeechIndexDegradationReason::SpeedBoundaryDegenerate);
        }
        if left.source_frames() <= 0 || right.source_frames() <= 0 {
            degraded_reasons.push(index::SpeechIndexDegradationReason::NoSourceMargin);
        }
        if !seam.recoverable_source_range.contains_range(seam.removed_source_range) {
            degraded_reasons.push(index::SpeechIndexDegradationReason::NoSourceMargin);
        }
        let mut breath_available = degraded_reasons.is_empty();
        let mut candidate = SpeechRestoreCandidate {
            join_id: join_id.clone(),
            source_id: seam.source_id.clone(),
            asset_id: seam.asset_id,
            committed_request_id: record.request_id.clone(),
            committed_revision_id: record.revision_id,
            committed_revision_checksum: record.checksum.clone(),
            left_clip_id: format!(
                "c{}",
                revision
                    .clips
                    .iter()
                    .position(|clip| clip.id == left.id)
                    .unwrap_or(0)
                    + 1
            ),
            left_clip_uuid: left.id,
            right_clip_id: format!(
                "c{}",
                revision
                    .clips
                    .iter()
                    .position(|clip| clip.id == right.id)
                    .unwrap_or(0)
                    + 1
            ),
            right_clip_uuid: right.id,
            left_clip_source_range: SpeechFrameRange::new(left.in_frame, left.out_frame),
            right_clip_source_range: SpeechFrameRange::new(right.in_frame, right.out_frame),
            left_source_frame: seam.removed_source_range.start_frame,
            right_source_frame: seam.removed_source_range.end_frame,
            timeline_frame: right.start_frame,
            recoverable_source_range: seam.recoverable_source_range,
            gap_source_range: seam.removed_source_range,
            breath_available,
            speed,
            safe_range: None,
            degraded_reasons: degraded_reasons.clone(),
        };
        if breath_available {
            if let Some(safe_range) = compute_restore_safe_range(&candidate) {
                candidate.safe_range = Some(safe_range);
            } else {
                breath_available = false;
                candidate.breath_available = false;
                let reason = index::SpeechIndexDegradationReason::NonIntegralBoundary;
                if !candidate.degraded_reasons.contains(&reason) {
                    candidate.degraded_reasons.push(reason);
                }
            }
        }
        built.snapshot.joins.push(SpeechJoin {
            id: join_id.clone(),
            left_source: seam.source_id.clone(),
            right_source: seam.source_id.clone(),
            breath_available,
            state: SpeechJoinState::Available,
            locked: false,
            protected: false,
        });
        built.timing.joins.push(SpeechJoinTiming {
            id: join_id,
            timeline_frame: right.start_frame,
            left_source_frame: seam.removed_source_range.start_frame,
            right_source_frame: seam.removed_source_range.end_frame,
            recoverable_source_start_frame: seam.recoverable_source_range.start_frame,
            recoverable_source_end_frame: seam.recoverable_source_range.end_frame,
            restore_speed: speed,
        });
        built.restore_candidates.committed_record_verified = true;
        built.restore_candidates.candidates.push(candidate);
        added_joins = true;
    }
    if added_joins {
        let timeline_digest = compute_timeline_digest_local(&built.snapshot, &built.timing)?;
        built.binding.timeline_digest = timeline_digest;
        built.binding.fingerprint = compute_binding_fingerprint_local(&built.binding)?;
        built.document.binding_fingerprint = built.binding.fingerprint.clone();
        built.document.checksum = compute_document_checksum_local(&built.document)?;
    }
    let _ = &mut built;
    let document = built.document.clone();
    let snapshot = built.snapshot.clone();
    let timing = built.timing.clone();
    let asset_map = built.asset_map.clone();
    let binding = built.binding.clone();
    // Use the existing public registration path so all C02 validation and
    // sidecar safety checks remain authoritative.
    let mut probe = built.clone();
    probe.document = document;
    probe.snapshot = snapshot;
    probe.timing = timing;
    probe.asset_map = asset_map;
    probe.binding = binding;
    register_built_speech_index(workspace, probe.clone())?;
    Ok(probe)
}

// ---------------------------------------------------------------------------
// Projection verification report (post-execution evidence)
// ---------------------------------------------------------------------------

fn project_point_local(
    parent_frame: i64,
    spans: &[(SpeechFrameRange, SpeechFrameRange)],
) -> Option<i64> {
    for (parent, result) in spans {
        if parent.start_frame <= parent_frame && parent_frame < parent.end_frame {
            let b_len = parent.len();
            let a_len = result.len();
            if b_len <= 0 || a_len <= 0 {
                continue;
            }
            let offset = parent_frame - parent.start_frame;
            let mapped = map_span_offset_local(offset, b_len, a_len)?
                .min(a_len - 1)
                .max(0);
            return result.start_frame.checked_add(mapped);
        }
    }
    None
}

fn project_cue_ms_local(
    at_ms: u32,
    spans: &[(SpeechFrameRange, SpeechFrameRange)],
    rate: Rate,
) -> Option<u32> {
    let parent_frame = cue_ms_frame(rate, at_ms)?;
    let parent_ms = frames_to_ms(parent_frame, rate)?;
    let remainder = at_ms.checked_sub(parent_ms)?;
    let result_frame = project_point_local(parent_frame, spans)?;
    let base = frames_to_ms(result_frame, rate)?;
    let next = frames_to_ms(result_frame.checked_add(1)?, rate)?;
    let upper = next.checked_sub(1)?;
    Some(base.checked_add(remainder)?.min(upper))
}

fn follow_music_insertion_local(
    mix: &crate::audio::Mix,
    spans: &[(SpeechFrameRange, SpeechFrameRange)],
    rate: Rate,
) -> crate::audio::Mix {
    let mut next = mix.clone();
    next.cues.retain_mut(|cue| {
        if cue_role_is_effect(cue) {
            return true;
        }
        match project_cue_ms_local(cue.at_ms, spans, rate) {
            Some(ms) => {
                cue.at_ms = ms;
                true
            }
            None => false,
        }
    });
    next
}

fn placeholder_uuid(counter: &mut u128, parent_ids: &HashSet<Uuid>) -> Uuid {
    loop {
        *counter += 1;
        let id = Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0000u128 + *counter);
        if !parent_ids.contains(&id) {
            return id;
        }
    }
}

struct ExpectedClipDesc {
    parent_index: Option<usize>,
    fixed_id: Option<Uuid>,
    clip: crate::project::Clip,
}

struct ExpectedProjection {
    clips: Vec<ExpectedClipDesc>,
    spans: Vec<(SpeechFrameRange, SpeechFrameRange)>,
    splits: Vec<(Uuid, Uuid)>,
    total_frames: i64,
    inserted_count: usize,
    modified_parents: HashMap<usize, Vec<NaturalExpectedRemoval>>,
}

fn expectation_from_records(
    workspace: &Workspace,
    project: &Project,
    child: &Revision,
) -> Result<NaturalProjectionExpectation, SpeechApplicationError> {
    let mut expectation = NaturalProjectionExpectation::default();
    if let Some(record) = load_natural_execution_record(workspace, child.id)?
        && record.kind == NaturalExecutionKind::PauseTrim
        && let (Some(timeline), Some(source), Some(seam)) = (
            record.removed_timeline_range,
            record.removed_source_range,
            record.pause_seam.as_ref(),
        )
    {
        expectation.expected_removals.push(NaturalExpectedRemoval {
            parent_clip_uuid: seam.parent_clip_uuid,
            source_range: source,
            timeline_range: timeline,
        });
    }
    if let Some(record) = super::load_revision_speech_records(workspace, child.id)? {
        let parent_revision = child
            .parent
            .and_then(|parent_id| project.revision(parent_id).ok());
        for seam in &record.seam_records {
            if seam.reason != SpeechSeamReason::RemoveWords {
                continue;
            }
            let Some(parent) = parent_revision else {
                continue;
            };
            if let Some(parent_clip) = parent.clips.iter().find(|clip| {
                clip.start_frame <= seam.removed_timeline_range.start_frame
                    && seam.removed_timeline_range.end_frame
                        <= clip.start_frame + clip.duration()
            }) {
                expectation.expected_removals.push(NaturalExpectedRemoval {
                    parent_clip_uuid: parent_clip.id,
                    source_range: seam.removed_source_range,
                    timeline_range: seam.removed_timeline_range,
                });
            }
        }
        for join in &record.join_records {
            if join.reason != SpeechSeamReason::RestorePause {
                continue;
            }
            let asset_id = record
                .asset_map
                .get(&join.left_source)
                .copied()
                .or_else(|| join.left_source.parse::<Uuid>().ok());
            if let Some(asset_id) = asset_id {
                expectation
                    .expected_insertions
                    .push(NaturalExpectedInsertion {
                        asset_id,
                        source_range: join.restored_source_range,
                        timeline_frame: join.timeline_insert_frame,
                        parent_timeline_frame: join.parent_timeline_frame,
                        speed: join.restore_speed,
                    });
            }
        }
    }
    expectation
        .expected_removals
        .sort_by_key(|removal| {
            (
                removal.parent_clip_uuid,
                removal.timeline_range.start_frame,
                removal.timeline_range.end_frame,
            )
        });
    expectation.expected_removals.dedup_by(|left, right| {
        left.parent_clip_uuid == right.parent_clip_uuid
            && left.timeline_range == right.timeline_range
            && left.source_range == right.source_range
    });
    expectation
        .expected_insertions
        .sort_by_key(|insertion| {
            (
                insertion.parent_timeline_frame,
                insertion.timeline_frame,
                insertion.asset_id,
            )
        });
    Ok(expectation)
}

fn expected_clip_duration(source_frames: i64, speed: f32) -> Option<i64> {
    checked_round(source_frames as f64 / f64::from(speed)).map(|value| value.max(1))
}

fn build_expected_projection(
    project: &Project,
    parent: &Revision,
    expectation: &NaturalProjectionExpectation,
) -> Result<ExpectedProjection, String> {
    let parent_ids: HashSet<Uuid> = parent.clips.iter().map(|clip| clip.id).collect();
    let mut removals_by_parent: HashMap<Uuid, Vec<NaturalExpectedRemoval>> = HashMap::new();
    for removal in &expectation.expected_removals {
        let parent_clip = parent
            .clips
            .iter()
            .find(|clip| clip.id == removal.parent_clip_uuid)
            .ok_or_else(|| {
                format!(
                    "预期移除引用不存在的父片段 {}",
                    removal.parent_clip_uuid
                )
            })?;
        if removal.timeline_range.is_empty() || removal.source_range.is_empty() {
            return Err(format!(
                "预期移除了零时长/空区间（片段 {} timeline {:?} source {:?}）",
                parent_clip.id, removal.timeline_range, removal.source_range
            ));
        }
        let clip_end = parent_clip.start_frame + parent_clip.duration();
        if removal.timeline_range.start_frame < parent_clip.start_frame
            || removal.timeline_range.end_frame > clip_end
        {
            return Err(format!(
                "预期移除区间 {:?} 超出父片段 {} 时间线范围",
                removal.timeline_range, parent_clip.id
            ));
        }
        let mapped_start = checked_round(
            (removal.timeline_range.start_frame - parent_clip.start_frame) as f64
                * f64::from(parent_clip.speed),
        )
        .and_then(|offset| parent_clip.in_frame.checked_add(offset))
        .ok_or_else(|| format!("预期移除起点源映射溢出 {}", parent_clip.id))?;
        let mapped_end = checked_round(
            (removal.timeline_range.end_frame - parent_clip.start_frame) as f64
                * f64::from(parent_clip.speed),
        )
        .and_then(|offset| parent_clip.in_frame.checked_add(offset))
        .ok_or_else(|| format!("预期移除终点源映射溢出 {}", parent_clip.id))?;
        let mapped = SpeechFrameRange::new(mapped_start, mapped_end);
        if mapped != removal.source_range || mapped.is_empty() {
            return Err(format!(
                "预期移除源区间 {:?} 与父片段 {} 速度 {} 时间线 {:?} 映射结果 {:?} 不一致",
                removal.source_range,
                parent_clip.id,
                parent_clip.speed,
                removal.timeline_range,
                mapped
            ));
        }
        removals_by_parent
            .entry(parent_clip.id)
            .or_default()
            .push(removal.clone());
    }
    for removals in removals_by_parent.values_mut() {
        removals.sort_by_key(|removal| {
            (
                removal.timeline_range.start_frame,
                removal.timeline_range.end_frame,
            )
        });
    }
    // Validate insertions against parent geometry and complete clip attributes.
    for insertion in &expectation.expected_insertions {
        if insertion.source_range.is_empty() {
            return Err("预期插入源区间为空".to_string());
        }
        if !insertion.speed.is_finite()
            || !(MIN_SPEED..=MAX_SPEED).contains(&insertion.speed)
        {
            return Err(format!("预期插入速度无效 {}", insertion.speed));
        }
        if project.asset(insertion.asset_id).is_err() {
            return Err(format!(
                "预期插入素材 {} 不在项目中",
                insertion.asset_id
            ));
        }
        let pair = parent
            .clips
            .windows(2)
            .find(|pair| {
                let left = &pair[0];
                let right = &pair[1];
                left.start_frame + left.duration() == insertion.parent_timeline_frame
                    && right.start_frame == insertion.parent_timeline_frame
                    && left.asset_id == insertion.asset_id
                    && right.asset_id == insertion.asset_id
                    && left.out_frame == insertion.source_range.start_frame
                    && right.in_frame == insertion.source_range.end_frame
            })
            .ok_or_else(|| {
                format!(
                    "预期插入 {:?}@{} 无法匹配父版本相邻片段边界",
                    insertion.source_range, insertion.parent_timeline_frame
                )
            })?;
        let left = &pair[0];
        let right = &pair[1];
        let attrs_equal = left.scale == right.scale
            && left.focus_x == right.focus_x
            && left.focus_y == right.focus_y
            && left.gain_db == right.gain_db
            && left.transition_in == right.transition_in
            && left.speed == right.speed;
        if !attrs_equal {
            return Err(format!(
                "预期插入左右父片段属性不一致（片段 {} / {}）",
                left.id, right.id
            ));
        }
        if (left.speed - insertion.speed).abs() > 1e-6 {
            return Err(format!(
                "预期插入速度 {} 与父片段速度 {} 不一致",
                insertion.speed, left.speed
            ));
        }
    }

    let mut cursor = 0i64;
    let mut counter = 0u128;
    let mut clips: Vec<ExpectedClipDesc> = Vec::new();
    let mut spans: Vec<(SpeechFrameRange, SpeechFrameRange)> = Vec::new();
    let mut splits: Vec<(Uuid, Uuid)> = Vec::new();
    let mut used_insertions: HashSet<usize> = HashSet::new();
    let mut modified_parents: HashMap<usize, Vec<NaturalExpectedRemoval>> = HashMap::new();

    for (parent_index, parent_clip) in parent.clips.iter().enumerate() {
        let removals = removals_by_parent
            .get(&parent_clip.id)
            .cloned()
            .unwrap_or_default();
        if !removals.is_empty() {
            modified_parents.insert(parent_index, removals.clone());
        }
        let parent_end = parent_clip.start_frame + parent_clip.duration();
        let mut intervals: Vec<(i64, i64)> = Vec::new();
        let mut position = parent_clip.start_frame;
        for removal in &removals {
            if removal.timeline_range.start_frame < position
                || removal.timeline_range.end_frame > parent_end
            {
                return Err(format!(
                    "预期移除区间在父片段 {} 内重叠或越界",
                    parent_clip.id
                ));
            }
            if removal.timeline_range.start_frame > position {
                intervals.push((position, removal.timeline_range.start_frame));
            }
            position = removal.timeline_range.end_frame;
        }
        if position < parent_end {
            intervals.push((position, parent_end));
        }
        if intervals.is_empty() {
            return Err(format!("预期移除覆盖整个父片段 {}", parent_clip.id));
        }
        for (piece_index, (timeline_start, timeline_end)) in intervals.iter().enumerate() {
            let source_start = checked_round(
                (*timeline_start - parent_clip.start_frame) as f64
                    * f64::from(parent_clip.speed),
            )
            .and_then(|offset| parent_clip.in_frame.checked_add(offset))
            .ok_or_else(|| format!("父片段 {} 分片源起点溢出", parent_clip.id))?;
            let source_end = checked_round(
                (*timeline_end - parent_clip.start_frame) as f64
                    * f64::from(parent_clip.speed),
            )
            .and_then(|offset| parent_clip.in_frame.checked_add(offset))
            .ok_or_else(|| format!("父片段 {} 分片源终点溢出", parent_clip.id))?;
            if source_end <= source_start
                || source_start < parent_clip.in_frame
                || source_end > parent_clip.out_frame
            {
                return Err(format!(
                    "父片段 {} 分片源区间 [{}, {}) 无效",
                    parent_clip.id, source_start, source_end
                ));
            }
            let duration = expected_clip_duration(source_end - source_start, parent_clip.speed)
                .ok_or_else(|| format!("父片段 {} 分片时长溢出", parent_clip.id))?;
            let (id, fixed_id) = if piece_index == 0 {
                (parent_clip.id, Some(parent_clip.id))
            } else {
                let id = placeholder_uuid(&mut counter, &parent_ids);
                splits.push((parent_clip.id, id));
                (id, None)
            };
            let expected_clip = crate::project::Clip {
                id,
                asset_id: parent_clip.asset_id,
                in_frame: source_start,
                out_frame: source_end,
                start_frame: cursor,
                scale: parent_clip.scale,
                focus_x: parent_clip.focus_x,
                focus_y: parent_clip.focus_y,
                speed: parent_clip.speed,
                gain_db: parent_clip.gain_db,
                transition_in: if *timeline_start == parent_clip.start_frame {
                    parent_clip.transition_in.clone()
                } else {
                    None
                },
            };
            clips.push(ExpectedClipDesc {
                parent_index: Some(parent_index),
                fixed_id,
                clip: expected_clip,
            });
            spans.push((
                SpeechFrameRange::new(*timeline_start, *timeline_end),
                SpeechFrameRange::new(cursor, cursor + duration),
            ));
            cursor += duration;
        }
        let mut insertion_indices: Vec<usize> = expectation
            .expected_insertions
            .iter()
            .enumerate()
            .filter(|(_, insertion)| insertion.parent_timeline_frame == parent_end)
            .map(|(index, _)| index)
            .collect();
        insertion_indices.sort_by_key(|&index| {
            (
                expectation.expected_insertions[index].timeline_frame,
                index,
            )
        });
        for insertion_index in insertion_indices {
            if !used_insertions.insert(insertion_index) {
                return Err("预期插入重复消费".to_string());
            }
            let insertion = &expectation.expected_insertions[insertion_index];
            let right = parent.clips.get(parent_index + 1).ok_or_else(|| {
                format!(
                    "预期插入 {:?}@{} 后缺少右父片段",
                    insertion.source_range, insertion.parent_timeline_frame
                )
            })?;
            if right.start_frame != parent_end
                || parent_clip.asset_id != insertion.asset_id
                || right.asset_id != insertion.asset_id
                || parent_clip.out_frame != insertion.source_range.start_frame
                || right.in_frame != insertion.source_range.end_frame
            {
                return Err(format!(
                    "预期插入 {:?} 未精确衔接父片段 {} / {}",
                    insertion.source_range, parent_clip.id, right.id
                ));
            }
            if cursor != insertion.timeline_frame {
                return Err(format!(
                    "预期插入时间线帧 {} 与投影游标 {} 不一致",
                    insertion.timeline_frame, cursor
                ));
            }
            let duration = expected_clip_duration(
                insertion.source_range.len(),
                insertion.speed,
            )
            .ok_or_else(|| "预期插入时长溢出".to_string())?;
            let id = placeholder_uuid(&mut counter, &parent_ids);
            let expected_clip = crate::project::Clip {
                id,
                asset_id: insertion.asset_id,
                in_frame: insertion.source_range.start_frame,
                out_frame: insertion.source_range.end_frame,
                start_frame: cursor,
                scale: parent_clip.scale,
                focus_x: parent_clip.focus_x,
                focus_y: parent_clip.focus_y,
                speed: insertion.speed,
                gain_db: parent_clip.gain_db,
                transition_in: parent_clip.transition_in.clone(),
            };
            clips.push(ExpectedClipDesc {
                parent_index: None,
                fixed_id: None,
                clip: expected_clip,
            });
            cursor += duration;
        }
    }
    if used_insertions.len() != expectation.expected_insertions.len() {
        return Err("部分预期插入未落在父片段边界".to_string());
    }
    Ok(ExpectedProjection {
        clips,
        spans,
        splits,
        total_frames: cursor,
        inserted_count: expectation.expected_insertions.len(),
        modified_parents,
    })
}

fn json_diff_fields(
    left: &serde_json::Value,
    right: &serde_json::Value,
    path: &str,
    out: &mut Vec<String>,
) {
    use serde_json::Value;
    match (left, right) {
        (Value::Object(left_map), Value::Object(right_map)) => {
            let mut keys: Vec<&String> = left_map.keys().chain(right_map.keys()).collect();
            keys.sort();
            keys.dedup();
            for key in keys {
                let next_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match (left_map.get(key), right_map.get(key)) {
                    (Some(left_value), Some(right_value)) => {
                        json_diff_fields(left_value, right_value, &next_path, out)
                    }
                    (Some(left_value), None) => {
                        out.push(format!("{next_path}: 缺失（前值 {left_value}）"))
                    }
                    (None, Some(right_value)) => {
                        out.push(format!("{next_path}: 新增（后值 {right_value}）"))
                    }
                    (None, None) => {}
                }
            }
        }
        (Value::Array(left_items), Value::Array(right_items)) => {
            if left_items.len() != right_items.len() {
                out.push(format!(
                    "{path}.length: {} -> {}",
                    left_items.len(),
                    right_items.len()
                ));
            }
            for (index, (left_value, right_value)) in
                left_items.iter().zip(right_items.iter()).enumerate()
            {
                json_diff_fields(left_value, right_value, &format!("{path}[{index}]"), out);
            }
        }
        _ => {
            if left != right {
                out.push(format!("{path}: {left} -> {right}"));
            }
        }
    }
}

fn object_diff_detail<T: Serialize>(label: &str, expected: &T, actual: &T) -> String {
    let left = serde_json::to_value(expected).unwrap_or(serde_json::Value::Null);
    let right = serde_json::to_value(actual).unwrap_or(serde_json::Value::Null);
    let mut fields = Vec::new();
    json_diff_fields(&left, &right, "", &mut fields);
    if fields.is_empty() {
        format!("{label} 结构不相等（含未列/未来字段）")
    } else {
        format!("{label}: {}", fields.join("; "))
    }
}

fn compare_full_object<T: PartialEq + Serialize>(
    expected: &T,
    actual: &T,
    label: &str,
    warnings: &mut Vec<String>,
    safe: &mut bool,
) -> bool {
    if expected == actual {
        return true;
    }
    *safe = false;
    warnings.push(object_diff_detail(label, expected, actual));
    false
}

fn expected_overlay_projection(
    project: &Project,
    overlay: &crate::project::Overlay,
    spans: &[(SpeechFrameRange, SpeechFrameRange)],
    total_frames: i64,
    bridge_insertions: bool,
) -> Option<crate::project::Overlay> {
    let (start, end, front_trim) =
        project_interval_local(overlay.start_frame, overlay.end_frame, spans, total_frames, bridge_insertions)?;
    let mut next = overlay.clone();
    next.start_frame = start;
    next.end_frame = end;
    if front_trim > 0
        && let crate::project::OverlaySource::Asset { in_frame, .. } = &mut next.source
    {
        *in_frame = in_frame.saturating_add(
            checked_round(front_trim as f64 * f64::from(next.speed)).unwrap_or(0),
        );
    }
    if let crate::project::OverlaySource::Asset { id, in_frame } = next.source
        && let Ok(asset) = project.asset(id)
    {
        let available = (asset.frames - in_frame).max(0);
        let max_timeline = (available as f64 / f64::from(next.speed)).floor() as i64;
        if max_timeline <= 0 {
            return None;
        }
        next.end_frame = next.end_frame.min(next.start_frame + max_timeline);
    }
    if next.end_frame <= next.start_frame {
        return None;
    }
    next.fade_frames = next
        .fade_frames
        .min((next.end_frame - next.start_frame) / 2);
    Some(next)
}

pub fn verify_natural_projection(
    workspace: &Workspace,
    parent_revision_id: Uuid,
    child_revision_id: Uuid,
) -> Result<NaturalProjectionReport, SpeechApplicationError> {
    let project = read_workspace_project(workspace)?;
    let child = load_project_revision(&project, child_revision_id)?;
    let expectation = expectation_from_records(workspace, &project, child)?;
    verify_natural_projection_with_expectation(
        workspace,
        parent_revision_id,
        child_revision_id,
        &expectation,
    )
}

/// Verify a child revision against an explicit expectation. Objects are
/// compared as complete serialized/model structures (all fields, including
/// future fields via JSON diff) so unexpected changes cannot hide behind
/// partially checked attributes.
pub fn verify_natural_projection_with_expectation(
    workspace: &Workspace,
    parent_revision_id: Uuid,
    child_revision_id: Uuid,
    expectation: &NaturalProjectionExpectation,
) -> Result<NaturalProjectionReport, SpeechApplicationError> {
    let project = read_workspace_project(workspace)?;
    let parent = load_project_revision(&project, parent_revision_id)?;
    let child = load_project_revision(&project, child_revision_id)?;
    let rate = child.rate;
    let mut warnings: Vec<String> = Vec::new();
    let expected = match build_expected_projection(&project, parent, expectation) {
        Ok(expected) => expected,
        Err(issue) => {
            warnings.push(format!("预期投影/编辑声明无效：{issue}"));
            let mut unedited_clips = Vec::new();
            for parent_clip in &parent.clips {
                let child_clip = child.clips.iter().find(|clip| clip.id == parent_clip.id);
                unedited_clips.push(NaturalProjectionItem {
                    kind: "clip".to_string(),
                    id: parent_clip.id.to_string(),
                    parent_range: Some(SpeechFrameRange::new(
                        parent_clip.start_frame,
                        parent_clip.start_frame + parent_clip.duration(),
                    )),
                    child_range: child_clip.map(|clip| {
                        SpeechFrameRange::new(clip.start_frame, clip.start_frame + clip.duration())
                    }),
                    parent_text: None,
                    child_text: None,
                    preserved: false,
                    detail: "预期投影无效，无法证明安全".to_string(),
                });
            }
            return Ok(NaturalProjectionReport {
                parent_revision_id,
                child_revision_id,
                parent_frames: parent.frames,
                child_frames: child.frames,
                frame_delta: child.frames - parent.frames,
                unedited_clips,
                captions: Vec::new(),
                overlays: Vec::new(),
                audio_cues: Vec::new(),
                manual_captions: Vec::new(),
                locks_preserved: false,
                safe: false,
                warnings,
            });
        }
    };

    let mut clips_safe = true;
    if child.clips.len() != expected.clips.len() {
        clips_safe = false;
        warnings.push(format!(
            "片段数量不符：期望 {} 个（含 {} 个插入/切分），实际 {} 个；期望片段=[{}] 实际片段=[{}]",
            expected.clips.len(),
            expected.inserted_count,
            child.clips.len(),
            expected
                .clips
                .iter()
                .map(|item| format!("{}:[{}, {})", item.clip.id, item.clip.in_frame, item.clip.out_frame))
                .collect::<Vec<_>>()
                .join(", "),
            child
                .clips
                .iter()
                .map(|clip| format!("{}:[{}, {})@{}", clip.id, clip.in_frame, clip.out_frame, clip.start_frame))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let mut child_ids = HashSet::new();
    for (index, actual) in child.clips.iter().enumerate() {
        if !child_ids.insert(actual.id) {
            clips_safe = false;
            warnings.push(format!("子版本出现重复片段 ID {}（下标 {index}）", actual.id));
        }
    }
    let mut matched_child: Vec<Option<usize>> = vec![None; expected.clips.len()];
    let mut used_children: HashSet<usize> = HashSet::new();
    for (expected_index, expected_desc) in expected.clips.iter().enumerate() {
        let label_for = |actual_id: Uuid| -> String {
            match expected_desc.parent_index {
                Some(pi) if expected.modified_parents.contains_key(&pi) => format!(
                    "目标片段 {} 投影/属性/速度/时间线不符",
                    parent.clips[pi].id
                ),
                Some(pi) => format!(
                    "未编辑片段 {} 投影/属性/速度/时间线不符",
                    parent.clips[pi].id
                ),
                None => format!(
                    "恢复插入片段 {actual_id} 投影/属性/速度/时间线不符"
                ),
            }
        };
        if let Some(fixed_id) = expected_desc.fixed_id {
            let Some(actual_index) = child.clips.iter().position(|clip| clip.id == fixed_id) else {
                clips_safe = false;
                warnings.push(format!(
                    "片段 ID/身份不符：子版本缺少期望片段 {}（源 [{}, {})@{} speed {}）",
                    fixed_id,
                    expected_desc.clip.in_frame,
                    expected_desc.clip.out_frame,
                    expected_desc.clip.start_frame,
                    expected_desc.clip.speed
                ));
                continue;
            };
            if !used_children.insert(actual_index) {
                clips_safe = false;
                warnings.push(format!("子片段 {} 被重复匹配", fixed_id));
                continue;
            }
            matched_child[expected_index] = Some(actual_index);
            let actual = &child.clips[actual_index];
            if actual != &expected_desc.clip {
                clips_safe = false;
                warnings.push(object_diff_detail(
                    &label_for(actual.id),
                    &expected_desc.clip,
                    actual,
                ));
            }
        } else {
            let mut candidates: Vec<usize> = child
                .clips
                .iter()
                .enumerate()
                .filter(|(index, clip)| {
                    !used_children.contains(index)
                        && !parent.clips.iter().any(|parent_clip| parent_clip.id == clip.id)
                        && clip.asset_id == expected_desc.clip.asset_id
                        && clip.in_frame == expected_desc.clip.in_frame
                        && clip.out_frame == expected_desc.clip.out_frame
                        && clip.start_frame == expected_desc.clip.start_frame
                })
                .map(|(index, _)| index)
                .collect();
            candidates.sort_unstable();
            match candidates.len() {
                0 => {
                    clips_safe = false;
                    let what = if expected_desc.parent_index.is_some() {
                        "期望的切分片段"
                    } else {
                        "期望的恢复插入片段"
                    };
                    warnings.push(format!(
                        "子版本缺少{what}（资产 {} 源 [{}, {})@时间线 {}）",
                        expected_desc.clip.asset_id,
                        expected_desc.clip.in_frame,
                        expected_desc.clip.out_frame,
                        expected_desc.clip.start_frame
                    ));
                }
                1 => {
                    let actual_index = candidates[0];
                    used_children.insert(actual_index);
                    matched_child[expected_index] = Some(actual_index);
                    let actual = &child.clips[actual_index];
                    let mut expected_with_id = expected_desc.clip.clone();
                    expected_with_id.id = actual.id;
                    if actual != &expected_with_id {
                        clips_safe = false;
                        warnings.push(object_diff_detail(
                            &label_for(actual.id),
                            &expected_with_id,
                            actual,
                        ));
                    }
                }
                _ => {
                    clips_safe = false;
                    warnings.push(format!(
                        "期望的切分/插入片段匹配到多个相同几何子片段 {:?}（资产 {} 源 [{}, {})@{}）",
                        candidates
                            .iter()
                            .map(|&index| child.clips[index].id)
                            .collect::<Vec<_>>(),
                        expected_desc.clip.asset_id,
                        expected_desc.clip.in_frame,
                        expected_desc.clip.out_frame,
                        expected_desc.clip.start_frame
                    ));
                }
            }
        }
    }
    // Check relative order of matched expected clips (no reorder).
    let mut previous_child_index: Option<usize> = None;
    for (expected_index, position) in matched_child.iter().enumerate() {
        let Some(child_index) = position else { continue };
        if previous_child_index.is_some_and(|previous| *child_index < previous) {
            clips_safe = false;
            warnings.push(format!(
                "片段顺序/重排不符：期望片段 {}（子片段 {}）出现在前序片段之前",
                expected_index, child.clips[*child_index].id
            ));
        }
        previous_child_index = Some(*child_index);
    }
    for (index, extra) in child.clips.iter().enumerate() {
        if !used_children.contains(&index) {
            clips_safe = false;
            warnings.push(format!(
                "出现非预期新增/额外切分片段 {} 源 [{}, {})@{} speed {} scale {} focus ({}, {}) gain {}",
                extra.id,
                extra.in_frame,
                extra.out_frame,
                extra.start_frame,
                extra.speed,
                extra.scale,
                extra.focus_x,
                extra.focus_y,
                extra.gain_db
            ));
        }
    }
    if child.frames != expected.total_frames {
        clips_safe = false;
        warnings.push(format!(
            "子版本帧数不符：期望投影 {} 实际 {}",
            expected.total_frames, child.frames
        ));
    }

    // Build report clip items and detect expected vs unexpected modifications.
    let mut unedited_clips = Vec::new();
    for (pi, parent_clip) in parent.clips.iter().enumerate() {
        let expected_indices: Vec<usize> = expected
            .clips
            .iter()
            .enumerate()
            .filter(|(_, desc)| desc.parent_index == Some(pi))
            .map(|(index, _)| index)
            .collect();
        let expected_modified = expected.modified_parents.contains_key(&pi);
        let first_child_range = expected_indices
            .first()
            .and_then(|&index| matched_child[index])
            .and_then(|child_index| child.clips.get(child_index))
            .map(|clip| SpeechFrameRange::new(clip.start_frame, clip.start_frame + clip.duration()));
        let preserved = if expected_modified || expected_indices.len() != 1 {
            false
        } else {
            let expected_desc = &expected.clips[expected_indices[0]];
            matched_child[expected_indices[0]]
                .and_then(|index| child.clips.get(index))
                .is_some_and(|actual| {
                    actual.id == parent_clip.id
                        && expected_desc.fixed_id == Some(parent_clip.id)
                        && actual == &expected_desc.clip
                        && actual.start_frame == expected_desc.clip.start_frame
                })
        };
        let detail = if expected_modified {
            format!(
                "声明的目标移除：{:?}（切分 {} 片）",
                expected.modified_parents[&pi],
                expected_indices.len()
            )
        } else if expected_indices.len() > 1 {
            format!("预期存在 {} 个分片", expected_indices.len())
        } else if let Some(&index) = expected_indices.first() {
            match matched_child[index].and_then(|child_index| child.clips.get(child_index)) {
                Some(actual) if actual != &expected.clips[index].clip => format!(
                    "{}",
                    object_diff_detail("clip", &expected.clips[index].clip, actual)
                ),
                Some(actual) => format!(
                    "source [{}, {}) speed {} start {} preserved",
                    actual.in_frame, actual.out_frame, actual.speed, actual.start_frame
                ),
                None => "片段在子版本消失".to_string(),
            }
        } else {
            "片段在子版本消失".to_string()
        };
        unedited_clips.push(NaturalProjectionItem {
            kind: "clip".to_string(),
            id: parent_clip.id.to_string(),
            parent_range: Some(SpeechFrameRange::new(
                parent_clip.start_frame,
                parent_clip.start_frame + parent_clip.duration(),
            )),
            child_range: first_child_range,
            parent_text: None,
            child_text: None,
            preserved,
            detail,
        });
    }

    let bridge_insertions = expected.inserted_count > 0;
    // Captions: full struct comparison (all style/color/size/highlight/etc fields).
    let mut captions_safe = true;
    let mut captions = Vec::new();
    let parent_caption_ids: HashSet<Uuid> = parent.captions.iter().map(|caption| caption.id).collect();
    for caption in &parent.captions {
        let expected_caption = project_interval_local(
            caption.start_frame,
            caption.end_frame,
            &expected.spans,
            expected.total_frames,
            bridge_insertions,
        )
        .map(|(start, end, _)| {
            let mut next = caption.clone();
            next.start_frame = start;
            next.end_frame = end;
            next
        });
        let child_caption = child.captions.iter().find(|item| item.id == caption.id);
        let actual_range = child_caption
            .map(|item| SpeechFrameRange::new(item.start_frame, item.end_frame));
        let preserved = match (&expected_caption, child_caption) {
            (Some(expected_caption), Some(actual)) => {
                let matches = compare_full_object(
                    expected_caption,
                    actual,
                    &format!("字幕 {} 投影/属性不符", caption.id),
                    &mut warnings,
                    &mut captions_safe,
                );
                matches
            }
            (None, _) => {
                captions_safe = false;
                warnings.push(format!(
                    "字幕 {} 在预期投影中被吞没/丢弃（父 [{}, {})）",
                    caption.id, caption.start_frame, caption.end_frame
                ));
                false
            }
            (Some(_), None) => {
                captions_safe = false;
                warnings.push(format!("字幕 {} 在子版本缺失", caption.id));
                false
            }
        };
        captions.push(NaturalProjectionItem {
            kind: "caption".to_string(),
            id: caption.id.to_string(),
            parent_range: Some(SpeechFrameRange::new(caption.start_frame, caption.end_frame)),
            child_range: actual_range,
            parent_text: Some(caption.text.clone()),
            child_text: child_caption.map(|item| item.text.clone()),
            preserved,
            detail: format!(
                "expected_range={:?}",
                expected_caption
                    .as_ref()
                    .map(|item| SpeechFrameRange::new(item.start_frame, item.end_frame))
            ),
        });
    }
    for child_caption in &child.captions {
        if !parent_caption_ids.contains(&child_caption.id) {
            captions_safe = false;
            warnings.push(format!("子版本出现新增/重复字幕 {}", child_caption.id));
        }
    }
    if child.captions.len() != parent.captions.len() {
        captions_safe = false;
        warnings.push(format!(
            "字幕数量变化：父 {} -> 子 {}",
            parent.captions.len(),
            child.captions.len()
        ));
    }

    // Overlays: full struct comparison including scale/focus/opacity/source/audio.
    let mut overlays_safe = true;
    let mut overlays = Vec::new();
    let parent_overlay_ids: HashSet<Uuid> = parent.overlays.iter().map(|overlay| overlay.id).collect();
    for overlay in &parent.overlays {
        let expected_overlay = expected_overlay_projection(
            &project,
            overlay,
            &expected.spans,
            expected.total_frames,
            bridge_insertions,
        );
        let child_overlay = child.overlays.iter().find(|item| item.id == overlay.id);
        let actual_range = child_overlay
            .map(|item| SpeechFrameRange::new(item.start_frame, item.end_frame));
        let preserved = match (&expected_overlay, child_overlay) {
            (Some(expected_overlay), Some(actual)) => compare_full_object(
                expected_overlay,
                actual,
                &format!("叠画 {} 投影/属性不符", overlay.id),
                &mut warnings,
                &mut overlays_safe,
            ),
            (None, _) => {
                overlays_safe = false;
                warnings.push(format!(
                    "叠画 {} 在预期投影中被丢弃（父 [{}, {})）",
                    overlay.id, overlay.start_frame, overlay.end_frame
                ));
                false
            }
            (Some(_), None) => {
                overlays_safe = false;
                warnings.push(format!("叠画 {} 在子版本缺失", overlay.id));
                false
            }
        };
        overlays.push(NaturalProjectionItem {
            kind: "overlay".to_string(),
            id: overlay.id.to_string(),
            parent_range: Some(SpeechFrameRange::new(overlay.start_frame, overlay.end_frame)),
            child_range: actual_range,
            parent_text: None,
            child_text: None,
            preserved,
            detail: format!(
                "expected_range={:?}",
                expected_overlay
                    .as_ref()
                    .map(|item| SpeechFrameRange::new(item.start_frame, item.end_frame))
            ),
        });
    }
    for child_overlay in &child.overlays {
        if !parent_overlay_ids.contains(&child_overlay.id) {
            overlays_safe = false;
            warnings.push(format!("子版本出现新增/重复叠画 {}", child_overlay.id));
        }
    }
    if child.overlays.len() != parent.overlays.len() {
        overlays_safe = false;
        warnings.push(format!(
            "叠画数量变化：父 {} -> 子 {}",
            parent.overlays.len(),
            child.overlays.len()
        ));
    }

    // Audio cues: full Mix/Cue struct comparison (all fields including mix-level).
    let expected_clips: Vec<crate::project::Clip> =
        expected.clips.iter().map(|desc| desc.clip.clone()).collect();
    let mut base_mix = parent.mix.clone();
    if bridge_insertions {
        base_mix = follow_music_insertion_local(&base_mix, &expected.spans, rate);
    }
    let expected_mix = base_mix.follow_cut_multi(
        &parent.clips,
        &expected_clips,
        &expected.splits,
        rate,
        expected.total_frames,
    );
    let mut cues_safe = true;
    let mut audio_cues = Vec::new();
    if expected_mix != child.mix {
        cues_safe = false;
        warnings.push(object_diff_detail(
            "混音/音频 cue 投影/属性不符",
            &expected_mix,
            &child.mix,
        ));
    }
    if expected_mix.cues.len() != parent.mix.cues.len() {
        cues_safe = false;
        warnings.push(format!(
            "音频 cue 数量因预期投影变化/丢失：父 {} -> 期望 {}",
            parent.mix.cues.len(),
            expected_mix.cues.len()
        ));
    }
    if child.mix.cues.len() != expected_mix.cues.len() {
        cues_safe = false;
        warnings.push(format!(
            "音频 cue 数量不符：期望 {} -> 子 {}",
            expected_mix.cues.len(),
            child.mix.cues.len()
        ));
    }
    for (index, cue) in parent.mix.cues.iter().enumerate() {
        let expected_cue = expected_mix.cues.get(index);
        let actual_cue = child.mix.cues.get(index);
        let preserved = expected_cue.is_some_and(|expected_cue| {
            actual_cue.is_some_and(|actual_cue| actual_cue == expected_cue)
        }) && expected_mix.cues.len() == parent.mix.cues.len()
            && child.mix.cues.len() == expected_mix.cues.len();
        if !preserved && expected_cue.is_some_and(|_| actual_cue.is_some()) {
            // Object diff already emitted through Mix diff; keep item detail.
        }
        audio_cues.push(NaturalProjectionItem {
            kind: "audio_cue".to_string(),
            id: format!("cue-{index}-{}", cue.sound_id),
            parent_range: None,
            child_range: None,
            parent_text: Some(format!("{}ms", cue.at_ms)),
            child_text: actual_cue.map(|item| format!("{}ms", item.at_ms)),
            preserved,
            detail: format!(
                "expected={:?}",
                expected_cue
            ),
        });
    }

    let parent_state = protection::protection_state_for_revision(workspace, parent_revision_id)
        .map_err(|error| map_protection_error(workspace, error))?;
    let child_state = protection::protection_state_for_revision(workspace, child_revision_id)
        .map_err(|error| map_protection_error(workspace, error))?;
    let mut manual_captions = Vec::new();
    let mut manual_safe = true;
    for edit in parent_state
        .as_ref()
        .map(|state| state.manual_caption_edits.as_slice())
        .unwrap_or(&[])
    {
        let child_edit = child_state.as_ref().and_then(|state| {
            state
                .manual_caption_edits
                .iter()
                .find(|item| item.edit_id == edit.edit_id)
        });
        let child_caption = child
            .captions
            .iter()
            .find(|caption| caption.id == edit.caption_id);
        let preserved = child_edit.is_some_and(|item| {
            item.text == edit.text && item.caption_id == edit.caption_id
        }) && child_caption.is_some_and(|caption| caption.text == edit.text);
        if !preserved {
            manual_safe = false;
            warnings.push(format!("人工改字 {} 在子版本中未保留", edit.edit_id));
        }
        manual_captions.push(NaturalProjectionItem {
            kind: "manual_caption".to_string(),
            id: edit.edit_id.to_string(),
            parent_range: Some(SpeechFrameRange::new(
                edit.timeline_range.start_frame,
                edit.timeline_range.end_frame,
            )),
            child_range: child_edit.map(|item| {
                SpeechFrameRange::new(item.timeline_range.start_frame, item.timeline_range.end_frame)
            }),
            parent_text: Some(edit.text.clone()),
            child_text: child_edit.map(|item| item.text.clone()),
            preserved,
            detail: format!("人工改字字幕 {}", edit.caption_id),
        });
    }
    let parent_lock_ids: HashSet<Uuid> = parent_state
        .as_ref()
        .map(|state| state.locks.iter().map(|lock| lock.lock_id).collect())
        .unwrap_or_default();
    let child_lock_ids: HashSet<Uuid> = child_state
        .as_ref()
        .map(|state| state.locks.iter().map(|lock| lock.lock_id).collect())
        .unwrap_or_default();
    let locks_preserved = parent_lock_ids.is_subset(&child_lock_ids);
    if !locks_preserved {
        warnings.push("父版本保护锁未完整保留到子版本".to_string());
    }
    let safe = clips_safe
        && captions_safe
        && overlays_safe
        && cues_safe
        && manual_safe
        && locks_preserved
        && warnings.is_empty();
    Ok(NaturalProjectionReport {
        parent_revision_id,
        child_revision_id,
        parent_frames: parent.frames,
        child_frames: child.frames,
        frame_delta: child.frames - parent.frames,
        unedited_clips,
        captions,
        overlays,
        audio_cues,
        manual_captions,
        locks_preserved,
        safe,
        warnings,
    })
}

/// List committed natural pause restore candidates visible in a revision chain
/// (execution records only; pure read helper for C05/C06 tooling).
pub fn list_natural_pause_records(
    workspace: &Workspace,
    revision_id: Uuid,
) -> Result<Vec<NaturalExecutionRecord>, SpeechApplicationError> {
    let project = read_workspace_project(workspace)?;
    collect_natural_pause_records_for_revision(workspace, &project, revision_id)
}

/// Re-exported strict v1 semantic conversion helper for downstream clients:
/// builds the typed strict `remove_words` request from an analysis record and
/// candidate IDs without executing.
pub fn natural_remove_words_request(
    analysis: &NaturalAnalysisRecord,
    candidate_ids: &[String],
    request_id: &str,
) -> Result<SpeechEditRequest, SpeechApplicationError> {
    if analysis.planning_only || analysis.mode != SpeechRhythmMode::Natural {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "mode",
            "策略仅做纯规划，不能转换执行请求",
        )
        .with_context(json!({"reason": "planning_only_mode", "mode": analysis.mode.as_str()})));
    }
    session::validate_request_id(request_id)
        .map_err(|error| super::from_commit_error(error, std::path::Path::new("")))?;
    let project_id = analysis.project_id;
    let mut edits = Vec::new();
    for candidate_id in candidate_ids {
        let Some(candidate) = analysis
            .adopted_word_candidates
            .iter()
            .find(|item| item.candidate_id == *candidate_id)
        else {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidRequest,
                "candidate_ids",
                format!("分析记录没有采用词候选 {candidate_id}"),
            )
            .with_context(json!({"reason": "candidate_not_found", "candidate_id": candidate_id})));
        };
        edits.push(SpeechEdit::RemoveWords {
            clip: candidate.clip_id.clone(),
            first: candidate.first_word_id.clone(),
            last_inclusive: candidate.last_word_id.clone(),
        });
    }
    if edits.is_empty() {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "candidate_ids",
            "至少需要一个候选 ID",
        )
        .with_context(json!({"reason": "empty_candidate_ids"})));
    }
    Ok(SpeechEditRequest {
        schema: SPEECH_EDIT_SCHEMA_V1.to_string(),
        project_id: project_id.to_string(),
        expected_revision: analysis.revision_id.to_string(),
        index_snapshot: analysis.snapshot_id.clone(),
        request_id: request_id.to_string(),
        edits,
    })
}

// Keep the natural request schema constant referenced for downstream.
pub const NATURAL_REMOVE_WORDS_SCHEMA_V1: &str = NATURAL_REMOVE_WORDS_SCHEMA;
