//! T29-A：`cutline.speech.v1` 口播 Edit IR 的纯解析与语义校验。
//!
//! 本模块只接收调用者显式传入的只读 [`SpeechSnapshot`]，不会隐式读取当前项目或
//! 当前 Revision。请求只允许引用快照里的片段实例、词、句、接缝与镜头 ID；任何
//! 手算时间、帧区间、偏移或底层操作字段都会被结构化拒绝。校验不会修改输入。
//!
//! 注意：本步只完成 A（纯契约），不编译为区间操作，不接入持久化/API/Pi。

use std::{
    collections::HashMap,
    fmt,
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Request schema identifier for the v1 speech Edit IR.
pub const SPEECH_EDIT_SCHEMA_V1: &str = "cutline.speech.v1";

const ROOT_FIELDS: &[&str] = &[
    "schema",
    "project_id",
    "expected_revision",
    "index_snapshot",
    "request_id",
    "edits",
];
const REMOVE_WORDS_FIELDS: &[&str] = &["op", "clip", "first", "last_inclusive"];
const RESTORE_PAUSE_FIELDS: &[&str] = &["op", "join", "amount"];
const COVER_SPEECH_FIELDS: &[&str] = &["op", "clip", "sentence", "shot"];
const OPERATIONS: &[&str] = &["remove_words", "restore_pause", "cover_speech"];

/// Fields that models may try to smuggle in as manually calculated timing,
/// frame coordinates, offsets, or low-level operations. They are still
/// rejected as unknown fields, with this distinction recorded in the context.
const FORBIDDEN_MANUAL_FIELDS: &[&str] = &[
    "start_frame",
    "end_frame",
    "frame",
    "frames",
    "start_ms",
    "end_ms",
    "ms",
    "at_ms",
    "in_ms",
    "duration_ms",
    "duration_frames",
    "offset",
    "offsets",
    "offset_ms",
    "speed",
    "source",
    "timeline",
    "start",
    "end",
    "range",
    "ranges",
    "seconds",
    "operations",
    "keep_segments",
    "cut_segments",
    "trim_silences",
    "overlay_ops",
    "caption_ops",
    "cue_ops",
    "in_frame",
    "out_frame",
];

/// Structured error codes returned by parsing and semantic validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechEditErrorCode {
    InvalidJson,
    InvalidType,
    MissingField,
    UnknownField,
    InvalidValue,
    EmptyEdits,
    UnsupportedSchema,
    UnsupportedOperation,
    UnknownSnapshot,
    ProjectMismatch,
    RevisionMismatch,
    InvalidSnapshot,
    UnknownClip,
    UnknownWord,
    UnknownSentence,
    UnknownJoin,
    UnknownShot,
    CrossInstanceReference,
    WordsNotSameSentence,
    WordOrderReversed,
    InvalidAmount,
    JoinDisappeared,
    JoinSourceMismatch,
    JoinNoBreath,
    LockedRegion,
    OverlappingIntent,
    // T29-B compile/record layer errors.
    StaleSnapshot,
    MissingTiming,
    InvalidTiming,
    TimingMismatch,
    InvalidSpeed,
    NonIntegralFrame,
    NoSourceMargin,
    NoRecoverableRange,
    RequestIdConflict,
    UnsupportedCompile,
}

impl SpeechEditErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidJson => "invalid_json",
            Self::InvalidType => "invalid_type",
            Self::MissingField => "missing_field",
            Self::UnknownField => "unknown_field",
            Self::InvalidValue => "invalid_value",
            Self::EmptyEdits => "empty_edits",
            Self::UnsupportedSchema => "unsupported_schema",
            Self::UnsupportedOperation => "unsupported_operation",
            Self::UnknownSnapshot => "unknown_snapshot",
            Self::ProjectMismatch => "project_mismatch",
            Self::RevisionMismatch => "revision_mismatch",
            Self::InvalidSnapshot => "invalid_snapshot",
            Self::UnknownClip => "unknown_clip",
            Self::UnknownWord => "unknown_word",
            Self::UnknownSentence => "unknown_sentence",
            Self::UnknownJoin => "unknown_join",
            Self::UnknownShot => "unknown_shot",
            Self::CrossInstanceReference => "cross_instance_reference",
            Self::WordsNotSameSentence => "words_not_same_sentence",
            Self::WordOrderReversed => "word_order_reversed",
            Self::InvalidAmount => "invalid_amount",
            Self::JoinDisappeared => "join_disappeared",
            Self::JoinSourceMismatch => "join_source_mismatch",
            Self::JoinNoBreath => "join_no_breath",
            Self::LockedRegion => "locked_region",
            Self::OverlappingIntent => "overlapping_intent",
            Self::StaleSnapshot => "stale_snapshot",
            Self::MissingTiming => "missing_timing",
            Self::InvalidTiming => "invalid_timing",
            Self::TimingMismatch => "timing_mismatch",
            Self::InvalidSpeed => "invalid_speed",
            Self::NonIntegralFrame => "non_integral_frame",
            Self::NoSourceMargin => "no_source_margin",
            Self::NoRecoverableRange => "no_recoverable_range",
            Self::RequestIdConflict => "request_id_conflict",
            Self::UnsupportedCompile => "unsupported_compile",
        }
    }
}

impl fmt::Display for SpeechEditErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A structured request validation error with an error code, JSON field path,
/// human-readable message, and context object carrying relevant IDs/values.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeechEditError {
    pub code: SpeechEditErrorCode,
    pub path: String,
    pub message: String,
    pub context: Value,
}

impl SpeechEditError {
    pub fn new(
        code: SpeechEditErrorCode,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            path: path.into(),
            message: message.into(),
            context: Value::Object(Map::new()),
        }
    }

    pub fn with_context(mut self, context: Value) -> Self {
        self.context = context;
        self
    }
}

impl fmt::Display for SpeechEditError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} at {}: {}", self.code, self.path, self.message)
    }
}

impl std::error::Error for SpeechEditError {}

/// Read-only speech index snapshot explicitly passed by the caller.
///
/// Vector order inside each sentence defines word order. IDs are global within
/// the snapshot and must be unique; duplicate or empty IDs make the snapshot
/// invalid rather than silently picking one object.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechSnapshot {
    /// Snapshot/index ID; request `index_snapshot` must match exactly.
    pub snapshot_id: String,
    pub project_id: String,
    /// Revision ID this index was built from; request `expected_revision` must match.
    pub revision_id: String,
    #[serde(default)]
    pub clips: Vec<SpeechClip>,
    #[serde(default)]
    pub joins: Vec<SpeechJoin>,
    #[serde(default)]
    pub shots: Vec<SpeechShot>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechClip {
    pub id: String,
    #[serde(default)]
    pub sentences: Vec<SpeechSentence>,
    /// User lock or protected region covering the whole clip instance.
    #[serde(default)]
    pub locked: bool,
    /// Explicit protected-region alias; either flag blocks edits in the region.
    #[serde(default)]
    pub protected: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechSentence {
    pub id: String,
    #[serde(default)]
    pub words: Vec<SpeechWord>,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub protected: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechWord {
    pub id: String,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub protected: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechJoinState {
    #[default]
    Available,
    Disappeared,
}

/// Existing join/seam record in the snapshot.
///
/// `one_breath` is only accepted when this record still exists, both sides refer
/// to the same source, and the original recording still has breath available.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechJoin {
    pub id: String,
    pub left_source: String,
    pub right_source: String,
    pub breath_available: bool,
    #[serde(default)]
    pub state: SpeechJoinState,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub protected: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechShot {
    pub id: String,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub protected: bool,
}

/// The only currently allowed restore-pause amount. Exact numeric durations or
/// offsets are intentionally not part of v1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestorePauseAmount {
    OneBreath,
}

/// Parsed and validated `cutline.speech.v1` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechEditRequest {
    pub schema: String,
    pub project_id: String,
    pub expected_revision: String,
    pub index_snapshot: String,
    pub request_id: String,
    pub edits: Vec<SpeechEdit>,
}

/// Object-reference-only speech edit intent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum SpeechEdit {
    RemoveWords {
        clip: String,
        first: String,
        last_inclusive: String,
    },
    RestorePause {
        join: String,
        amount: RestorePauseAmount,
    },
    CoverSpeech {
        clip: String,
        sentence: String,
        shot: String,
    },
}

/// Parse a JSON text request and run full semantic validation against the
/// explicitly supplied snapshot.
pub fn parse_speech_request_json(
    input: &str,
    snapshot: &SpeechSnapshot,
) -> Result<SpeechEditRequest, SpeechEditError> {
    let value: Value = serde_json::from_str(input).map_err(|error| {
        SpeechEditError::new(
            SpeechEditErrorCode::InvalidJson,
            "$",
            format!("JSON 解析失败：{error}"),
        )
        .with_context(json!({
            "line": error.line(),
            "column": error.column(),
        }))
    })?;
    validate_speech_request_value(&value, snapshot)
}

/// Strict structural parse only (no snapshot checks). Unknown fields and bad
/// types return structured errors and the input `Value` is left untouched.
pub fn parse_speech_request_value(value: &Value) -> Result<SpeechEditRequest, SpeechEditError> {
    let object = value.as_object().ok_or_else(|| {
        invalid_type("$", "object", value)
    })?;
    reject_unknown_fields(object, "$", ROOT_FIELDS, None)?;

    let schema = required_non_empty_string(object, "$", "schema")?;
    if schema != SPEECH_EDIT_SCHEMA_V1 {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::UnsupportedSchema,
            "$.schema",
            format!("不支持的请求协议：{schema}"),
        )
        .with_context(json!({
            "expected": SPEECH_EDIT_SCHEMA_V1,
            "actual": schema,
        })));
    }
    let project_id = required_non_empty_string(object, "$", "project_id")?;
    let expected_revision = required_non_empty_string(object, "$", "expected_revision")?;
    let index_snapshot = required_non_empty_string(object, "$", "index_snapshot")?;
    let request_id = required_non_empty_string(object, "$", "request_id")?;

    let edits_value = object.get("edits").ok_or_else(|| missing_field("$.edits"))?;
    let edits_array = edits_value.as_array().ok_or_else(|| {
        invalid_type("$.edits", "array", edits_value)
    })?;
    if edits_array.is_empty() {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::EmptyEdits,
            "$.edits",
            "edits 至少需要一条引用对象的编辑意图",
        )
        .with_context(json!({"min_items": 1})));
    }

    let mut edits = Vec::with_capacity(edits_array.len());
    for (index, edit_value) in edits_array.iter().enumerate() {
        edits.push(parse_edit_value(index, edit_value)?);
    }

    Ok(SpeechEditRequest {
        schema,
        project_id,
        expected_revision,
        index_snapshot,
        request_id,
        edits,
    })
}

/// Run full parse + semantic validation directly from a JSON `Value`.
/// The supplied `value` is borrowed and never modified.
pub fn validate_speech_request_value(
    value: &Value,
    snapshot: &SpeechSnapshot,
) -> Result<SpeechEditRequest, SpeechEditError> {
    let request = parse_speech_request_value(value)?;
    validate_speech_request(&request, snapshot)?;
    Ok(request)
}

/// Validate an already-parsed request against the explicit snapshot.
pub fn validate_speech_request(
    request: &SpeechEditRequest,
    snapshot: &SpeechSnapshot,
) -> Result<(), SpeechEditError> {
    validate_envelope(request, snapshot)?;
    let index = SnapshotIndex::build(snapshot)?;
    let mut resolved: Vec<ResolvedIntent> = Vec::with_capacity(request.edits.len());

    for (edit_index, edit) in request.edits.iter().enumerate() {
        let edit_path = format!("$.edits[{edit_index}]");
        let intent = match edit {
            SpeechEdit::RemoveWords {
                clip,
                first,
                last_inclusive,
            } => resolve_remove_words(
                &index,
                snapshot,
                edit_index,
                &edit_path,
                clip,
                first,
                last_inclusive,
            )?,
            SpeechEdit::RestorePause { join, amount } => resolve_restore_pause(
                &index,
                edit_index,
                &edit_path,
                join,
                *amount,
            )?,
            SpeechEdit::CoverSpeech {
                clip,
                sentence,
                shot,
            } => resolve_cover_speech(
                &index,
                snapshot,
                edit_index,
                &edit_path,
                clip,
                sentence,
                shot,
            )?,
        };
        check_overlap(&intent, &resolved, &edit_path)?;
        resolved.push(intent);
    }
    Ok(())
}

fn validate_envelope(
    request: &SpeechEditRequest,
    snapshot: &SpeechSnapshot,
) -> Result<(), SpeechEditError> {
    if request.schema != SPEECH_EDIT_SCHEMA_V1 {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::UnsupportedSchema,
            "$.schema",
            format!("不支持的请求协议：{}", request.schema),
        )
        .with_context(json!({
            "expected": SPEECH_EDIT_SCHEMA_V1,
            "actual": request.schema,
        })));
    }
    for (field, value) in [
        ("project_id", snapshot.project_id.as_str()),
        ("revision_id", snapshot.revision_id.as_str()),
        ("snapshot_id", snapshot.snapshot_id.as_str()),
    ] {
        if value.trim().is_empty() {
            return Err(invalid_snapshot("snapshot", field, "empty_field"));
        }
        if value != value.trim() {
            return Err(invalid_snapshot("snapshot", field, "padded_field"));
        }
    }
    for (field, value) in [
        ("project_id", request.project_id.as_str()),
        ("expected_revision", request.expected_revision.as_str()),
        ("index_snapshot", request.index_snapshot.as_str()),
        ("request_id", request.request_id.as_str()),
    ] {
        if value.trim().is_empty() {
            return Err(SpeechEditError::new(
                SpeechEditErrorCode::InvalidValue,
                format!("$.{field}"),
                format!("{field} 不能为空"),
            )
            .with_context(json!({"field": field, "reason": "must be non-empty"})));
        }
        if value != value.trim() {
            return Err(SpeechEditError::new(
                SpeechEditErrorCode::InvalidValue,
                format!("$.{field}"),
                format!("{field} 不能包含首尾空白"),
            )
            .with_context(json!({"field": field, "reason": "must not have surrounding whitespace"})));
        }
    }
    if request.edits.is_empty() {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::EmptyEdits,
            "$.edits",
            "edits 至少需要一条引用对象的编辑意图",
        )
        .with_context(json!({"min_items": 1})));
    }

    if request.project_id != snapshot.project_id {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::ProjectMismatch,
            "$.project_id",
            format!(
                "project_id 与索引快照不匹配：{} != {}",
                request.project_id, snapshot.project_id
            ),
        )
        .with_context(json!({
            "request_project_id": request.project_id,
            "snapshot_project_id": snapshot.project_id,
        })));
    }
    if request.index_snapshot != snapshot.snapshot_id {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::UnknownSnapshot,
            "$.index_snapshot",
            format!("索引快照不存在：{}", request.index_snapshot),
        )
        .with_context(json!({
            "requested": request.index_snapshot,
            "known": snapshot.snapshot_id,
        })));
    }
    if request.expected_revision != snapshot.revision_id {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::RevisionMismatch,
            "$.expected_revision",
            format!(
                "expected_revision 与索引快照版本不一致：{} != {}",
                request.expected_revision, snapshot.revision_id
            ),
        )
        .with_context(json!({
            "expected_revision": request.expected_revision,
            "snapshot_revision": snapshot.revision_id,
        })));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct SentenceLocation {
    clip_idx: usize,
    sentence_idx: usize,
}

#[derive(Clone, Copy)]
struct WordLocation {
    clip_idx: usize,
    sentence_idx: usize,
    word_idx: usize,
}

struct SnapshotIndex<'a> {
    clips: HashMap<&'a str, usize>,
    sentences: HashMap<&'a str, SentenceLocation>,
    words: HashMap<&'a str, WordLocation>,
    joins: HashMap<&'a str, &'a SpeechJoin>,
    shots: HashMap<&'a str, &'a SpeechShot>,
}

impl<'a> SnapshotIndex<'a> {
    fn build(snapshot: &'a SpeechSnapshot) -> Result<Self, SpeechEditError> {
        let mut index = Self {
            clips: HashMap::new(),
            sentences: HashMap::new(),
            words: HashMap::new(),
            joins: HashMap::new(),
            shots: HashMap::new(),
        };
        // All object IDs share one namespace: a word and a sentence (or join/shot/clip)
        // must never resolve to the same token.
        let mut global_ids: HashMap<&'a str, &'static str> = HashMap::new();
        for (clip_idx, clip) in snapshot.clips.iter().enumerate() {
            register_global_id(&mut global_ids, &clip.id, "clip")?;
            index.clips.insert(clip.id.as_str(), clip_idx);
            for (sentence_idx, sentence) in clip.sentences.iter().enumerate() {
                register_global_id(&mut global_ids, &sentence.id, "sentence")?;
                index.sentences.insert(
                    sentence.id.as_str(),
                    SentenceLocation {
                        clip_idx,
                        sentence_idx,
                    },
                );
                for (word_idx, word) in sentence.words.iter().enumerate() {
                    register_global_id(&mut global_ids, &word.id, "word")?;
                    index.words.insert(
                        word.id.as_str(),
                        WordLocation {
                            clip_idx,
                            sentence_idx,
                            word_idx,
                        },
                    );
                }
            }
        }
        for join in &snapshot.joins {
            register_global_id(&mut global_ids, &join.id, "join")?;
            validate_join_sources(join)?;
            index.joins.insert(join.id.as_str(), join);
        }
        for shot in &snapshot.shots {
            register_global_id(&mut global_ids, &shot.id, "shot")?;
            index.shots.insert(shot.id.as_str(), shot);
        }
        Ok(index)
    }
}

fn register_global_id<'a>(
    seen: &mut HashMap<&'a str, &'static str>,
    id: &'a str,
    kind: &'static str,
) -> Result<(), SpeechEditError> {
    require_snapshot_id(id, kind)?;
    if let Some(previous_kind) = seen.get(id) {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::InvalidSnapshot,
            "snapshot",
            format!(
                "索引快照 ID 冲突：{kind} {id} 与已有 {previous_kind} 同名"
            ),
        )
        .with_context(json!({
            "kind": kind,
            "id": id,
            "reason": "duplicate_id",
            "conflicting_kind": previous_kind,
        })));
    }
    seen.insert(id, kind);
    Ok(())
}

fn validate_join_sources(join: &SpeechJoin) -> Result<(), SpeechEditError> {
    for (field, value) in [
        ("left_source", join.left_source.as_str()),
        ("right_source", join.right_source.as_str()),
    ] {
        if value.trim().is_empty() {
            return Err(SpeechEditError::new(
                SpeechEditErrorCode::InvalidSnapshot,
                "snapshot",
                format!("索引快照无效：join {} 的 {field} 不能为空", join.id),
            )
            .with_context(json!({
                "kind": "join",
                "id": join.id,
                "field": field,
                "reason": "empty_source",
            })));
        }
        if value != value.trim() {
            return Err(SpeechEditError::new(
                SpeechEditErrorCode::InvalidSnapshot,
                "snapshot",
                format!("索引快照无效：join {} 的 {field} 不能包含首尾空白", join.id),
            )
            .with_context(json!({
                "kind": "join",
                "id": join.id,
                "field": field,
                "reason": "padded_source",
            })));
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
enum ResolvedIntent {
    RemoveWords {
        edit_index: usize,
        clip: String,
        sentence: String,
        first: String,
        last_inclusive: String,
        start_idx: usize,
        end_idx: usize,
    },
    RestorePause {
        edit_index: usize,
        join: String,
    },
    CoverSpeech {
        edit_index: usize,
        clip: String,
        sentence: String,
        shot: String,
    },
}

impl ResolvedIntent {
    fn edit_index(&self) -> usize {
        match self {
            Self::RemoveWords { edit_index, .. }
            | Self::RestorePause { edit_index, .. }
            | Self::CoverSpeech { edit_index, .. } => *edit_index,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::RemoveWords { .. } => "remove_words",
            Self::RestorePause { .. } => "restore_pause",
            Self::CoverSpeech { .. } => "cover_speech",
        }
    }
}

fn resolve_remove_words<'a>(
    index: &SnapshotIndex<'a>,
    snapshot: &'a SpeechSnapshot,
    edit_index: usize,
    edit_path: &str,
    clip_id: &str,
    first_id: &str,
    last_id: &str,
) -> Result<ResolvedIntent, SpeechEditError> {
    let clip_idx = *index.clips.get(clip_id).ok_or_else(|| {
        SpeechEditError::new(
            SpeechEditErrorCode::UnknownClip,
            format!("{edit_path}.clip"),
            format!("找不到片段实例：{clip_id}"),
        )
        .with_context(json!({"kind": "clip", "id": clip_id}))
    })?;
    let clip = &snapshot.clips[clip_idx];

    let first_loc = *index.words.get(first_id).ok_or_else(|| {
        SpeechEditError::new(
            SpeechEditErrorCode::UnknownWord,
            format!("{edit_path}.first"),
            format!("找不到起点词：{first_id}"),
        )
        .with_context(json!({"kind": "word", "id": first_id}))
    })?;
    if first_loc.clip_idx != clip_idx {
        let actual_clip = &snapshot.clips[first_loc.clip_idx].id;
        return Err(cross_instance(
            format!("{edit_path}.first"),
            "word",
            first_id,
            clip_id,
            actual_clip,
        ));
    }

    let last_loc = *index.words.get(last_id).ok_or_else(|| {
        SpeechEditError::new(
            SpeechEditErrorCode::UnknownWord,
            format!("{edit_path}.last_inclusive"),
            format!("找不到终点词：{last_id}"),
        )
        .with_context(json!({"kind": "word", "id": last_id}))
    })?;
    if last_loc.clip_idx != clip_idx {
        let actual_clip = &snapshot.clips[last_loc.clip_idx].id;
        return Err(cross_instance(
            format!("{edit_path}.last_inclusive"),
            "word",
            last_id,
            clip_id,
            actual_clip,
        ));
    }

    let first_sentence = &clip.sentences[first_loc.sentence_idx];
    let last_sentence = &clip.sentences[last_loc.sentence_idx];
    if first_loc.sentence_idx != last_loc.sentence_idx {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::WordsNotSameSentence,
            format!("{edit_path}.last_inclusive"),
            format!(
                "首尾词必须位于同一句：{first_id} 在 {}，{last_id} 在 {}",
                first_sentence.id, last_sentence.id
            ),
        )
        .with_context(json!({
            "clip": clip_id,
            "first": first_id,
            "last_inclusive": last_id,
            "first_sentence": first_sentence.id,
            "last_sentence": last_sentence.id,
        })));
    }
    if first_loc.word_idx > last_loc.word_idx {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::WordOrderReversed,
            format!("{edit_path}.last_inclusive"),
            format!(
                "词序非法：{first_id}（下标 {}）在 {last_id}（下标 {}）之后",
                first_loc.word_idx, last_loc.word_idx
            ),
        )
        .with_context(json!({
            "clip": clip_id,
            "sentence": first_sentence.id,
            "first": first_id,
            "last_inclusive": last_id,
            "first_index": first_loc.word_idx,
            "last_index": last_loc.word_idx,
        })));
    }

    if let Some(reason) = lock_reason(clip.locked, clip.protected) {
        return Err(locked_region(
            format!("{edit_path}.clip"),
            "clip",
            &clip.id,
            reason,
            json!({"clip": clip_id}),
        ));
    }
    if let Some(reason) = lock_reason(first_sentence.locked, first_sentence.protected) {
        return Err(locked_region(
            format!("{edit_path}.first"),
            "sentence",
            &first_sentence.id,
            reason,
            json!({
                "clip": clip_id,
                "sentence": first_sentence.id,
                "first": first_id,
                "last_inclusive": last_id,
            }),
        ));
    }
    for word_idx in first_loc.word_idx..=last_loc.word_idx {
        let word = &first_sentence.words[word_idx];
        if let Some(reason) = lock_reason(word.locked, word.protected) {
            let field = if word_idx == first_loc.word_idx {
                "first"
            } else if word_idx == last_loc.word_idx {
                "last_inclusive"
            } else {
                "first"
            };
            return Err(locked_region(
                format!("{edit_path}.{field}"),
                "word",
                &word.id,
                reason,
                json!({
                    "clip": clip_id,
                    "sentence": first_sentence.id,
                    "first": first_id,
                    "last_inclusive": last_id,
                    "word": word.id,
                }),
            ));
        }
    }

    Ok(ResolvedIntent::RemoveWords {
        edit_index,
        clip: clip_id.to_owned(),
        sentence: first_sentence.id.clone(),
        first: first_id.to_owned(),
        last_inclusive: last_id.to_owned(),
        start_idx: first_loc.word_idx,
        end_idx: last_loc.word_idx,
    })
}

fn resolve_restore_pause<'a>(
    index: &SnapshotIndex<'a>,
    edit_index: usize,
    edit_path: &str,
    join_id: &str,
    _amount: RestorePauseAmount,
) -> Result<ResolvedIntent, SpeechEditError> {
    let join = *index.joins.get(join_id).ok_or_else(|| {
        SpeechEditError::new(
            SpeechEditErrorCode::UnknownJoin,
            format!("{edit_path}.join"),
            format!("找不到接缝：{join_id}"),
        )
        .with_context(json!({"kind": "join", "id": join_id}))
    })?;
    if join.state == SpeechJoinState::Disappeared {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::JoinDisappeared,
            format!("{edit_path}.join"),
            format!("接缝已消失，不能恢复：{join_id}"),
        )
        .with_context(json!({
            "kind": "join",
            "id": join_id,
            "state": "disappeared",
        })));
    }
    if join.left_source != join.right_source {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::JoinSourceMismatch,
            format!("{edit_path}.join"),
            format!("接缝两侧来源不匹配：{join_id}"),
        )
        .with_context(json!({
            "kind": "join",
            "id": join_id,
            "left_source": join.left_source,
            "right_source": join.right_source,
        })));
    }
    if !join.breath_available {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::JoinNoBreath,
            format!("{edit_path}.join"),
            format!("接缝没有可用的原始换气：{join_id}"),
        )
        .with_context(json!({
            "kind": "join",
            "id": join_id,
            "breath_available": false,
        })));
    }
    if let Some(reason) = lock_reason(join.locked, join.protected) {
        return Err(locked_region(
            format!("{edit_path}.join"),
            "join",
            &join.id,
            reason,
            json!({"join": join_id}),
        ));
    }
    Ok(ResolvedIntent::RestorePause {
        edit_index,
        join: join_id.to_owned(),
    })
}

fn resolve_cover_speech<'a>(
    index: &SnapshotIndex<'a>,
    snapshot: &'a SpeechSnapshot,
    edit_index: usize,
    edit_path: &str,
    clip_id: &str,
    sentence_id: &str,
    shot_id: &str,
) -> Result<ResolvedIntent, SpeechEditError> {
    let clip_idx = *index.clips.get(clip_id).ok_or_else(|| {
        SpeechEditError::new(
            SpeechEditErrorCode::UnknownClip,
            format!("{edit_path}.clip"),
            format!("找不到片段实例：{clip_id}"),
        )
        .with_context(json!({"kind": "clip", "id": clip_id}))
    })?;
    let clip = &snapshot.clips[clip_idx];

    let sentence_loc = *index.sentences.get(sentence_id).ok_or_else(|| {
        SpeechEditError::new(
            SpeechEditErrorCode::UnknownSentence,
            format!("{edit_path}.sentence"),
            format!("找不到句：{sentence_id}"),
        )
        .with_context(json!({"kind": "sentence", "id": sentence_id}))
    })?;
    if sentence_loc.clip_idx != clip_idx {
        let actual_clip = &snapshot.clips[sentence_loc.clip_idx].id;
        return Err(cross_instance(
            format!("{edit_path}.sentence"),
            "sentence",
            sentence_id,
            clip_id,
            actual_clip,
        ));
    }
    let shot = *index.shots.get(shot_id).ok_or_else(|| {
        SpeechEditError::new(
            SpeechEditErrorCode::UnknownShot,
            format!("{edit_path}.shot"),
            format!("找不到镜头：{shot_id}"),
        )
        .with_context(json!({"kind": "shot", "id": shot_id}))
    })?;
    let sentence = &clip.sentences[sentence_loc.sentence_idx];

    if let Some(reason) = lock_reason(clip.locked, clip.protected) {
        return Err(locked_region(
            format!("{edit_path}.clip"),
            "clip",
            &clip.id,
            reason,
            json!({"clip": clip_id, "sentence": sentence_id}),
        ));
    }
    if let Some(reason) = lock_reason(sentence.locked, sentence.protected) {
        return Err(locked_region(
            format!("{edit_path}.sentence"),
            "sentence",
            &sentence.id,
            reason,
            json!({"clip": clip_id, "sentence": sentence.id}),
        ));
    }
    for word in &sentence.words {
        if let Some(reason) = lock_reason(word.locked, word.protected) {
            return Err(locked_region(
                format!("{edit_path}.sentence"),
                "word",
                &word.id,
                reason,
                json!({
                    "clip": clip_id,
                    "sentence": sentence.id,
                    "word": word.id,
                }),
            ));
        }
    }
    if let Some(reason) = lock_reason(shot.locked, shot.protected) {
        return Err(locked_region(
            format!("{edit_path}.shot"),
            "shot",
            &shot.id,
            reason,
            json!({"shot": shot.id, "sentence": sentence.id}),
        ));
    }

    Ok(ResolvedIntent::CoverSpeech {
        edit_index,
        clip: clip_id.to_owned(),
        sentence: sentence.id.clone(),
        shot: shot.id.clone(),
    })
}

fn check_overlap(
    intent: &ResolvedIntent,
    previous: &[ResolvedIntent],
    edit_path: &str,
) -> Result<(), SpeechEditError> {
    for prior in previous {
        let details = match (intent, prior) {
            (
                ResolvedIntent::RemoveWords {
                    clip,
                    sentence,
                    first,
                    last_inclusive,
                    start_idx,
                    end_idx,
                    ..
                },
                ResolvedIntent::RemoveWords {
                    clip: prior_clip,
                    sentence: prior_sentence,
                    start_idx: prior_start,
                    end_idx: prior_end,
                    ..
                },
            ) => {
                if clip == prior_clip
                    && sentence == prior_sentence
                    && start_idx <= prior_end
                    && prior_start <= end_idx
                {
                    Some(json!({
                        "intent": "remove_words",
                        "clip": clip,
                        "sentence": sentence,
                        "first": first,
                        "last_inclusive": last_inclusive,
                        "range": [start_idx, end_idx],
                        "previous_range": [prior_start, prior_end],
                    }))
                } else {
                    None
                }
            }
            (
                ResolvedIntent::RemoveWords {
                    clip,
                    sentence,
                    first,
                    last_inclusive,
                    ..
                },
                ResolvedIntent::CoverSpeech {
                    clip: prior_clip,
                    sentence: prior_sentence,
                    shot,
                    ..
                },
            ) => {
                if clip == prior_clip && sentence == prior_sentence {
                    Some(json!({
                        "intent": "remove_words",
                        "conflicts_with": "cover_speech",
                        "clip": clip,
                        "sentence": sentence,
                        "first": first,
                        "last_inclusive": last_inclusive,
                        "shot": shot,
                    }))
                } else {
                    None
                }
            }
            (
                ResolvedIntent::CoverSpeech {
                    clip,
                    sentence,
                    shot,
                    ..
                },
                ResolvedIntent::CoverSpeech {
                    clip: prior_clip,
                    sentence: prior_sentence,
                    shot: prior_shot,
                    ..
                },
            ) => {
                if clip == prior_clip && sentence == prior_sentence {
                    Some(json!({
                        "intent": "cover_speech",
                        "clip": clip,
                        "sentence": sentence,
                        "shot": shot,
                        "previous_shot": prior_shot,
                    }))
                } else {
                    None
                }
            }
            (
                ResolvedIntent::CoverSpeech {
                    clip,
                    sentence,
                    shot,
                    ..
                },
                ResolvedIntent::RemoveWords {
                    clip: prior_clip,
                    sentence: prior_sentence,
                    first,
                    last_inclusive,
                    ..
                },
            ) => {
                if clip == prior_clip && sentence == prior_sentence {
                    Some(json!({
                        "intent": "cover_speech",
                        "conflicts_with": "remove_words",
                        "clip": clip,
                        "sentence": sentence,
                        "shot": shot,
                        "first": first,
                        "last_inclusive": last_inclusive,
                    }))
                } else {
                    None
                }
            }
            (
                ResolvedIntent::RestorePause { join, .. },
                ResolvedIntent::RestorePause { join: prior_join, .. },
            ) => {
                if join == prior_join {
                    Some(json!({
                        "intent": "restore_pause",
                        "join": join,
                    }))
                } else {
                    None
                }
            }
            _ => None,
        };

        if let Some(details) = details {
            let mut context = Map::new();
            context.insert("previous_index".into(), json!(prior.edit_index()));
            context.insert("previous_operation".into(), json!(prior.kind()));
            if let Value::Object(details) = details {
                for (key, value) in details {
                    context.insert(key, value);
                }
            }
            return Err(SpeechEditError::new(
                SpeechEditErrorCode::OverlappingIntent,
                edit_path,
                format!(
                    "本条意图与第 {} 条操作重叠或重复（{}）",
                    prior.edit_index(),
                    prior.kind()
                ),
            )
            .with_context(Value::Object(context)));
        }
    }
    Ok(())
}

fn parse_edit_value(index: usize, value: &Value) -> Result<SpeechEdit, SpeechEditError> {
    let edit_path = format!("$.edits[{index}]");
    let object = value.as_object().ok_or_else(|| {
        invalid_type(&edit_path, "object", value)
    })?;
    let op_value = object.get("op").ok_or_else(|| {
        missing_field(&format!("{edit_path}.op"))
    })?;
    let op_path = format!("{edit_path}.op");
    let op = op_value.as_str().ok_or_else(|| {
        invalid_type(&op_path, "string", op_value)
    })?;

    match op {
        "remove_words" => {
            reject_unknown_fields(object, &edit_path, REMOVE_WORDS_FIELDS, Some(op))?;
            let clip = required_non_empty_string(object, &edit_path, "clip")?;
            let first = required_non_empty_string(object, &edit_path, "first")?;
            let last_inclusive =
                required_non_empty_string(object, &edit_path, "last_inclusive")?;
            Ok(SpeechEdit::RemoveWords {
                clip,
                first,
                last_inclusive,
            })
        }
        "restore_pause" => {
            reject_unknown_fields(object, &edit_path, RESTORE_PAUSE_FIELDS, Some(op))?;
            let join = required_non_empty_string(object, &edit_path, "join")?;
            let amount_path = format!("{edit_path}.amount");
            let amount_value = object
                .get("amount")
                .ok_or_else(|| missing_field(&amount_path))?;
            let amount_str = amount_value.as_str().ok_or_else(|| {
                invalid_type(&amount_path, "string", amount_value)
            })?;
            if amount_str != "one_breath" {
                return Err(SpeechEditError::new(
                    SpeechEditErrorCode::InvalidAmount,
                    amount_path,
                    format!("不支持的恢复时长枚举：{amount_str}；当前只允许 one_breath"),
                )
                .with_context(json!({
                    "allowed": ["one_breath"],
                    "actual": amount_str,
                })));
            }
            Ok(SpeechEdit::RestorePause {
                join,
                amount: RestorePauseAmount::OneBreath,
            })
        }
        "cover_speech" => {
            reject_unknown_fields(object, &edit_path, COVER_SPEECH_FIELDS, Some(op))?;
            let clip = required_non_empty_string(object, &edit_path, "clip")?;
            let sentence = required_non_empty_string(object, &edit_path, "sentence")?;
            let shot = required_non_empty_string(object, &edit_path, "shot")?;
            Ok(SpeechEdit::CoverSpeech {
                clip,
                sentence,
                shot,
            })
        }
        other => Err(SpeechEditError::new(
            SpeechEditErrorCode::UnsupportedOperation,
            op_path,
            format!("不支持的口播操作：{other}"),
        )
        .with_context(json!({
            "allowed": OPERATIONS,
            "actual": other,
        }))),
    }
}

fn reject_unknown_fields(
    object: &Map<String, Value>,
    base_path: &str,
    allowed: &[&str],
    operation: Option<&str>,
) -> Result<(), SpeechEditError> {
    for key in object.keys() {
        if allowed.contains(&key.as_str()) {
            continue;
        }
        let forbidden = is_forbidden_manual_field(key);
        let mut context = Map::new();
        context.insert("field".into(), json!(key));
        context.insert("manual_or_low_level".into(), json!(forbidden));
        context.insert("allowed_fields".into(), json!(allowed));
        if let Some(op) = operation {
            context.insert("operation".into(), json!(op));
        }
        let message = if forbidden {
            format!("字段 {key} 不允许出现在 cutline.speech.v1 中：禁止手算时间、帧区间、偏移或混入底层操作")
        } else {
            format!("未知字段：{key}")
        };
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::UnknownField,
            format!("{base_path}.{key}"),
            message,
        )
        .with_context(Value::Object(context)));
    }
    Ok(())
}

fn is_forbidden_manual_field(key: &str) -> bool {
    FORBIDDEN_MANUAL_FIELDS.contains(&key)
}

fn required_non_empty_string(
    object: &Map<String, Value>,
    base_path: &str,
    field: &str,
) -> Result<String, SpeechEditError> {
    let path = format!("{base_path}.{field}");
    let value = object
        .get(field)
        .ok_or_else(|| missing_field(&path))?;
    let text = value.as_str().ok_or_else(|| {
        invalid_type(&path, "string", value)
    })?;
    if text.trim().is_empty() {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::InvalidValue,
            path,
            format!("{field} 不能为空字符串"),
        )
        .with_context(json!({"field": field, "reason": "must be non-empty"})));
    }
    if text != text.trim() {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::InvalidValue,
            path,
            format!("{field} 不能包含首尾空白"),
        )
        .with_context(json!({"field": field, "reason": "must not have surrounding whitespace"})));
    }
    Ok(text.to_owned())
}

fn missing_field(path: &str) -> SpeechEditError {
    SpeechEditError::new(
        SpeechEditErrorCode::MissingField,
        path,
        format!("缺少必填字段：{path}"),
    )
    .with_context(json!({"field": path}))
}

fn invalid_type(path: &str, expected: &str, value: &Value) -> SpeechEditError {
    let actual = value_type_name(value);
    SpeechEditError::new(
        SpeechEditErrorCode::InvalidType,
        path,
        format!("字段类型错误：需要 {expected}，实际为 {actual}"),
    )
    .with_context(json!({
        "expected": expected,
        "actual": actual,
    }))
}

fn value_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn cross_instance(
    path: String,
    kind: &str,
    id: &str,
    expected_clip: &str,
    actual_clip: &str,
) -> SpeechEditError {
    SpeechEditError::new(
        SpeechEditErrorCode::CrossInstanceReference,
        path,
        format!(
            "{kind} {id} 属于片段实例 {actual_clip}，不属于操作指定的 {expected_clip}"
        ),
    )
    .with_context(json!({
        "kind": kind,
        "id": id,
        "expected_clip": expected_clip,
        "actual_clip": actual_clip,
    }))
}

fn lock_reason(locked: bool, protected: bool) -> Option<&'static str> {
    if locked {
        Some("locked")
    } else if protected {
        Some("protected")
    } else {
        None
    }
}

fn locked_region(
    path: String,
    kind: &str,
    id: &str,
    reason: &str,
    extra: Value,
) -> SpeechEditError {
    let mut context = Map::new();
    context.insert("kind".into(), json!(kind));
    context.insert("id".into(), json!(id));
    context.insert("reason".into(), json!(reason));
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            context.insert(key, value);
        }
    }
    SpeechEditError::new(
        SpeechEditErrorCode::LockedRegion,
        path,
        format!("操作命中锁定/保护区：{kind} {id}（{reason}）"),
    )
    .with_context(Value::Object(context))
}

fn require_snapshot_id(id: &str, kind: &str) -> Result<(), SpeechEditError> {
    if id.trim().is_empty() {
        return Err(invalid_snapshot(kind, id, "empty_id"));
    }
    if id != id.trim() {
        return Err(invalid_snapshot(kind, id, "padded_id"));
    }
    Ok(())
}

fn invalid_snapshot(kind: &str, id: &str, reason: &str) -> SpeechEditError {
    SpeechEditError::new(
        SpeechEditErrorCode::InvalidSnapshot,
        "snapshot",
        format!("索引快照无效：{kind} {id}（{reason}）"),
    )
    .with_context(json!({
        "kind": kind,
        "id": id,
        "reason": reason,
    }))
}
