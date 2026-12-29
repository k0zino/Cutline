//! C02：从已验证的逐素材转写缓存构建可校验口播索引。
//!
//! 本模块以**已保存的 Revision** 为唯一时间线起点，读取每个主轨片段所用
//! 素材的可信转写缓存（C01 身份校验接口），输出：
//! - [`SpeechSnapshot`]：实例隔离的片段、句、词 ID 与锁定标记；
//! - [`SpeechTimingSnapshot`]：源/时间线帧区间、速度、帧率、接缝几何；
//! - `source_id -> asset UUID` 映射；
//! - [`SpeechIndexBinding`]：项目、版本、素材与缓存/引擎/配置指纹；
//! - [`SpeechIndexDocument`]：保存正文与显示文稿、可定位短 ID、缺口与降级原因。
//!
//! 关键约束：
//! - 所有区间左闭右开；`remove_words` 的 `last_inclusive` 由现有编译层解释为含最后词；
//! - 同源片段复用时每个片段实例分别生成句/词 ID，互不共享可编辑对象；
//! - 版本统一以解析后的 Revision UUID 表示，生成时复用项目现有 Revision 别名解析；
//! - 缺词级时间、跨切点词/句、转场重叠、速度取整退化时降级整句保留并报告缺口，
//!   绝不按字数均分词时长，也不凭字幕/句时间合成词边界；
//! - 无源余量或边界不可精确往返的词保留定位但标记不可作为安全删除区间；
//! - 接缝恢复候选只从可验证的已提交口播记录与当前 Revision 的左右片段实例派生；
//! - 注册、载入与新鲜度验证分离：注册校验绑定结构与项目几何，载入校验持久化完整性
//!   与项目/版本身份，新鲜度验证重新核对素材内容、缓存身份与配置指纹；
//! - 缓存/源/素材变化使旧快照不能用于**新**提交，但 T07 历史提交重放不执行新鲜度
//!   闭包，仍可取得原版本。

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    io::Read as _,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    agent::Provider,
    project::{self, Asset, Project, Revision},
    session::publish::sha256_hex,
    speech::{
        compile::{
            SpeechClipTiming, SpeechFrameRange, SpeechJoinTiming, SpeechSentenceTiming,
            SpeechSeamReason, SpeechWordTiming,
        },
        SpeechClip, SpeechEdit, SpeechEditRequest, SpeechJoin, SpeechJoinState, SpeechSentence,
        SpeechSnapshot, SpeechTimingSnapshot, SpeechWord,
    },
    store::Workspace,
    time::Rate,
    transcribe::{
        cache::{validate_transcript, TranscriptCacheRecord, TRANSCRIPT_CACHE_SCHEMA_VERSION},
        LocalBackendConfig, SourceBindingInput, TranscribePolicy, Transcript, TranscriptCacheKey,
        TranscriptIdentity,
    },
};

use super::{
    asset_map_digest, identifier_problem, read_sidecar_bytes, read_workspace_project,
    register_speech_index, resolve_stable_snapshot_revision_id, sidecar_storage_error,
    strict_json_value, write_new_sidecar_json, SpeechApplicationError,
    SpeechApplicationErrorCode, SpeechIndexRecord, SpeechIndexRegistration,
    SpeechIndexRegistrationOutcome,
};

pub const SPEECH_INDEX_BINDING_SCHEMA_VERSION: u32 = 2;
pub const SPEECH_INDEX_BINDING_SCHEMA_VERSION_LEGACY_V1: u32 = 1;
pub const SPEECH_INDEX_DOCUMENT_SCHEMA_VERSION: u32 = 1;
pub const SPEECH_INDEX_DOCUMENT_DIR: &str = "speech/documents";
pub const DEFAULT_SPEECH_INDEX_PAGE_LIMIT: usize = 20;
pub const MAX_SPEECH_INDEX_PAGE_LIMIT: usize = 200;
pub const SPEECH_INDEX_DISPLAY_EXCERPT_CHARS: usize = 48;

const MIN_SPEED: f32 = 0.25;
const MAX_SPEED: f32 = 4.0;

// ---------------------------------------------------------------------------
// Binding / fingerprint persisted inside the index record
// ---------------------------------------------------------------------------

/// Per-asset trusted transcript fingerprint bound into a C02 index snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechTranscriptBinding {
    pub source_id: String,
    pub asset_id: Uuid,
    pub asset_frames: i64,
    pub rate: Rate,
    pub language: Option<String>,
    pub engine: String,
    pub model_version: String,
    pub params: BTreeMap<String, String>,
    pub cache_key: TranscriptCacheKey,
    pub transcript_digest: String,
    pub word_timing_complete: bool,
    pub missing_word_timing_segments: Vec<usize>,
}

/// Snapshot identity binding: project, resolved revision, asset map and all
/// per-asset transcript cache/engine/config fingerprints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechIndexBinding {
    pub schema_version: u32,
    pub project_id: Uuid,
    pub resolved_revision_id: Uuid,
    pub revision_frames: i64,
    pub rate: Rate,
    pub asset_map_digest: String,
    pub transcripts: Vec<SpeechTranscriptBinding>,
    /// SHA-256 over the canonical snapshot+timing pair bound with this index.
    /// Absent (empty) in legacy schema 1 bindings written before round 2.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub timeline_digest: String,
    pub fingerprint: String,
}

#[derive(Serialize)]
struct SpeechIndexBindingFingerprintView<'a> {
    schema_version: u32,
    project_id: Uuid,
    resolved_revision_id: Uuid,
    revision_frames: i64,
    rate: Rate,
    asset_map_digest: &'a str,
    transcripts: &'a [SpeechTranscriptBinding],
    timeline_digest: &'a str,
}

#[derive(Serialize)]
struct SpeechIndexBindingFingerprintViewV1<'a> {
    schema_version: u32,
    project_id: Uuid,
    resolved_revision_id: Uuid,
    revision_frames: i64,
    rate: Rate,
    asset_map_digest: &'a str,
    transcripts: &'a [SpeechTranscriptBinding],
}

fn compute_binding_fingerprint_v1(
    binding: &SpeechIndexBinding,
) -> Result<String, SpeechApplicationError> {
    let view = SpeechIndexBindingFingerprintViewV1 {
        schema_version: SPEECH_INDEX_BINDING_SCHEMA_VERSION_LEGACY_V1,
        project_id: binding.project_id,
        resolved_revision_id: binding.resolved_revision_id,
        revision_frames: binding.revision_frames,
        rate: binding.rate,
        asset_map_digest: &binding.asset_map_digest,
        transcripts: &binding.transcripts,
    };
    let bytes = serde_json::to_vec(&view).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "speech_index_binding",
            format!("无法序列化旧版索引绑定指纹：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed", "retryable": false}))
    })?;
    Ok(sha256_hex(&bytes))
}

#[derive(Serialize)]
struct SpeechTimelineDigestView<'a> {
    snapshot: &'a SpeechSnapshot,
    timing: &'a SpeechTimingSnapshot,
}

fn compute_timeline_digest(
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
) -> Result<String, SpeechApplicationError> {
    let bytes = serde_json::to_vec(&SpeechTimelineDigestView { snapshot, timing }).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "speech_index_binding",
            format!("无法序列化索引时间线以计算摘要：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed", "retryable": false}))
    })?;
    Ok(sha256_hex(&bytes))
}

fn compute_binding_fingerprint(binding: &SpeechIndexBinding) -> Result<String, SpeechApplicationError> {
    let view = SpeechIndexBindingFingerprintView {
        schema_version: binding.schema_version,
        project_id: binding.project_id,
        resolved_revision_id: binding.resolved_revision_id,
        revision_frames: binding.revision_frames,
        rate: binding.rate,
        asset_map_digest: &binding.asset_map_digest,
        transcripts: &binding.transcripts,
        timeline_digest: &binding.timeline_digest,
    };
    let bytes = serde_json::to_vec(&view).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "speech_index_binding",
            format!("无法序列化索引绑定指纹：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed", "retryable": false}))
    })?;
    Ok(sha256_hex(&bytes))
}

fn binding_corrupt(
    logical_path: &str,
    reason: &str,
    message: impl Into<String>,
    extra: Value,
) -> SpeechApplicationError {
    super::corrupt_record(logical_path, "speech_index", reason, {
        let mut object = serde_json::Map::new();
        object.insert("binding_error".into(), json!(message.into()));
        if let Value::Object(extra) = extra {
            for (key, value) in extra {
                object.insert(key, value);
            }
        }
        Value::Object(object)
    })
}

fn rates_equal(left: Rate, right: Rate) -> bool {
    u64::from(left.num) * u64::from(right.den)
        == u64::from(right.num) * u64::from(left.den)
}

fn is_hidden_language_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

fn normalize_language_tag(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 64
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || is_hidden_language_format_char(ch))
    {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

fn normalize_document_language(raw: Option<&str>) -> Result<Option<String>, ()> {
    match raw {
        None => Ok(None),
        Some(value) => normalize_language_tag(value).map(Some).ok_or(()),
    }
}

fn document_language_is_compatible(
    binding_language: Option<&str>,
    document_language: Option<&str>,
) -> bool {
    let reported = match normalize_document_language(document_language) {
        Ok(value) => value,
        Err(()) => return false,
    };
    let requested = match binding_language {
        None => None,
        Some(raw) => match normalize_language_tag(raw) {
            Some(value) => Some(value),
            None => return false,
        },
    };
    match (requested, reported) {
        (None, _) => true,
        (Some(_), None) => true,
        (Some(requested), Some(reported)) => {
            let requested_primary = requested.split(['-', '_']).next().unwrap_or("");
            let reported_primary = reported.split(['-', '_']).next().unwrap_or("");
            !requested_primary.is_empty() && requested_primary == reported_primary
        }
    }
}

/// Strict write-side validation for *new* registrations. A freshly built or
/// newly registered binding must use the current schema and carry a valid
/// timeline digest. Legacy schema 1 records are readable/replayable only and
/// must never be newly written through this path.
pub(crate) fn validate_new_registration_binding(
    binding: &SpeechIndexBinding,
    logical_path: &str,
) -> Result<(), SpeechApplicationError> {
    if binding.schema_version != SPEECH_INDEX_BINDING_SCHEMA_VERSION {
        return Err(binding_corrupt(
            logical_path,
            "new_registration_requires_schema2",
            "新注册索引绑定必须使用当前 schema 2，不能新建旧 schema 1 记录",
            json!({
                "expected_schema_version": SPEECH_INDEX_BINDING_SCHEMA_VERSION,
                "actual_schema_version": binding.schema_version,
                "timeline_digest_empty": binding.timeline_digest.is_empty(),
            }),
        ));
    }
    if binding.timeline_digest.len() != 64
        || !binding
            .timeline_digest
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(binding_corrupt(
            logical_path,
            "new_registration_missing_timeline_digest",
            "新注册 schema 2 绑定必须带有效 64 位小写十六进制 timeline_digest",
            json!({
                "timeline_digest": binding.timeline_digest,
            }),
        ));
    }
    Ok(())
}

/// Structural/self-consistency validation of a stored binding. No current
/// transcript cache or asset availability is consulted here (that is the
/// freshness phase).
pub(crate) fn validate_binding_self(
    record: &SpeechIndexRecord,
    logical_path: &str,
) -> Result<(), SpeechApplicationError> {
    let Some(binding) = record.binding.as_ref() else {
        return Ok(());
    };
    let legacy_schema_v1 = binding.schema_version == SPEECH_INDEX_BINDING_SCHEMA_VERSION_LEGACY_V1;
    if !legacy_schema_v1 && binding.schema_version != SPEECH_INDEX_BINDING_SCHEMA_VERSION {
        return Err(binding_corrupt(
            logical_path,
            "unsupported_binding_schema",
            format!("不支持的索引绑定版本 {}", binding.schema_version),
            json!({
                "supported": [
                    SPEECH_INDEX_BINDING_SCHEMA_VERSION_LEGACY_V1,
                    SPEECH_INDEX_BINDING_SCHEMA_VERSION,
                ],
                "expected_current": SPEECH_INDEX_BINDING_SCHEMA_VERSION,
                "actual": binding.schema_version,
            }),
        ));
    }
    let legacy_missing_timeline_digest = legacy_schema_v1 && binding.timeline_digest.is_empty();
    let record_project = record.project_id.parse::<Uuid>().map_err(|_| {
        binding_corrupt(
            logical_path,
            "invalid_project_id",
            "索引记录 project_id 不是 UUID",
            json!({"project_id": record.project_id}),
        )
    })?;
    if binding.project_id != record_project {
        return Err(binding_corrupt(
            logical_path,
            "binding_project_mismatch",
            "索引绑定 project_id 与索引记录不一致",
            json!({
                "binding_project_id": binding.project_id,
                "record_project_id": record_project,
            }),
        ));
    }
    if binding.resolved_revision_id != record.resolved_revision_id
        || binding.resolved_revision_id.to_string() != record.revision_id
    {
        return Err(binding_corrupt(
            logical_path,
            "binding_revision_mismatch",
            "索引绑定版本与索引记录/规范 UUID 不一致",
            json!({
                "binding_resolved_revision_id": binding.resolved_revision_id,
                "record_resolved_revision_id": record.resolved_revision_id,
                "record_revision_id": record.revision_id,
            }),
        ));
    }
    let digest = asset_map_digest(&record.asset_map).map_err(|error| {
        binding_corrupt(
            logical_path,
            "asset_map_digest_failed",
            error.message,
            json!({}),
        )
    })?;
    if binding.asset_map_digest != record.asset_map_digest || binding.asset_map_digest != digest {
        return Err(binding_corrupt(
            logical_path,
            "binding_asset_map_digest_mismatch",
            "索引绑定 asset_map 摘要不一致",
            json!({
                "binding_digest": binding.asset_map_digest,
                "record_digest": record.asset_map_digest,
                "computed_digest": digest,
            }),
        ));
    }
    if binding.revision_frames <= 0 {
        return Err(binding_corrupt(
            logical_path,
            "invalid_binding_revision_frames",
            "索引绑定版本帧数无效",
            json!({"revision_frames": binding.revision_frames}),
        ));
    }
    if binding.rate.num == 0 || binding.rate.den == 0 {
        return Err(binding_corrupt(
            logical_path,
            "invalid_binding_rate",
            "索引绑定帧率无效",
            json!({"rate": binding.rate}),
        ));
    }
    if !legacy_missing_timeline_digest {
        let expected_timeline_digest = compute_timeline_digest(&record.snapshot, &record.timing)
            .map_err(|error| {
                binding_corrupt(
                    logical_path,
                    "timeline_digest_failed",
                    error.message,
                    json!({}),
                )
            })?;
        if binding.timeline_digest != expected_timeline_digest {
            return Err(binding_corrupt(
                logical_path,
                "binding_timeline_digest_mismatch",
                "索引绑定时间线摘要与记录快照/时序不一致",
                json!({
                    "expected_timeline_digest": expected_timeline_digest,
                    "binding_timeline_digest": binding.timeline_digest,
                    "legacy_schema_v1": legacy_schema_v1,
                }),
            ));
        }
    }

    // Transcript bindings must cover exactly the asset map keys, sorted and unique.
    let mut expected_sources: Vec<(&str, Uuid)> = record
        .asset_map
        .iter()
        .map(|(source_id, asset_id)| (source_id.as_str(), *asset_id))
        .collect();
    expected_sources.sort_by(|left, right| left.0.cmp(right.0));
    if binding.transcripts.len() != expected_sources.len() {
        return Err(binding_corrupt(
            logical_path,
            "binding_transcript_coverage_mismatch",
            "索引绑定转写条目数与 asset_map 不一致",
            json!({
                "transcripts": binding.transcripts.len(),
                "asset_map_entries": expected_sources.len(),
            }),
        ));
    }
    for (index, entry) in binding.transcripts.iter().enumerate() {
        let Some((expected_source, expected_asset)) = expected_sources.get(index) else {
            return Err(binding_corrupt(
                logical_path,
                "binding_transcript_coverage_mismatch",
                "索引绑定含多余转写条目",
                json!({"index": index, "source_id": entry.source_id}),
            ));
        };
        if entry.source_id != *expected_source || entry.asset_id != *expected_asset {
            return Err(binding_corrupt(
                logical_path,
                "binding_transcript_source_mismatch",
                "索引绑定转写来源/素材与 asset_map 不一致",
                json!({
                    "index": index,
                    "binding_source_id": entry.source_id,
                    "binding_asset_id": entry.asset_id,
                    "expected_source_id": expected_source,
                    "expected_asset_id": expected_asset,
                }),
            ));
        }
        if let Some(reason) = identifier_problem(&entry.source_id) {
            return Err(binding_corrupt(
                logical_path,
                "invalid_binding_source_id",
                format!("索引绑定来源 ID 无效（{reason}）"),
                json!({"source_id": entry.source_id, "reason": reason}),
            ));
        }
        if entry.asset_id.to_string() != entry.source_id {
            return Err(binding_corrupt(
                logical_path,
                "binding_source_not_canonical_asset_uuid",
                "索引绑定 source_id 必须是素材规范 UUID 字符串",
                json!({
                    "source_id": entry.source_id,
                    "asset_id": entry.asset_id,
                }),
            ));
        }
        if entry.cache_key.validate().is_err() {
            return Err(binding_corrupt(
                logical_path,
                "invalid_binding_cache_key",
                "索引绑定转写缓存身份无效",
                json!({"source_id": entry.source_id}),
            ));
        }
        let key = &entry.cache_key;
        let expected_binding_asset_map = {
            let mut map = BTreeMap::new();
            map.insert(entry.asset_id.to_string(), entry.asset_id);
            map
        };
        if key.source.source_id != entry.source_id
            || key.source.asset_map.len() != 1
            || key.source.asset_map.get(&entry.source_id).map(String::as_str)
                != Some(entry.asset_id.to_string().as_str())
            || SourceBindingInput::for_asset(entry.asset_id).asset_map != expected_binding_asset_map
        {
            return Err(binding_corrupt(
                logical_path,
                "binding_cache_source_mismatch",
                "索引绑定缓存来源映射与素材不一致",
                json!({"source_id": entry.source_id, "asset_id": entry.asset_id}),
            ));
        }
        if entry.asset_frames != key.total_frames || entry.asset_frames <= 0 {
            return Err(binding_corrupt(
                logical_path,
                "binding_asset_frames_mismatch",
                "索引绑定素材总帧与缓存身份不一致",
                json!({
                    "source_id": entry.source_id,
                    "asset_frames": entry.asset_frames,
                    "cache_total_frames": key.total_frames,
                }),
            ));
        }
        if entry.rate != key.rate.to_rate() || !rates_equal(entry.rate, binding.rate) {
            return Err(binding_corrupt(
                logical_path,
                "binding_rate_mismatch",
                "索引绑定帧率与缓存/版本绑定不一致",
                json!({
                    "source_id": entry.source_id,
                    "entry_rate": entry.rate,
                    "cache_rate": key.rate,
                    "binding_rate": binding.rate,
                }),
            ));
        }
        if entry.language != key.language
            || entry.engine != key.engine
            || entry.model_version != key.model_version
            || entry.params != key.params
        {
            return Err(binding_corrupt(
                logical_path,
                "binding_config_mismatch",
                "索引绑定引擎/模型/语言/参数与缓存身份不一致",
                json!({"source_id": entry.source_id}),
            ));
        }
        if entry.transcript_digest.len() != 64
            || !entry
                .transcript_digest
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(binding_corrupt(
                logical_path,
                "invalid_transcript_digest",
                "索引绑定转写摘要格式无效",
                json!({"source_id": entry.source_id}),
            ));
        }
    }
    let expected_fingerprint = if legacy_missing_timeline_digest {
        compute_binding_fingerprint_v1(binding)
    } else {
        compute_binding_fingerprint(binding)
    }
    .map_err(|error| {
        binding_corrupt(
            logical_path,
            "binding_fingerprint_failed",
            error.message,
            json!({}),
        )
    })?;
    if binding.fingerprint != expected_fingerprint {
        return Err(binding_corrupt(
            logical_path,
            "binding_fingerprint_mismatch",
            "索引绑定指纹不一致",
            json!({
                "expected_fingerprint": expected_fingerprint,
                "actual_fingerprint": binding.fingerprint,
                "legacy_schema_v1_missing_timeline_digest": legacy_missing_timeline_digest,
            }),
        ));
    }
    Ok(())
}

/// Project/revision identity validation for a stored binding (does not check
/// current asset availability or transcript cache contents).
pub(crate) fn validate_binding_project(
    project: &Project,
    record: &SpeechIndexRecord,
    logical_path: &str,
) -> Result<(), SpeechApplicationError> {
    let Some(binding) = record.binding.as_ref() else {
        return Ok(());
    };
    if binding.project_id != project.id {
        return Err(binding_corrupt(
            logical_path,
            "binding_project_mismatch",
            "索引绑定项目与工作区项目不一致",
            json!({
                "binding_project_id": binding.project_id,
                "project_id": project.id,
            }),
        ));
    }
    let revision = project.revision(binding.resolved_revision_id).map_err(|_| {
        binding_corrupt(
            logical_path,
            "binding_revision_not_found",
            "索引绑定版本不在项目中",
            json!({"revision_id": binding.resolved_revision_id}),
        )
    })?;
    if revision.frames != binding.revision_frames
        || !rates_equal(revision.rate, binding.rate)
    {
        return Err(binding_corrupt(
            logical_path,
            "binding_revision_geometry_mismatch",
            "索引绑定版本帧数/帧率与项目版本不一致",
            json!({
                "binding_revision_frames": binding.revision_frames,
                "revision_frames": revision.frames,
                "binding_rate": binding.rate,
                "revision_rate": revision.rate,
            }),
        ));
    }
    Ok(())
}

/// Validate a binding against the actual project/revision at registration time,
/// including asset existence and canonical source mapping.
pub(crate) fn validate_binding_for_registration(
    project: &Project,
    record: &SpeechIndexRecord,
) -> Result<(), SpeechApplicationError> {
    validate_binding_self(record, "speech_index")?;
    validate_binding_project(project, record, "speech_index")?;
    let Some(binding) = record.binding.as_ref() else {
        return Ok(());
    };
    for entry in &binding.transcripts {
        if !project.assets.iter().any(|asset| asset.id == entry.asset_id) {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::AssetMappingInvalid,
                "asset_map",
                format!(
                    "索引绑定来源 {} 的素材 {} 不在项目中",
                    entry.source_id, entry.asset_id
                ),
            )
            .with_context(json!({
                "reason": "asset_not_found",
                "source_id": entry.source_id,
                "asset_id": entry.asset_id,
                "stage": "binding_registration",
            })));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Build request / output
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct SpeechIndexBuildRequest {
    pub snapshot_id: String,
    pub project_id: Uuid,
    pub revision: String,
    pub language: Option<String>,
    pub policy: TranscribePolicy,
    pub backend: LocalBackendConfig,
}

impl SpeechIndexBuildRequest {
    pub fn local_default(
        snapshot_id: impl Into<String>,
        project_id: Uuid,
        revision: impl Into<String>,
    ) -> Self {
        Self {
            snapshot_id: snapshot_id.into(),
            project_id,
            revision: revision.into(),
            language: None,
            policy: TranscribePolicy::local_only(),
            backend: LocalBackendConfig::from_env(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct BuiltSpeechIndex {
    pub snapshot: SpeechSnapshot,
    pub timing: SpeechTimingSnapshot,
    pub asset_map: BTreeMap<String, Uuid>,
    pub binding: SpeechIndexBinding,
    pub document: SpeechIndexDocument,
    pub restore_candidates: SpeechRestoreCandidateSet,
}

impl BuiltSpeechIndex {
    pub fn registration(&self) -> SpeechIndexRegistration {
        SpeechIndexRegistration::new_with_binding(
            self.snapshot.clone(),
            self.timing.clone(),
            self.asset_map.clone(),
            self.binding.clone(),
        )
    }
}

fn invalid_index_input(
    path: impl Into<String>,
    message: impl Into<String>,
    reason: &str,
    extra: Value,
) -> SpeechApplicationError {
    SpeechApplicationError::new(
        SpeechApplicationErrorCode::InvalidSnapshot,
        path,
        message,
    )
    .with_context({
        let mut object = serde_json::Map::new();
        object.insert("reason".into(), json!(reason));
        object.insert("stage".into(), json!("build"));
        if let Value::Object(extra) = extra {
            for (key, value) in extra {
                object.insert(key, value);
            }
        }
        Value::Object(object)
    })
}

fn map_identity_error(error: crate::transcribe::TranscribeError, asset_id: Uuid) -> SpeechApplicationError {
    let code = error.code.as_str();
    invalid_index_input(
        format!("transcript.{asset_id}"),
        format!("无法建立素材 {asset_id} 的可信转写身份：{error}"),
        code,
        json!({
            "asset_id": asset_id,
            "transcribe_code": code,
            "retryable": error.retryable,
            "details": error.details,
        }),
    )
}

fn map_cache_read_error(
    error: crate::transcribe::CacheError,
    asset_id: Uuid,
) -> SpeechApplicationError {
    let code = error.code.as_str();
    invalid_index_input(
        format!("transcript.{asset_id}"),
        format!("素材 {asset_id} 没有可用可信转写缓存：{error}"),
        code,
        json!({
            "asset_id": asset_id,
            "cache_code": code,
            "retryable": error.retryable,
        }),
    )
}

// ---------------------------------------------------------------------------
// Document types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechIndexDegradationReason {
    MissingWordTiming,
    InvalidWordTiming,
    CrossCutWord,
    SentenceCrossesCut,
    TransitionOverlap,
    SpeedBoundaryDegenerate,
    NoSourceMargin,
    NonIntegralBoundary,
    GapContainsRemovedWords,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechIndexDisplayTextSource {
    TranscriptBody,
    Caption,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechIndexGap {
    pub gap_id: String,
    pub clip_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sentence_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub word_id: Option<String>,
    pub reason: SpeechIndexDegradationReason,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_range: Option<SpeechFrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline_range: Option<SpeechFrameRange>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechIndexWordDocument {
    pub word_id: String,
    pub text: String,
    pub source_range: SpeechFrameRange,
    pub timeline_range: SpeechFrameRange,
    pub roundtrip_exact: bool,
    pub source_margin_before_frames: i64,
    pub source_margin_after_frames: i64,
    pub degraded: bool,
    pub degradation_reasons: Vec<SpeechIndexDegradationReason>,
    pub safe_to_edit: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechIndexSentenceDocument {
    pub sentence_id: String,
    pub source_range: SpeechFrameRange,
    pub timeline_range: SpeechFrameRange,
    pub body_text: String,
    pub display_text: String,
    pub display_text_source: SpeechIndexDisplayTextSource,
    pub words: Vec<SpeechIndexWordDocument>,
    pub degraded: bool,
    pub degradation_reasons: Vec<SpeechIndexDegradationReason>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechIndexClipDocument {
    pub clip_id: String,
    pub clip_uuid: Uuid,
    pub source_id: String,
    pub asset_id: Uuid,
    pub source_in_frame: i64,
    pub source_out_frame: i64,
    pub speed: f32,
    pub timeline_start_frame: i64,
    pub timeline_end_frame: i64,
    pub language: Option<String>,
    pub engine: String,
    pub sentences: Vec<SpeechIndexSentenceDocument>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechIndexDocument {
    pub schema_version: u32,
    pub snapshot_id: String,
    pub project_id: Uuid,
    pub revision_id: String,
    pub resolved_revision_id: Uuid,
    pub rate: Rate,
    pub binding_fingerprint: String,
    pub clips: Vec<SpeechIndexClipDocument>,
    pub gaps: Vec<SpeechIndexGap>,
    pub checksum: String,
}

#[derive(Serialize)]
struct SpeechIndexDocumentChecksumView<'a> {
    schema_version: u32,
    snapshot_id: &'a str,
    project_id: Uuid,
    revision_id: &'a str,
    resolved_revision_id: Uuid,
    rate: Rate,
    binding_fingerprint: &'a str,
    clips: &'a [SpeechIndexClipDocument],
    gaps: &'a [SpeechIndexGap],
}

fn compute_document_checksum(
    document: &SpeechIndexDocument,
) -> Result<String, SpeechApplicationError> {
    let view = SpeechIndexDocumentChecksumView {
        schema_version: document.schema_version,
        snapshot_id: &document.snapshot_id,
        project_id: document.project_id,
        revision_id: &document.revision_id,
        resolved_revision_id: document.resolved_revision_id,
        rate: document.rate,
        binding_fingerprint: &document.binding_fingerprint,
        clips: &document.clips,
        gaps: &document.gaps,
    };
    let bytes = serde_json::to_vec(&view).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "speech_index_document",
            format!("无法序列化索引文稿以计算校验和：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed", "retryable": false}))
    })?;
    Ok(sha256_hex(&bytes))
}

// ---------------------------------------------------------------------------
// Safe windows / restore candidates
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechIndexSafeWindow {
    pub clip_id: String,
    pub source_id: String,
    pub asset_id: Uuid,
    pub first_word_id: String,
    pub last_word_id: String,
    pub source_range: SpeechFrameRange,
    pub timeline_range: SpeechFrameRange,
    pub speed: f32,
    pub source_margin_before_frames: i64,
    pub source_margin_after_frames: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechRestoreSafeRange {
    pub source_range: SpeechFrameRange,
    pub timeline_range: SpeechFrameRange,
    pub speed: f32,
    pub left_margin_frames: i64,
    pub right_margin_frames: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechRestoreCandidate {
    pub join_id: String,
    pub source_id: String,
    pub asset_id: Uuid,
    pub committed_request_id: String,
    pub committed_revision_id: Uuid,
    pub committed_revision_checksum: String,
    pub left_clip_id: String,
    pub left_clip_uuid: Uuid,
    pub right_clip_id: String,
    pub right_clip_uuid: Uuid,
    pub left_clip_source_range: SpeechFrameRange,
    pub right_clip_source_range: SpeechFrameRange,
    pub left_source_frame: i64,
    pub right_source_frame: i64,
    pub timeline_frame: i64,
    pub recoverable_source_range: SpeechFrameRange,
    pub gap_source_range: SpeechFrameRange,
    pub breath_available: bool,
    pub speed: f32,
    pub safe_range: Option<SpeechRestoreSafeRange>,
    pub degraded_reasons: Vec<SpeechIndexDegradationReason>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechRestoreCandidateSet {
    pub project_id: Uuid,
    pub revision_id: Uuid,
    pub committed_record_verified: bool,
    pub candidates: Vec<SpeechRestoreCandidate>,
}

// ---------------------------------------------------------------------------
// Geometry helpers
// ---------------------------------------------------------------------------

fn checked_round_f64_to_i64(value: f64) -> Option<i64> {
    const I64_MIN_AS_F64: f64 = -9_223_372_036_854_775_808.0;
    const I64_MAX_EXCLUSIVE_AS_F64: f64 = 9_223_372_036_854_775_808.0;
    if !value.is_finite() {
        return None;
    }
    let rounded = value.round();
    if !rounded.is_finite()
        || rounded < I64_MIN_AS_F64
        || rounded >= I64_MAX_EXCLUSIVE_AS_F64
    {
        return None;
    }
    Some(rounded as i64)
}

fn speed_is_treated_as_one(speed: f32) -> bool {
    (speed - 1.0).abs() < 1e-4
}

fn checked_timeline_offset_for_source(offset: i64, speed: f32) -> Option<i64> {
    if offset < 0 || !speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&speed) {
        return None;
    }
    if speed_is_treated_as_one(speed) {
        return Some(offset);
    }
    checked_round_f64_to_i64(offset as f64 / f64::from(speed))
}

fn checked_source_offset_for_timeline(offset: i64, speed: f32) -> Option<i64> {
    if offset < 0 || !speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&speed) {
        return None;
    }
    if speed_is_treated_as_one(speed) {
        return Some(offset);
    }
    checked_round_f64_to_i64(offset as f64 * f64::from(speed))
}

fn clip_timeline_end(clip: &project::Clip) -> Result<i64, SpeechApplicationError> {
    let duration = clip.duration();
    if duration <= 0 {
        return Err(invalid_index_input(
            "revision.clips",
            format!("片段 {} 的时间线时长无效", clip.id),
            "invalid_clip_duration",
            json!({"clip_id": clip.id, "duration": duration}),
        ));
    }
    clip.start_frame.checked_add(duration).ok_or_else(|| {
        invalid_index_input(
            "revision.clips",
            format!("片段 {} 的时间线终点溢出", clip.id),
            "clip_timeline_overflow",
            json!({"clip_id": clip.id, "start_frame": clip.start_frame}),
        )
    })
}

fn mapped_timeline_offset_clamped(
    offset: i64,
    speed: f32,
    timeline_len: i64,
) -> Option<i64> {
    if timeline_len < 0 {
        return None;
    }
    let offset = checked_timeline_offset_for_source(offset, speed)?;
    Some(offset.clamp(0, timeline_len))
}

fn map_source_frame_to_timeline(
    clip: &project::Clip,
    timeline_end: i64,
    source_frame: i64,
) -> Option<i64> {
    let timeline_len = timeline_end.checked_sub(clip.start_frame)?;
    let offset = source_frame.checked_sub(clip.in_frame)?;
    let timeline_offset = mapped_timeline_offset_clamped(offset, clip.speed, timeline_len)?;
    clip.start_frame.checked_add(timeline_offset)
}

fn source_range_mapped_raw_bounds(
    source_range: SpeechFrameRange,
    clip_source_in: i64,
    clip_timeline_start: i64,
    clip_timeline_end: i64,
    speed: f32,
) -> Option<(i64, i64)> {
    if source_range.is_empty()
        || clip_timeline_end <= clip_timeline_start
        || source_range.start_frame < clip_source_in
    {
        return None;
    }
    let timeline_len = clip_timeline_end.checked_sub(clip_timeline_start)?;
    let start_offset = source_range.start_frame.checked_sub(clip_source_in)?;
    let end_offset = source_range.end_frame.checked_sub(clip_source_in)?;
    let start = clip_timeline_start
        .checked_add(mapped_timeline_offset_clamped(start_offset, speed, timeline_len)?)?;
    let end = clip_timeline_start
        .checked_add(mapped_timeline_offset_clamped(end_offset, speed, timeline_len)?)?;
    Some((start, end))
}

fn source_range_mapping_degenerate(
    source_range: SpeechFrameRange,
    clip_source_in: i64,
    clip_timeline_start: i64,
    clip_timeline_end: i64,
    speed: f32,
) -> bool {
    match source_range_mapped_raw_bounds(
        source_range,
        clip_source_in,
        clip_timeline_start,
        clip_timeline_end,
        speed,
    ) {
        Some((start, end)) => end <= start,
        None => true,
    }
}

fn source_range_touches_clip_boundary(
    source_range: SpeechFrameRange,
    clip_source_in: i64,
    clip_source_out: i64,
) -> bool {
    source_range.start_frame == clip_source_in || source_range.end_frame == clip_source_out
}

fn frame_ranges_overlap(left: SpeechFrameRange, right: SpeechFrameRange) -> bool {
    left.start_frame < right.end_frame && right.start_frame < left.end_frame
}

fn speed_can_generate_degenerate(speed: f32) -> bool {
    speed.is_finite()
        && (MIN_SPEED..=MAX_SPEED).contains(&speed)
        && speed > 1.0
        && !speed_is_treated_as_one(speed)
}

fn nondegenerate_solo_speed_degenerate_possible(
    source_range: SpeechFrameRange,
    time_clip: &SpeechClipTiming,
) -> bool {
    if !speed_can_generate_degenerate(time_clip.speed) {
        return false;
    }
    let Some(timeline_len) = time_clip
        .timeline_end_frame
        .checked_sub(time_clip.timeline_start_frame)
    else {
        return false;
    };
    if timeline_len <= 0 {
        return false;
    }
    let Some(lo_offset) = source_range.start_frame.checked_sub(time_clip.source_in_frame) else {
        return false;
    };
    let Some(hi_offset) = source_range.end_frame.checked_sub(time_clip.source_in_frame) else {
        return false;
    };
    if lo_offset < 0 || hi_offset <= lo_offset {
        return false;
    }
    for offset in lo_offset..hi_offset {
        let left = mapped_timeline_offset_clamped(offset, time_clip.speed, timeline_len);
        let right = mapped_timeline_offset_clamped(offset + 1, time_clip.speed, timeline_len);
        match (left, right) {
            (Some(left), Some(right)) => {
                if left >= right {
                    return true;
                }
            }
            _ => return true,
        }
    }
    false
}

fn map_source_range_to_timeline_range(
    source_range: SpeechFrameRange,
    clip_source_in: i64,
    clip_timeline_start: i64,
    clip_timeline_end: i64,
    speed: f32,
) -> Option<SpeechFrameRange> {
    let (raw_start, raw_end) = source_range_mapped_raw_bounds(
        source_range,
        clip_source_in,
        clip_timeline_start,
        clip_timeline_end,
        speed,
    )?;
    let start = raw_start.clamp(clip_timeline_start, clip_timeline_end - 1);
    let end = raw_end.clamp(start + 1, clip_timeline_end);
    Some(SpeechFrameRange::new(start, end))
}

fn roundtrip_exact(clip: &project::Clip, source_frame: i64, timeline_frame: i64) -> bool {
    let Some(timeline_offset) = timeline_frame.checked_sub(clip.start_frame) else {
        return false;
    };
    let Some(source_offset) = checked_source_offset_for_timeline(timeline_offset, clip.speed) else {
        return false;
    };
    clip.in_frame.checked_add(source_offset) == Some(source_frame)
}

struct PreparedWord {
    text: String,
    source_start: i64,
    source_end: i64,
    timeline_start: i64,
    timeline_end: i64,
    roundtrip_exact: bool,
    source_margin_before: i64,
    source_margin_after: i64,
    reasons: Vec<SpeechIndexDegradationReason>,
}

fn dedup_reasons(reasons: &mut Vec<SpeechIndexDegradationReason>) {
    reasons.sort();
    reasons.dedup();
}

fn sentence_gap_message(reason: SpeechIndexDegradationReason) -> String {
    match reason {
        SpeechIndexDegradationReason::MissingWordTiming => {
            "转写缺少词级时间，降级保留整句，不按字数均分造词".to_owned()
        }
        SpeechIndexDegradationReason::InvalidWordTiming => {
            "词级时间结构不可靠，降级保留整句".to_owned()
        }
        SpeechIndexDegradationReason::CrossCutWord => {
            "词跨越裁切边界，降级保留整句".to_owned()
        }
        SpeechIndexDegradationReason::SentenceCrossesCut => {
            "句跨越裁切边界，降级保留整句".to_owned()
        }
        SpeechIndexDegradationReason::TransitionOverlap => {
            "句与转场区间重叠，降级保留整句".to_owned()
        }
        SpeechIndexDegradationReason::SpeedBoundaryDegenerate => {
            "变速取整导致词区间退化，降级保留整句".to_owned()
        }
        SpeechIndexDegradationReason::NoSourceMargin => {
            "词位于片段边缘，没有可保留源余量".to_owned()
        }
        SpeechIndexDegradationReason::NonIntegralBoundary => {
            "词边界在变速下不能精确往返".to_owned()
        }
        SpeechIndexDegradationReason::GapContainsRemovedWords => {
            "缺口包含已删除的词，不能当作纯停顿恢复".to_owned()
        }
    }
}

fn word_gap_message(reason: SpeechIndexDegradationReason) -> String {
    match reason {
        SpeechIndexDegradationReason::NoSourceMargin => {
            "词贴片段源边界，无安全删除余量".to_owned()
        }
        SpeechIndexDegradationReason::NonIntegralBoundary => {
            "词边界在变速下不能精确往返，不提供安全区间".to_owned()
        }
        _ => "词区间降级".to_owned(),
    }
}

fn is_sentence_level_reason(reason: SpeechIndexDegradationReason) -> bool {
    matches!(
        reason,
        SpeechIndexDegradationReason::MissingWordTiming
            | SpeechIndexDegradationReason::InvalidWordTiming
            | SpeechIndexDegradationReason::CrossCutWord
            | SpeechIndexDegradationReason::SentenceCrossesCut
            | SpeechIndexDegradationReason::TransitionOverlap
            | SpeechIndexDegradationReason::SpeedBoundaryDegenerate
    )
}

fn sentence_reasons_are_canonical(reasons: &[SpeechIndexDegradationReason]) -> bool {
    if reasons.is_empty() {
        return false;
    }
    if reasons.iter().any(|reason| !is_sentence_level_reason(*reason)) {
        return false;
    }
    let mut normalized = reasons.to_vec();
    dedup_reasons(&mut normalized);
    normalized == reasons
}

fn derive_expected_gaps_from_document(document: &SpeechIndexDocument) -> Vec<SpeechIndexGap> {
    let mut gaps = Vec::new();
    let mut next_gap = 0usize;
    for clip in &document.clips {
        for sentence in &clip.sentences {
            if sentence.degraded {
                for reason in &sentence.degradation_reasons {
                    next_gap += 1;
                    gaps.push(SpeechIndexGap {
                        gap_id: format!("g{next_gap}"),
                        clip_id: clip.clip_id.clone(),
                        sentence_id: Some(sentence.sentence_id.clone()),
                        word_id: None,
                        reason: *reason,
                        message: sentence_gap_message(*reason),
                        source_range: Some(sentence.source_range),
                        timeline_range: Some(sentence.timeline_range),
                    });
                }
            } else {
                for word in &sentence.words {
                    for reason in &word.degradation_reasons {
                        next_gap += 1;
                        gaps.push(SpeechIndexGap {
                            gap_id: format!("g{next_gap}"),
                            clip_id: clip.clip_id.clone(),
                            sentence_id: Some(sentence.sentence_id.clone()),
                            word_id: Some(word.word_id.clone()),
                            reason: *reason,
                            message: word_gap_message(*reason),
                            source_range: Some(word.source_range),
                            timeline_range: Some(word.timeline_range),
                        });
                    }
                }
            }
        }
    }
    gaps
}

fn display_text_for_sentence(
    revision: &Revision,
    asset_id: Uuid,
    body_text: &str,
    timeline_range: SpeechFrameRange,
) -> (String, SpeechIndexDisplayTextSource) {
    for caption in &revision.captions {
        if caption.transcript_asset == Some(asset_id)
            && caption.start_frame < timeline_range.end_frame
            && timeline_range.start_frame < caption.end_frame
            && !caption.text.trim().is_empty()
        {
            return (caption.text.clone(), SpeechIndexDisplayTextSource::Caption);
        }
    }
    (body_text.to_owned(), SpeechIndexDisplayTextSource::TranscriptBody)
}

fn clip_transition_range(clip: &project::Clip, clip_end: i64) -> Option<SpeechFrameRange> {
    clip.transition_in.and_then(|transition| {
        if transition.duration_frames > 0 {
            let end = clip
                .start_frame
                .checked_add(transition.duration_frames)?
                .min(clip_end);
            (end > clip.start_frame).then(|| SpeechFrameRange::new(clip.start_frame, end))
        } else {
            None
        }
    })
}

// ---------------------------------------------------------------------------
// Builder
// ---------------------------------------------------------------------------

struct GapsBuilder {
    next_id: usize,
    gaps: Vec<SpeechIndexGap>,
}

impl GapsBuilder {
    fn new() -> Self {
        Self {
            next_id: 0,
            gaps: Vec::new(),
        }
    }

    fn push(
        &mut self,
        clip_id: &str,
        sentence_id: Option<&str>,
        word_id: Option<&str>,
        reason: SpeechIndexDegradationReason,
        message: impl Into<String>,
        source_range: Option<SpeechFrameRange>,
        timeline_range: Option<SpeechFrameRange>,
    ) {
        self.next_id += 1;
        self.gaps.push(SpeechIndexGap {
            gap_id: format!("g{}", self.next_id),
            clip_id: clip_id.to_owned(),
            sentence_id: sentence_id.map(str::to_owned),
            word_id: word_id.map(str::to_owned),
            reason,
            message: message.into(),
            source_range,
            timeline_range,
        });
    }
}

/// Build a verifiable speech index from a saved project revision and trusted
/// per-asset transcript caches.
pub async fn build_speech_index_from_revision(
    workspace: &Workspace,
    request: &SpeechIndexBuildRequest,
    provider: Option<&Provider>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<BuiltSpeechIndex, SpeechApplicationError> {
    if let Some(reason) = identifier_problem(&request.snapshot_id) {
        return Err(invalid_index_input(
            "snapshot_id",
            format!("snapshot_id 无效（{reason}）"),
            reason,
            json!({"snapshot_id": request.snapshot_id}),
        ));
    }
    let project = read_workspace_project(workspace)?;
    if project.id != request.project_id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::ProjectMismatch,
            "project_id",
            format!(
                "构建设置的项目 {} 与工作区项目 {} 不一致",
                request.project_id, project.id
            ),
        )
        .with_context(json!({
            "reason": "project_id_mismatch",
            "requested_project_id": request.project_id,
            "workspace_project_id": project.id,
            "stage": "build",
        })));
    }
    let Some(project_rate) = project.rate else {
        return Err(invalid_index_input(
            "project.rate",
            "项目缺少帧率，不能构建口播索引",
            "project_rate_missing",
            json!({}),
        ));
    };
    let resolved_revision_id =
        resolve_stable_snapshot_revision_id(&project, &request.revision, "revision")?;
    let revision = project
        .revision(resolved_revision_id)
        .map_err(|_| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::RevisionNotFound,
                "revision",
                format!("找不到构建设置的版本「{}」", request.revision),
            )
            .with_context(json!({
                "reason": "revision_not_found",
                "revision_id": request.revision,
            }))
        })?
        .clone();
    if !rates_equal(project_rate, revision.rate) {
        return Err(invalid_index_input(
            "revision.rate",
            format!(
                "项目帧率 {}/{} 与版本帧率 {}/{} 不一致",
                project_rate.num, project_rate.den, revision.rate.num, revision.rate.den
            ),
            "revision_project_rate_mismatch",
            json!({
                "project_rate": project_rate,
                "revision_rate": revision.rate,
            }),
        ));
    }
    if revision.clips.is_empty() {
        return Err(invalid_index_input(
            "revision.clips",
            "版本没有主轨片段，不能构建口播索引",
            "no_main_track_clips",
            json!({"revision_id": revision.id}),
        ));
    }
    if revision.clips.len() > project::MAX_CLIPS {
        return Err(invalid_index_input(
            "revision.clips",
            format!(
                "主轨片段数 {} 超过上限 {}",
                revision.clips.len(),
                project::MAX_CLIPS
            ),
            "too_many_clips",
            json!({"clip_count": revision.clips.len(), "max_clips": project::MAX_CLIPS}),
        ));
    }

    // Validate main-track geometry and collect referenced assets.
    let mut expected_start = 0i64;
    let mut asset_ids: BTreeSet<Uuid> = BTreeSet::new();
    for (index, clip) in revision.clips.iter().enumerate() {
        if clip.start_frame != expected_start {
            return Err(invalid_index_input(
                format!("revision.clips[{index}].start_frame"),
                format!(
                    "片段 {} 的时间线起点 {} 与上一片段终点 {} 不连续",
                    clip.id, clip.start_frame, expected_start
                ),
                "non_contiguous_timeline",
                json!({"clip_index": index, "clip_id": clip.id}),
            ));
        }
        if clip.in_frame < 0 || clip.in_frame >= clip.out_frame {
            return Err(invalid_index_input(
                format!("revision.clips[{index}].in_frame"),
                format!("片段 {} 的源入出点无效", clip.id),
                "invalid_source_range",
                json!({
                    "clip_index": index,
                    "clip_id": clip.id,
                    "in_frame": clip.in_frame,
                    "out_frame": clip.out_frame,
                }),
            ));
        }
        if !clip.speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&clip.speed) {
            return Err(invalid_index_input(
                format!("revision.clips[{index}].speed"),
                format!("片段 {} 的倍速 {} 无效", clip.id, clip.speed),
                "invalid_speed",
                json!({
                    "clip_index": index,
                    "clip_id": clip.id,
                    "speed": clip.speed,
                    "min": MIN_SPEED,
                    "max": MAX_SPEED,
                }),
            ));
        }
        let asset = project.asset(clip.asset_id).map_err(|_| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::AssetMappingInvalid,
                format!("revision.clips[{index}].asset_id"),
                format!("片段 {} 引用的素材 {} 不在项目中", clip.id, clip.asset_id),
            )
            .with_context(json!({
                "reason": "asset_not_found",
                "clip_index": index,
                "clip_id": clip.id,
                "asset_id": clip.asset_id,
                "stage": "build",
            }))
        })?;
        if clip.out_frame > asset.frames {
            return Err(invalid_index_input(
                format!("revision.clips[{index}].out_frame"),
                format!(
                    "片段 {} 的源出点 {} 超出素材总帧 {}",
                    clip.id, clip.out_frame, asset.frames
                ),
                "clip_out_exceeds_asset",
                json!({
                    "clip_index": index,
                    "clip_id": clip.id,
                    "out_frame": clip.out_frame,
                    "asset_frames": asset.frames,
                }),
            ));
        }
        if !asset.has_audio {
            return Err(invalid_index_input(
                format!("revision.clips[{index}].asset_id"),
                format!("片段 {} 的素材 {} 没有原声音轨", clip.id, clip.asset_id),
                "asset_without_audio",
                json!({
                    "clip_index": index,
                    "clip_id": clip.id,
                    "asset_id": clip.asset_id,
                }),
            ));
        }
        expected_start = clip_timeline_end(clip)?;
        asset_ids.insert(clip.asset_id);
    }
    if expected_start != revision.frames {
        return Err(invalid_index_input(
            "revision.frames",
            format!(
                "片段总时长 {} 与版本帧数 {} 不一致",
                expected_start, revision.frames
            ),
            "revision_total_mismatch",
            json!({
                "clip_total_frames": expected_start,
                "revision_frames": revision.frames,
            }),
        ));
    }

    // Resolve/read trusted transcript caches per referenced asset.
    let mut transcripts: BTreeMap<Uuid, (Asset, Transcript, TranscriptCacheKey)> = BTreeMap::new();
    for asset_id in &asset_ids {
        let asset = project.asset(*asset_id).cloned().map_err(|_| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::AssetMappingInvalid,
                "asset_map",
                format!("素材 {asset_id} 不在项目中"),
            )
            .with_context(json!({"reason": "asset_not_found", "asset_id": asset_id}))
        })?;
        if cancel.is_cancelled() {
            return Err(invalid_index_input(
                "transcript",
                "口播索引构建已取消",
                "cancelled",
                json!({"asset_id": asset_id}),
            ));
        }
        let source_path = workspace.source_path(&asset);
        let binding_input = SourceBindingInput::for_asset(asset.id);
        let identity = TranscriptIdentity::resolve(
            &source_path,
            revision.rate,
            asset.frames,
            request.language.as_deref(),
            &binding_input,
            &request.policy,
            &request.backend,
            provider,
            cancel,
        )
        .await
        .map_err(|error| map_identity_error(error, asset.id))?;
        let transcript = identity
            .load_verified(&workspace.asset_transcript_path(asset.id))
            .await
            .map_err(|error| map_cache_read_error(error, asset.id))?;
        transcripts.insert(asset.id, (asset, transcript, identity.key().clone()));
    }

    // Stable canonical source -> asset UUID mapping.
    let mut asset_map = BTreeMap::new();
    for asset_id in &asset_ids {
        let source_id = asset_id.to_string();
        asset_map.insert(source_id, *asset_id);
    }
    let asset_map_digest = asset_map_digest(&asset_map)?;

    // Transcript bindings.
    let mut transcript_bindings = Vec::with_capacity(transcripts.len());
    for asset_id in &asset_ids {
        let (asset, transcript, key) = transcripts
            .get(asset_id)
            .expect("transcript resolved for every referenced asset");
        let digest_bytes = serde_json::to_vec(transcript).map_err(|error| {
            invalid_index_input(
                format!("transcript.{asset_id}"),
                format!("无法序列化素材 {asset_id} 的转写以计算摘要：{error}"),
                "transcript_digest_failed",
                json!({"asset_id": asset_id}),
            )
        })?;
        transcript_bindings.push(SpeechTranscriptBinding {
            source_id: asset.id.to_string(),
            asset_id: asset.id,
            asset_frames: asset.frames,
            rate: key.rate.to_rate(),
            language: key.language.clone(),
            engine: key.engine.clone(),
            model_version: key.model_version.clone(),
            params: key.params.clone(),
            cache_key: key.clone(),
            transcript_digest: sha256_hex(&digest_bytes),
            word_timing_complete: transcript.has_complete_word_timings(),
            missing_word_timing_segments: transcript.segments_without_word_timings(),
        });
    }
    // Build clips/sentences/words and the presentational document.
    let mut gaps = GapsBuilder::new();
    let mut snapshot_clips = Vec::with_capacity(revision.clips.len());
    let mut timing_clips = Vec::with_capacity(revision.clips.len());
    let mut document_clips = Vec::with_capacity(revision.clips.len());
    let mut next_sentence = 0usize;
    let mut next_word = 0usize;

    for (clip_index, clip) in revision.clips.iter().enumerate() {
        let clip_short = format!("c{}", clip_index + 1);
        let clip_end = clip_timeline_end(clip)?;
        if project.asset(clip.asset_id).is_err() {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::AssetMappingInvalid,
                format!("revision.clips[{clip_index}]"),
                format!("片段 {} 引用的素材不在项目中", clip.id),
            )
            .with_context(json!({"reason": "asset_not_found", "clip_id": clip.id})));
        }
        let (_, transcript, _) = transcripts
            .get(&clip.asset_id)
            .expect("transcript resolved for every referenced asset");
        let source_id = clip.asset_id.to_string();
        let doc_clip_language = match transcript.language.as_deref() {
            None => None,
            Some(raw) => Some(normalize_language_tag(raw).ok_or_else(|| {
                invalid_index_input(
                    format!("transcript.{}", clip.asset_id),
                    format!("转写上报语言无效：{raw:?}"),
                    "invalid_transcript_language",
                    json!({"asset_id": clip.asset_id, "language": raw}),
                )
            })?),
        };

        let mut snapshot_sentences = Vec::new();
        let mut timing_sentences = Vec::new();
        let mut document_sentences = Vec::new();

        for segment in &transcript.segments {
            if segment.end_frame <= clip.in_frame || segment.start_frame >= clip.out_frame {
                continue;
            }
            next_sentence += 1;
            let sentence_id = format!("s{next_sentence}");
            let clipped_start = segment.start_frame.max(clip.in_frame);
            let clipped_end = segment.end_frame.min(clip.out_frame);
            if clipped_start >= clipped_end {
                next_sentence -= 1;
                continue;
            }
            let clipped_source_range = SpeechFrameRange::new(clipped_start, clipped_end);
            let Some(sentence_timeline_range) = map_source_range_to_timeline_range(
                clipped_source_range,
                clip.in_frame,
                clip.start_frame,
                clip_end,
                clip.speed,
            ) else {
                next_sentence -= 1;
                continue;
            };
            let raw_degenerate = source_range_mapping_degenerate(
                clipped_source_range,
                clip.in_frame,
                clip.start_frame,
                clip_end,
                clip.speed,
            );
            let mut sentence_reasons: Vec<SpeechIndexDegradationReason> = Vec::new();
            if raw_degenerate {
                sentence_reasons.push(
                    SpeechIndexDegradationReason::SpeedBoundaryDegenerate,
                );
            }
            let segment_inside =
                segment.start_frame >= clip.in_frame && segment.end_frame <= clip.out_frame;
            if !segment_inside {
                debug_assert!(source_range_touches_clip_boundary(
                    clipped_source_range,
                    clip.in_frame,
                    clip.out_frame,
                ));
            }

            let crosses_cut_word = segment.words.iter().any(|word| {
                word.start_frame < clip.in_frame && word.end_frame > clip.in_frame
                    || word.start_frame < clip.out_frame && word.end_frame > clip.out_frame
                    || word.start_frame < clip.in_frame
                    || word.end_frame > clip.out_frame
            });
            if !segment_inside {
                if crosses_cut_word {
                    sentence_reasons.push(SpeechIndexDegradationReason::CrossCutWord);
                } else {
                    sentence_reasons.push(SpeechIndexDegradationReason::SentenceCrossesCut);
                }
            }

            if segment.words.is_empty() {
                sentence_reasons.push(SpeechIndexDegradationReason::MissingWordTiming);
            } else if segment_inside {
                let mut previous_end = segment.start_frame;
                let mut valid = true;
                for word in &segment.words {
                    if word.word.trim().is_empty()
                        || word.start_frame < segment.start_frame
                        || word.end_frame > segment.end_frame
                        || word.start_frame >= word.end_frame
                        || word.start_frame < previous_end
                    {
                        valid = false;
                        break;
                    }
                    previous_end = word.end_frame;
                }
                if !valid {
                    sentence_reasons.push(SpeechIndexDegradationReason::InvalidWordTiming);
                }
            }

            let transition_range = clip_transition_range(clip, clip_end);
            if let Some(transition_range) = transition_range
                && frame_ranges_overlap(transition_range, sentence_timeline_range)
            {
                sentence_reasons.push(SpeechIndexDegradationReason::TransitionOverlap);
            }
            dedup_reasons(&mut sentence_reasons);

            let mut prepared_words: Vec<PreparedWord> = Vec::new();
            if sentence_reasons.is_empty() && !segment.words.is_empty() {
                let mut previous_timeline_end: Option<i64> = None;
                let mut speed_failed = false;
                for word in &segment.words {
                    let Some(tl_start) =
                        map_source_frame_to_timeline(clip, clip_end, word.start_frame)
                    else {
                        speed_failed = true;
                        break;
                    };
                    let Some(tl_end) = map_source_frame_to_timeline(clip, clip_end, word.end_frame)
                    else {
                        speed_failed = true;
                        break;
                    };
                    if tl_start < clip.start_frame
                        || tl_end > clip_end
                        || tl_start >= tl_end
                        || previous_timeline_end.is_some_and(|end| tl_start < end)
                    {
                        speed_failed = true;
                        break;
                    }
                    previous_timeline_end = Some(tl_end);
                    let margin_before = word.start_frame - clip.in_frame;
                    let margin_after = clip.out_frame - word.end_frame;
                    let exact_start = roundtrip_exact(clip, word.start_frame, tl_start);
                    let exact_end = roundtrip_exact(clip, word.end_frame, tl_end);
                    let exact = exact_start && exact_end;
                    let mut reasons = Vec::new();
                    if margin_before == 0 || margin_after == 0 {
                        reasons.push(SpeechIndexDegradationReason::NoSourceMargin);
                    }
                    if !exact {
                        reasons.push(SpeechIndexDegradationReason::NonIntegralBoundary);
                    }
                    dedup_reasons(&mut reasons);
                    prepared_words.push(PreparedWord {
                        text: word.word.clone(),
                        source_start: word.start_frame,
                        source_end: word.end_frame,
                        timeline_start: tl_start,
                        timeline_end: tl_end,
                        roundtrip_exact: exact,
                        source_margin_before: margin_before,
                        source_margin_after: margin_after,
                        reasons,
                    });
                }
                if speed_failed || prepared_words.is_empty() {
                    sentence_reasons.push(SpeechIndexDegradationReason::SpeedBoundaryDegenerate);
                    dedup_reasons(&mut sentence_reasons);
                    prepared_words.clear();
                }
            }

            let sentence_degraded = !sentence_reasons.is_empty();
            let body_text = segment.text.clone();
            let (display_text, display_text_source) = display_text_for_sentence(
                &revision,
                clip.asset_id,
                &body_text,
                sentence_timeline_range,
            );

            if sentence_degraded {
                prepared_words.clear();
                for reason in &sentence_reasons {
                    gaps.push(
                        &clip_short,
                        Some(&sentence_id),
                        None,
                        *reason,
                        sentence_gap_message(*reason),
                        Some(clipped_source_range),
                        Some(sentence_timeline_range),
                    );
                }
            }

            let mut snapshot_words = Vec::new();
            let mut timing_words = Vec::new();
            let mut document_words = Vec::new();
            for prepared in prepared_words {
                next_word += 1;
                let word_id = format!("w{next_word}");
                let word_source =
                    SpeechFrameRange::new(prepared.source_start, prepared.source_end);
                let word_timeline =
                    SpeechFrameRange::new(prepared.timeline_start, prepared.timeline_end);
                let word_degraded = !prepared.reasons.is_empty();
                let safe_to_edit = prepared.reasons.is_empty()
                    && prepared.roundtrip_exact
                    && prepared.source_margin_before > 0
                    && prepared.source_margin_after > 0;
                if word_degraded {
                    for reason in &prepared.reasons {
                        gaps.push(
                            &clip_short,
                            Some(&sentence_id),
                            Some(&word_id),
                            *reason,
                            word_gap_message(*reason),
                            Some(word_source),
                            Some(word_timeline),
                        );
                    }
                }
                snapshot_words.push(SpeechWord {
                    id: word_id.clone(),
                    locked: false,
                    protected: false,
                });
                timing_words.push(SpeechWordTiming {
                    id: word_id.clone(),
                    source_start_frame: prepared.source_start,
                    source_end_frame: prepared.source_end,
                    timeline_start_frame: prepared.timeline_start,
                    timeline_end_frame: prepared.timeline_end,
                });
                document_words.push(SpeechIndexWordDocument {
                    word_id,
                    text: prepared.text,
                    source_range: word_source,
                    timeline_range: word_timeline,
                    roundtrip_exact: prepared.roundtrip_exact,
                    source_margin_before_frames: prepared.source_margin_before,
                    source_margin_after_frames: prepared.source_margin_after,
                    degraded: word_degraded,
                    degradation_reasons: prepared.reasons,
                    safe_to_edit,
                });
            }

            let (document_sentence_source, document_sentence_timeline) =
                if !sentence_degraded
                    && let (Some(first_word), Some(last_word)) =
                        (document_words.first(), document_words.last())
                {
                    (
                        SpeechFrameRange::new(
                            first_word.source_range.start_frame,
                            last_word.source_range.end_frame,
                        ),
                        SpeechFrameRange::new(
                            first_word.timeline_range.start_frame,
                            last_word.timeline_range.end_frame,
                        ),
                    )
                } else {
                    (clipped_source_range, sentence_timeline_range)
                };
            snapshot_sentences.push(SpeechSentence {
                id: sentence_id.clone(),
                words: snapshot_words,
                locked: false,
                protected: false,
            });
            timing_sentences.push(SpeechSentenceTiming {
                id: sentence_id.clone(),
                words: timing_words,
            });
            document_sentences.push(SpeechIndexSentenceDocument {
                sentence_id,
                source_range: document_sentence_source,
                timeline_range: document_sentence_timeline,
                body_text,
                display_text,
                display_text_source,
                words: document_words,
                degraded: sentence_degraded,
                degradation_reasons: sentence_reasons,
            });
        }

        snapshot_clips.push(SpeechClip {
            id: clip_short.clone(),
            sentences: snapshot_sentences,
            locked: false,
            protected: false,
        });
        timing_clips.push(SpeechClipTiming {
            id: clip_short.clone(),
            source_id: source_id.clone(),
            source_in_frame: clip.in_frame,
            source_out_frame: clip.out_frame,
            speed: clip.speed,
            timeline_start_frame: clip.start_frame,
            timeline_end_frame: clip_end,
            sentences: timing_sentences,
        });
        document_clips.push(SpeechIndexClipDocument {
            clip_id: clip_short,
            clip_uuid: clip.id,
            source_id,
            asset_id: clip.asset_id,
            source_in_frame: clip.in_frame,
            source_out_frame: clip.out_frame,
            speed: clip.speed,
            timeline_start_frame: clip.start_frame,
            timeline_end_frame: clip_end,
            language: doc_clip_language,
            engine: transcript.engine.clone(),
            sentences: document_sentences,
        });
    }

    // Derive seam recovery candidates only from verified committed revision
    // records and actual left/right clip instances.
    let restore_candidates = collect_restore_candidates(workspace, &project, revision.id)?;
    let mut snapshot_joins = Vec::new();
    let mut timing_joins = Vec::new();
    for candidate in &restore_candidates.candidates {
        snapshot_joins.push(SpeechJoin {
            id: candidate.join_id.clone(),
            left_source: candidate.source_id.clone(),
            right_source: candidate.source_id.clone(),
            breath_available: candidate.breath_available,
            state: SpeechJoinState::Available,
            locked: false,
            protected: false,
        });
        timing_joins.push(SpeechJoinTiming {
            id: candidate.join_id.clone(),
            timeline_frame: candidate.timeline_frame,
            left_source_frame: candidate.left_source_frame,
            right_source_frame: candidate.right_source_frame,
            recoverable_source_start_frame: candidate.recoverable_source_range.start_frame,
            recoverable_source_end_frame: candidate.recoverable_source_range.end_frame,
            restore_speed: candidate.speed,
        });
    }

    let snapshot_id = request.snapshot_id.clone();
    let project_id_string = project.id.to_string();
    let revision_id_string = revision.id.to_string();
    let snapshot = SpeechSnapshot {
        snapshot_id: snapshot_id.clone(),
        project_id: project_id_string.clone(),
        revision_id: revision_id_string.clone(),
        clips: snapshot_clips,
        joins: snapshot_joins,
        shots: Vec::new(),
    };
    let timing = SpeechTimingSnapshot {
        snapshot_id: snapshot_id.clone(),
        project_id: project_id_string.clone(),
        revision_id: revision_id_string.clone(),
        current_revision_id: project.current.map(|id| id.to_string()),
        rate: Some(revision.rate),
        clips: timing_clips,
        joins: timing_joins,
        shots: Vec::new(),
    };
    let timeline_digest = compute_timeline_digest(&snapshot, &timing)?;
    let mut binding = SpeechIndexBinding {
        schema_version: SPEECH_INDEX_BINDING_SCHEMA_VERSION,
        project_id: project.id,
        resolved_revision_id: revision.id,
        revision_frames: revision.frames,
        rate: revision.rate,
        asset_map_digest: asset_map_digest.clone(),
        transcripts: transcript_bindings,
        timeline_digest,
        fingerprint: String::new(),
    };
    binding.fingerprint = compute_binding_fingerprint(&binding)?;

    let mut document = SpeechIndexDocument {
        schema_version: SPEECH_INDEX_DOCUMENT_SCHEMA_VERSION,
        snapshot_id: snapshot_id.clone(),
        project_id: project.id,
        revision_id: revision_id_string,
        resolved_revision_id: revision.id,
        rate: revision.rate,
        binding_fingerprint: binding.fingerprint.clone(),
        clips: document_clips,
        gaps: gaps.gaps,
        checksum: String::new(),
    };
    document.checksum = compute_document_checksum(&document)?;

    Ok(BuiltSpeechIndex {
        snapshot,
        timing,
        asset_map,
        binding,
        document,
        restore_candidates,
    })
}

/// Convenience wrapper using a fresh cancellation token.
pub async fn build_speech_index_local(
    workspace: &Workspace,
    request: &SpeechIndexBuildRequest,
) -> Result<BuiltSpeechIndex, SpeechApplicationError> {
    let cancel = tokio_util::sync::CancellationToken::new();
    build_speech_index_from_revision(workspace, request, None, &cancel).await
}

// ---------------------------------------------------------------------------
// Registration / document persistence
// ---------------------------------------------------------------------------

fn document_filename(snapshot_id: &str) -> String {
    format!("{}.json", sha256_hex(snapshot_id.as_bytes()))
}

fn document_logical_path(snapshot_id: &str) -> String {
    format!(
        "{SPEECH_INDEX_DOCUMENT_DIR}/{}",
        document_filename(snapshot_id)
    )
}

fn validate_document_self(
    document: &SpeechIndexDocument,
    logical_path: &str,
) -> Result<(), SpeechApplicationError> {
    if document.schema_version != SPEECH_INDEX_DOCUMENT_SCHEMA_VERSION {
        return Err(super::corrupt_record(
            logical_path,
            "speech_index_document",
            "unsupported_schema_version",
            json!({
                "expected": SPEECH_INDEX_DOCUMENT_SCHEMA_VERSION,
                "actual": document.schema_version,
            }),
        ));
    }
    let expected = compute_document_checksum(document).map_err(|error| {
        super::corrupt_record(
            logical_path,
            "speech_index_document",
            "checksum_serialization_failed",
            json!({"detail": error.message}),
        )
    })?;
    if document.checksum != expected {
        return Err(super::corrupt_record(
            logical_path,
            "speech_index_document",
            "checksum_mismatch",
            json!({"expected_checksum": expected, "actual_checksum": document.checksum}),
        ));
    }
    Ok(())
}

/// Register a built index through the existing [`register_speech_index`] and
/// persist its paginated document sidecar.
pub fn register_built_speech_index(
    workspace: &Workspace,
    built: BuiltSpeechIndex,
) -> Result<SpeechIndexRegistrationOutcome, SpeechApplicationError> {
    let document_logical = document_logical_path(&built.document.snapshot_id);
    validate_document_self(&built.document, &document_logical)?;
    validate_new_registration_binding(&built.binding, &document_logical)?;
    let project = read_workspace_project(workspace)?;
    let probe_record = SpeechIndexRecord {
        schema_version: super::SPEECH_INDEX_SCHEMA_VERSION,
        snapshot_id: built.snapshot.snapshot_id.clone(),
        project_id: built.snapshot.project_id.clone(),
        revision_id: built.binding.resolved_revision_id.to_string(),
        resolved_revision_id: built.binding.resolved_revision_id,
        stale_at_registration: false,
        snapshot: built.snapshot.clone(),
        timing: built.timing.clone(),
        asset_map: built.asset_map.clone(),
        asset_map_digest: built.binding.asset_map_digest.clone(),
        binding: Some(built.binding.clone()),
        checksum: String::new(),
    };
    validate_binding_self(&probe_record, &document_logical)?;
    validate_binding_project(&project, &probe_record, &document_logical)?;
    validate_binding_for_registration(&project, &probe_record)?;
    validate_document_against_geometry(
        &built.document,
        &built.snapshot,
        &built.timing,
        &built.asset_map,
        &built.binding,
        Some(&project),
        &document_logical,
    )?;

    // Preflight the target document before touching the index file: never
    // overwrite a corrupt or different existing document, and reject before
    // writing the index so validation/conflict failures are zero-write.
    let existing_document = load_document_bytes(workspace, &built.document.snapshot_id)?;
    if let Some(existing) = existing_document.as_ref()
        && existing != &built.document
    {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::SnapshotConflict,
            "speech_index_document",
            format!(
                "索引快照 {} 已有关联文稿且内容不同；拒绝覆盖",
                built.document.snapshot_id
            ),
        )
        .with_context(json!({
            "reason": "document_content_conflict",
            "snapshot_id": built.document.snapshot_id,
            "existing_checksum": existing.checksum,
            "incoming_checksum": built.document.checksum,
        })));
    }

    let outcome = register_speech_index(workspace, &project, built.registration())?;
    if existing_document.is_some() {
        return Ok(outcome);
    }
    let filename = document_filename(&built.document.snapshot_id);
    let logical_path = document_logical_path(&built.document.snapshot_id);
    let created = write_new_sidecar_json(
        workspace,
        &["speech", "documents"],
        &filename,
        &logical_path,
        &built.document,
        "speech_index_document",
    )?;
    if !created {
        let existing = load_document_bytes(workspace, &built.document.snapshot_id)?
            .ok_or_else(|| {
                sidecar_storage_error(
                    "读取并发的索引文稿",
                    &logical_path,
                    "missing_after_race",
                    "并发的索引文稿在读取前消失",
                    json!({}),
                    false,
                )
            })?;
        if existing != built.document {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::SnapshotConflict,
                "speech_index_document",
                format!(
                    "索引快照 {} 已有关联文稿且内容不同；拒绝覆盖",
                    built.document.snapshot_id
                ),
            )
            .with_context(json!({
                "reason": "document_content_conflict",
                "snapshot_id": built.document.snapshot_id,
                "existing_checksum": existing.checksum,
                "incoming_checksum": built.document.checksum,
            })));
        }
    }
    Ok(outcome)
}

fn load_document_bytes(
    workspace: &Workspace,
    snapshot_id: &str,
) -> Result<Option<SpeechIndexDocument>, SpeechApplicationError> {
    let logical_path = document_logical_path(snapshot_id);
    let Some(bytes) = read_sidecar_bytes(
        workspace,
        &["speech", "documents"],
        &document_filename(snapshot_id),
        &logical_path,
        "speech_index_document",
    )?
    else {
        return Ok(None);
    };
    let value = strict_json_value(&bytes, &logical_path, "speech_index_document")?;
    let document: SpeechIndexDocument = serde_json::from_value(value).map_err(|error| {
        super::corrupt_record(
            &logical_path,
            "speech_index_document",
            "invalid_structure",
            json!({"detail": error.to_string()}),
        )
    })?;
    validate_document_self(&document, &logical_path)?;
    Ok(Some(document))
}

/// Load and validate the document associated with a registered index. This
/// does not run freshness checks against current transcript caches.
pub fn load_speech_index_document(
    workspace: &Workspace,
    snapshot_id: &str,
) -> Result<SpeechIndexDocument, SpeechApplicationError> {
    let record = super::load_speech_index(workspace, snapshot_id)?.ok_or_else(|| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::UnknownSnapshot,
            "snapshot_id",
            format!("找不到已注册的口播索引快照：{snapshot_id}"),
        )
        .with_context(json!({"reason": "unknown_snapshot", "snapshot_id": snapshot_id}))
    })?;
    let document = load_document_bytes(workspace, snapshot_id)?.ok_or_else(|| {
        super::corrupt_record(
            &document_logical_path(snapshot_id),
            "speech_index_document",
            "missing_document",
            json!({"snapshot_id": snapshot_id}),
        )
    })?;
    let project = read_workspace_project(workspace)?;
    validate_document_against_record(&project, &record, &document)?;
    Ok(document)
}

fn roundtrip_exact_with_timing_clip(
    clip: &SpeechClipTiming,
    source_frame: i64,
    timeline_frame: i64,
) -> bool {
    let Some(timeline_offset) = timeline_frame.checked_sub(clip.timeline_start_frame) else {
        return false;
    };
    let Some(source_offset) = checked_source_offset_for_timeline(timeline_offset, clip.speed) else {
        return false;
    };
    clip.source_in_frame.checked_add(source_offset) == Some(source_frame)
}

fn sentence_overlaps_clip_transition(
    revision_clip: &project::Clip,
    time_clip: &SpeechClipTiming,
    sentence_timeline_range: SpeechFrameRange,
) -> bool {
    clip_transition_range(revision_clip, time_clip.timeline_end_frame)
        .is_some_and(|range| frame_ranges_overlap(range, sentence_timeline_range))
}

#[allow(clippy::too_many_arguments)]
fn validate_degraded_sentence_reason_semantics(
    reasons: &[SpeechIndexDegradationReason],
    source_range: SpeechFrameRange,
    timeline_range: SpeechFrameRange,
    time_clip: &SpeechClipTiming,
    revision_clip: &project::Clip,
    clip_id: &str,
    sentence_id: &str,
    logical_path: &str,
) -> Result<(), SpeechApplicationError> {
    let has_missing = reasons.contains(&SpeechIndexDegradationReason::MissingWordTiming);
    let has_invalid = reasons.contains(&SpeechIndexDegradationReason::InvalidWordTiming);
    let has_cross_word = reasons.contains(&SpeechIndexDegradationReason::CrossCutWord);
    let has_cross_sentence = reasons.contains(&SpeechIndexDegradationReason::SentenceCrossesCut);
    let has_transition = reasons.contains(&SpeechIndexDegradationReason::TransitionOverlap);
    let has_speed = reasons.contains(&SpeechIndexDegradationReason::SpeedBoundaryDegenerate);
    let touches_source_boundary =
        source_range_touches_clip_boundary(source_range, time_clip.source_in_frame, time_clip.source_out_frame);
    if (has_cross_word || has_cross_sentence) && !touches_source_boundary {
        return Err(document_mismatch(
            logical_path,
            "document_sentence_reason_semantically_invalid",
            "跨切降级原因只能出现在触及片段源入/出点的句上",
            json!({
                "clip_id": clip_id,
                "sentence_id": sentence_id,
                "source_range": source_range,
                "clip_source_range": [time_clip.source_in_frame, time_clip.source_out_frame],
                "degradation_reasons": reasons,
            }),
        ));
    }
    if has_cross_word && has_cross_sentence {
        return Err(document_mismatch(
            logical_path,
            "document_sentence_reason_semantically_invalid",
            "CrossCutWord 与 SentenceCrossesCut 互斥",
            json!({"clip_id": clip_id, "sentence_id": sentence_id, "degradation_reasons": reasons}),
        ));
    }
    if has_missing && has_invalid {
        return Err(document_mismatch(
            logical_path,
            "document_sentence_reason_semantically_invalid",
            "缺词级时间与非法词时间结构不能同时成立",
            json!({"clip_id": clip_id, "sentence_id": sentence_id, "degradation_reasons": reasons}),
        ));
    }
    if has_missing && has_cross_word {
        return Err(document_mismatch(
            logical_path,
            "document_sentence_reason_semantically_invalid",
            "缺词级时间的句不可能同时携带词级跨切原因 CrossCutWord",
            json!({"clip_id": clip_id, "sentence_id": sentence_id, "degradation_reasons": reasons}),
        ));
    }
    if has_invalid && (has_cross_word || has_cross_sentence) {
        return Err(document_mismatch(
            logical_path,
            "document_sentence_reason_semantically_invalid",
            "非法词时间结构只可能出现在片段内部句，不能同时携带跨切原因",
            json!({"clip_id": clip_id, "sentence_id": sentence_id, "degradation_reasons": reasons}),
        ));
    }
    let expected_transition =
        sentence_overlaps_clip_transition(revision_clip, time_clip, timeline_range);
    if has_transition != expected_transition {
        return Err(document_mismatch(
            logical_path,
            "document_sentence_reason_semantically_invalid",
            "TransitionOverlap 必须与项目片段实际转场区间和句时间线范围相交一致",
            json!({
                "clip_id": clip_id,
                "sentence_id": sentence_id,
                "declared_transition_overlap": has_transition,
                "expected_transition_overlap": expected_transition,
                "timeline_range": timeline_range,
                "clip_transition": revision_clip.transition_in,
                "degradation_reasons": reasons,
            }),
        ));
    }
    let raw_degenerate = source_range_mapping_degenerate(
        source_range,
        time_clip.source_in_frame,
        time_clip.timeline_start_frame,
        time_clip.timeline_end_frame,
        time_clip.speed,
    );
    if raw_degenerate && !has_speed {
        return Err(document_mismatch(
            logical_path,
            "document_sentence_reason_semantically_invalid",
            "源范围在速度映射下退化时必须携带 SpeedBoundaryDegenerate",
            json!({"clip_id": clip_id, "sentence_id": sentence_id, "degradation_reasons": reasons}),
        ));
    }
    if has_speed && !speed_can_generate_degenerate(time_clip.speed) {
        return Err(document_mismatch(
            logical_path,
            "document_sentence_reason_semantically_invalid",
            "speed 被视作 1x、speed < 1 或无效速度的片段不可能产生 SpeedBoundaryDegenerate",
            json!({
                "clip_id": clip_id,
                "sentence_id": sentence_id,
                "speed": time_clip.speed,
                "degradation_reasons": reasons,
            }),
        ));
    }
    if !raw_degenerate && has_speed {
        if reasons.len() != 1 {
            return Err(document_mismatch(
                logical_path,
                "document_sentence_reason_semantically_invalid",
                "非退化源映射下 SpeedBoundaryDegenerate 只能由词级映射失败单独产生，不能与其他句级原因并存",
                json!({
                    "clip_id": clip_id,
                    "sentence_id": sentence_id,
                    "degradation_reasons": reasons,
                }),
            ));
        }
        if !nondegenerate_solo_speed_degenerate_possible(source_range, time_clip) {
            return Err(document_mismatch(
                logical_path,
                "document_sentence_reason_semantically_invalid",
                "该片段速度/偏移/句源范围内不存在取整退化的词级区间，不能产生 SpeedBoundaryDegenerate",
                json!({
                    "clip_id": clip_id,
                    "sentence_id": sentence_id,
                    "source_range": source_range,
                    "timeline_range": timeline_range,
                    "speed": time_clip.speed,
                    "degradation_reasons": reasons,
                }),
            ));
        }
    }
    Ok(())
}

fn document_mismatch(
    logical_path: &str,
    reason: &str,
    message: impl Into<String>,
    extra: Value,
) -> SpeechApplicationError {
    super::corrupt_record(logical_path, "speech_index_document", reason, {
        let mut object = serde_json::Map::new();
        object.insert("detail".into(), json!(message.into()));
        if let Value::Object(extra) = extra {
            for (key, value) in extra {
                object.insert(key, value);
            }
        }
        Value::Object(object)
    })
}

/// Thorough cross-validation between a document and the snapshot/timing/asset
/// map/binding it claims to describe. Used at registration, load and inside the
/// commit build closure so a mutated public `timing` or document cannot make
/// paginated ranges differ from committed cuts.
#[allow(clippy::too_many_arguments)]
fn validate_document_against_geometry(
    document: &SpeechIndexDocument,
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
    asset_map: &BTreeMap<String, Uuid>,
    binding: &SpeechIndexBinding,
    project: Option<&Project>,
    logical_path: &str,
) -> Result<(), SpeechApplicationError> {
    let resolved_string = binding.resolved_revision_id.to_string();
    if document.snapshot_id != snapshot.snapshot_id
        || document.snapshot_id != timing.snapshot_id
        || snapshot.project_id != binding.project_id.to_string()
        || timing.project_id != binding.project_id.to_string()
        || snapshot.revision_id != resolved_string
        || timing.revision_id != resolved_string
        || document.project_id != binding.project_id
        || document.resolved_revision_id != binding.resolved_revision_id
        || document.revision_id != resolved_string
        || !rates_equal(document.rate, binding.rate)
        || timing.rate.is_some_and(|rate| !rates_equal(rate, binding.rate))
        || document.binding_fingerprint != binding.fingerprint
        || snapshot.clips.len() != timing.clips.len()
        || snapshot.clips.len() != document.clips.len()
    {
        return Err(document_mismatch(
            logical_path,
            "document_geometry_identity_mismatch",
            "索引文稿与快照/时序/绑定身份不一致",
            json!({
                "document_snapshot_id": document.snapshot_id,
                "snapshot_snapshot_id": snapshot.snapshot_id,
                "timing_snapshot_id": timing.snapshot_id,
                "document_project_id": document.project_id,
                "binding_project_id": binding.project_id,
                "document_revision_id": document.revision_id,
                "binding_revision_id": resolved_string,
                "document_binding_fingerprint": document.binding_fingerprint,
                "binding_fingerprint": binding.fingerprint,
                "document_clips": document.clips.len(),
                "snapshot_clips": snapshot.clips.len(),
                "timing_clips": timing.clips.len(),
            }),
        ));
    }
    let revision = if let Some(project) = project {
        if project.id != binding.project_id {
            return Err(document_mismatch(
                logical_path,
                "document_project_mismatch",
                "工作区项目与文稿绑定项目不一致",
                json!({"project_id": project.id, "binding_project_id": binding.project_id}),
            ));
        }
        let revision = project.revision(binding.resolved_revision_id).map_err(|_| {
            document_mismatch(
                logical_path,
                "document_revision_not_found",
                "文稿绑定版本不在项目中",
                json!({"revision_id": binding.resolved_revision_id}),
            )
        })?;
        if revision.frames != binding.revision_frames
            || !rates_equal(revision.rate, binding.rate)
            || revision.clips.len() != document.clips.len()
        {
            return Err(document_mismatch(
                logical_path,
                "document_revision_geometry_mismatch",
                "项目版本帧数/帧率/片段数与文稿绑定不一致",
                json!({
                    "revision_frames": revision.frames,
                    "binding_revision_frames": binding.revision_frames,
                    "revision_rate": revision.rate,
                    "binding_rate": binding.rate,
                    "revision_clips": revision.clips.len(),
                    "document_clips": document.clips.len(),
                }),
            ));
        }
        revision
    } else {
        return Err(document_mismatch(
            logical_path,
            "document_validation_project_required",
            "文稿语义校验需要当前项目版本来核对转场/片段事实",
            json!({"snapshot_id": document.snapshot_id}),
        ));
    };
    let transcript_by_source: BTreeMap<&str, &SpeechTranscriptBinding> = binding
        .transcripts
        .iter()
        .map(|entry| (entry.source_id.as_str(), entry))
        .collect();

    for clip_index in 0..document.clips.len() {
        let doc_clip = &document.clips[clip_index];
        let snap_clip = &snapshot.clips[clip_index];
        let time_clip = &timing.clips[clip_index];
        if doc_clip.clip_id != snap_clip.id
            || doc_clip.clip_id != time_clip.id
            || doc_clip.source_id != time_clip.source_id
            || asset_map.get(&doc_clip.source_id) != Some(&doc_clip.asset_id)
            || doc_clip.source_in_frame != time_clip.source_in_frame
            || doc_clip.source_out_frame != time_clip.source_out_frame
            || doc_clip.speed != time_clip.speed
            || doc_clip.timeline_start_frame != time_clip.timeline_start_frame
            || doc_clip.timeline_end_frame != time_clip.timeline_end_frame
        {
            return Err(document_mismatch(
                logical_path,
                "document_clip_timing_mismatch",
                "文稿片段范围/来源/速度/时间线与时序快照不一致",
                json!({
                    "clip_index": clip_index,
                    "document_clip_id": doc_clip.clip_id,
                    "snapshot_clip_id": snap_clip.id,
                    "timing_clip_id": time_clip.id,
                    "document_source_id": doc_clip.source_id,
                    "timing_source_id": time_clip.source_id,
                }),
            ));
        }
        let Some(transcript_binding) = transcript_by_source.get(doc_clip.source_id.as_str()) else {
            return Err(document_mismatch(
                logical_path,
                "document_clip_missing_transcript_binding",
                "文稿片段来源缺少转写绑定",
                json!({"clip_id": doc_clip.clip_id, "source_id": doc_clip.source_id}),
            ));
        };
        if transcript_binding.asset_id != doc_clip.asset_id
            || doc_clip.engine != transcript_binding.engine
        {
            return Err(document_mismatch(
                logical_path,
                "document_clip_binding_mismatch",
                "文稿片段素材/引擎与绑定不相符",
                json!({
                    "clip_id": doc_clip.clip_id,
                    "source_id": doc_clip.source_id,
                    "document_asset_id": doc_clip.asset_id,
                    "binding_asset_id": transcript_binding.asset_id,
                    "document_engine": doc_clip.engine,
                    "binding_engine": transcript_binding.engine,
                }),
            ));
        }
        if !document_language_is_compatible(
            transcript_binding.language.as_deref(),
            doc_clip.language.as_deref(),
        ) {
            return Err(document_mismatch(
                logical_path,
                "document_clip_language_mismatch",
                "文稿片段上报语言与绑定请求语言不兼容",
                json!({
                    "clip_id": doc_clip.clip_id,
                    "source_id": doc_clip.source_id,
                    "requested_language": transcript_binding.language,
                    "reported_language": doc_clip.language,
                }),
            ));
        }
        let revision_clip = &revision.clips[clip_index];
        let revision_timeline_end = revision_clip
            .start_frame
            .checked_add(revision_clip.duration())
            .ok_or_else(|| {
                document_mismatch(
                    logical_path,
                    "revision_clip_overflow",
                    "项目片段时间线终点溢出",
                    json!({"clip_index": clip_index}),
                )
            })?;
        if doc_clip.clip_uuid != revision_clip.id
            || doc_clip.asset_id != revision_clip.asset_id
            || doc_clip.source_in_frame != revision_clip.in_frame
            || doc_clip.source_out_frame != revision_clip.out_frame
            || doc_clip.speed != revision_clip.speed
            || doc_clip.timeline_start_frame != revision_clip.start_frame
            || doc_clip.timeline_end_frame != revision_timeline_end
        {
            return Err(document_mismatch(
                logical_path,
                "document_clip_revision_mismatch",
                "文稿片段实例/范围与项目版本真实片段不一致",
                json!({
                    "clip_index": clip_index,
                    "document_clip_uuid": doc_clip.clip_uuid,
                    "revision_clip_uuid": revision_clip.id,
                    "document_clip_id": doc_clip.clip_id,
                }),
            ));
        }
        if doc_clip.sentences.len() != snap_clip.sentences.len()
            || doc_clip.sentences.len() != time_clip.sentences.len()
        {
            return Err(document_mismatch(
                logical_path,
                "document_sentence_count_mismatch",
                "文稿句数与快照/时序不一致",
                json!({
                    "clip_id": doc_clip.clip_id,
                    "document_sentences": doc_clip.sentences.len(),
                    "snapshot_sentences": snap_clip.sentences.len(),
                    "timing_sentences": time_clip.sentences.len(),
                }),
            ));
        }
        for sentence_index in 0..doc_clip.sentences.len() {
            let doc_sentence = &doc_clip.sentences[sentence_index];
            let snap_sentence = &snap_clip.sentences[sentence_index];
            let time_sentence = &time_clip.sentences[sentence_index];
            if doc_sentence.sentence_id != snap_sentence.id
                || doc_sentence.sentence_id != time_sentence.id
                || doc_sentence.words.len() != snap_sentence.words.len()
                || doc_sentence.words.len() != time_sentence.words.len()
            {
                return Err(document_mismatch(
                    logical_path,
                    "document_sentence_id_or_count_mismatch",
                    "文稿句 ID/词数/顺序与快照/时序不一致",
                    json!({
                        "clip_id": doc_clip.clip_id,
                        "sentence_index": sentence_index,
                        "document_sentence_id": doc_sentence.sentence_id,
                        "snapshot_sentence_id": snap_sentence.id,
                        "timing_sentence_id": time_sentence.id,
                    }),
                ));
            }
            if doc_sentence.body_text.trim().is_empty()
                || doc_sentence.display_text.trim().is_empty()
                || doc_sentence.source_range.is_empty()
                || doc_sentence.timeline_range.is_empty()
            {
                return Err(document_mismatch(
                    logical_path,
                    "document_sentence_empty_field",
                    "文稿句正文/显示/范围为空",
                    json!({"clip_id": doc_clip.clip_id, "sentence_id": doc_sentence.sentence_id}),
                ));
            }
            for word_index in 0..doc_sentence.words.len() {
                let doc_word = &doc_sentence.words[word_index];
                let snap_word = &snap_sentence.words[word_index];
                let time_word = &time_sentence.words[word_index];
                let expected_source = SpeechFrameRange::new(
                    time_word.source_start_frame,
                    time_word.source_end_frame,
                );
                let expected_timeline = SpeechFrameRange::new(
                    time_word.timeline_start_frame,
                    time_word.timeline_end_frame,
                );
                if doc_word.word_id != snap_word.id
                    || doc_word.word_id != time_word.id
                    || doc_word.source_range != expected_source
                    || doc_word.timeline_range != expected_timeline
                {
                    return Err(document_mismatch(
                        logical_path,
                        "document_word_timing_mismatch",
                        "文稿词 ID/源范围/时间线范围与时序不一致",
                        json!({
                            "clip_id": doc_clip.clip_id,
                            "sentence_id": doc_sentence.sentence_id,
                            "word_index": word_index,
                            "document_word_id": doc_word.word_id,
                            "snapshot_word_id": snap_word.id,
                            "timing_word_id": time_word.id,
                            "document_source_range": doc_word.source_range,
                            "timing_source_range": expected_source,
                            "document_timeline_range": doc_word.timeline_range,
                            "timing_timeline_range": expected_timeline,
                        }),
                    ));
                }
                if doc_word.text.trim().is_empty() {
                    return Err(document_mismatch(
                        logical_path,
                        "document_word_empty_text",
                        "文稿词文本为空",
                        json!({"word_id": doc_word.word_id}),
                    ));
                }
                let clip_source_range = SpeechFrameRange::new(
                    time_clip.source_in_frame,
                    time_clip.source_out_frame,
                );
                let clip_timeline_range = SpeechFrameRange::new(
                    time_clip.timeline_start_frame,
                    time_clip.timeline_end_frame,
                );
                if doc_word.source_range.is_empty()
                    || !clip_source_range.contains_range(doc_word.source_range)
                    || doc_word.timeline_range.is_empty()
                    || !clip_timeline_range.contains_range(doc_word.timeline_range)
                {
                    return Err(document_mismatch(
                        logical_path,
                        "document_word_out_of_clip",
                        "文稿词范围超出片段范围",
                        json!({"clip_id": doc_clip.clip_id, "word_id": doc_word.word_id}),
                    ));
                }
                let margin_before = doc_word.source_range.start_frame - time_clip.source_in_frame;
                let margin_after = time_clip.source_out_frame - doc_word.source_range.end_frame;
                let exact = roundtrip_exact_with_timing_clip(
                    time_clip,
                    doc_word.source_range.start_frame,
                    doc_word.timeline_range.start_frame,
                ) && roundtrip_exact_with_timing_clip(
                    time_clip,
                    doc_word.source_range.end_frame,
                    doc_word.timeline_range.end_frame,
                );
                let mut expected_reasons = Vec::new();
                if margin_before == 0 || margin_after == 0 {
                    expected_reasons.push(SpeechIndexDegradationReason::NoSourceMargin);
                }
                if !exact {
                    expected_reasons.push(SpeechIndexDegradationReason::NonIntegralBoundary);
                }
                dedup_reasons(&mut expected_reasons);
                let expected_safe = expected_reasons.is_empty()
                    && exact
                    && margin_before > 0
                    && margin_after > 0;
                if doc_word.source_margin_before_frames != margin_before
                    || doc_word.source_margin_after_frames != margin_after
                    || doc_word.roundtrip_exact != exact
                    || doc_word.degradation_reasons != expected_reasons
                    || doc_word.degraded != !expected_reasons.is_empty()
                    || doc_word.safe_to_edit != expected_safe
                {
                    return Err(document_mismatch(
                        logical_path,
                        "document_word_derived_flags_mismatch",
                        "文稿词余量/往返/降级/安全标记与几何不一致",
                        json!({
                            "clip_id": doc_clip.clip_id,
                            "word_id": doc_word.word_id,
                            "margin_before": margin_before,
                            "margin_after": margin_after,
                            "exact": exact,
                        }),
                    ));
                }
            }
            let snap_word_empty = snap_sentence.words.is_empty();
            let time_word_empty = time_sentence.words.is_empty();
            if doc_sentence.degraded {
                if !doc_sentence.words.is_empty()
                    || !snap_word_empty
                    || !time_word_empty
                    || doc_sentence.degradation_reasons.is_empty()
                {
                    return Err(document_mismatch(
                        logical_path,
                        "document_degraded_sentence_mismatch",
                        "降级句不得携带词 ID 且必须说明原因",
                        json!({"clip_id": doc_clip.clip_id, "sentence_id": doc_sentence.sentence_id}),
                    ));
                }
                if !sentence_reasons_are_canonical(&doc_sentence.degradation_reasons) {
                    return Err(document_mismatch(
                        logical_path,
                        "document_sentence_reason_set_invalid",
                        "句级降级原因必须合法、无重复且按规范顺序排序",
                        json!({
                            "clip_id": doc_clip.clip_id,
                            "sentence_id": doc_sentence.sentence_id,
                            "degradation_reasons": doc_sentence.degradation_reasons,
                        }),
                    ));
                }
                validate_degraded_sentence_reason_semantics(
                    &doc_sentence.degradation_reasons,
                    doc_sentence.source_range,
                    doc_sentence.timeline_range,
                    time_clip,
                    revision_clip,
                    &doc_clip.clip_id,
                    &doc_sentence.sentence_id,
                    logical_path,
                )?;
                let clip_source_range = SpeechFrameRange::new(
                    time_clip.source_in_frame,
                    time_clip.source_out_frame,
                );
                let clip_timeline_range = SpeechFrameRange::new(
                    time_clip.timeline_start_frame,
                    time_clip.timeline_end_frame,
                );
                if doc_sentence.source_range.is_empty()
                    || !clip_source_range.contains_range(doc_sentence.source_range)
                    || doc_sentence.timeline_range.is_empty()
                    || !clip_timeline_range.contains_range(doc_sentence.timeline_range)
                    || map_source_range_to_timeline_range(
                        doc_sentence.source_range,
                        time_clip.source_in_frame,
                        time_clip.timeline_start_frame,
                        time_clip.timeline_end_frame,
                        time_clip.speed,
                    ) != Some(doc_sentence.timeline_range)
                {
                    return Err(document_mismatch(
                        logical_path,
                        "document_degraded_sentence_range_mismatch",
                        "降级句源/时间线范围未裁剪到片段或与速度映射不一致",
                        json!({
                            "clip_id": doc_clip.clip_id,
                            "sentence_id": doc_sentence.sentence_id,
                            "source_range": doc_sentence.source_range,
                            "timeline_range": doc_sentence.timeline_range,
                            "clip_source_range": clip_source_range,
                            "clip_timeline_range": clip_timeline_range,
                        }),
                    ));
                }
            } else {
                if !doc_sentence.degradation_reasons.is_empty()
                    || doc_sentence.words.is_empty()
                    || snap_word_empty
                    || time_word_empty
                {
                    return Err(document_mismatch(
                        logical_path,
                        "document_sentence_degraded_flag_mismatch",
                        "非降级句必须有词且无降级原因",
                        json!({"clip_id": doc_clip.clip_id, "sentence_id": doc_sentence.sentence_id}),
                    ));
                }
                if sentence_overlaps_clip_transition(revision_clip, time_clip, doc_sentence.timeline_range) {
                    return Err(document_mismatch(
                        logical_path,
                        "document_sentence_reason_semantically_invalid",
                        "与项目片段实际转场重叠的句必须降级并标明 TransitionOverlap",
                        json!({
                            "clip_id": doc_clip.clip_id,
                            "sentence_id": doc_sentence.sentence_id,
                            "timeline_range": doc_sentence.timeline_range,
                            "clip_transition": revision_clip.transition_in,
                        }),
                    ));
                }
                let expected_sentence_source = SpeechFrameRange::new(
                    doc_sentence.words.first().expect("nonempty").source_range.start_frame,
                    doc_sentence.words.last().expect("nonempty").source_range.end_frame,
                );
                let expected_sentence_timeline = SpeechFrameRange::new(
                    doc_sentence.words.first().expect("nonempty").timeline_range.start_frame,
                    doc_sentence.words.last().expect("nonempty").timeline_range.end_frame,
                );
                if doc_sentence.source_range != expected_sentence_source
                    || doc_sentence.timeline_range != expected_sentence_timeline
                {
                    return Err(document_mismatch(
                        logical_path,
                        "document_sentence_range_mismatch",
                        "文稿句范围与首尾词/时序不一致",
                        json!({
                            "clip_id": doc_clip.clip_id,
                            "sentence_id": doc_sentence.sentence_id,
                            "document_source_range": doc_sentence.source_range,
                            "expected_source_range": expected_sentence_source,
                            "document_timeline_range": doc_sentence.timeline_range,
                            "expected_timeline_range": expected_sentence_timeline,
                        }),
                    ));
                }
            }
        }
    }

    // Validate gap references and that every gap range is clipped/mapped within
    // its clip instance (no out-of-clip time leaks).
    for (gap_index, gap) in document.gaps.iter().enumerate() {
        let Some(doc_clip) = document.clips.iter().find(|clip| clip.clip_id == gap.clip_id) else {
            return Err(document_mismatch(
                logical_path,
                "document_gap_unknown_clip",
                "文稿缺口引用未知片段",
                json!({"gap_index": gap_index, "gap_id": gap.gap_id, "clip_id": gap.clip_id}),
            ));
        };
        let time_clip = timing
            .clips
            .iter()
            .find(|clip| clip.id == gap.clip_id)
            .ok_or_else(|| {
                document_mismatch(
                    logical_path,
                    "document_gap_unknown_clip",
                    "文稿缺口引用未知时序片段",
                    json!({"gap_index": gap_index, "clip_id": gap.clip_id}),
                )
            })?;
        if let Some(sentence_id) = gap.sentence_id.as_deref() {
            let Some(doc_sentence) = doc_clip
                .sentences
                .iter()
                .find(|sentence| sentence.sentence_id == sentence_id)
            else {
                return Err(document_mismatch(
                    logical_path,
                    "document_gap_unknown_sentence",
                    "文稿缺口引用未知句",
                    json!({"gap_index": gap_index, "sentence_id": sentence_id}),
                ));
            };
            if let Some(word_id) = gap.word_id.as_deref() {
                let Some(doc_word) = doc_sentence
                    .words
                    .iter()
                    .find(|word| word.word_id == word_id)
                else {
                    return Err(document_mismatch(
                        logical_path,
                        "document_gap_unknown_word",
                        "文稿缺口引用未知词",
                        json!({"gap_index": gap_index, "word_id": word_id}),
                    ));
                };
                if gap.source_range.is_some_and(|range| range != doc_word.source_range)
                    || gap.timeline_range.is_some_and(|range| range != doc_word.timeline_range)
                {
                    return Err(document_mismatch(
                        logical_path,
                        "document_gap_word_range_mismatch",
                        "词级缺口范围与词文稿范围不一致",
                        json!({"gap_index": gap_index, "word_id": word_id}),
                    ));
                }
            } else if gap.source_range.is_some_and(|range| range != doc_sentence.source_range)
                || gap.timeline_range.is_some_and(|range| range != doc_sentence.timeline_range)
            {
                return Err(document_mismatch(
                    logical_path,
                    "document_gap_sentence_range_mismatch",
                    "句级缺口范围与句文稿范围不一致",
                    json!({"gap_index": gap_index, "sentence_id": sentence_id}),
                ));
            }
        } else if gap.word_id.is_some() {
            return Err(document_mismatch(
                logical_path,
                "document_gap_word_without_sentence",
                "词级缺口缺少句引用",
                json!({"gap_index": gap_index}),
            ));
        }
        let clip_source_range =
            SpeechFrameRange::new(time_clip.source_in_frame, time_clip.source_out_frame);
        let clip_timeline_range = SpeechFrameRange::new(
            time_clip.timeline_start_frame,
            time_clip.timeline_end_frame,
        );
        match (gap.source_range, gap.timeline_range) {
            (Some(source), Some(timeline)) => {
                if source.is_empty()
                    || !clip_source_range.contains_range(source)
                    || timeline.is_empty()
                    || !clip_timeline_range.contains_range(timeline)
                    || map_source_range_to_timeline_range(
                        source,
                        time_clip.source_in_frame,
                        time_clip.timeline_start_frame,
                        time_clip.timeline_end_frame,
                        time_clip.speed,
                    ) != Some(timeline)
                {
                    return Err(document_mismatch(
                        logical_path,
                        "document_gap_range_mismatch",
                        "文稿缺口范围未裁剪到片段或与速度映射不一致",
                        json!({
                            "gap_index": gap_index,
                            "gap_id": gap.gap_id,
                            "source_range": source,
                            "timeline_range": timeline,
                        }),
                    ));
                }
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(document_mismatch(
                    logical_path,
                    "document_gap_partial_range",
                    "文稿缺口只提供了单边范围",
                    json!({"gap_index": gap_index, "gap_id": gap.gap_id}),
                ));
            }
            (None, None) => {}
        }
    }
    let expected_gaps = derive_expected_gaps_from_document(document);
    if document.gaps != expected_gaps {
        return Err(document_mismatch(
            logical_path,
            "document_gap_set_mismatch",
            "文稿缺口集合与降级标记推导结果不一致",
            json!({
                "expected_gap_count": expected_gaps.len(),
                "actual_gap_count": document.gaps.len(),
                "expected_gaps": expected_gaps,
                "actual_gaps": document.gaps,
            }),
        ));
    }
    Ok(())
}

fn validate_document_against_record(
    project: &Project,
    record: &SpeechIndexRecord,
    document: &SpeechIndexDocument,
) -> Result<(), SpeechApplicationError> {
    let logical_path = document_logical_path(&record.snapshot_id);
    let Some(binding) = record.binding.as_ref() else {
        return Err(super::corrupt_record(
            &logical_path,
            "speech_index_document",
            "index_not_bound",
            json!({"snapshot_id": record.snapshot_id}),
        ));
    };
    validate_document_against_geometry(
        document,
        &record.snapshot,
        &record.timing,
        &record.asset_map,
        binding,
        Some(project),
        &logical_path,
    )
}

fn load_document_bytes_from_dir(
    workspace_dir: &Path,
    snapshot_id: &str,
) -> Result<Option<SpeechIndexDocument>, SpeechApplicationError> {
    let logical_path = document_logical_path(snapshot_id);
    let mut current = workspace_dir.to_path_buf();
    for component in ["speech", "documents"] {
        let next = current.join(component);
        let component_logical = if component == "speech" {
            "speech".to_owned()
        } else {
            "speech/documents".to_owned()
        };
        match fs::symlink_metadata(&next) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(sidecar_storage_error(
                    "检查索引文稿目录",
                    &component_logical,
                    "io_read_failed",
                    format!("检查 {component_logical} 失败：{error}"),
                    json!({"io_kind": format!("{:?}", error.kind())}),
                    false,
                ));
            }
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() => {
                return Err(super::corrupt_record(
                    &component_logical,
                    "speech_index_document",
                    "not_directory",
                    json!({}),
                ));
            }
            Ok(_) => current = next,
        }
    }
    let path = current.join(document_filename(snapshot_id));
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(sidecar_storage_error(
            "检查索引文稿",
            &logical_path,
            "io_read_failed",
            format!("检查 {logical_path} 失败：{error}"),
            json!({"io_kind": format!("{:?}", error.kind())}),
            false,
        )),
        Ok(metadata) if !metadata.file_type().is_file() => Err(super::corrupt_record(
            &logical_path,
            "speech_index_document",
            "not_regular_file",
            json!({}),
        )),
        Ok(_) => {
            let bytes = fs::read(&path).map_err(|error| {
                sidecar_storage_error(
                    "读取索引文稿",
                    &logical_path,
                    "io_read_failed",
                    format!("读取 {logical_path} 失败：{error}"),
                    json!({"io_kind": format!("{:?}", error.kind())}),
                    false,
                )
            })?;
            let value = strict_json_value(&bytes, &logical_path, "speech_index_document")?;
            let document: SpeechIndexDocument = serde_json::from_value(value).map_err(|error| {
                super::corrupt_record(
                    &logical_path,
                    "speech_index_document",
                    "invalid_structure",
                    json!({"detail": error.to_string()}),
                )
            })?;
            validate_document_self(&document, &logical_path)?;
            Ok(Some(document))
        }
    }
}

// ---------------------------------------------------------------------------
// Paginated read
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SpeechIndexPageRequest {
    pub offset: usize,
    pub limit: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_id: Option<String>,
}

impl Default for SpeechIndexPageRequest {
    fn default() -> Self {
        Self {
            offset: 0,
            limit: DEFAULT_SPEECH_INDEX_PAGE_LIMIT,
            clip_id: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechIndexWordPage {
    pub word_id: String,
    pub text: String,
    pub source_range: SpeechFrameRange,
    pub timeline_range: SpeechFrameRange,
    pub roundtrip_exact: bool,
    pub source_margin_before_frames: i64,
    pub source_margin_after_frames: i64,
    pub degraded: bool,
    pub degradation_reasons: Vec<SpeechIndexDegradationReason>,
    pub safe_to_edit: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechIndexSentencePage {
    pub ordinal: usize,
    pub clip_id: String,
    pub clip_uuid: Uuid,
    pub source_id: String,
    pub asset_id: Uuid,
    pub sentence_id: String,
    pub body_text: String,
    pub display_text: String,
    pub display_text_source: SpeechIndexDisplayTextSource,
    pub display_excerpt: String,
    pub source_range: SpeechFrameRange,
    pub timeline_range: SpeechFrameRange,
    pub word_count: usize,
    pub first_word_id: Option<String>,
    pub last_word_id: Option<String>,
    pub degraded: bool,
    pub degradation_reasons: Vec<SpeechIndexDegradationReason>,
    pub words: Vec<SpeechIndexWordPage>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechIndexPage {
    pub snapshot_id: String,
    pub project_id: Uuid,
    pub revision_id: String,
    pub resolved_revision_id: Uuid,
    pub binding_fingerprint: String,
    pub offset: usize,
    pub limit: usize,
    pub total_sentences: usize,
    pub next_offset: Option<usize>,
    pub total_words: usize,
    pub total_gaps: usize,
    pub sentences: Vec<SpeechIndexSentencePage>,
    pub gaps: Vec<SpeechIndexGap>,
}

fn excerpt(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    if max_chars <= 1 {
        return "…".to_owned();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// Read a bounded page of sentences/words with short IDs, saved body text and
/// display text separated, plus gaps relevant to the requested sentences.
pub fn read_speech_index_page(
    workspace: &Workspace,
    snapshot_id: &str,
    request: &SpeechIndexPageRequest,
) -> Result<SpeechIndexPage, SpeechApplicationError> {
    if request.limit == 0 || request.limit > MAX_SPEECH_INDEX_PAGE_LIMIT {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "limit",
            format!(
                "分页 limit 必须在 1..={} 之间",
                MAX_SPEECH_INDEX_PAGE_LIMIT
            ),
        )
        .with_context(json!({
            "reason": "invalid_page_limit",
            "limit": request.limit,
            "max": MAX_SPEECH_INDEX_PAGE_LIMIT,
        })));
    }
    let document = load_speech_index_document(workspace, snapshot_id)?;
    if let Some(filter) = request.clip_id.as_deref()
        && !document.clips.iter().any(|clip| clip.clip_id == filter)
    {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "clip_id",
            format!("索引中不存在片段实例 {filter}"),
        )
        .with_context(json!({"reason": "unknown_clip_filter", "clip_id": filter})));
    }

    let mut entries: Vec<(
        usize,
        &SpeechIndexClipDocument,
        &SpeechIndexSentenceDocument,
    )> = Vec::new();
    for clip in &document.clips {
        if request.clip_id.as_deref().is_some_and(|filter| filter != clip.clip_id) {
            continue;
        }
        for sentence in &clip.sentences {
            entries.push((entries.len(), clip, sentence));
        }
    }
    let total_sentences = entries.len();
    let total_words: usize = entries
        .iter()
        .map(|(_, _, sentence)| sentence.words.len())
        .sum();
    let start = request.offset.min(total_sentences);
    let end = start.saturating_add(request.limit).min(total_sentences);
    let page_entries = &entries[start..end];

    let mut sentences = Vec::with_capacity(page_entries.len());
    let mut page_sentence_ids: BTreeSet<String> = BTreeSet::new();
    let mut page_clip_ids: BTreeSet<String> = BTreeSet::new();
    for (ordinal, clip, sentence) in page_entries {
        page_sentence_ids.insert(sentence.sentence_id.clone());
        page_clip_ids.insert(clip.clip_id.clone());
        let words = sentence
            .words
            .iter()
            .map(|word| SpeechIndexWordPage {
                word_id: word.word_id.clone(),
                text: word.text.clone(),
                source_range: word.source_range,
                timeline_range: word.timeline_range,
                roundtrip_exact: word.roundtrip_exact,
                source_margin_before_frames: word.source_margin_before_frames,
                source_margin_after_frames: word.source_margin_after_frames,
                degraded: word.degraded,
                degradation_reasons: word.degradation_reasons.clone(),
                safe_to_edit: word.safe_to_edit,
            })
            .collect::<Vec<_>>();
        sentences.push(SpeechIndexSentencePage {
            ordinal: *ordinal,
            clip_id: clip.clip_id.clone(),
            clip_uuid: clip.clip_uuid,
            source_id: clip.source_id.clone(),
            asset_id: clip.asset_id,
            sentence_id: sentence.sentence_id.clone(),
            body_text: sentence.body_text.clone(),
            display_text: sentence.display_text.clone(),
            display_text_source: sentence.display_text_source,
            display_excerpt: excerpt(&sentence.display_text, SPEECH_INDEX_DISPLAY_EXCERPT_CHARS),
            source_range: sentence.source_range,
            timeline_range: sentence.timeline_range,
            word_count: sentence.words.len(),
            first_word_id: sentence.words.first().map(|word| word.word_id.clone()),
            last_word_id: sentence.words.last().map(|word| word.word_id.clone()),
            degraded: sentence.degraded,
            degradation_reasons: sentence.degradation_reasons.clone(),
            words,
        });
    }
    let gaps = document
        .gaps
        .iter()
        .filter(|gap| {
            page_clip_ids.contains(&gap.clip_id)
                && gap
                    .sentence_id
                    .as_ref()
                    .is_none_or(|id| page_sentence_ids.contains(id))
        })
        .cloned()
        .collect();
    let next_offset = (end < total_sentences).then_some(end);
    Ok(SpeechIndexPage {
        snapshot_id: document.snapshot_id,
        project_id: document.project_id,
        revision_id: document.revision_id,
        resolved_revision_id: document.resolved_revision_id,
        binding_fingerprint: document.binding_fingerprint,
        offset: start,
        limit: request.limit,
        total_sentences,
        next_offset,
        total_words,
        total_gaps: document.gaps.len(),
        sentences,
        gaps,
    })
}

// ---------------------------------------------------------------------------
// Safe word ranges reserved for C04
// ---------------------------------------------------------------------------

/// Return all words with an exact, non-degraded, positive-margin safe window.
pub fn speech_index_safe_word_windows(
    document: &SpeechIndexDocument,
) -> Vec<SpeechIndexSafeWindow> {
    let mut out = Vec::new();
    for clip in &document.clips {
        for sentence in &clip.sentences {
            if sentence.degraded {
                continue;
            }
            for word in &sentence.words {
                if !word.safe_to_edit || word.degraded {
                    continue;
                }
                out.push(SpeechIndexSafeWindow {
                    clip_id: clip.clip_id.clone(),
                    source_id: clip.source_id.clone(),
                    asset_id: clip.asset_id,
                    first_word_id: word.word_id.clone(),
                    last_word_id: word.word_id.clone(),
                    source_range: word.source_range,
                    timeline_range: word.timeline_range,
                    speed: clip.speed,
                    source_margin_before_frames: word.source_margin_before_frames,
                    source_margin_after_frames: word.source_margin_after_frames,
                });
            }
        }
    }
    out
}

/// Compute a safe range for a contiguous same-sentence word range. Returns
/// `None` if any word is degraded/missing, spans clips or sentences, has zero
/// source margin, or fails exact roundtrip at speed.
pub fn speech_index_safe_window_for_word_range(
    document: &SpeechIndexDocument,
    clip_id: &str,
    first_word_id: &str,
    last_word_id: &str,
) -> Option<SpeechIndexSafeWindow> {
    let clip = document.clips.iter().find(|clip| clip.clip_id == clip_id)?;
    for sentence in &clip.sentences {
        if sentence.degraded {
            continue;
        }
        let Some(first_index) = sentence
            .words
            .iter()
            .position(|word| word.word_id == first_word_id)
        else {
            continue;
        };
        let Some(last_index) = sentence
            .words
            .iter()
            .position(|word| word.word_id == last_word_id)
        else {
            continue;
        };
        if first_index > last_index {
            return None;
        }
        let slice = &sentence.words[first_index..=last_index];
        if slice
            .iter()
            .any(|word| word.degraded || !word.safe_to_edit || !word.roundtrip_exact)
        {
            return None;
        }
        let first = slice.first()?;
        let last = slice.last()?;
        let source_range = SpeechFrameRange::new(
            first.source_range.start_frame,
            last.source_range.end_frame,
        );
        let timeline_range = SpeechFrameRange::new(
            first.timeline_range.start_frame,
            last.timeline_range.end_frame,
        );
        if source_range.is_empty() || timeline_range.is_empty() {
            return None;
        }
        return Some(SpeechIndexSafeWindow {
            clip_id: clip.clip_id.clone(),
            source_id: clip.source_id.clone(),
            asset_id: clip.asset_id,
            first_word_id: first.word_id.clone(),
            last_word_id: last.word_id.clone(),
            source_range,
            timeline_range,
            speed: clip.speed,
            source_margin_before_frames: first.source_margin_before_frames,
            source_margin_after_frames: last.source_margin_after_frames,
        });
    }
    None
}

// ---------------------------------------------------------------------------
// Seam recovery candidates (C04 reserved)
// ---------------------------------------------------------------------------

/// Collect restore candidates strictly from a verified committed speech revision
/// record and the actual left/right clip instances of `revision_id`.
pub fn collect_restore_candidates(
    workspace: &Workspace,
    project: &Project,
    revision_id: Uuid,
) -> Result<SpeechRestoreCandidateSet, SpeechApplicationError> {
    let revision = project.revision(revision_id).map_err(|_| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::RevisionNotFound,
            "revision_id",
            format!("找不到版本 {revision_id}"),
        )
        .with_context(json!({
            "reason": "revision_not_found",
            "revision_id": revision_id,
            "stage": "restore_candidates",
        }))
    })?;
    // Walk this revision and its verifiable committed ancestors. A historical
    // seam remains a candidate only if its exact left/right clip instances are
    // still adjacent in the current revision.
    let mut chain: Vec<Uuid> = Vec::new();
    let mut seen: HashSet<Uuid> = HashSet::new();
    let mut cursor = Some(revision_id);
    while let Some(id) = cursor {
        if !seen.insert(id) {
            return Err(binding_corrupt(
                &super::speech_revision_logical_path(revision_id),
                "restore_candidate_revision_cycle",
                "版本父链存在环，无法验证已提交接缝记录",
                json!({"revision_id": revision_id, "repeated_revision_id": id}),
            ));
        }
        let rev = project.revision(id).map_err(|_| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::RevisionNotFound,
                "revision_id",
                format!("版本父链缺少版本 {id}"),
            )
            .with_context(json!({
                "reason": "revision_chain_missing",
                "revision_id": id,
                "requested_revision_id": revision_id,
                "stage": "restore_candidates",
            }))
        })?;
        chain.push(id);
        cursor = rev.parent;
    }
    let mut records = Vec::new();
    for ancestor_id in chain {
        if let Some(record) = super::load_revision_speech_records(workspace, ancestor_id)? {
            if record.project_id != project.id || record.revision_id != ancestor_id {
                return Err(binding_corrupt(
                    &super::speech_revision_logical_path(ancestor_id),
                    "restore_candidate_record_mismatch",
                    "已提交口播记录与当前项目/版本不一致",
                    json!({
                        "record_project_id": record.project_id,
                        "project_id": project.id,
                        "record_revision_id": record.revision_id,
                        "revision_id": ancestor_id,
                    }),
                ));
            }
            records.push(record);
        }
    }
    if records.is_empty() {
        return Ok(SpeechRestoreCandidateSet {
            project_id: project.id,
            revision_id,
            committed_record_verified: false,
            candidates: Vec::new(),
        });
    }
    let mut candidates = Vec::new();
    let mut join_counter = 0usize;
    let mut seen_seams: HashSet<(String, i64, i64, Uuid, Uuid)> = HashSet::new();
    for record in &records {
        for seam in &record.seam_records {
            if seam.reason != SpeechSeamReason::RemoveWords || seam.left_source != seam.right_source {
                continue;
            }
            let Some(asset_id) = record
                .asset_map
                .get(&seam.left_source)
                .copied()
                .or_else(|| seam.left_source.parse::<Uuid>().ok())
            else {
                continue;
            };
            let mut matches: Vec<(usize, &project::Clip, &project::Clip)> = Vec::new();
            for (index, pair) in revision.clips.windows(2).enumerate() {
                let (left, right) = (&pair[0], &pair[1]);
                let Some(left_end) = left.start_frame.checked_add(left.duration()) else {
                    continue;
                };
                if left_end == right.start_frame
                    && left.asset_id == asset_id
                    && right.asset_id == asset_id
                    && left.out_frame == seam.removed_source_range.start_frame
                    && right.in_frame == seam.removed_source_range.end_frame
                    && left.out_frame < right.in_frame
                    && left.id != right.id
                {
                    matches.push((index, left, right));
                }
            }
            if matches.len() != 1 {
                // Zero matches: seam no longer exists; multiple: ambiguous
                // instance identity must not be guessed.
                continue;
            }
            let (left_index, left_clip, right_clip) = matches[0];
            let gap_source = SpeechFrameRange::new(left_clip.out_frame, right_clip.in_frame);
            let seam_key = (
                seam.left_source.clone(),
                gap_source.start_frame,
                gap_source.end_frame,
                left_clip.id,
                right_clip.id,
            );
            if !seen_seams.insert(seam_key) {
                continue;
            }
            let recoverable = seam.recoverable_source_range;
            if recoverable.is_empty()
                || recoverable.start_frame > gap_source.start_frame
                || recoverable.end_frame < gap_source.end_frame
            {
                continue;
            }
            let speed = if left_clip.speed.is_finite()
                && (MIN_SPEED..=MAX_SPEED).contains(&left_clip.speed)
            {
                left_clip.speed
            } else {
                1.0
            };
            let mut degraded_reasons = Vec::new();
            // Seams recorded from remove_words contain deleted speech and must
            // never be treated as a pure pause restore.
            degraded_reasons.push(SpeechIndexDegradationReason::GapContainsRemovedWords);
            let breath_available = false;
            if left_clip.transition_in.is_some() || right_clip.transition_in.is_some() {
                degraded_reasons.push(SpeechIndexDegradationReason::TransitionOverlap);
            }
            let left_margin = left_clip.source_frames();
            let right_margin = right_clip.source_frames();
            if left_margin <= 0 || right_margin <= 0 {
                degraded_reasons.push(SpeechIndexDegradationReason::NoSourceMargin);
            }
            dedup_reasons(&mut degraded_reasons);
            join_counter += 1;
            let join_id = format!("j{join_counter}");
            let mut candidate = SpeechRestoreCandidate {
                join_id,
                source_id: seam.left_source.clone(),
                asset_id,
                committed_request_id: record.request_id.clone(),
                committed_revision_id: record.revision_id,
                committed_revision_checksum: record.checksum.clone(),
                left_clip_id: format!("c{}", left_index + 1),
                left_clip_uuid: left_clip.id,
                right_clip_id: format!("c{}", left_index + 2),
                right_clip_uuid: right_clip.id,
                left_clip_source_range: SpeechFrameRange::new(left_clip.in_frame, left_clip.out_frame),
                right_clip_source_range: SpeechFrameRange::new(right_clip.in_frame, right_clip.out_frame),
                left_source_frame: gap_source.start_frame,
                right_source_frame: gap_source.end_frame,
                timeline_frame: right_clip.start_frame,
                recoverable_source_range: recoverable,
                gap_source_range: gap_source,
                breath_available,
                speed,
                safe_range: None,
                degraded_reasons,
            };
            candidate.safe_range = compute_restore_safe_range(&candidate);
            candidates.push(candidate);
        }
    }
    Ok(SpeechRestoreCandidateSet {
        project_id: project.id,
        revision_id,
        committed_record_verified: true,
        candidates,
    })
}

/// Filtered safe-range computation reserved for C04 pause candidates. A range
/// is safe only when the gap is breath-available (no removed words), positive,
/// recoverable, on the same asset/source, transition-free, has positive content
/// margins on both sides, and roundtrips exactly at restore speed.
pub fn compute_restore_safe_range(
    candidate: &SpeechRestoreCandidate,
) -> Option<SpeechRestoreSafeRange> {
    if !candidate.breath_available
        || candidate.degraded_reasons.contains(&SpeechIndexDegradationReason::GapContainsRemovedWords)
        || candidate.degraded_reasons.contains(&SpeechIndexDegradationReason::TransitionOverlap)
        || candidate.degraded_reasons.contains(&SpeechIndexDegradationReason::NoSourceMargin)
    {
        return None;
    }
    if candidate.gap_source_range.is_empty()
        || candidate.recoverable_source_range.start_frame > candidate.gap_source_range.start_frame
        || candidate.recoverable_source_range.end_frame < candidate.gap_source_range.end_frame
        || !candidate.speed.is_finite()
        || !(MIN_SPEED..=MAX_SPEED).contains(&candidate.speed)
    {
        return None;
    }
    let left_margin = candidate.left_clip_source_range.checked_len()?;
    let right_margin = candidate.right_clip_source_range.checked_len()?;
    if left_margin <= 0 || right_margin <= 0 {
        return None;
    }
    let gap_len = candidate.gap_source_range.checked_len()?;
    if gap_len <= 0 {
        return None;
    }
    let timeline_len = checked_timeline_offset_for_source(gap_len, candidate.speed)?;
    if timeline_len <= 0 {
        return None;
    }
    let back = checked_source_offset_for_timeline(timeline_len, candidate.speed)?;
    if back != gap_len {
        return None;
    }
    let timeline_start = candidate.timeline_frame;
    let timeline_end = timeline_start.checked_add(timeline_len)?;
    Some(SpeechRestoreSafeRange {
        source_range: candidate.gap_source_range,
        timeline_range: SpeechFrameRange::new(timeline_start, timeline_end),
        speed: candidate.speed,
        left_margin_frames: left_margin,
        right_margin_frames: right_margin,
    })
}

// ---------------------------------------------------------------------------
// Freshness validation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechIndexFreshnessState {
    Fresh,
    LegacyUnbound,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechIndexFreshness {
    pub snapshot_id: String,
    pub project_id: Uuid,
    pub resolved_revision_id: Uuid,
    pub state: SpeechIndexFreshnessState,
    pub fresh: bool,
    pub checked_transcripts: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_fingerprint: Option<String>,
}

struct FreshnessIssue {
    reason: &'static str,
    message: String,
    details: Value,
}

fn stale_snapshot_error(
    path: impl Into<String>,
    issue: FreshnessIssue,
    extra: Value,
) -> SpeechApplicationError {
    SpeechApplicationError::new(
        SpeechApplicationErrorCode::StaleSnapshot,
        path,
        issue.message,
    )
    .with_context({
        let mut object = serde_json::Map::new();
        object.insert("reason".into(), json!(issue.reason));
        object.insert("stage".into(), json!("freshness"));
        if let Value::Object(issue_details) = issue.details {
            for (key, value) in issue_details {
                object.insert(key, value);
            }
        }
        if let Value::Object(extra) = extra {
            for (key, value) in extra {
                object.insert(key, value);
            }
        }
        Value::Object(object)
    })
}

fn asset_source_path(workspace_dir: &Path, asset: &Asset) -> PathBuf {
    if let Some(ext_path) = &asset.external_path
        && ext_path.is_file()
    {
        return ext_path.clone();
    }
    workspace_dir
        .join("media")
        .join(format!("{}.{}", asset.id, asset.extension))
}

fn asset_transcript_cache_path(workspace_dir: &Path, asset_id: Uuid) -> PathBuf {
    workspace_dir
        .join("media")
        .join(format!("{asset_id}.transcript.json"))
}

#[derive(Serialize)]
struct CacheRecordChecksumView<'a> {
    schema_version: u32,
    complete: bool,
    created_unix_ms: u64,
    key: &'a TranscriptCacheKey,
    transcript: &'a Transcript,
}

fn hash_file_streaming(path: &Path) -> Result<(String, u64), FreshnessIssue> {
    let mut file = fs::File::open(path).map_err(|error| FreshnessIssue {
        reason: "source_missing",
        message: format!("无法读取素材源文件：{error}"),
        details: json!({"io_kind": format!("{:?}", error.kind())}),
    })?;
    let metadata = file.metadata().map_err(|error| FreshnessIssue {
        reason: "source_missing",
        message: format!("无法读取素材源文件元数据：{error}"),
        details: json!({"io_kind": format!("{:?}", error.kind())}),
    })?;
    if !metadata.is_file() {
        return Err(FreshnessIssue {
            reason: "source_changed",
            message: "素材源路径不是普通文件".into(),
            details: json!({}),
        });
    }
    let mut hasher = StreamingSha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer).map_err(|error| FreshnessIssue {
            reason: "source_unreadable",
            message: format!("读取素材源文件失败：{error}"),
            details: json!({"io_kind": format!("{:?}", error.kind())}),
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total = total.checked_add(read as u64).ok_or_else(|| FreshnessIssue {
            reason: "source_changed",
            message: "素材源文件大小溢出".into(),
            details: json!({}),
        })?;
    }
    Ok((hex_lower(&hasher.finalize()), total))
}

fn validate_cache_sync(
    cache_path: &Path,
    expected_key: &TranscriptCacheKey,
) -> Result<Transcript, FreshnessIssue> {
    let metadata = match fs::metadata(cache_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(FreshnessIssue {
                reason: "cache_missing",
                message: "转写缓存不存在".into(),
                details: json!({"cache_code": "cache_missing"}),
            });
        }
        Err(error) => {
            return Err(FreshnessIssue {
                reason: "cache_io",
                message: format!("无法读取转写缓存元数据：{error}"),
                details: json!({"cache_code": "cache_io"}),
            });
        }
    };
    if !metadata.is_file() {
        return Err(FreshnessIssue {
            reason: "cache_corrupt",
            message: "转写缓存不是普通文件".into(),
            details: json!({"cache_code": "cache_corrupt"}),
        });
    }
    if metadata.len() > crate::transcribe::cache::MAX_TRANSCRIPT_CACHE_BYTES {
        return Err(FreshnessIssue {
            reason: "cache_corrupt",
            message: "转写缓存超过大小上限".into(),
            details: json!({"cache_code": "cache_corrupt"}),
        });
    }
    let bytes = fs::read(cache_path).map_err(|error| FreshnessIssue {
        reason: "cache_io",
        message: format!("读取转写缓存失败：{error}"),
        details: json!({"cache_code": "cache_io"}),
    })?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| FreshnessIssue {
        reason: "cache_corrupt",
        message: "转写缓存不是有效 JSON".into(),
        details: json!({"cache_code": "cache_corrupt"}),
    })?;
    if !value.is_object() {
        return Err(FreshnessIssue {
            reason: "cache_corrupt",
            message: "转写缓存记录类型无效".into(),
            details: json!({"cache_code": "cache_corrupt"}),
        });
    }
    let Some(schema_value) = value.get("schema_version") else {
        return Err(FreshnessIssue {
            reason: "legacy_cache_unverified",
            message: "旧转写缓存没有身份信息".into(),
            details: json!({"cache_code": "legacy_cache_unverified"}),
        });
    };
    let Some(schema_version) = schema_value.as_u64() else {
        return Err(FreshnessIssue {
            reason: "cache_corrupt",
            message: "转写缓存 schema_version 无效".into(),
            details: json!({"cache_code": "cache_corrupt"}),
        });
    };
    if schema_version != u64::from(TRANSCRIPT_CACHE_SCHEMA_VERSION) {
        return Err(FreshnessIssue {
            reason: "unsupported_cache_schema",
            message: format!("不支持的转写缓存版本 {schema_version}"),
            details: json!({
                "cache_code": "unsupported_cache_schema",
                "schema_version": schema_version,
            }),
        });
    }
    let record: TranscriptCacheRecord = serde_json::from_value(value).map_err(|_| FreshnessIssue {
        reason: "cache_corrupt",
        message: "转写缓存记录结构无效".into(),
        details: json!({"cache_code": "cache_corrupt"}),
    })?;
    if !record.complete {
        return Err(FreshnessIssue {
            reason: "cache_incomplete",
            message: "转写分析尚未完成".into(),
            details: json!({"cache_code": "cache_incomplete"}),
        });
    }
    let view = CacheRecordChecksumView {
        schema_version: record.schema_version,
        complete: record.complete,
        created_unix_ms: record.created_unix_ms,
        key: &record.key,
        transcript: &record.transcript,
    };
    let checksum_bytes = serde_json::to_vec(&view).map_err(|_| FreshnessIssue {
        reason: "cache_corrupt",
        message: "无法规范化转写缓存以校验".into(),
        details: json!({"cache_code": "cache_corrupt"}),
    })?;
    let recomputed = sha256_hex(&checksum_bytes);
    if recomputed != record.checksum {
        return Err(FreshnessIssue {
            reason: "cache_corrupt",
            message: "转写缓存校验和不一致".into(),
            details: json!({"cache_code": "cache_corrupt"}),
        });
    }
    if record.key.validate().is_err() {
        return Err(FreshnessIssue {
            reason: "invalid_cache_identity",
            message: "转写缓存身份无效".into(),
            details: json!({"cache_code": "invalid_cache_identity"}),
        });
    }
    if &record.key != expected_key {
        return Err(FreshnessIssue {
            reason: "cache_identity_mismatch",
            message: "转写缓存身份与索引绑定不一致".into(),
            details: json!({"cache_code": "cache_identity_mismatch"}),
        });
    }
    validate_transcript(expected_key, &record.transcript).map_err(|error| FreshnessIssue {
        reason: "cache_corrupt",
        message: error.message.clone(),
        details: json!({"cache_code": "cache_corrupt"}),
    })?;
    Ok(record.transcript)
}

/// Check snapshot freshness against the current project, source bytes, asset
/// metadata, transcript cache envelope/checksum/identity and transcript digest.
/// Does not run backend/config resolution; see
/// [`validate_speech_index_freshness_with_config`] for engine/config binding.
pub fn validate_speech_index_freshness(
    workspace: &Workspace,
    project: &Project,
    record: &SpeechIndexRecord,
) -> Result<SpeechIndexFreshness, SpeechApplicationError> {
    validate_freshness_with_dir(&workspace.dir, project, record)
}

/// Synchronous freshness check used inside T07's commit build closure. T07
/// replays skip the closure entirely, so historical requests still replay.
pub(crate) fn verify_speech_index_freshness_sync(
    workspace_dir: &Path,
    project: &Project,
    record: &SpeechIndexRecord,
) -> Result<(), SpeechApplicationError> {
    if record.binding.is_none() {
        return Ok(());
    }
    // Reuse the public check with a temporary workspace-shaped directory view.
    // The helper below only needs `workspace.dir`; construct it via a local
    // reference-free implementation to avoid a fake Workspace.
    validate_freshness_with_dir(workspace_dir, project, record).map(|_| ())
}

/// Reject bound-snapshot v1 edits that target degraded or unsafe words (for
/// example no-source-margin or non-integral-boundary words). Runs inside the
/// T07 commit build closure so invalid requests leave zero versions/writes.
/// Legacy unbound snapshots keep their prior compile-only behavior.
pub(crate) fn validate_bound_submission_edits(
    workspace_dir: &Path,
    project: &Project,
    record: &SpeechIndexRecord,
    request: &SpeechEditRequest,
) -> Result<(), SpeechApplicationError> {
    let Some(binding) = record.binding.as_ref() else {
        return Ok(());
    };
    let logical_path = document_logical_path(&record.snapshot_id);
    let document = load_document_bytes_from_dir(workspace_dir, &record.snapshot_id)?
        .ok_or_else(|| {
            super::corrupt_record(
                &logical_path,
                "speech_index_document",
                "missing_document",
                json!({"snapshot_id": record.snapshot_id}),
            )
        })?;
    validate_document_against_geometry(
        &document,
        &record.snapshot,
        &record.timing,
        &record.asset_map,
        binding,
        Some(project),
        &logical_path,
    )?;
    for (edit_index, edit) in request.edits.iter().enumerate() {
        if let SpeechEdit::RemoveWords {
            clip,
            first,
            last_inclusive,
        } = edit
        {
            let edit_path = format!("$.edits[{edit_index}]");
            let clip_doc = document
                .clips
                .iter()
                .find(|candidate| &candidate.clip_id == clip)
                .ok_or_else(|| {
                    super::corrupt_record(
                        &logical_path,
                        "speech_index_document",
                        "document_missing_clip",
                        json!({"clip": clip, "edit_index": edit_index}),
                    )
                })?;
            let mut found = false;
            let mut unsafe_words = Vec::new();
            for sentence in &clip_doc.sentences {
                let Some(first_pos) = sentence
                    .words
                    .iter()
                    .position(|word| &word.word_id == first)
                else {
                    continue;
                };
                let Some(last_pos) = sentence
                    .words
                    .iter()
                    .position(|word| &word.word_id == last_inclusive)
                else {
                    continue;
                };
                found = true;
                if first_pos > last_pos {
                    break;
                }
                for word in &sentence.words[first_pos..=last_pos] {
                    if word.degraded || !word.safe_to_edit {
                        unsafe_words.push(json!({
                            "word_id": word.word_id,
                            "source_range": word.source_range,
                            "timeline_range": word.timeline_range,
                            "degraded": word.degraded,
                            "safe_to_edit": word.safe_to_edit,
                            "degradation_reasons": word.degradation_reasons,
                        }));
                    }
                }
                break;
            }
            if !found {
                return Err(super::corrupt_record(
                    &logical_path,
                    "speech_index_document",
                    "document_missing_selected_words",
                    json!({
                        "clip": clip,
                        "first": first,
                        "last_inclusive": last_inclusive,
                        "edit_index": edit_index,
                    }),
                ));
            }
            if !unsafe_words.is_empty() {
                return Err(SpeechApplicationError::new(
                    SpeechApplicationErrorCode::InvalidTiming,
                    edit_path,
                    "绑定口播索引拒绝删除降级或无安全余量的词",
                )
                .with_context(json!({
                    "reason": "unsafe_word_window",
                    "stage": "bound_submission_validation",
                    "retryable": false,
                    "clip": clip,
                    "first": first,
                    "last_inclusive": last_inclusive,
                    "unsafe_words": unsafe_words,
                })));
            }
        }
    }
    Ok(())
}

fn validate_freshness_with_dir(
    workspace_dir: &Path,
    project: &Project,
    record: &SpeechIndexRecord,
) -> Result<SpeechIndexFreshness, SpeechApplicationError> {
    validate_binding_self(record, "speech_index")?;
    validate_binding_project(project, record, "speech_index")?;
    let Some(binding) = record.binding.as_ref() else {
        return Ok(SpeechIndexFreshness {
            snapshot_id: record.snapshot_id.clone(),
            project_id: project.id,
            resolved_revision_id: record.resolved_revision_id,
            state: SpeechIndexFreshnessState::LegacyUnbound,
            fresh: false,
            checked_transcripts: 0,
            binding_fingerprint: None,
        });
    };
    if project.id != binding.project_id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::ProjectMismatch,
            "snapshot.project_id",
            "索引绑定项目与当前项目不一致",
        )
        .with_context(json!({
            "reason": "project_mismatch",
            "stage": "freshness",
            "binding_project_id": binding.project_id,
            "project_id": project.id,
        })));
    }
    if project.current != Some(binding.resolved_revision_id) {
        return Err(stale_snapshot_error(
            "snapshot.revision_id",
            FreshnessIssue {
                reason: "revision_not_current",
                message: format!(
                    "索引版本 {} 已不是项目当前版本",
                    binding.resolved_revision_id
                ),
                details: json!({
                    "snapshot_revision_id": binding.resolved_revision_id,
                    "current_revision_id": project.current,
                }),
            },
            json!({"snapshot_id": record.snapshot_id}),
        ));
    }
    let revision = project.revision(binding.resolved_revision_id).map_err(|_| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::RevisionNotFound,
            "snapshot.revision_id",
            format!("项目缺少索引版本 {}", binding.resolved_revision_id),
        )
        .with_context(json!({
            "reason": "revision_not_found",
            "stage": "freshness",
            "revision_id": binding.resolved_revision_id,
        }))
    })?;
    if !rates_equal(revision.rate, binding.rate)
        || revision.frames != binding.revision_frames
        || project
            .rate
            .is_none_or(|project_rate| !rates_equal(project_rate, binding.rate))
    {
        return Err(stale_snapshot_error(
            "snapshot.revision_id",
            FreshnessIssue {
                reason: "revision_geometry_changed",
                message: "项目/版本帧率或帧数与索引绑定不一致".into(),
                details: json!({
                    "project_rate": project.rate,
                    "revision_rate": revision.rate,
                    "binding_rate": binding.rate,
                    "revision_frames": revision.frames,
                    "binding_revision_frames": binding.revision_frames,
                }),
            },
            json!({"snapshot_id": record.snapshot_id}),
        ));
    }
    // Cross-check persisted document against timing/snapshot/binding and the
    // actual revision clip instances before accepting a fresh submission.
    let logical_document_path = document_logical_path(&record.snapshot_id);
    let document = load_document_bytes_from_dir(workspace_dir, &record.snapshot_id)?
        .ok_or_else(|| {
            super::corrupt_record(
                &logical_document_path,
                "speech_index_document",
                "missing_document",
                json!({"snapshot_id": record.snapshot_id}),
            )
        })?;
    validate_document_against_geometry(
        &document,
        &record.snapshot,
        &record.timing,
        &record.asset_map,
        binding,
        Some(project),
        &logical_document_path,
    )?;
    for entry in &binding.transcripts {
        if record.asset_map.get(&entry.source_id) != Some(&entry.asset_id) {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::AssetMappingInvalid,
                "asset_map",
                "索引 asset_map 与转写绑定不一致",
            )
            .with_context(json!({
                "reason": "binding_asset_map_mismatch",
                "stage": "freshness",
                "source_id": entry.source_id,
                "asset_id": entry.asset_id,
            })));
        }
        let asset = project.asset(entry.asset_id).map_err(|_| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::AssetMappingInvalid,
                "asset_map",
                format!("索引绑定的素材 {} 不在项目中", entry.asset_id),
            )
            .with_context(json!({
                "reason": "asset_not_found",
                "stage": "freshness",
                "source_id": entry.source_id,
                "asset_id": entry.asset_id,
            }))
        })?;
        if asset.frames != entry.asset_frames || asset.frames != entry.cache_key.total_frames {
            return Err(stale_snapshot_error(
                format!("transcript.{}", entry.asset_id),
                FreshnessIssue {
                    reason: "asset_frames_changed",
                    message: "素材总帧数已变化，索引过期".into(),
                    details: json!({
                        "asset_id": entry.asset_id,
                        "asset_frames": asset.frames,
                        "binding_asset_frames": entry.asset_frames,
                    }),
                },
                json!({"source_id": entry.source_id}),
            ));
        }
        let source_path = asset_source_path(workspace_dir, asset);
        let (sha256, size_bytes) = hash_file_streaming(&source_path).map_err(|issue| {
            stale_snapshot_error(
                format!("transcript.{}", entry.asset_id),
                issue,
                json!({
                    "source_id": entry.source_id,
                    "asset_id": entry.asset_id,
                }),
            )
        })?;
        if sha256 != entry.cache_key.material.sha256
            || size_bytes != entry.cache_key.material.size_bytes
        {
            return Err(stale_snapshot_error(
                format!("transcript.{}", entry.asset_id),
                FreshnessIssue {
                    reason: "source_changed",
                    message: "素材源文件内容已变化，索引过期".into(),
                    details: json!({
                        "asset_id": entry.asset_id,
                        "expected_sha256": entry.cache_key.material.sha256,
                        "actual_sha256": sha256,
                        "expected_size_bytes": entry.cache_key.material.size_bytes,
                        "actual_size_bytes": size_bytes,
                    }),
                },
                json!({"source_id": entry.source_id}),
            ));
        }
        let cache_path = asset_transcript_cache_path(workspace_dir, entry.asset_id);
        let transcript = validate_cache_sync(&cache_path, &entry.cache_key).map_err(|issue| {
            stale_snapshot_error(
                format!("transcript.{}", entry.asset_id),
                issue,
                json!({
                    "source_id": entry.source_id,
                    "asset_id": entry.asset_id,
                }),
            )
        })?;
        let digest_bytes = serde_json::to_vec(&transcript).map_err(|error| {
            stale_snapshot_error(
                format!("transcript.{}", entry.asset_id),
                FreshnessIssue {
                    reason: "transcript_digest_failed",
                    message: format!("无法序列化转写以校验摘要：{error}"),
                    details: json!({"asset_id": entry.asset_id}),
                },
                json!({"source_id": entry.source_id}),
            )
        })?;
        if sha256_hex(&digest_bytes) != entry.transcript_digest {
            return Err(stale_snapshot_error(
                format!("transcript.{}", entry.asset_id),
                FreshnessIssue {
                    reason: "transcript_digest_mismatch",
                    message: "转写正文摘要与索引绑定不一致".into(),
                    details: json!({"asset_id": entry.asset_id}),
                },
                json!({"source_id": entry.source_id}),
            ));
        }
        if transcript.has_complete_word_timings() != entry.word_timing_complete
            || transcript.segments_without_word_timings() != entry.missing_word_timing_segments
        {
            return Err(stale_snapshot_error(
                format!("transcript.{}", entry.asset_id),
                FreshnessIssue {
                    reason: "transcript_word_timing_changed",
                    message: "转写词级时间完整性记录与索引绑定不一致".into(),
                    details: json!({"asset_id": entry.asset_id}),
                },
                json!({"source_id": entry.source_id}),
            ));
        }
    }
    Ok(SpeechIndexFreshness {
        snapshot_id: record.snapshot_id.clone(),
        project_id: project.id,
        resolved_revision_id: binding.resolved_revision_id,
        state: SpeechIndexFreshnessState::Fresh,
        fresh: true,
        checked_transcripts: binding.transcripts.len(),
        binding_fingerprint: Some(binding.fingerprint.clone()),
    })
}

/// Re-resolve every bound source with the current backend/config and compare
/// the resulting cache key with the stored fingerprint. Detects model/engine/
/// language/params changes even before the cache file itself is rewritten.
pub async fn validate_speech_index_freshness_with_config(
    workspace: &Workspace,
    project: &Project,
    record: &SpeechIndexRecord,
    current_language: Option<&str>,
    config: &LocalBackendConfig,
    policy: &TranscribePolicy,
    provider: Option<&Provider>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<SpeechIndexFreshness, SpeechApplicationError> {
    let report = validate_speech_index_freshness(workspace, project, record)?;
    let Some(binding) = record.binding.as_ref() else {
        return Ok(report);
    };
    for entry in &binding.transcripts {
        if cancel.is_cancelled() {
            return Err(stale_snapshot_error(
                format!("transcript.{}", entry.asset_id),
                FreshnessIssue {
                    reason: "cancelled",
                    message: "新鲜度验证已取消".into(),
                    details: json!({"asset_id": entry.asset_id}),
                },
                json!({"source_id": entry.source_id}),
            ));
        }
        let asset = project.asset(entry.asset_id).map_err(|_| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::AssetMappingInvalid,
                "asset_map",
                format!("索引绑定的素材 {} 不在项目中", entry.asset_id),
            )
            .with_context(json!({
                "reason": "asset_not_found",
                "stage": "freshness_config",
                "asset_id": entry.asset_id,
            }))
        })?;
        let source_path = workspace.source_path(asset);
        let binding_input = SourceBindingInput::for_asset(asset.id);
        let identity = TranscriptIdentity::resolve(
            &source_path,
            binding.rate,
            entry.asset_frames,
            current_language,
            &binding_input,
            policy,
            config,
            provider,
            cancel,
        )
        .await
        .map_err(|error| {
            stale_snapshot_error(
                format!("transcript.{}", entry.asset_id),
                FreshnessIssue {
                    reason: error.code.as_str(),
                    message: format!("无法按当前配置重新解析转写身份：{error}"),
                    details: json!({
                        "asset_id": entry.asset_id,
                        "transcribe_code": error.code.as_str(),
                    }),
                },
                json!({"source_id": entry.source_id}),
            )
        })?;
        if identity.key() != &entry.cache_key {
            return Err(stale_snapshot_error(
                format!("transcript.{}", entry.asset_id),
                FreshnessIssue {
                    reason: "config_fingerprint_mismatch",
                    message: "当前引擎/模型/语言/参数配置与索引绑定不一致".into(),
                    details: json!({
                        "asset_id": entry.asset_id,
                        "expected_engine": entry.cache_key.engine,
                        "actual_engine": identity.key().engine,
                        "expected_model_version": entry.cache_key.model_version,
                        "actual_model_version": identity.key().model_version,
                        "expected_language": entry.cache_key.language,
                        "actual_language": identity.key().language,
                        "expected_params": entry.cache_key.params,
                        "actual_params": identity.key().params,
                    }),
                },
                json!({"source_id": entry.source_id}),
            ));
        }
    }
    Ok(report)
}

// ---------------------------------------------------------------------------
// Minimal streaming SHA-256 (no extra dependency; repository has no sha2 crate)
// ---------------------------------------------------------------------------

struct StreamingSha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

impl StreamingSha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a,
                0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19,
            ],
            buffer: [0; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        let mut padding = [0u8; 128];
        padding[0] = 0x80;
        let pad_len: usize = if self.buffer_len < 56 {
            56 - self.buffer_len
        } else {
            120 - self.buffer_len
        };
        let mut tail = Vec::with_capacity(pad_len + 8);
        tail.extend_from_slice(&padding[..pad_len]);
        tail.extend_from_slice(&bit_len.to_be_bytes());
        let saved = self.total_len;
        self.update(&tail);
        self.total_len = saved;
        let mut output = [0u8; 32];
        for (index, word) in self.state.iter().enumerate() {
            output[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        output
    }

    fn compress(&mut self, block: &[u8; 64]) {
        const K: [u32; 64] = [
            0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5,
            0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
            0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3,
            0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
            0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc,
            0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
            0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
            0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
            0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13,
            0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
            0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3,
            0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
            0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5,
            0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
            0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208,
            0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
        ];
        let mut w = [0u32; 64];
        for index in 0..16 {
            w[index] = u32::from_be_bytes([
                block[index * 4],
                block[index * 4 + 1],
                block[index * 4 + 2],
                block[index * 4 + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}
