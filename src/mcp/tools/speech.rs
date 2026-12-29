//! C06: restricted MCP speech workflow (K5 mapping).
//!
//! Seven top-level MCP tools stay unchanged. Read-only speech queries
//! (`speech_index`, `speech_candidates`, `speech_review`, `speech_audition`,
//! `speech_preview_retry`) and side-effecting speech actions
//! (`speech_index_build`, `speech_analyze`, `apply_pause_candidate`) are
//! restricted `project_task` actions. Strict `cutline.speech.v1` writes are
//! routed through `project_task action="apply_edit"` after the schema split
//! and are committed by the existing speech application layer/T07 ledger.
//!
//! This module contains only MCP orchestration, bounded response shaping and
//! error projection. Business validation, compilation, natural analysis,
//! protection checks and single-commit transactions remain in
//! `crate::application::speech*` and `crate::review`.

use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::*;
use crate::{
    application::{
        edit::{
            EditApplicationContent, EditApplicationOutcome, EditCommitCredential, ProofMode,
        },
        speech::{
            self as speech_app,
            index::{
                self as speech_index, SpeechIndexBuildRequest, SpeechIndexDocument,
                SpeechIndexPageRequest,
            },
            natural::{
                self as natural, NaturalAnalysisRequest, NaturalAnalysisRecord,
            },
            SpeechApplicationError, SpeechApplicationErrorCode, SpeechSubmitOutcome,
        },
    },
    audio::windows::{
        AnalysisWindow, EventKind, SourceSpan, WindowPlanRequest, WindowWord,
        WindowedTranscriptInput, AUDIO_WINDOWS_SCHEMA_VERSION, plan_windows,
    },
    project::{PreviewError, PreviewState, Project, Revision},
    review::{
        self as review_service, audition::SeamAuditionSideLabel, SeamAudioInput,
        SeamPriorReviewInput, SeamReviewOptions,
    },
    speech::{
        self as speech_ir, SpeechEditRequest, SpeechFrameRange, SpeechPauseContext,
        SpeechProtectedRange, SpeechRecordingDemoRange, SpeechRhythmMode,
        SpeechRhythmPolicy, SpeechSpeakerProfile,
    },
    store::Workspace,
    time::Rate,
};

const MAX_SPEECH_INDEX_PAGE_LIMIT: usize = 50;
const DEFAULT_SPEECH_INDEX_PAGE_LIMIT: usize = 10;
const MAX_SPEECH_CANDIDATE_PAGE_LIMIT: usize = 100;
const DEFAULT_SPEECH_CANDIDATE_PAGE_LIMIT: usize = 20;
const MAX_INLINE_ADOPTED_CANDIDATES: usize = 32;
const MAX_INLINE_EVIDENCE_GAPS: usize = 64;
const MAX_INLINE_GAPS: usize = 32;
const MAX_AUDIO_WINDOW_MS: u32 = 600_000;
const AUTO_WINDOW_MS: u32 = 60_000;
const AUTO_WINDOW_OVERLAP_MS: u32 = 2_000;
/// Deterministic local acoustic-silence event confidence used only for
/// automatically generated overlap windows from `audio::analyze` quiet ranges.
/// This is not an ASR model confidence and is not a human listening result.
const LOCAL_ACOUSTIC_PAUSE_CONFIDENCE: f32 = 0.95;

fn default_index_limit() -> usize {
    DEFAULT_SPEECH_INDEX_PAGE_LIMIT
}

fn default_candidate_limit() -> usize {
    DEFAULT_SPEECH_CANDIDATE_PAGE_LIMIT
}

fn default_review_limit() -> usize {
    review_service::REVIEW_PAGE_DEFAULT_LIMIT
}

fn default_true() -> bool {
    true
}

fn invalid_input(action: &str, detail: &str) -> RpcError {
    let _ = detail;
    super::rpc_invalid_params(format!("{action} 的 input 参数无效"))
}

fn parse_typed<T: for<'de> Deserialize<'de>>(input: &Value, action: &str) -> Result<T, RpcError> {
    if !input.is_object() {
        return Err(super::rpc_invalid_params(format!("{action} 需要 input 对象")));
    }
    serde_json::from_value(input.clone())
        .map_err(|_| super::rpc_invalid_params(format!("{action} 的 input 参数无效")))
}

fn parse_nested<T: for<'de> Deserialize<'de>>(value: Option<&Value>, action: &str) -> Result<Option<T>, RpcError> {
    match value {
        None => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|_| invalid_input(action, "nested field")),
    }
}

fn is_safe_identifier(raw: &str, max_bytes: usize) -> bool {
    !raw.is_empty()
        && raw.len() <= max_bytes
        && raw.trim() == raw
        && !raw.chars().any(char::is_control)
}

fn validate_optional_project_id(raw: Option<&str>, field: &str) -> Result<Option<Uuid>, RpcError> {
    match raw {
        None => Ok(None),
        Some(raw) => Ok(Some(super::parse_uuid_arg(raw, field)?)),
    }
}

fn validate_fixed_revision_string(raw: &str, field: &str) -> Result<(), RpcError> {
    if raw.trim().is_empty()
        || raw.trim() != raw
        || raw.chars().any(char::is_control)
        || matches!(
            raw.to_ascii_lowercase().as_str(),
            "null" | "none" | "empty" | "current" | "latest"
        )
    {
        return Err(super::rpc_invalid_params(format!(
            "{field} 必须是固定版本号或版本 UUID；不接受空值、current/latest 或伪 null"
        )));
    }
    Ok(())
}

fn validate_expected_revision_value(value: &Value, field: &str, allow_null: bool) -> Result<(), RpcError> {
    match value {
        Value::Null if allow_null => Ok(()),
        Value::String(raw) => validate_fixed_revision_string(raw, field),
        _ => Err(super::rpc_invalid_params(format!(
            "{field} 必须是固定版本号/UUID{}",
            if allow_null { " 或显式 JSON null（仅空时间线）" } else { "" }
        ))),
    }
}

fn validate_snapshot_id(raw: &str, field: &str) -> Result<(), RpcError> {
    if !is_safe_identifier(raw, speech_app::MAX_SPEECH_IDENTIFIER_LEN) {
        return Err(super::rpc_invalid_params(format!(
            "{field} 不能为空、含首尾空白/控制字符或超过最大长度"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpeechIndexBuildInput {
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    project_id: Option<String>,
    expected_revision: Value,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    snapshot_id: Option<String>,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    language: Option<String>,
    #[serde(default)]
    compact: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpeechIndexInput {
    index_snapshot: String,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_index_limit")]
    limit: usize,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    clip_id: Option<String>,
    #[serde(default)]
    compact: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpeechAnalyzeInput {
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    project_id: Option<String>,
    expected_revision: String,
    index_snapshot: String,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    mode: Option<String>,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null")]
    audio_windows: Option<Value>,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null")]
    recording_demo_ranges: Option<Value>,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null")]
    protected_ranges: Option<Value>,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null")]
    speaker_profiles: Option<Value>,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null")]
    pause_contexts: Option<Value>,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null")]
    policy: Option<Value>,
    #[serde(default = "default_true")]
    auto_audio: bool,
    #[serde(default)]
    compact: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpeechCandidatesInput {
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    project_id: Option<String>,
    index_snapshot: String,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    analysis_id: Option<String>,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    kind: Option<String>,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_candidate_limit")]
    limit: usize,
    #[serde(default)]
    compact: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApplyPauseCandidateInput {
    project_id: String,
    expected_revision: String,
    index_snapshot: String,
    request_id: String,
    candidate_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpeechReviewInput {
    version: String,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    project_id: Option<String>,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    seam_id: Option<String>,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_review_limit")]
    limit: usize,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null")]
    prior_review: Option<Value>,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    prior_review_fingerprint: Option<String>,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null")]
    audio: Option<Value>,
    #[serde(default)]
    compact: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpeechAuditionInput {
    version: String,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    project_id: Option<String>,
    seam_id: String,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null")]
    context_ms: Option<u32>,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    side: Option<String>,
    #[serde(default)]
    compact: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpeechPreviewRetryInput {
    version: String,
    #[serde(default, deserialize_with = "super::deserialize_optional_non_null_string")]
    project_id: Option<String>,
    #[serde(default)]
    compact: bool,
}

struct AnalyzeOptions {
    mode: SpeechRhythmMode,
    audio_windows: Option<Vec<WindowedTranscriptInput>>,
    recording_demo_ranges: Vec<SpeechRecordingDemoRange>,
    protected_ranges: Vec<SpeechProtectedRange>,
    speaker_profiles: Option<Vec<SpeechSpeakerProfile>>,
    pause_contexts: Vec<SpeechPauseContext>,
    policy: SpeechRhythmPolicy,
}

fn parse_analyze_options(input: &SpeechAnalyzeInput) -> Result<AnalyzeOptions, RpcError> {
    let mode = match input.mode.as_deref() {
        None | Some("natural") => SpeechRhythmMode::Natural,
        Some("tight") => SpeechRhythmMode::Tight,
        Some("preserve_original") => SpeechRhythmMode::PreserveOriginal,
        _ => return Err(super::rpc_invalid_params("speech_analyze.mode 仅支持 natural/tight/preserve_original")),
    };
    let audio_windows = match input.audio_windows.as_ref() {
        None => None,
        Some(value @ Value::Array(_)) => Some(serde_json::from_value(value.clone())
            .map_err(|_| invalid_input("speech_analyze", "audio_windows"))?),
        Some(_) => return Err(super::rpc_invalid_params("speech_analyze.audio_windows 必须是数组")),
    };
    let recording_demo_ranges = parse_nested::<Vec<SpeechRecordingDemoRange>>(
        input.recording_demo_ranges.as_ref(),
        "speech_analyze",
    )?
    .unwrap_or_default();
    let protected_ranges = parse_nested::<Vec<SpeechProtectedRange>>(
        input.protected_ranges.as_ref(),
        "speech_analyze",
    )?
    .unwrap_or_default();
    let speaker_profiles = parse_nested::<Vec<SpeechSpeakerProfile>>(
        input.speaker_profiles.as_ref(),
        "speech_analyze",
    )?;
    let pause_contexts = parse_nested::<Vec<SpeechPauseContext>>(
        input.pause_contexts.as_ref(),
        "speech_analyze",
    )?
    .unwrap_or_default();
    let policy = parse_nested::<SpeechRhythmPolicy>(input.policy.as_ref(), "speech_analyze")?
        .unwrap_or_default();
    Ok(AnalyzeOptions {
        mode,
        audio_windows,
        recording_demo_ranges,
        protected_ranges,
        speaker_profiles,
        pause_contexts,
        policy,
    })
}

pub(crate) fn parse_speech_index_build_input(input: &Value) -> Result<SpeechIndexBuildInput, RpcError> {
    let parsed: SpeechIndexBuildInput = parse_typed(input, "speech_index_build")?;
    let _ = validate_optional_project_id(parsed.project_id.as_deref(), "project_id")?;
    validate_expected_revision_value(&parsed.expected_revision, "expected_revision", true)?;
    if let Some(snapshot_id) = &parsed.snapshot_id {
        validate_snapshot_id(snapshot_id, "snapshot_id")?;
    }
    if let Some(language) = &parsed.language {
        if language.trim().is_empty()
            || language.len() > 64
            || language.chars().any(char::is_control)
        {
            return Err(super::rpc_invalid_params("speech_index_build.language 无效"));
        }
    }
    Ok(parsed)
}

pub(crate) fn parse_speech_index_input(input: &Value) -> Result<SpeechIndexInput, RpcError> {
    let parsed: SpeechIndexInput = parse_typed(input, "speech_index")?;
    validate_snapshot_id(&parsed.index_snapshot, "index_snapshot")?;
    if parsed.limit == 0 || parsed.limit > MAX_SPEECH_INDEX_PAGE_LIMIT {
        return Err(super::rpc_invalid_params(format!(
            "speech_index.limit 需在 1..={MAX_SPEECH_INDEX_PAGE_LIMIT} 之间"
        )));
    }
    if let Some(clip_id) = &parsed.clip_id {
        if !is_safe_identifier(clip_id, speech_app::MAX_SPEECH_IDENTIFIER_LEN) {
            return Err(super::rpc_invalid_params("speech_index.clip_id 无效"));
        }
    }
    Ok(parsed)
}

pub(crate) fn parse_speech_analyze_input(input: &Value) -> Result<SpeechAnalyzeInput, RpcError> {
    let parsed: SpeechAnalyzeInput = parse_typed(input, "speech_analyze")?;
    let _ = validate_optional_project_id(parsed.project_id.as_deref(), "project_id")?;
    validate_fixed_revision_string(&parsed.expected_revision, "expected_revision")?;
    validate_snapshot_id(&parsed.index_snapshot, "index_snapshot")?;
    let _ = parse_analyze_options(&parsed)?;
    Ok(parsed)
}

pub(crate) fn parse_speech_candidates_input(input: &Value) -> Result<SpeechCandidatesInput, RpcError> {
    let parsed: SpeechCandidatesInput = parse_typed(input, "speech_candidates")?;
    let _ = validate_optional_project_id(parsed.project_id.as_deref(), "project_id")?;
    validate_snapshot_id(&parsed.index_snapshot, "index_snapshot")?;
    if let Some(analysis_id) = &parsed.analysis_id {
        validate_snapshot_id(analysis_id, "analysis_id")?;
    }
    if let Some(kind) = &parsed.kind {
        if !matches!(kind.as_str(), "word" | "pause" | "all") {
            return Err(super::rpc_invalid_params("speech_candidates.kind 仅支持 word/pause/all"));
        }
    }
    if parsed.limit == 0 || parsed.limit > MAX_SPEECH_CANDIDATE_PAGE_LIMIT {
        return Err(super::rpc_invalid_params(format!(
            "speech_candidates.limit 需在 1..={MAX_SPEECH_CANDIDATE_PAGE_LIMIT} 之间"
        )));
    }
    Ok(parsed)
}

pub(crate) fn parse_apply_pause_candidate_input(input: &Value) -> Result<ApplyPauseCandidateInput, RpcError> {
    let parsed: ApplyPauseCandidateInput = parse_typed(input, "apply_pause_candidate")?;
    let _ = super::parse_uuid_arg(&parsed.project_id, "project_id")?;
    validate_fixed_revision_string(&parsed.expected_revision, "expected_revision")?;
    validate_snapshot_id(&parsed.index_snapshot, "index_snapshot")?;
    session::validate_request_id(&parsed.request_id)
        .map_err(|_| super::rpc_invalid_params("apply_pause_candidate.request_id 无效"))?;
    validate_snapshot_id(&parsed.candidate_id, "candidate_id")?;
    Ok(parsed)
}

pub(crate) fn parse_speech_review_input(input: &Value) -> Result<SpeechReviewInput, RpcError> {
    let parsed: SpeechReviewInput = parse_typed(input, "speech_review")?;
    validate_fixed_revision_string(&parsed.version, "version")?;
    let _ = validate_optional_project_id(parsed.project_id.as_deref(), "project_id")?;
    if let Some(seam_id) = &parsed.seam_id {
        if !is_safe_identifier(seam_id, 128) {
            return Err(super::rpc_invalid_params("speech_review.seam_id 无效"));
        }
    }
    if parsed.limit == 0 || parsed.limit > review_service::REVIEW_PAGE_MAX_LIMIT {
        return Err(super::rpc_invalid_params(format!(
            "speech_review.limit 需在 1..={} 之间",
            review_service::REVIEW_PAGE_MAX_LIMIT
        )));
    }
    if parsed.offset > 1_000_000 {
        return Err(super::rpc_invalid_params("speech_review.offset 过大"));
    }
    if let Some(prior_review) = &parsed.prior_review {
        let _: SeamPriorReviewInput = serde_json::from_value(prior_review.clone())
            .map_err(|_| invalid_input("speech_review", "prior_review"))?;
    }
    if let Some(audio) = &parsed.audio {
        let _: SeamAudioInput = serde_json::from_value(audio.clone())
            .map_err(|_| invalid_input("speech_review", "audio"))?;
    }
    if let Some(fingerprint) = &parsed.prior_review_fingerprint {
        if fingerprint.is_empty()
            || fingerprint.len() > 256
            || fingerprint.chars().any(char::is_control)
        {
            return Err(super::rpc_invalid_params("speech_review.prior_review_fingerprint 无效"));
        }
    }
    Ok(parsed)
}

pub(crate) fn parse_speech_audition_input(input: &Value) -> Result<SpeechAuditionInput, RpcError> {
    let parsed: SpeechAuditionInput = parse_typed(input, "speech_audition")?;
    validate_fixed_revision_string(&parsed.version, "version")?;
    let _ = validate_optional_project_id(parsed.project_id.as_deref(), "project_id")?;
    if !is_safe_identifier(&parsed.seam_id, 128) {
        return Err(super::rpc_invalid_params("speech_audition.seam_id 无效"));
    }
    if let Some(context_ms) = parsed.context_ms {
        if !(100..=30_000).contains(&context_ms) {
            return Err(super::rpc_invalid_params("speech_audition.context_ms 需在 100..=30000 之间"));
        }
    }
    if let Some(side) = &parsed.side {
        if !matches!(side.as_str(), "a" | "b") {
            return Err(super::rpc_invalid_params("speech_audition.side 仅支持 a/b"));
        }
    }
    Ok(parsed)
}

pub(crate) fn parse_speech_preview_retry_input(input: &Value) -> Result<SpeechPreviewRetryInput, RpcError> {
    let parsed: SpeechPreviewRetryInput = parse_typed(input, "speech_preview_retry")?;
    validate_fixed_revision_string(&parsed.version, "version")?;
    let _ = validate_optional_project_id(parsed.project_id.as_deref(), "project_id")?;
    Ok(parsed)
}

fn extract_speech_presentation(input: &Value) -> Result<(Value, ProofMode, bool), RpcError> {
    let Some(map) = input.as_object() else {
        return Err(super::rpc_invalid_params("apply_edit.input 需要对象"));
    };
    let mut stripped = map.clone();
    let proof = match stripped.remove("proof") {
        None => ProofMode::None,
        Some(Value::String(raw)) => match raw.as_str() {
            "changed" => ProofMode::Changed,
            "overview" => ProofMode::Overview,
            "none" => ProofMode::None,
            _ => return Err(super::rpc_invalid_params("apply_edit.input.proof 无效")),
        },
        Some(_) => return Err(super::rpc_invalid_params("apply_edit.input.proof 必须是字符串")),
    };
    let compact = match stripped.remove("compact") {
        None => false,
        Some(Value::Bool(flag)) => flag,
        Some(_) => return Err(super::rpc_invalid_params("apply_edit.input.compact 必须是布尔值")),
    };
    Ok((Value::Object(stripped), proof, compact))
}

pub(crate) fn validate_speech_edit_input(input: &Value) -> Result<(), RpcError> {
    let (strict_input, _, _) = extract_speech_presentation(input)?;
    let request = speech_ir::parse_speech_request_value(&strict_input)
        .map_err(|_| super::rpc_invalid_params("apply_edit.input 口播请求无效或混入手动剪辑字段"))?;
    let _ = super::parse_uuid_arg(&request.project_id, "apply_edit.input.project_id")?;
    validate_fixed_revision_string(&request.expected_revision, "apply_edit.input.expected_revision")?;
    validate_snapshot_id(&request.index_snapshot, "apply_edit.input.index_snapshot")?;
    session::validate_request_id(&request.request_id)
        .map_err(|_| super::rpc_invalid_params("apply_edit.input.request_id 无效"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Error mapping / safe details
// ---------------------------------------------------------------------------

fn safe_token(raw: &str, max_bytes: usize) -> Option<&str> {
    (!raw.is_empty()
        && raw.len() <= max_bytes
        && !raw.chars().any(char::is_control)
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
    .then_some(raw)
}

fn copy_safe_scalar(target: &mut Map<String, Value>, key: &str, value: &Value) {
    match value {
        Value::Bool(_) | Value::Null => {
            target.insert(key.to_owned(), value.clone());
        }
        Value::Number(number) if number.is_i64() || number.is_u64() => {
            target.insert(key.to_owned(), value.clone());
        }
        Value::String(text)
            if text.len() <= 256 && !text.chars().any(char::is_control) =>
        {
            target.insert(key.to_owned(), value.clone());
        }
        _ => {}
    }
}

fn sanitize_speech_context(context: &Value) -> Map<String, Value> {
    let mut details = Map::new();
    let Some(object) = context.as_object() else {
        return details;
    };
    for key in [
        "reason",
        "state",
        "field",
        "candidate_id",
        "analysis_id",
        "snapshot_id",
        "request_id",
        "expected_revision",
        "resolved_revision_id",
        "snapshot_resolved_revision_id",
        "revision_id",
        "parent_revision_id",
        "revision_number",
        "available_versions",
        "project_unchanged",
        "retryable",
        "committed",
        "seams_repaired",
        "cache_code",
        "transcribe_code",
        "backend",
        "mode",
        "kind",
        "existing_kind",
        "existing_revision_id",
        "clip",
        "first",
        "last_inclusive",
        "join",
        "amount",
        "edit_index",
        "source_id",
        "asset_id",
        "snapshot_revision_id",
        "current_revision_id",
        "protection_code",
        "lock_id",
        "repairable",
        "repair_action",
        "source",
    ] {
        if let Some(value) = object.get(key) {
            copy_safe_scalar(&mut details, key, value);
        }
    }
    if let Some(reason) = details.get("reason").and_then(Value::as_str)
        && safe_token(reason, 96).is_none()
    {
        details.remove("reason");
    }
    for key in [
        "source_range",
        "timeline_range",
        "removed_source_range",
        "removed_timeline_range",
        "recoverable_source_range",
        "pause_source_range",
        "gap_source_range",
    ] {
        if let Some(value) = object.get(key)
            && let Some(safe) = super::safe_frame_range(value)
        {
            details.insert(key.to_owned(), safe);
        }
    }
    if let Some(value) = object.get("object")
        && let Some(safe) = super::sanitize_safe_protection_object(value)
    {
        details.insert("object".to_owned(), safe);
    }
    if let Some(value) = object.get("unsafe_words").and_then(Value::as_array) {
        let mut words = Vec::new();
        for item in value.iter().take(64) {
            let mut safe = Map::new();
            if let Some(word_id) = item.get("word_id").and_then(Value::as_str)
                && session::validate_request_id(word_id).is_ok()
            {
                safe.insert("word_id".into(), json!(word_id));
            }
            for key in ["source_range", "timeline_range"] {
                if let Some(range) = item.get(key).and_then(super::safe_frame_range) {
                    safe.insert(key.into(), range);
                }
            }
            for key in ["degraded", "safe_to_edit"] {
                if let Some(flag) = item.get(key).and_then(Value::as_bool) {
                    safe.insert(key.into(), json!(flag));
                }
            }
            if let Some(reasons) = item.get("degradation_reasons").and_then(Value::as_array) {
                let reasons: Vec<Value> = reasons
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|reason| safe_token(reason, 64).map(|s| json!(s)))
                    .collect();
                safe.insert("degradation_reasons".into(), Value::Array(reasons));
            }
            words.push(Value::Object(safe));
        }
        details.insert("unsafe_words".to_owned(), Value::Array(words));
    }
    details
}

fn speech_error_message(code: SpeechApplicationErrorCode, reason: Option<&str>) -> &'static str {
    match reason {
        Some("no_timeline") | Some("no_main_track_clips") => {
            "当前项目还没有可索引的时间线，请先建立初始明确版本或转写源素材"
        }
        Some("asset_without_audio") | Some("source_audio_missing") => {
            "源素材没有音频轨，无法转写或建立口播索引"
        }
        Some("cache_missing") | Some("legacy_cache_unverified") | Some("cache_incomplete") => {
            "没有可用的可信源转写，请先对源素材执行本地转写"
        }
        Some("cache_identity_mismatch") | Some("config_fingerprint_mismatch") => {
            "转写缓存身份或配置已变化，请重新转写后建立新索引"
        }
        Some("revision_not_current") | Some("revision_geometry_changed")
        | Some("source_changed") | Some("asset_frames_changed")
        | Some("transcript_digest_mismatch") | Some("cache_corrupt") => {
            "口播索引已过期或源/转写已变化，请对当前固定版本重新构建索引"
        }
        Some("missing_word_timing") => {
            "转写缺少词级时间，不能执行逐词删除；已保留原句并返回缺口原因"
        }
        Some("locked_region") => "目标位于锁定或人工保护区域，已拒绝修改",
        Some("parent_conflict") | Some("resolved_parent_mismatch") => {
            "版本已变化，请读取当前版本并用新的固定父版重试"
        }
        Some("request_id_reused_with_different_content") => "请求号已用于不同内容的编辑",
        Some("candidate_not_found") => "找不到指定的口播候选，请重新读取候选列表",
        Some("analysis_not_found") => "找不到指定的自然模式分析记录",
        Some("unknown_snapshot") | Some("analysis_not_found_snapshot") => {
            "找不到指定的口播索引快照，请先建立或读取索引"
        }
        _ => match code {
            SpeechApplicationErrorCode::UnknownSnapshot => "找不到指定的口播索引快照",
            SpeechApplicationErrorCode::InvalidSnapshot => "口播索引快照无效或缺少可信证据",
            SpeechApplicationErrorCode::InvalidTiming => "口播时间/词安全窗口不满足约束",
            SpeechApplicationErrorCode::InvalidRequest => "口播请求或候选无效",
            SpeechApplicationErrorCode::ProjectMismatch => "项目身份不匹配",
            SpeechApplicationErrorCode::RevisionNotFound => "找不到指定的剪辑版本",
            SpeechApplicationErrorCode::StaleRevision | SpeechApplicationErrorCode::StaleSnapshot => {
                "口播索引或父版本已过期"
            }
            SpeechApplicationErrorCode::LockedRegion => "目标位于锁定或人工保护区域",
            SpeechApplicationErrorCode::Conflict | SpeechApplicationErrorCode::SnapshotConflict => {
                "口播状态或请求号冲突"
            }
            SpeechApplicationErrorCode::StoreLocked => "Cutline 数据目录正被另一个进程使用",
            SpeechApplicationErrorCode::CorruptRecord => "口播记录损坏，已拒绝处理",
            SpeechApplicationErrorCode::Storage => "无法写入口播记录",
            SpeechApplicationErrorCode::InvalidPlan => "无法在项目上执行口播编辑",
            SpeechApplicationErrorCode::AssetMappingMissing
            | SpeechApplicationErrorCode::AssetMappingInvalid => "索引素材映射无效或缺失",
        }
    }
}

fn committed_extra_from_context(
    context: &Value,
    request_id_hint: Option<&str>,
) -> Option<(Uuid, usize, String)> {
    let object = context.as_object()?;
    if object.get("committed").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let revision_id = object
        .get("revision_id")
        .and_then(Value::as_str)
        .and_then(|raw| Uuid::parse_str(raw).ok())?;
    let revision_number = object
        .get("revision_number")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())?;
    let request_id = object
        .get("request_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| request_id_hint.map(str::to_owned))?;
    Some((revision_id, revision_number, request_id))
}

pub(crate) fn speech_error_to_tool_error(error: SpeechApplicationError) -> ToolError {
    let reason = error
        .context
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let retryable = error
        .context
        .get("retryable")
        .and_then(Value::as_bool)
        .unwrap_or(matches!(
            error.code,
            SpeechApplicationErrorCode::Storage | SpeechApplicationErrorCode::StoreLocked
        ));
    let speech_error_info = error.speech_error.as_ref().map(|speech_error| {
        (
            speech_error.code.as_str().to_owned(),
            speech_error.path.clone(),
            speech_error.context.clone(),
        )
    });
    let mut details = sanitize_speech_context(&error.context);
    details.insert("speech_code".into(), json!(error.code.as_str()));
    if !details.contains_key("reason") {
        details.insert("reason".into(), json!(error.code.as_str()));
    }
    if let Some((code, path, context)) = speech_error_info {
        details.insert("speech_error_code".into(), json!(code));
        if path.len() <= 128 && !path.chars().any(char::is_control) {
            details.insert("speech_error_path".into(), json!(path));
        }
        for (key, value) in sanitize_speech_context(&context) {
            details.entry(key).or_insert(value);
        }
    }
    let code = super::static_tool_error_code(error.code.as_str());
    ToolError::new(code, speech_error_message(error.code, reason.as_deref()))
        .with_retryable(retryable)
        .with_details(Value::Object(details))
}

fn review_error_to_tool_error(error: review_service::ReviewError) -> ToolError {
    let mut details = sanitize_speech_context(&error.context);
    details.insert("review_code".into(), json!(error.code.as_str()));
    if !details.contains_key("reason") {
        details.insert("reason".into(), json!(error.code.as_str()));
    }
    let code = super::static_tool_error_code(error.code.as_str());
    ToolError::new(code, error.message)
        .with_retryable(error.retryable)
        .with_details(Value::Object(details))
}

// ---------------------------------------------------------------------------
// Shared preview / envelope helpers
// ---------------------------------------------------------------------------

fn speech_commit_credential(
    request_id: &str,
    revision_id: Uuid,
    revision_number: usize,
    replayed: bool,
    state: PreviewState,
    preview_error: Option<PreviewError>,
) -> EditCommitCredential {
    EditCommitCredential {
        request_id: Some(request_id.to_owned()),
        committed: true,
        revision_id,
        revision_number,
        replayed,
        preview_state: state,
        preview_error,
    }
}

async fn completion_preview_state(
    workspace: &Workspace,
    revision_id: Uuid,
) -> Result<(PreviewState, Option<PreviewError>), ToolError> {
    let (status, _) = super::trusted_preview_status(workspace, revision_id).await?;
    Ok((status.state, status.error))
}

async fn ensure_commit_preview_arc(
    handler: &ApplicationHandler,
    workspace: &std::sync::Arc<Workspace>,
    credential: &mut EditCommitCredential,
    cancel: &CancellationToken,
) -> Result<(), ToolError> {
    if credential.replayed {
        let (initial_status, _) =
            super::trusted_preview_status(workspace, credential.revision_id).await?;
        if matches!(
            initial_status.state,
            PreviewState::Pending | PreviewState::Generating
        ) {
            let _ = preview_worker::recover_abandoned_previews(workspace.clone()).await;
        }
        let (status, _) = super::trusted_preview_status(workspace, credential.revision_id).await?;
        credential.preview_state = status.state;
        credential.preview_error = status.error;
        return Ok(());
    }
    let worker_result = preview_worker::generate_preview_cancellable(
        handler.engines(),
        workspace.clone(),
        credential.revision_id,
        cancel.clone(),
    )
    .await;
    match worker_result {
        Ok(report) => {
            credential.preview_state = report.state;
            credential.preview_error = report.error;
        }
        Err(error) => {
            let preview_error = PreviewError::new(
                "preview_failed",
                format!("预览生成未能完成：{error:#}"),
            );
            if !cancel.is_cancelled() {
                let _ = workspace
                    .update(|project| {
                        project.mark_preview_failed(credential.revision_id, preview_error.clone())
                    })
                    .await;
            }
            match super::trusted_preview_status(workspace, credential.revision_id).await {
                Ok((status, _)) => {
                    credential.preview_state = status.state;
                    credential.preview_error = status.error;
                }
                Err(_) => {
                    credential.preview_state = PreviewState::Failed;
                    credential.preview_error = Some(preview_error);
                }
            }
        }
    }
    let (status, _) = super::trusted_preview_status(workspace, credential.revision_id).await?;
    credential.preview_state = status.state;
    credential.preview_error = status.error;
    Ok(())
}

fn resolve_fixed_revision(
    project: &Project,
    raw: &str,
    field: &str,
) -> Result<Uuid, ToolError> {
    if raw.trim().is_empty()
        || raw.trim() != raw
        || raw.chars().any(char::is_control)
        || matches!(
            raw.to_ascii_lowercase().as_str(),
            "null" | "none" | "empty" | "current" | "latest"
        )
    {
        return Err(ToolError::new(
            ERR_INVALID_REQUEST,
            "版本必须是固定版本号或版本 UUID；不接受空值、current/latest 或伪 null",
        )
        .with_retryable(false)
        .with_details(json!({"reason": "non_fixed_expected_revision", "field": field})));
    }
    project.resolve_revision_id(raw).map_err(|_| {
        ToolError::new(ERR_REVISION_NOT_FOUND, "找不到指定的剪辑版本")
            .with_retryable(false)
            .with_details(json!({"reason": "revision_not_found", "field": field}))
    })
}

fn normalize_speech_edit_request(
    input: &Value,
    project: &Project,
) -> Result<(String, Value, ProofMode, bool), ToolError> {
    let (strict_input, proof, compact) = extract_speech_presentation(input).map_err(|_| {
        ToolError::new(ERR_INVALID_REQUEST, "口播请求的展示选项无效")
            .with_retryable(false)
            .with_details(json!({"reason": "invalid_speech_presentation"}))
    })?;
    let parsed = speech_ir::parse_speech_request_value(&strict_input).map_err(|_| {
        ToolError::new(ERR_INVALID_REQUEST, "口播请求无效或混入手动剪辑字段")
            .with_retryable(false)
            .with_details(json!({"reason": "invalid_speech_request"}))
    })?;
    let requested_project = Uuid::parse_str(&parsed.project_id).map_err(|_| {
        ToolError::new(ERR_INVALID_REQUEST, "project_id 需要有效的 UUID")
            .with_retryable(false)
            .with_details(json!({"reason": "invalid_project_uuid"}))
    })?;
    if requested_project != project.id {
        return Err(ToolError::new(crate::application::locate::ERR_PROJECT_MISMATCH, "项目身份不匹配")
            .with_retryable(false)
            .with_details(json!({"reason": "project_id_mismatch"})));
    }
    let revision_id = resolve_fixed_revision(project, &parsed.expected_revision, "expected_revision")?;
    let normalized = SpeechEditRequest {
        schema: parsed.schema,
        project_id: project.id.to_string(),
        expected_revision: revision_id.to_string(),
        index_snapshot: parsed.index_snapshot,
        request_id: parsed.request_id,
        edits: parsed.edits,
    };
    let value = serde_json::to_value(&normalized).map_err(|_| {
        ToolError::new(ERR_INTERNAL, "无法序列化口播请求")
    })?;
    Ok((normalized.request_id, value, proof, compact))
}

async fn speech_error_with_commit_extra(
    error: SpeechApplicationError,
    workspace: &Workspace,
    request_id_hint: Option<&str>,
) -> ToolError {
    let committed = committed_extra_from_context(&error.context, request_id_hint);
    let mut tool = speech_error_to_tool_error(error);
    if let Some((revision_id, revision_number, request_id)) = committed {
        let (state, preview_error) = completion_preview_state(workspace, revision_id)
            .await
            .unwrap_or((PreviewState::Failed, None));
        let credential = speech_commit_credential(
            &request_id,
            revision_id,
            revision_number,
            false,
            state,
            preview_error,
        );
        tool = tool
            .with_extra_field("commit", super::safe_edit_commit_value(credential))
            .with_authoritative();
    }
    tool
}

async fn committed_replay_or_cancelled(
    workspace: &Arc<Workspace>,
    request_id: &str,
) -> Result<bool, ToolError> {
    match session::lookup_commit(workspace, request_id).await {
        Ok(Some(_)) => Ok(true),
        Ok(None) => Ok(false),
        Err(_) => Err(ToolError::new(ERR_CORRUPT_LEDGER, "无法读取提交账本")
            .with_retryable(false)
            .with_details(json!({"reason": "corrupt_commit_state"}))
            .with_authoritative()),
    }
}

enum CommitAwait<T> {
    Finished(T),
    Cancelled,
    LookupError(ToolError),
}

async fn await_commit_future<T, F>(
    future: std::pin::Pin<Box<F>>,
    workspace: &Arc<Workspace>,
    request_id: &str,
    before_project: &Project,
    before_journal: &BTreeMap<String, Vec<u8>>,
    cancel: &CancellationToken,
) -> CommitAwait<T>
where
    F: std::future::Future<Output = T>,
{
    let mut boxed = future;
    loop {
        tokio::select! {
            biased;
            result = boxed.as_mut() => return CommitAwait::Finished(result),
            _ = cancel.cancelled() => {
                let started = match committed_replay_or_cancelled(workspace, request_id).await {
                    Ok(true) => true,
                    Ok(false) => {
                        let after_project = workspace.snapshot().await;
                        let after_journal = super::commit_journal_snapshot(&workspace.dir);
                        super::edit_commit_started_or_committed(
                            before_project,
                            &after_project,
                            before_journal,
                            &after_journal,
                        )
                    }
                    Err(error) => return CommitAwait::LookupError(error),
                };
                if started {
                    return CommitAwait::Finished(boxed.as_mut().await);
                }
                return CommitAwait::Cancelled;
            }
        }
    }
}

fn speech_edit_result_value(outcome: &SpeechSubmitOutcome, revision: &Revision) -> Value {
    let summary = format!(
        "口播剪辑 v{} · {} 帧 · {} 条接缝/{} 条恢复记录{}",
        outcome.revision_number,
        revision.frames,
        outcome.seam_records.len(),
        outcome.join_records.len(),
        if outcome.replayed { " · 重放" } else { "" },
    );
    json!({
        "kind": "speech_edit",
        "schema": speech_ir::SPEECH_EDIT_SCHEMA_V1,
        "request_id": outcome.request_id,
        "project_id": outcome.project_id,
        "snapshot_id": outcome.snapshot_id,
        "parent_revision": outcome.parent_revision_id.to_string(),
        "parent_revision_id": outcome.parent_revision_id,
        "revision_id": outcome.revision_id,
        "revision_number": outcome.revision_number,
        "frames": revision.frames,
        "rate": revision.rate,
        "replayed": outcome.replayed,
        "seams_repaired": outcome.seams_repaired,
        "current_revision_id": outcome.current_revision_id,
        "version_count": outcome.version_count,
        "asset_map_digest": outcome.asset_map_digest,
        "operations": outcome.operations,
        "seam_records": outcome.seam_records,
        "join_records": outcome.join_records,
        "text": summary,
    })
}

fn pause_candidate_result_value(
    outcome: &natural::NaturalExecutionOutcome,
    revision: &Revision,
) -> Value {
    let summary = format!(
        "停顿候选 {} v{} · {} 帧{}",
        outcome.candidate_ids.join(","),
        outcome.revision_number,
        revision.frames,
        if outcome.replayed { " · 重放" } else { "" },
    );
    json!({
        "kind": "pause_trim",
        "request_id": outcome.request_id,
        "project_id": outcome.project_id,
        "index_snapshot": outcome.index_snapshot,
        "parent_revision": outcome.parent_revision_id.to_string(),
        "parent_revision_id": outcome.parent_revision_id,
        "revision_id": outcome.revision_id,
        "revision_number": outcome.revision_number,
        "frames": revision.frames,
        "rate": revision.rate,
        "replayed": outcome.replayed,
        "seams_repaired": outcome.seams_repaired,
        "current_revision_id": outcome.current_revision_id,
        "version_count": outcome.version_count,
        "analysis_ids": outcome.analysis_ids,
        "candidate_ids": outcome.candidate_ids,
        "removed_source_range": outcome.removed_source_range,
        "removed_timeline_range": outcome.removed_timeline_range,
        "restored_source_range": outcome.restored_source_range,
        "restored_timeline_range": outcome.restored_timeline_range,
        "pause_seam": outcome.pause_seam,
        "record_checksum": outcome.record.checksum,
        "text": summary,
    })
}

fn custom_preview_failed_error(
    action: &'static str,
    credential: &EditCommitCredential,
    snapshot: &Project,
    workspace_dir: &Path,
    data_dir: &Path,
    summary: &str,
    result: &Value,
) -> ToolError {
    let preview_error = credential
        .preview_error
        .as_ref()
        .map(|error| {
            let mut safe = super::sanitize_preview_error(
                error.clone(),
                credential.revision_id,
                Path::new("preview"),
            );
            safe.code = super::safe_preview_error_code(&error.code);
            safe.message = super::safe_preview_message_for_code(&safe.code).to_string();
            safe
        });
    let mut safe_credential = credential.clone();
    safe_credential.preview_error = preview_error.clone();
    let commit = super::safe_edit_commit_value(safe_credential);
    let project = crate::application::locate::ProjectSummary::from_project(
        snapshot,
        workspace_dir,
        None,
    );
    let mut extra = Map::new();
    extra.insert("command".into(), json!("project.task"));
    extra.insert("action".into(), json!(action));
    extra.insert(
        "project".into(),
        serde_json::to_value(&project).unwrap_or_else(|_| json!({})),
    );
    extra.insert("data_dir".into(), json!(data_dir));
    extra.insert("summary".into(), json!(summary));
    extra.insert(
        "result".into(),
        json!({
            "committed": true,
            "revision_id": credential.revision_id,
            "revision_number": credential.revision_number,
            "preview_state": "failed",
            "speech": result,
        }),
    );
    extra.insert("commit".into(), commit);
    ToolError::new(
        ERR_PREVIEW_FAILED,
        format!("版本 {} 已提交，但预览生成失败", credential.revision_id),
    )
    .with_retryable(true)
    .with_details(json!({
        "committed": true,
        "revision_id": credential.revision_id,
        "revision_number": credential.revision_number,
        "replayed": credential.replayed,
        "preview_state": "failed",
        "preview_error": preview_error,
    }))
    .with_extra_map(extra)
    .with_authoritative()
}

impl ApplicationHandler {
    pub(crate) async fn apply_speech_edit_task(
        &self,
        workspace: &std::sync::Arc<Workspace>,
        workspace_dir: &Path,
        data_dir: &Path,
        input: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let parse_snapshot = workspace.snapshot().await;
        let (request_id, normalized_input, proof_mode, compact) =
            normalize_speech_edit_request(&input, &parse_snapshot)?;
        if cancel.is_cancelled() {
            if !committed_replay_or_cancelled(workspace, &request_id).await? {
                return Err(ToolError::cancelled());
            }
        }
        let before_project = workspace.snapshot().await;
        let before_journal = super::commit_journal_snapshot(&workspace.dir);
        let workspace_clone = workspace.clone();
        let normalized_for_future = normalized_input.clone();
        let future = Box::pin(async move {
            speech_app::submit_speech_edit_value(&workspace_clone, &normalized_for_future).await
        });
        let result = await_commit_future(
            future,
            workspace,
            &request_id,
            &before_project,
            &before_journal,
            cancel,
        )
        .await;
        let speech_outcome = match result {
            CommitAwait::Finished(Ok(outcome)) => outcome,
            CommitAwait::Finished(Err(error)) => {
                return Err(speech_error_with_commit_extra(
                    error,
                    workspace,
                    Some(&request_id),
                )
                .await)
            }
            CommitAwait::Cancelled => return Err(ToolError::cancelled()),
            CommitAwait::LookupError(error) => return Err(error),
        };
        let snapshot = workspace.snapshot().await;
        let revision = snapshot
            .revision(speech_outcome.revision_id)
            .cloned()
            .map_err(|_| {
                let credential = speech_commit_credential(
                    &speech_outcome.request_id,
                    speech_outcome.revision_id,
                    speech_outcome.revision_number,
                    speech_outcome.replayed,
                    PreviewState::Failed,
                    None,
                );
                ToolError::new(ERR_STORAGE, "已提交版本无法在项目清单中读回")
                    .with_retryable(true)
                    .with_details(json!({
                        "committed": true,
                        "revision_id": speech_outcome.revision_id,
                        "revision_number": speech_outcome.revision_number,
                    }))
                    .with_extra_field("commit", super::safe_edit_commit_value(credential))
                    .with_authoritative()
            })?;
        let result_value = speech_edit_result_value(&speech_outcome, &revision);
        let summary = format!(
            "口播剪辑 · 第 {} 版 · {} 帧{}",
            speech_outcome.revision_number,
            revision.frames,
            if speech_outcome.replayed { " · 重放原提交" } else { "" },
        );
        let mut credential = speech_commit_credential(
            &speech_outcome.request_id,
            speech_outcome.revision_id,
            speech_outcome.revision_number,
            speech_outcome.replayed,
            PreviewState::Saved,
            None,
        );
        ensure_commit_preview_arc(self, workspace, &mut credential, cancel).await?;
        if credential.preview_state == PreviewState::Failed {
            let synthetic = EditApplicationOutcome {
                commit: credential.clone(),
                project: snapshot.clone(),
                revision: revision.clone(),
                summary: summary.clone(),
                content: EditApplicationContent::Json(result_value),
                proof_frames: Vec::new(),
                warnings: Vec::new(),
                proof_jpeg: None,
            };
            return Err(super::preview_failed_error(&synthetic, workspace, workspace_dir).await);
        }
        let previous = revision
            .parent
            .and_then(|parent_id| snapshot.revision(parent_id).ok().cloned());
        let proof_frames = if proof_mode == ProofMode::None {
            Vec::new()
        } else {
            crate::application::edit::select_proof_frames(previous.as_ref(), &revision, proof_mode)
        };
        let content = if compact {
            let mut text = format!(
                "{} · v{} · {} 帧 · 接缝 {}/恢复 {}\n{}",
                summary,
                revision.number,
                revision.frames,
                speech_outcome.seam_records.len(),
                speech_outcome.join_records.len(),
                speech_outcome.request_id,
            );
            if !proof_frames.is_empty() {
                use std::fmt::Write as _;
                let _ = writeln!(text, "Proof frames: {:?}", proof_frames);
            }
            EditApplicationContent::CompactText(text.trim_end().to_owned())
        } else {
            EditApplicationContent::Json(result_value)
        };
        let mut outcome = EditApplicationOutcome {
            commit: credential,
            project: snapshot.clone(),
            revision,
            summary,
            content,
            proof_frames,
            warnings: Vec::new(),
            proof_jpeg: None,
        };
        let omission = super::materialize_proof_image(self.engines(), workspace, &mut outcome).await;
        super::edit_success_envelope(
            &outcome,
            &snapshot,
            workspace_dir,
            data_dir,
            omission.as_ref(),
        )
    }

    pub(crate) async fn handle_apply_pause_candidate(
        &self,
        folder: &str,
        input: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let parsed = parse_apply_pause_candidate_input(input)
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "apply_pause_candidate 参数无效"))?;
        let project_uuid = Uuid::parse_str(&parsed.project_id).map_err(|_| {
            ToolError::new(ERR_INVALID_REQUEST, "project_id 需要有效的 UUID")
        })?;
        let _guard = self.lock_store_gate(cancel).await?;
        ensure_not_cancelled(cancel)?;
        let (workspace, workspace_dir, snapshot, store) =
            self.locate_bound_workspace(folder, Some(project_uuid)).await?;
        let data_dir = store.data_dir().to_path_buf();
        drop(store);
        let parent_id =
            resolve_fixed_revision(&snapshot, &parsed.expected_revision, "expected_revision")?;
        let request = natural::PauseCandidateApplyRequest {
            project_id: snapshot.id,
            expected_revision: parent_id.to_string(),
            index_snapshot: parsed.index_snapshot,
            request_id: parsed.request_id.clone(),
            candidate_id: parsed.candidate_id,
        };
        if cancel.is_cancelled()
            && !committed_replay_or_cancelled(&workspace, &request.request_id).await?
        {
            return Err(ToolError::cancelled());
        }
        let before_project = workspace.snapshot().await;
        let before_journal = super::commit_journal_snapshot(&workspace.dir);
        let workspace_clone = workspace.clone();
        let request_for_future = request.clone();
        let future = Box::pin(async move {
            natural::apply_pause_candidate(&workspace_clone, request_for_future).await
        });
        let result = await_commit_future(
            future,
            &workspace,
            &request.request_id,
            &before_project,
            &before_journal,
            cancel,
        )
        .await;
        let outcome = match result {
            CommitAwait::Finished(Ok(outcome)) => outcome,
            CommitAwait::Finished(Err(error)) => {
                return Err(speech_error_with_commit_extra(
                    error,
                    &workspace,
                    Some(&request.request_id),
                )
                .await)
            }
            CommitAwait::Cancelled => return Err(ToolError::cancelled()),
            CommitAwait::LookupError(error) => return Err(error),
        };
        let snapshot_after = workspace.snapshot().await;
        let revision = snapshot_after
            .revision(outcome.revision_id)
            .cloned()
            .map_err(|_| {
                let credential = speech_commit_credential(
                    &outcome.request_id,
                    outcome.revision_id,
                    outcome.revision_number,
                    outcome.replayed,
                    PreviewState::Failed,
                    None,
                );
                ToolError::new(ERR_STORAGE, "已提交停顿版本无法在项目清单中读回")
                    .with_retryable(true)
                    .with_details(json!({
                        "committed": true,
                        "revision_id": outcome.revision_id,
                        "revision_number": outcome.revision_number,
                    }))
                    .with_extra_field("commit", super::safe_edit_commit_value(credential))
                    .with_authoritative()
            })?;
        let result_value = pause_candidate_result_value(&outcome, &revision);
        let summary = format!(
            "停顿候选缩短 · 第 {} 版 · {} 帧{}",
            outcome.revision_number,
            revision.frames,
            if outcome.replayed { " · 重放原提交" } else { "" },
        );
        let mut credential = speech_commit_credential(
            &outcome.request_id,
            outcome.revision_id,
            outcome.revision_number,
            outcome.replayed,
            PreviewState::Saved,
            None,
        );
        ensure_commit_preview_arc(self, &workspace, &mut credential, cancel).await?;
        if credential.preview_state == PreviewState::Failed {
            return Err(custom_preview_failed_error(
                "apply_pause_candidate",
                &credential,
                &snapshot_after,
                &workspace_dir,
                &data_dir,
                &summary,
                &result_value,
            ));
        }
        let project = crate::application::locate::ProjectSummary::from_project(
            &snapshot_after,
            &workspace_dir,
            None,
        );
        let commit = super::safe_edit_commit_value(credential);
        let mut extra = Map::new();
        extra.insert("commit".into(), commit);
        let envelope = json!({
            "ok": true,
            "command": "project.task",
            "action": "apply_pause_candidate",
            "project": project,
            "data_dir": data_dir,
            "summary": summary,
            "result": result_value,
        });
        let mut object = envelope.as_object().cloned().unwrap_or_default();
        for (key, value) in extra {
            object.insert(key, value);
        }
        Ok(Value::Object(object))
    }
}

fn document_summary(document: &SpeechIndexDocument) -> Value {
    let clips = document.clips.len();
    let mut sentences = 0usize;
    let mut words = 0usize;
    let mut degraded_sentences = 0usize;
    let mut degraded_words = 0usize;
    for clip in &document.clips {
        for sentence in &clip.sentences {
            sentences += 1;
            if sentence.degraded {
                degraded_sentences += 1;
            }
            words += sentence.words.len();
            degraded_words += sentence
                .words
                .iter()
                .filter(|word| word.degraded || !word.safe_to_edit)
                .count();
        }
    }
    let gaps: Vec<Value> = document
        .gaps
        .iter()
        .take(MAX_INLINE_GAPS)
        .map(|gap| {
            json!({
                "gap_id": gap.gap_id,
                "clip_id": gap.clip_id,
                "sentence_id": gap.sentence_id,
                "word_id": gap.word_id,
                "reason": gap.reason,
                "message": gap.message,
                "source_range": gap.source_range,
                "timeline_range": gap.timeline_range,
            })
        })
        .collect();
    json!({
        "clips": clips,
        "sentences": sentences,
        "words": words,
        "degraded_sentences": degraded_sentences,
        "degraded_or_unsafe_words": degraded_words,
        "gap_count": document.gaps.len(),
        "gaps": gaps,
        "gaps_truncated": document.gaps.len() > MAX_INLINE_GAPS,
    })
}

fn joins_summary(built: &speech_index::BuiltSpeechIndex) -> Value {
    let joins: Vec<Value> = built
        .snapshot
        .joins
        .iter()
        .map(|join| {
            json!({
                "id": join.id,
                "left_source": join.left_source,
                "right_source": join.right_source,
                "breath_available": join.breath_available,
                "state": join.state,
                "locked": join.locked,
                "protected": join.protected,
            })
        })
        .collect();
    Value::Array(joins)
}

fn joins_from_record(record: &speech_app::SpeechIndexRecord) -> Value {
    let joins: Vec<Value> = record
        .snapshot
        .joins
        .iter()
        .map(|join| {
            let timing = record.timing.joins.iter().find(|item| item.id == join.id);
            json!({
                "id": join.id,
                "left_source": join.left_source,
                "right_source": join.right_source,
                "breath_available": join.breath_available,
                "state": join.state,
                "locked": join.locked,
                "protected": join.protected,
                "timeline_frame": timing.map(|item| item.timeline_frame),
                "left_source_frame": timing.map(|item| item.left_source_frame),
                "right_source_frame": timing.map(|item| item.right_source_frame),
                "recoverable_source_range": timing.map(|item| {
                    SpeechFrameRange::new(
                        item.recoverable_source_start_frame,
                        item.recoverable_source_end_frame,
                    )
                }),
            })
        })
        .collect();
    Value::Array(joins)
}

fn index_result_summary(
    record: &speech_app::SpeechIndexRecord,
    built: &speech_index::BuiltSpeechIndex,
    keep_restore_candidates: bool,
) -> Value {
    let mut value = json!({
        "snapshot_id": built.document.snapshot_id,
        "project_id": built.document.project_id,
        "revision_id": built.document.resolved_revision_id,
        "revision_number": record.snapshot.revision_id,
        "revision_frames": record.binding.as_ref().map(|binding| binding.revision_frames),
        "rate": record.timing.rate,
        "binding_fingerprint": built.binding.fingerprint,
        "asset_map_digest": built.binding.asset_map_digest,
        "document": document_summary(&built.document),
        "joins": joins_summary(built),
        "restore_candidate_count": built.restore_candidates.candidates.len(),
        "restore_candidates_verified": built.restore_candidates.committed_record_verified,
    });
    if keep_restore_candidates {
        value["restore_candidates"] = serde_json::to_value(&built.restore_candidates.candidates)
            .unwrap_or_else(|_| json!([]));
    }
    value
}

fn compact_index_build_summary(record: &speech_app::SpeechIndexRecord, built: &speech_index::BuiltSpeechIndex) -> String {
    let (clips, sentences, words, degraded_sentences, _) = {
        let clips = built.document.clips.len();
        let mut sentences = 0usize;
        let mut words = 0usize;
        let mut degraded = 0usize;
        for clip in &built.document.clips {
            for sentence in &clip.sentences {
                sentences += 1;
                if sentence.degraded {
                    degraded += 1;
                }
                words += sentence.words.len();
            }
        }
        (clips, sentences, words, degraded, 0usize)
    };
    format!(
        "口播索引 {} · 版本 {} · {} 片段/{} 句/{} 词 · {} 降级句 · {} 缺口 · {} 恢复候选 · binding {}",
        built.document.snapshot_id,
        record.resolved_revision_id,
        clips,
        sentences,
        words,
        degraded_sentences,
        built.document.gaps.len(),
        built.restore_candidates.candidates.len(),
        built.binding.fingerprint,
    )
}

impl ApplicationHandler {
    pub(crate) async fn handle_speech_index_build(
        &self,
        folder: &str,
        input: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let parsed = parse_speech_index_build_input(input)
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "speech_index_build 参数无效"))?;
        let project_id = validate_optional_project_id(parsed.project_id.as_deref(), "project_id")
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "project_id 需要有效的 UUID"))?;
        let _guard = self.lock_store_gate(cancel).await?;
        ensure_not_cancelled(cancel)?;
        let (workspace, workspace_dir, snapshot, store) =
            self.locate_bound_workspace(folder, project_id).await?;
        let data_dir = store.data_dir().to_path_buf();
        drop(store);
        let resolved_revision_id = match &parsed.expected_revision {
            Value::Null => {
                if snapshot.revisions.is_empty() {
                    return Err(ToolError::new(
                        ERR_REVISION_NOT_FOUND,
                        "当前项目还没有时间线版本，请先转写源素材并建立明确的初始版本",
                    )
                    .with_retryable(false)
                    .with_details(json!({
                        "reason": "no_timeline",
                        "speech_code": "revision_not_found",
                        "available_versions": 0,
                        "project_unchanged": true,
                    })));
                }
                return Err(ToolError::new(
                    ERR_INVALID_REQUEST,
                    "当前项目已有时间线；请显式提供固定版本号或 UUID 构建口播索引",
                )
                .with_retryable(false)
                .with_details(json!({
                    "reason": "non_fixed_expected_revision",
                    "speech_code": "invalid_request",
                })));
            }
            Value::String(raw) => {
                match snapshot.resolve_revision_id(raw) {
                    Ok(id) => id,
                    Err(_) => {
                        let reason = if snapshot.revisions.is_empty() {
                            "no_timeline"
                        } else {
                            "revision_not_found"
                        };
                        return Err(ToolError::new(
                            ERR_REVISION_NOT_FOUND,
                            if reason == "no_timeline" {
                                "当前项目还没有时间线版本，请先转写源素材并建立明确的初始版本"
                            } else {
                                "找不到指定的固定版本；请先读取项目当前版本"
                            },
                        )
                        .with_retryable(false)
                        .with_details(json!({
                            "reason": reason,
                            "speech_code": "revision_not_found",
                            "available_versions": snapshot.revisions.len(),
                            "project_unchanged": true,
                        })));
                    }
                }
            }
            _ => {
                return Err(ToolError::new(ERR_INVALID_REQUEST, "expected_revision 参数无效"));
            }
        };
        let revision = snapshot.revision(resolved_revision_id).map_err(|_| {
            ToolError::new(ERR_REVISION_NOT_FOUND, "找不到指定的固定版本")
        })?;
        if revision.clips.is_empty() {
            return Err(ToolError::new(
                ERR_REVISION_NOT_FOUND,
                "当前版本没有主轨片段，不能建立口播索引；请先创建包含音频源素材的版本",
            )
            .with_retryable(false)
            .with_details(json!({
                "reason": "no_main_track_clips",
                "speech_code": "invalid_snapshot",
                "revision_id": resolved_revision_id,
                "project_unchanged": true,
            })));
        }
        let snapshot_id = parsed.snapshot_id.clone().unwrap_or_else(|| {
            format!(
                "idx-v{}-{}",
                revision.number,
                &crate::session::publish::sha256_hex(resolved_revision_id.as_bytes())[..8]
            )
        });
        validate_snapshot_id(&snapshot_id, "snapshot_id")
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "snapshot_id 无效"))?;
        let mut language = parsed.language.clone();
        if language.is_none() {
            // If the host omitted language, infer it from the already-written
            // verified source transcript cache so build matches the transcribe
            // call's identity key (all referenced assets must agree).
            let mut inferred: Option<Option<String>> = None;
            let mut consistent = true;
            let mut seen_assets = std::collections::BTreeSet::new();
            for clip in &revision.clips {
                if !seen_assets.insert(clip.asset_id) {
                    continue;
                }
                let cache_path = workspace.asset_transcript_path(clip.asset_id);
                let Ok(bytes) = fs::read(cache_path) else {
                    continue;
                };
                let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
                    continue;
                };
                let entry_language = match value.get("key").and_then(|key| key.get("language")) {
                    Some(Value::String(text)) => Some(text.clone()),
                    Some(Value::Null) | None => None,
                    Some(_) => {
                        consistent = false;
                        break;
                    }
                };
                if let Some(previous) = &inferred {
                    if previous != &entry_language {
                        consistent = false;
                        break;
                    }
                } else {
                    inferred = Some(entry_language);
                }
            }
            if consistent {
                language = inferred.flatten();
            }
        }
        let request = SpeechIndexBuildRequest {
            snapshot_id: snapshot_id.clone(),
            project_id: snapshot.id,
            revision: resolved_revision_id.to_string(),
            language,
            policy: crate::transcribe::TranscribePolicy::local_only(),
            backend: crate::transcribe::LocalBackendConfig::from_env(),
        };
        let built = natural::build_and_register_natural_index(&workspace, request)
            .await
            .map_err(|error| speech_error_to_tool_error(error))?;
        ensure_not_cancelled(cancel)?;
        let record = speech_app::load_speech_index(&workspace, &snapshot_id)
            .map_err(|error| speech_error_to_tool_error(error))?
            .ok_or_else(|| {
                ToolError::new(ERR_STORAGE, "索引写入后无法重新读取")
                    .with_retryable(true)
                    .with_details(json!({"reason": "index_read_after_write_failed"}))
            })?;
        let mut result = index_result_summary(&record, &built, false);
        result["revision_number"] = json!(revision.number);
        result["revision_id"] = json!(resolved_revision_id);
        let summary = format!(
            "口播索引 {} 已建立 · 版本 {} · {} 恢复候选",
            snapshot_id,
            revision.number,
            built.restore_candidates.candidates.len()
        );
        let result = if parsed.compact {
            Value::String(compact_index_build_summary(&record, &built))
        } else {
            result
        };
        let project = crate::application::locate::ProjectSummary::from_project(
            &snapshot, &workspace_dir, None,
        );
        Ok(super::task_envelope(
            "speech_index_build",
            &project,
            &data_dir,
            &summary,
            result,
            Vec::new(),
        ))
    }

    pub(crate) async fn handle_speech_index(
        &self,
        folder: &str,
        input: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let parsed = parse_speech_index_input(input)
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "speech_index 参数无效"))?;
        let _guard = self.lock_store_gate(cancel).await?;
        ensure_not_cancelled(cancel)?;
        let (workspace, workspace_dir, snapshot, store) =
            self.locate_bound_workspace(folder, None).await?;
        let data_dir = store.data_dir().to_path_buf();
        drop(store);
        let record = speech_app::load_speech_index(&workspace, &parsed.index_snapshot)
            .map_err(|error| speech_error_to_tool_error(error))?
            .ok_or_else(|| {
                ToolError::new("unknown_snapshot", "找不到指定的口播索引快照")
                    .with_retryable(false)
                    .with_details(json!({
                        "reason": "unknown_snapshot",
                        "speech_code": "unknown_snapshot",
                        "snapshot_id": parsed.index_snapshot,
                    }))
            })?;
        let request = SpeechIndexPageRequest {
            offset: parsed.offset,
            limit: parsed.limit,
            clip_id: parsed.clip_id.clone(),
        };
        let page = speech_index::read_speech_index_page(
            &workspace,
            &parsed.index_snapshot,
            &request,
        )
        .map_err(|error| speech_error_to_tool_error(error))?;
        let freshness = match speech_index::validate_speech_index_freshness(
            &workspace,
            &snapshot,
            &record,
        ) {
            Ok(freshness) => json!({
                "fresh": freshness.fresh,
                "state": freshness.state,
                "checked_transcripts": freshness.checked_transcripts,
                "binding_fingerprint": freshness.binding_fingerprint,
            }),
            Err(error)
                if matches!(
                    error.code,
                    SpeechApplicationErrorCode::StaleSnapshot
                        | SpeechApplicationErrorCode::StaleRevision
                ) =>
            {
                json!({
                    "fresh": false,
                    "state": "stale",
                    "code": error.code.as_str(),
                    "reason": error.context.get("reason").cloned().unwrap_or(Value::Null),
                    "message": speech_error_message(error.code, error.context.get("reason").and_then(Value::as_str)),
                })
            }
            Err(error) => return Err(speech_error_to_tool_error(error)),
        };
        let restore_candidates = speech_index::collect_restore_candidates(
            &workspace,
            &snapshot,
            record.resolved_revision_id,
        )
        .map_err(|error| speech_error_to_tool_error(error))?;
        let revision_number = snapshot
            .revision(record.resolved_revision_id)
            .ok()
            .map(|revision| revision.number);
        let mut result = serde_json::to_value(&page)
            .map_err(|_| ToolError::new(ERR_INTERNAL, "无法序列化索引分页"))?;
        if let Some(object) = result.as_object_mut() {
            object.insert("revision_number".into(), json!(revision_number));
            object.insert("freshness".into(), freshness.clone());
            object.insert("joins".into(), joins_from_record(&record));
            object.insert(
                "restore_candidates".into(),
                serde_json::to_value(&restore_candidates.candidates)
                    .unwrap_or_else(|_| json!([])),
            );
            object.insert(
                "restore_candidates_verified".into(),
                json!(restore_candidates.committed_record_verified),
            );
        }
        let summary = format!(
            "口播索引 {} · 第 {} 句起 {} 句（共 {} 句 / {} 词 / {} 缺口）",
            parsed.index_snapshot,
            page.offset,
            page.sentences.len(),
            page.total_sentences,
            page.total_words,
            page.total_gaps,
        );
        let result = if parsed.compact {
            let mut text = format!(
                "index={} total_sentences={} total_words={} total_gaps={} next_offset={:?} fresh={}\n",
                parsed.index_snapshot,
                page.total_sentences,
                page.total_words,
                page.total_gaps,
                page.next_offset,
                freshness["fresh"],
            );
            for sentence in &page.sentences {
                let _ = std::fmt::Write::write_fmt(
                    &mut text,
                    format_args!(
                        "s{} clip={} sentence={} words={}..{} display={} degraded={}\n",
                        sentence.ordinal,
                        sentence.clip_id,
                        sentence.sentence_id,
                        sentence.first_word_id.as_deref().unwrap_or("-"),
                        sentence.last_word_id.as_deref().unwrap_or("-"),
                        sentence.display_excerpt,
                        sentence.degraded,
                    ),
                );
            }
            Value::String(text)
        } else {
            result
        };
        let project = crate::application::locate::ProjectSummary::from_project(
            &snapshot, &workspace_dir, None,
        );
        Ok(super::task_envelope(
            "speech_index",
            &project,
            &data_dir,
            &summary,
            result,
            Vec::new(),
        ))
    }
}

fn frames_to_ms_checked(frames: i64, rate: Rate) -> Option<u32> {
    if frames <= 0 || rate.num == 0 || rate.den == 0 {
        return None;
    }
    let value = (i128::from(frames) * 1000 * i128::from(rate.den)
        + i128::from(rate.num) / 2)
        / i128::from(rate.num);
    u32::try_from(value).ok()
}

fn clip_span_to_window(window: SourceSpan, span: SourceSpan) -> Option<SourceSpan> {
    let start = window.start_ms.max(span.start_ms);
    let end = window.end_ms.min(span.end_ms);
    (start < end).then(|| SourceSpan::new(start, end))
}

fn public_analysis_error(
    reason: &'static str,
    code: SpeechApplicationErrorCode,
    message: &'static str,
) -> ToolError {
    ToolError::new(super::static_tool_error_code(code.as_str()), message)
        .with_retryable(false)
        .with_details(json!({
            "reason": reason,
            "speech_code": code.as_str(),
            "project_unchanged": true,
        }))
}

async fn build_auto_audio_windows(
    handler: &ApplicationHandler,
    workspace: &Workspace,
    project: &Project,
    record: &speech_app::SpeechIndexRecord,
) -> Result<Vec<WindowedTranscriptInput>, ToolError> {
    let binding = record.binding.as_ref().ok_or_else(|| {
        public_analysis_error(
            "unbound_legacy_snapshot",
            SpeechApplicationErrorCode::StaleSnapshot,
            "自动音频窗口只支持已绑定可信转写的 schema 2 索引快照",
        )
    })?;
    if binding.transcripts.is_empty() {
        return Err(public_analysis_error(
            "missing_transcript_binding",
            SpeechApplicationErrorCode::InvalidSnapshot,
            "索引快照没有可用的源转写绑定",
        ));
    }
    let mut outputs = Vec::with_capacity(binding.transcripts.len());
    for entry in &binding.transcripts {
        let asset = project.asset(entry.asset_id).map_err(|_| {
            public_analysis_error(
                "asset_not_found",
                SpeechApplicationErrorCode::AssetMappingInvalid,
                "索引绑定的源素材不在当前项目中",
            )
        })?;
        if !asset.has_audio {
            return Err(public_analysis_error(
                "asset_without_audio",
                SpeechApplicationErrorCode::InvalidSnapshot,
                "源素材没有音频轨，无法转写或建立口播索引",
            ));
        }
        let duration_ms = frames_to_ms_checked(asset.frames, entry.rate).ok_or_else(|| {
            public_analysis_error(
                "invalid_duration",
                SpeechApplicationErrorCode::InvalidTiming,
                "无法根据素材帧数和帧率计算音频时长",
            )
        })?;
        if duration_ms == 0 || duration_ms > MAX_AUDIO_WINDOW_MS {
            return Err(public_analysis_error(
                "audio_analysis_duration_unsupported",
                SpeechApplicationErrorCode::InvalidRequest,
                "自动音频证据当前仅支持最长 600 秒素材；更长时间线请显式提供 audio_windows",
            ));
        }
        let transcript = crate::transcribe::load_verified_transcript(
            &workspace.asset_transcript_path(asset.id),
            &entry.cache_key,
        )
        .await
        .map_err(|error| {
            ToolError::new(
                super::static_tool_error_code(SpeechApplicationErrorCode::InvalidSnapshot.as_str()),
                "没有可用的可信源转写，请先对源素材执行本地转写",
            )
            .with_retryable(false)
            .with_details(json!({
                "reason": error.code.as_str(),
                "speech_code": "invalid_snapshot",
                "cache_code": error.code.as_str(),
                "asset_id": asset.id,
                "project_unchanged": true,
            }))
        })?;
        let analysis = crate::audio::analyze(
            handler.engines(),
            &workspace.source_path(asset),
            0,
            duration_ms,
        )
        .await
        .map_err(|_| {
            public_analysis_error(
                "audio_analysis_failed",
                SpeechApplicationErrorCode::InvalidSnapshot,
                "无法分析源素材音频（素材可能无音轨或无法解码）",
            )
        })?;
        let plan = plan_windows(&WindowPlanRequest {
            duration_ms,
            window_ms: AUTO_WINDOW_MS.min(duration_ms),
            overlap_ms: AUTO_WINDOW_OVERLAP_MS.min(AUTO_WINDOW_MS.min(duration_ms).saturating_sub(1)),
        })
        .map_err(|_| {
            public_analysis_error(
                "audio_window_plan_failed",
                SpeechApplicationErrorCode::InvalidRequest,
                "无法规划音频证据窗口",
            )
        })?;
        let mut windows = Vec::with_capacity(plan.windows.len());
        for planned in &plan.windows {
            let mut window = AnalysisWindow {
                window_id: planned.window_id.clone(),
                span: planned.span,
                engine: Some(transcript.engine.clone()),
                model: Some(entry.model_version.clone()),
                language: transcript
                    .language
                    .clone()
                    .or_else(|| entry.language.clone()),
                words: Vec::new(),
                segments: Vec::new(),
                events: Vec::new(),
            };
            for segment in &transcript.segments {
                let segment_span = SourceSpan::new(segment.start_ms, segment.end_ms);
                if let Some(clipped) = clip_span_to_window(planned.span, segment_span) {
                    if !segment.text.trim().is_empty()
                        && segment.text.chars().count() <= 256
                        && !segment.text.chars().any(char::is_control)
                    {
                        window.segments.push(crate::audio::windows::WindowSegment {
                            text: segment.text.clone(),
                            span: clipped,
                            confidence: None,
                        });
                    }
                }
                for word in &segment.words {
                    let word_span = SourceSpan::new(word.start_ms, word.end_ms);
                    let Some(clipped) = clip_span_to_window(planned.span, word_span) else {
                        continue;
                    };
                    if word.word.trim().is_empty()
                        || word.word.chars().count() > 256
                        || word.word.chars().any(char::is_control)
                    {
                        continue;
                    }
                    window.words.push(WindowWord {
                        text: word.word.clone(),
                        span: clipped,
                        confidence: None,
                    });
                }
            }
            for &(start_ms, end_ms) in &analysis.quiet_ms {
                let span = SourceSpan::new(start_ms, end_ms);
                if let Some(clipped) = clip_span_to_window(planned.span, span) {
                    window.events.push(crate::audio::windows::WindowEvent {
                        kind: EventKind::Quiet,
                        span: clipped,
                        confidence: Some(LOCAL_ACOUSTIC_PAUSE_CONFIDENCE),
                    });
                }
            }
            windows.push(window);
        }
        outputs.push(WindowedTranscriptInput {
            schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
            source_id: entry.source_id.clone(),
            duration_ms,
            windows,
        });
    }
    Ok(outputs)
}

fn default_speaker_profile(record: &speech_app::SpeechIndexRecord, project: &Project) -> SpeechSpeakerProfile {
    let rate = record
        .timing
        .rate
        .or(project.rate)
        .unwrap_or(Rate { num: 25, den: 1 });
    let fps = rate.native_fps().max(1.0);
    let median = ((0.48 * fps).round() as i64).max(1);
    let p90 = ((0.80 * fps).round() as i64).max(median);
    let min_breath = ((0.20 * fps).round() as i64).max(1).min(p90);
    let sentence_ids: Vec<String> = record
        .snapshot
        .clips
        .iter()
        .flat_map(|clip| clip.sentences.iter().map(|sentence| sentence.id.clone()))
        .collect();
    SpeechSpeakerProfile {
        speaker_id: "speaker-default".into(),
        sentence_ids,
        median_pause_frames: median,
        p90_pause_frames: p90,
        min_breath_frames: Some(min_breath),
        natural_keep_ratio: None,
        tight_keep_ratio: None,
        preserve_keep_ratio: None,
        confidence: Some(0.98),
    }
}

fn adopted_word_summary(candidate: &natural::NaturalAdoptedWordCandidate) -> Value {
    serde_json::to_value(candidate).unwrap_or(Value::Null)
}

fn adopted_pause_summary(candidate: &natural::NaturalPauseCandidate) -> Value {
    serde_json::to_value(candidate).unwrap_or(Value::Null)
}

fn analysis_record_result(record: &NaturalAnalysisRecord, replayed: bool) -> Value {
    let word_total = record.adopted_word_candidates.len();
    let pause_total = record.adopted_pause_candidates.len();
    let gap_total = record.evidence_gaps.len();
    let word_candidates: Vec<Value> = record
        .adopted_word_candidates
        .iter()
        .take(MAX_INLINE_ADOPTED_CANDIDATES)
        .map(adopted_word_summary)
        .collect();
    let pause_candidates: Vec<Value> = record
        .adopted_pause_candidates
        .iter()
        .take(MAX_INLINE_ADOPTED_CANDIDATES)
        .map(adopted_pause_summary)
        .collect();
    let gaps: Vec<Value> = record
        .evidence_gaps
        .iter()
        .take(MAX_INLINE_EVIDENCE_GAPS)
        .map(|gap| serde_json::to_value(gap).unwrap_or(Value::Null))
        .collect();
    let truncated = word_total > MAX_INLINE_ADOPTED_CANDIDATES
        || pause_total > MAX_INLINE_ADOPTED_CANDIDATES
        || gap_total > MAX_INLINE_EVIDENCE_GAPS;
    json!({
        "analysis_id": record.analysis_id,
        "replayed": replayed,
        "project_id": record.project_id,
        "revision_id": record.revision_id,
        "snapshot_id": record.snapshot_id,
        "binding_fingerprint": record.binding_fingerprint,
        "protection_fingerprint": record.protection_fingerprint,
        "audio_evidence_digest": record.audio_evidence_digest,
        "mode": record.mode,
        "planning_only": record.planning_only,
        "counts": {
            "candidates": record.candidate_report.candidates.len(),
            "adopted_word_candidates": word_total,
            "adopted_pause_candidates": pause_total,
            "evidence_gaps": gap_total,
            "audio_sources": record.audio_sources.len(),
        },
        "audio_sources": record.audio_sources,
        "candidate_summary": record.candidate_report.summary,
        "adopted_word_candidates": word_candidates,
        "adopted_pause_candidates": pause_candidates,
        "evidence_gaps": gaps,
        "evidence_gaps_truncated": gap_total > MAX_INLINE_EVIDENCE_GAPS,
        "truncated": truncated,
        "record_checksum": record.checksum,
        "next_step": if truncated {
            json!({
                "action": "speech_candidates",
                "input": {
                    "index_snapshot": record.snapshot_id,
                    "analysis_id": record.analysis_id,
                    "kind": "all",
                    "offset": 0,
                    "limit": 20,
                },
                "note": "返回量已截断；用 speech_candidates 分页读取全部采用候选与证据缺口。"
            })
        } else {
            Value::Null
        },
    })
}

fn compact_analysis_summary(record: &NaturalAnalysisRecord, replayed: bool) -> String {
    let mut text = format!(
        "analysis={} replayed={} mode={} planning_only={} revision={} snapshot={}\nwords={} pauses={} gaps={} candidates={}\n",
        record.analysis_id,
        replayed,
        record.mode.as_str(),
        record.planning_only,
        record.revision_id,
        record.snapshot_id,
        record.adopted_word_candidates.len(),
        record.adopted_pause_candidates.len(),
        record.evidence_gaps.len(),
        record.candidate_report.candidates.len(),
    );
    for candidate in record.adopted_word_candidates.iter().take(8) {
        let _ = std::fmt::Write::write_fmt(
            &mut text,
            format_args!(
                "word candidate={} clip={} words={}..{} source={:?} timeline={:?} conf={:.2}\n",
                candidate.candidate_id,
                candidate.clip_id,
                candidate.first_word_id,
                candidate.last_word_id,
                candidate.source_range,
                candidate.timeline_range,
                candidate.confidence.score,
            ),
        );
    }
    for candidate in record.adopted_pause_candidates.iter().take(8) {
        let _ = std::fmt::Write::write_fmt(
            &mut text,
            format_args!(
                "pause candidate={} clip={} pause={} removed_source={:?} removed_timeline={:?} conf={:.2}\n",
                candidate.candidate_id,
                candidate.clip_id,
                candidate.pause_id,
                candidate.removed_source_range,
                candidate.removed_timeline_range,
                candidate.confidence.score,
            ),
        );
    }
    for gap in record.evidence_gaps.iter().take(4) {
        let _ = std::fmt::Write::write_fmt(
            &mut text,
            format_args!(
                "gap reason={:?} clip={:?} pause={:?} detail={}\n",
                gap.reason, gap.clip_id, gap.pause_id, gap.detail
            ),
        );
    }
    text
}

impl ApplicationHandler {
    pub(crate) async fn handle_speech_analyze(
        &self,
        folder: &str,
        input: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let parsed = parse_speech_analyze_input(input)
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "speech_analyze 参数无效"))?;
        let project_id = validate_optional_project_id(parsed.project_id.as_deref(), "project_id")
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "project_id 需要有效的 UUID"))?;
        let options = parse_analyze_options(&parsed)
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "speech_analyze 参数无效"))?;
        let _guard = self.lock_store_gate(cancel).await?;
        ensure_not_cancelled(cancel)?;
        let (workspace, workspace_dir, snapshot, store) =
            self.locate_bound_workspace(folder, project_id).await?;
        let data_dir = store.data_dir().to_path_buf();
        drop(store);
        if snapshot.revisions.is_empty() {
            return Err(ToolError::new(
                ERR_REVISION_NOT_FOUND,
                "当前项目还没有时间线版本，请先转写源素材并建立明确的初始版本",
            )
            .with_retryable(false)
            .with_details(json!({
                "reason": "no_timeline",
                "speech_code": "revision_not_found",
                "available_versions": 0,
                "project_unchanged": true,
            })));
        }
        let record = speech_app::load_speech_index(&workspace, &parsed.index_snapshot)
            .map_err(speech_error_to_tool_error)?
            .ok_or_else(|| {
                ToolError::new("unknown_snapshot", "找不到指定的口播索引快照")
                    .with_retryable(false)
                    .with_details(json!({
                        "reason": "unknown_snapshot",
                        "speech_code": "unknown_snapshot",
                        "snapshot_id": parsed.index_snapshot,
                    }))
            })?;
        let resolved_revision_id =
            resolve_fixed_revision(&snapshot, &parsed.expected_revision, "expected_revision")?;
        let audio_windows = match options.audio_windows {
            Some(explicit) => explicit,
            None if parsed.auto_audio => {
                build_auto_audio_windows(self, &workspace, &snapshot, &record).await?
            }
            None => Vec::new(),
        };
        let speaker_profiles = match options.speaker_profiles {
            Some(profiles) => profiles,
            None => vec![default_speaker_profile(&record, &snapshot)],
        };
        let request = NaturalAnalysisRequest {
            project_id: snapshot.id,
            expected_revision: resolved_revision_id.to_string(),
            index_snapshot: parsed.index_snapshot.clone(),
            mode: options.mode,
            audio_windows,
            recording_demo_ranges: options.recording_demo_ranges,
            protected_ranges: options.protected_ranges,
            speaker_profiles,
            pause_contexts: options.pause_contexts,
            policy: options.policy,
        };
        let outcome = natural::analyze_natural_speech(&workspace, request)
            .await
            .map_err(speech_error_to_tool_error)?;
        ensure_not_cancelled(cancel)?;
        let summary = format!(
            "自然模式分析 {} · 词候选 {} · 停顿候选 {} · 缺口 {}{}",
            outcome.analysis_id,
            outcome.record.adopted_word_candidates.len(),
            outcome.record.adopted_pause_candidates.len(),
            outcome.record.evidence_gaps.len(),
            if outcome.replayed { " · 重放" } else { "" },
        );
        let full = analysis_record_result(&outcome.record, outcome.replayed);
        let result = if parsed.compact {
            Value::String(compact_analysis_summary(&outcome.record, outcome.replayed))
        } else {
            full
        };
        let project = crate::application::locate::ProjectSummary::from_project(
            &snapshot, &workspace_dir, None,
        );
        Ok(super::task_envelope(
            "speech_analyze",
            &project,
            &data_dir,
            &summary,
            result,
            Vec::new(),
        ))
    }

    pub(crate) async fn handle_speech_candidates(
        &self,
        folder: &str,
        input: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let parsed = parse_speech_candidates_input(input)
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "speech_candidates 参数无效"))?;
        let project_id = validate_optional_project_id(parsed.project_id.as_deref(), "project_id")
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "project_id 需要有效的 UUID"))?;
        let _guard = self.lock_store_gate(cancel).await?;
        ensure_not_cancelled(cancel)?;
        let (workspace, workspace_dir, snapshot, store) =
            self.locate_bound_workspace(folder, project_id).await?;
        let data_dir = store.data_dir().to_path_buf();
        drop(store);
        let record = speech_app::load_speech_index(&workspace, &parsed.index_snapshot)
            .map_err(speech_error_to_tool_error)?
            .ok_or_else(|| {
                ToolError::new("unknown_snapshot", "找不到指定的口播索引快照")
                    .with_retryable(false)
                    .with_details(json!({
                        "reason": "unknown_snapshot",
                        "speech_code": "unknown_snapshot",
                        "snapshot_id": parsed.index_snapshot,
                    }))
            })?;
        let analyses = natural::list_natural_analyses(&workspace)
            .map_err(speech_error_to_tool_error)?;
        let mut selected = Vec::new();
        let mut found_analysis = parsed.analysis_id.is_none();
        let kind_filter = parsed.kind.as_deref().unwrap_or("all");
        for analysis in &analyses {
            if analysis.snapshot_id != parsed.index_snapshot {
                continue;
            }
            if let Some(analysis_id) = &parsed.analysis_id {
                if &analysis.analysis_id != analysis_id {
                    continue;
                }
                found_analysis = true;
            }
            if matches!(kind_filter, "word" | "all") {
                for candidate in &analysis.adopted_word_candidates {
                    selected.push((
                        format!("{}:{}", candidate.candidate_id, analysis.analysis_id),
                        json!({
                            "analysis_id": analysis.analysis_id,
                            "kind": "word",
                            "candidate": adopted_word_summary(candidate),
                        }),
                    ));
                }
            }
            if matches!(kind_filter, "pause" | "all") {
                for candidate in &analysis.adopted_pause_candidates {
                    selected.push((
                        format!("{}:{}", candidate.candidate_id, analysis.analysis_id),
                        json!({
                            "analysis_id": analysis.analysis_id,
                            "kind": "pause",
                            "candidate": adopted_pause_summary(candidate),
                        }),
                    ));
                }
            }
        }
        if !found_analysis {
            return Err(ToolError::new(ERR_INVALID_REQUEST, "找不到指定的自然模式分析记录")
                .with_retryable(false)
                .with_details(json!({
                    "reason": "analysis_not_found",
                    "speech_code": "invalid_request",
                    "analysis_id": parsed.analysis_id,
                })));
        }
        selected.sort_by(|left, right| left.0.cmp(&right.0));
        let total = selected.len();
        let start = parsed.offset.min(total);
        let end = start.saturating_add(parsed.limit).min(total);
        let items: Vec<Value> = selected[start..end]
            .iter()
            .map(|(_, value)| value.clone())
            .collect();
        let next_offset = (end < total).then_some(end);
        let result = if parsed.compact {
            let mut text = format!(
                "candidates index={} total={} offset={} returned={} next={:?}\n",
                parsed.index_snapshot,
                total,
                start,
                items.len(),
                next_offset
            );
            for item in &items {
                let candidate_id = item["candidate"]["candidate_id"].as_str().unwrap_or("-");
                let clip = item["candidate"]["clip_id"].as_str().unwrap_or("-");
                let kind = item["kind"].as_str().unwrap_or("-");
                let _ = std::fmt::Write::write_fmt(
                    &mut text,
                    format_args!(
                        "{} candidate={} clip={} analysis={}\n",
                        kind, candidate_id, clip, item["analysis_id"]
                    ),
                );
            }
            Value::String(text)
        } else {
            json!({
                "index_snapshot": parsed.index_snapshot,
                "project_id": record.project_id,
                "revision_id": record.resolved_revision_id,
                "offset": start,
                "limit": parsed.limit,
                "total": total,
                "returned": items.len(),
                "next_offset": next_offset,
                "items": items,
            })
        };
        let summary = format!(
            "自然模式候选 {} 项 · 返回 {} 项",
            total,
            end.saturating_sub(start)
        );
        let project = crate::application::locate::ProjectSummary::from_project(
            &snapshot, &workspace_dir, None,
        );
        Ok(super::task_envelope(
            "speech_candidates",
            &project,
            &data_dir,
            &summary,
            result,
            Vec::new(),
        ))
    }
}

impl ApplicationHandler {
    pub(crate) async fn handle_speech_review(
        &self,
        folder: &str,
        input: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let parsed = parse_speech_review_input(input)
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "speech_review 参数无效"))?;
        let project_id = validate_optional_project_id(parsed.project_id.as_deref(), "project_id")
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "project_id 需要有效的 UUID"))?;
        let _guard = self.lock_store_gate(cancel).await?;
        ensure_not_cancelled(cancel)?;
        let (workspace, workspace_dir, snapshot, store) =
            self.locate_bound_workspace(folder, project_id).await?;
        let data_dir = store.data_dir().to_path_buf();
        drop(store);
        let revision_id = review_service::resolve_fixed_revision(&snapshot, &parsed.version)
            .map_err(review_error_to_tool_error)?;
        let prior_review = parse_nested::<SeamPriorReviewInput>(
            parsed.prior_review.as_ref(),
            "speech_review",
        )
        .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "speech_review.prior_review 无效"))?;
        let audio = parse_nested::<SeamAudioInput>(parsed.audio.as_ref(), "speech_review")
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "speech_review.audio 无效"))?;
        let options = SeamReviewOptions {
            audio,
            prior_review,
            prior_review_fingerprint: parsed.prior_review_fingerprint.clone(),
            generated_for: None,
        };
        let report = if let Some(seam_id) = &parsed.seam_id {
            review_service::build_revision_seam_review_for_id(
                &workspace,
                &snapshot,
                revision_id,
                seam_id,
                &options,
            )
        } else {
            review_service::build_revision_seam_review(
                &workspace,
                &snapshot,
                revision_id,
                &options,
                parsed.offset,
                parsed.limit,
            )
        }
        .map_err(review_error_to_tool_error)?;
        ensure_not_cancelled(cancel)?;
        let summary = format!(
            "接缝审片 v{} · {} 处接缝 · 返回 {} 条 · 高风险 {} · 未人工确认",
            report.revision_number,
            report.pagination.total_seams,
            report.pagination.returned,
            report.automatic_detection.summary.high_risk,
        );
        let result = if parsed.compact {
            Value::String(format!(
                "{}\ncontent_fingerprint={}\nmanual_status={:?} confirmed_by_human={} auto_approved={}",
                report.text_evidence,
                report.content_fingerprint,
                report.manual_judgment.status,
                report.manual_judgment.confirmed_by_human,
                report.manual_judgment.auto_approved,
            ))
        } else {
            serde_json::to_value(&report)
                .map_err(|_| ToolError::new(ERR_INTERNAL, "无法序列化风险报告"))?
        };
        let project = crate::application::locate::ProjectSummary::from_project(
            &snapshot, &workspace_dir, None,
        );
        Ok(super::task_envelope(
            "speech_review",
            &project,
            &data_dir,
            &summary,
            result,
            Vec::new(),
        ))
    }

    pub(crate) async fn handle_speech_audition(
        &self,
        folder: &str,
        input: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let parsed = parse_speech_audition_input(input)
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "speech_audition 参数无效"))?;
        let project_id = validate_optional_project_id(parsed.project_id.as_deref(), "project_id")
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "project_id 需要有效的 UUID"))?;
        let _guard = self.lock_store_gate(cancel).await?;
        ensure_not_cancelled(cancel)?;
        let (workspace, workspace_dir, snapshot, store) =
            self.locate_bound_workspace(folder, project_id).await?;
        let data_dir = store.data_dir().to_path_buf();
        drop(store);
        let revision_id = review_service::resolve_fixed_revision(&snapshot, &parsed.version)
            .map_err(review_error_to_tool_error)?;
        let outcome = review_service::ensure_seam_audition(
            self.engines(),
            &workspace,
            revision_id,
            &parsed.seam_id,
            parsed.context_ms,
        )
        .await
        .map_err(review_error_to_tool_error)?;
        ensure_not_cancelled(cancel)?;
        let cache_key = outcome.manifest.cache_key.clone();
        let audio_references = json!([
            {
                "side": "a",
                "role": outcome.manifest.a.role,
                "revision_id": outcome.manifest.a.revision_id,
                "audio_url": outcome.manifest.a.audio_url,
                "workspace_relative_audio": format!("review/auditions/{cache_key}/a.m4a"),
                "artifact_sha256": outcome.manifest.a.artifact_sha256,
                "size_bytes": outcome.manifest.a.size_bytes,
                "codec": outcome.manifest.a.codec,
                "sample_rate": outcome.manifest.a.sample_rate,
                "channels": outcome.manifest.a.channels,
                "cut_marker_ms": outcome.manifest.a.cut_marker_ms,
                "window_start_ms": outcome.manifest.a.window_start_ms,
                "window_end_ms": outcome.manifest.a.window_end_ms,
                "window_duration_ms": outcome.manifest.a.window_duration_ms,
                "truncated_start": outcome.manifest.a.truncated_start,
                "truncated_end": outcome.manifest.a.truncated_end,
            },
            {
                "side": "b",
                "role": outcome.manifest.b.role,
                "revision_id": outcome.manifest.b.revision_id,
                "audio_url": outcome.manifest.b.audio_url,
                "workspace_relative_audio": format!("review/auditions/{cache_key}/b.m4a"),
                "artifact_sha256": outcome.manifest.b.artifact_sha256,
                "size_bytes": outcome.manifest.b.size_bytes,
                "codec": outcome.manifest.b.codec,
                "sample_rate": outcome.manifest.b.sample_rate,
                "channels": outcome.manifest.b.channels,
                "cut_marker_ms": outcome.manifest.b.cut_marker_ms,
                "window_start_ms": outcome.manifest.b.window_start_ms,
                "window_end_ms": outcome.manifest.b.window_end_ms,
                "window_duration_ms": outcome.manifest.b.window_duration_ms,
                "truncated_start": outcome.manifest.b.truncated_start,
                "truncated_end": outcome.manifest.b.truncated_end,
            }
        ]);
        let verified_audio = if let Some(side) = parsed.side.as_deref() {
            let label = SeamAuditionSideLabel::parse(side).ok_or_else(|| {
                ToolError::new(ERR_INVALID_REQUEST, "speech_audition.side 仅支持 a/b")
            })?;
            let (_, audio) = review_service::load_seam_audition_audio(
                self.engines(),
                &workspace,
                revision_id,
                &parsed.seam_id,
                label,
                parsed.context_ms,
            )
            .await
            .map_err(review_error_to_tool_error)?;
            json!({
                "side": audio.side.as_str(),
                "revision_id": audio.revision_id,
                "seam_id": audio.seam_id,
                "cut_marker_ms": audio.cut_marker_ms,
                "input_fingerprint": audio.input_fingerprint,
                "content_sha256": audio.content_sha256,
                "size_bytes": audio.bytes.len(),
                "audio_note": "MCP 仅返回校验后的引用与摘要，不内联音频字节；用本机相对 audio_url 或工作区相对文件打开试听",
            })
        } else {
            Value::Null
        };
        let mut result = serde_json::to_value(&outcome)
            .map_err(|_| ToolError::new(ERR_INTERNAL, "无法序列化试听清单"))?;
        if let Some(object) = result.as_object_mut() {
            object.insert("audio_references".into(), audio_references.clone());
            object.insert("verified_audio".into(), verified_audio.clone());
            object.insert(
                "approval_note".into(),
                json!("试听生成不记录人工认可；approval 字段保持 false"),
            );
        }
        let summary = format!(
            "接缝试听 v{} · {} · 缓存{}",
            outcome.manifest.child_revision_number,
            parsed.seam_id,
            if outcome.cache.hit { "命中" } else { "生成" },
        );
        let result = if parsed.compact {
            let a = &outcome.manifest.a;
            let b = &outcome.manifest.b;
            Value::String(format!(
                "seam={} parent={} child={} context_ms={} hit={} cut_marker_ms={} a={} b={}",
                parsed.seam_id,
                outcome.manifest.parent_revision_id,
                outcome.manifest.child_revision_id,
                outcome.manifest.context_ms,
                outcome.cache.hit,
                outcome.manifest.a.cut_marker_ms,
                a.audio_url,
                b.audio_url,
            ))
        } else {
            result
        };
        let project = crate::application::locate::ProjectSummary::from_project(
            &snapshot, &workspace_dir, None,
        );
        Ok(super::task_envelope(
            "speech_audition",
            &project,
            &data_dir,
            &summary,
            result,
            Vec::new(),
        ))
    }

    pub(crate) async fn handle_speech_preview_retry(
        &self,
        folder: &str,
        input: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        let parsed = parse_speech_preview_retry_input(input)
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "speech_preview_retry 参数无效"))?;
        let project_id = validate_optional_project_id(parsed.project_id.as_deref(), "project_id")
            .map_err(|_| ToolError::new(ERR_INVALID_REQUEST, "project_id 需要有效的 UUID"))?;
        let _guard = self.lock_store_gate(cancel).await?;
        ensure_not_cancelled(cancel)?;
        let (workspace, workspace_dir, snapshot, store) =
            self.locate_bound_workspace(folder, project_id).await?;
        let data_dir = store.data_dir().to_path_buf();
        drop(store);
        let revision_id = review_service::resolve_fixed_revision(&snapshot, &parsed.version)
            .map_err(review_error_to_tool_error)?;
        let outcome = review_service::retry_revision_preview(
            self.engines(),
            &workspace,
            snapshot.id,
            revision_id,
        )
        .await
        .map_err(review_error_to_tool_error)?;
        ensure_not_cancelled(cancel)?;
        let summary = format!(
            "固定版本预览{} · v{} · 状态 {}",
            if outcome.preview_changed { "已重试" } else { "检查" },
            outcome.revision_number,
            super::preview_state_name(outcome.state),
        );
        let result = if parsed.compact {
            Value::String(format!(
                "revision={} number={} state={} outcome={} preview_changed={} new_version={} version_count={}",
                outcome.revision_id,
                outcome.revision_number,
                super::preview_state_name(outcome.state),
                outcome.outcome,
                outcome.preview_changed,
                outcome.new_version,
                outcome.version_count,
            ))
        } else {
            serde_json::to_value(&outcome)
                .map_err(|_| ToolError::new(ERR_INTERNAL, "无法序列化预览重试结果"))?
        };
        let snapshot_after = workspace.snapshot().await;
        let project = crate::application::locate::ProjectSummary::from_project(
            &snapshot_after, &workspace_dir, None,
        );
        Ok(super::task_envelope(
            "speech_preview_retry",
            &project,
            &data_dir,
            &summary,
            result,
            Vec::new(),
        ))
    }
}
