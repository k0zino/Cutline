//! C03：跨版本、跨入口的持久保护区与人工改字记录。
//!
//! 本模块把一个项目目录里的保护状态保存在独立的带版本 sidecar
//! `protections.json` 中，而不是给 `Project` 增加公共字段。旧项目没有该文件
//! 时所有既有入口保持原行为；文件存在时，每次创建版本都会在唯一提交临界区
//! （T07 的目录锁 + writer 锁，或者 `Workspace::publish`/`save_revision_only`
//! 的写入点）按当前保护状态重新校验父版到子版的投影。
//!
//! 设计要点：
//! - 每个 Revision 保存一份规范化状态：活跃锁（按源素材/片段实例/源区间/
//!   时间线区间/句词身份锚定）、人工改字记录（按字幕实例+正文+素材+时间线
//!   与可推导的片段源锚点）、以及仅属于该版本的本地操作（本地新增锁 /
//!   本地撤销的锁 id / 是否捕获人工改字）。
//! - 子版状态由父版状态逐版本投影得到，再应用子版本地操作。无法证明映射
//!   （锁片段实例消失、源区间被裁掉、变速、人工字幕被覆盖/删除、局部插入
//!   穿过保护范围等）时返回结构化 `locked_region` 错误并整批零写入。
//! - 同一 `request_id` 的锁/解锁请求按规范化内容幂等重放；同号异内容拒绝。
//! - 文件带回退备份 `protections.bak.json`。任何写入前验证当前文件与项目
//!   版本链完全一致；不一致/损坏时拒绝有风险写入，`repair_protection` 可在
//!   不修改项目版本的前提下从备份/父版投影修复可修复项；无法投影时保留原件
//!   并报告不可修复。
//! - 迁移/回退约定：只接受当前 `schema_version` 与已知字段/枚举；任一文件出现
//!   更高或未知 `schema_version`、未知字段、未知枚举或重复 JSON 键都按结构化
//!   不可迁移错误拒绝（`repairable=false`、零写入、保留主/备原字节），绝不
//!   静默降级或覆盖。未来迁移必须显式实现并保留原件/备份，不自动猜测。

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::{
    project::{self, Clip, Project, Revision},
    session::{self, publish::sha256_hex},
    store::Workspace,
};

use super::StrictJson;

pub const PROTECTION_SCHEMA_VERSION: u32 = 1;
pub const PROTECTION_FILE: &str = "protections.json";
pub const PROTECTION_BACKUP_FILE: &str = "protections.bak.json";
const MAX_LABEL_LEN: usize = 256;
const MAX_PROTECTION_ERROR_MESSAGE_BYTES: usize = 256;
const MAX_PROTECTION_ERROR_PATH_BYTES: usize = 128;
const MAX_PROTECTION_ERROR_DETAIL_BYTES: usize = 200;
const MAX_PROTECTION_CONTEXT_STRING_BYTES: usize = 256;
const MAX_PROTECTION_CONTEXT_ITEMS: usize = 64;
const MAX_PROTECTION_CONTEXT_DEPTH: usize = 8;
const MAX_PROTECTION_FIELD_NAME_BYTES: usize = 64;

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let ellipsis = "...";
    if max_bytes <= ellipsis.len() {
        return ellipsis[..max_bytes].to_string();
    }
    let prefix_limit = max_bytes - ellipsis.len();
    let mut end = prefix_limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut output = String::with_capacity(end + ellipsis.len());
    output.push_str(&text[..end]);
    output.push_str(ellipsis);
    output
}

fn sanitize_context_value(value: Value, depth: usize) -> Value {
    if depth > MAX_PROTECTION_CONTEXT_DEPTH {
        return Value::String("<truncated>".to_string());
    }
    match value {
        Value::String(text) => {
            Value::String(truncate_utf8_bytes(&text, MAX_PROTECTION_CONTEXT_STRING_BYTES))
        }
        Value::Array(items) => {
            let truncated = items.len() > MAX_PROTECTION_CONTEXT_ITEMS;
            let mut output: Vec<Value> = items
                .into_iter()
                .take(MAX_PROTECTION_CONTEXT_ITEMS)
                .map(|item| sanitize_context_value(item, depth + 1))
                .collect();
            if truncated {
                output.push(Value::String("<truncated>".to_string()));
            }
            Value::Array(output)
        }
        Value::Object(map) => {
            let mut output = Map::new();
            for (index, (key, value)) in map.into_iter().enumerate() {
                if index >= MAX_PROTECTION_CONTEXT_ITEMS {
                    output.insert("<truncated>".to_string(), Value::Bool(true));
                    break;
                }
                let safe_key = truncate_utf8_bytes(&key, MAX_PROTECTION_FIELD_NAME_BYTES);
                output.insert(safe_key, sanitize_context_value(value, depth + 1));
            }
            Value::Object(output)
        }
        other => other,
    }
}

fn safe_io_error(error: &std::io::Error) -> String {
    format!("{:?}", error.kind())
}

fn bounded_serde_error_summary(error: &serde_json::Error, kind: &str) -> String {
    truncate_utf8_bytes(
        &format!("{kind} at line {} column {}", error.line(), error.column()),
        MAX_PROTECTION_ERROR_DETAIL_BYTES,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectionRange {
    pub start_frame: i64,
    pub end_frame: i64,
}

impl ProtectionRange {
    pub fn new(start_frame: i64, end_frame: i64) -> Self {
        Self { start_frame, end_frame }
    }

    pub fn is_non_empty(self) -> bool {
        self.start_frame < self.end_frame
    }

    pub fn contains(self, start: i64, end: i64) -> bool {
        self.start_frame <= start && end <= self.end_frame
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.start_frame < other.end_frame && other.start_frame < self.end_frame
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtectionTargetKind {
    Clip,
    Range,
    Sentence,
    Word,
}

/// Canonical protected object. It binds a concrete clip instance, source/asset
/// identity, source range and (when supplied) speech sentence/word IDs instead
/// of a bare timeline ordinal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectionTarget {
    pub kind: ProtectionTargetKind,
    pub clip_id: Uuid,
    pub asset_id: Uuid,
    /// Canonical source identifier (currently the asset UUID string).
    pub source_id: String,
    pub clip_source_in_frame: i64,
    pub clip_source_out_frame: i64,
    pub speed: f32,
    pub source_range: ProtectionRange,
    pub timeline_range: ProtectionRange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sentence_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub word_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectionLock {
    pub lock_id: Uuid,
    pub project_id: Uuid,
    /// Revision where this lock was created.
    pub revision_id: Uuid,
    pub request_id: String,
    pub targets: Vec<ProtectionTarget>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptionSourceAnchor {
    pub clip_id: Uuid,
    pub asset_id: Uuid,
    pub source_id: String,
    pub speed: f32,
    pub source_range: ProtectionRange,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManualCaptionEdit {
    pub edit_id: Uuid,
    pub project_id: Uuid,
    /// Revision where this manual text change was first captured.
    pub revision_id: Uuid,
    pub caption_id: Uuid,
    #[serde(default)]
    pub transcript_asset: Option<Uuid>,
    pub text: String,
    pub timeline_range: ProtectionRange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_anchor: Option<CaptionSourceAnchor>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevisionProtectionState {
    pub revision_id: Uuid,
    pub parent: Option<Uuid>,
    /// Legacy revisions seeded when the sidecar was first created do not
    /// retroactively turn old caption differences into manual edits; every
    /// revision created while tracking is active sets this to `true`.
    pub manual_capture_enabled: bool,
    pub locks: Vec<ProtectionLock>,
    pub manual_caption_edits: Vec<ManualCaptionEdit>,
    /// Local lock additions made on this revision (already anchored here).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_locks: Vec<ProtectionLock>,
    /// Lock ids explicitly unlocked on this revision.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_unlocks: Vec<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtectionRequestKind {
    Lock,
    Unlock,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectionRequestRecord {
    pub kind: ProtectionRequestKind,
    pub revision_id: Uuid,
    pub canonical_digest: String,
    pub lock_id: Uuid,
    pub targets: Vec<ProtectionTarget>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectionFile {
    pub schema_version: u32,
    pub project_id: Uuid,
    pub revisions: BTreeMap<Uuid, RevisionProtectionState>,
    pub requests: BTreeMap<String, ProtectionRequestRecord>,
    pub checksum: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtectionErrorCode {
    InvalidRequest,
    ProjectMismatch,
    RevisionNotFound,
    StaleRevision,
    RequestConflict,
    LockedRegion,
    AlreadyLocked,
    NotLocked,
    CorruptProtection,
    ProtectionInconsistent,
    UnrepairableProtection,
    StoreLocked,
    Storage,
}

impl ProtectionErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::ProjectMismatch => "project_mismatch",
            Self::RevisionNotFound => "revision_not_found",
            Self::StaleRevision => "stale_revision",
            Self::RequestConflict => "request_conflict",
            Self::LockedRegion => "locked_region",
            Self::AlreadyLocked => "already_locked",
            Self::NotLocked => "not_locked",
            Self::CorruptProtection => "corrupt_protection",
            Self::ProtectionInconsistent => "protection_inconsistent",
            Self::UnrepairableProtection => "unrepairable_protection",
            Self::StoreLocked => "store_locked",
            Self::Storage => "storage",
        }
    }
}

impl std::fmt::Display for ProtectionErrorCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProtectionError {
    pub code: ProtectionErrorCode,
    pub path: String,
    pub message: String,
    pub context: Value,
    pub retryable: bool,
}

impl ProtectionError {
    pub fn new(
        code: ProtectionErrorCode,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        let message = truncate_utf8_bytes(&message.into(), MAX_PROTECTION_ERROR_MESSAGE_BYTES);
        let path = truncate_utf8_bytes(&path.into(), MAX_PROTECTION_ERROR_PATH_BYTES);
        Self {
            code,
            path,
            message: message.clone(),
            context: json!({
                "reason": code.as_str(),
                "retryable": false,
            }),
            retryable: false,
        }
    }

    pub fn with_context(mut self, context: Value) -> Self {
        self.context = sanitize_context_value(context, 0);
        self
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        if let Some(object) = self.context.as_object_mut() {
            object.insert("retryable".into(), json!(retryable));
        }
        self
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = truncate_utf8_bytes(&path.into(), MAX_PROTECTION_ERROR_PATH_BYTES);
        self
    }
}

impl std::fmt::Display for ProtectionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} at {}: {}", self.code, self.path, self.message)?;
        if !self.context.is_null() && self.context != json!({}) {
            write!(formatter, " {}", self.context)?;
        }
        Ok(())
    }
}

impl std::error::Error for ProtectionError {}

fn invalid_request(path: &str, message: impl Into<String>, reason: &str) -> ProtectionError {
    ProtectionError::new(ProtectionErrorCode::InvalidRequest, path, message)
        .with_context(json!({"reason": reason, "retryable": false, "path": path}))
}

fn locked_region(
    reason: &str,
    message: impl Into<String>,
    object: Value,
) -> ProtectionError {
    let mut context = Map::new();
    context.insert("reason".into(), json!(reason));
    context.insert("retryable".into(), json!(false));
    context.insert("object".into(), object.clone());
    if let Value::Object(map) = object {
        for (key, value) in map {
            context.entry(key).or_insert(value);
        }
    }
    ProtectionError::new(ProtectionErrorCode::LockedRegion, "$", message)
        .with_context(Value::Object(context))
}

fn corrupt(reason: &str, message: impl Into<String>, extra: Value) -> ProtectionError {
    let mut object = Map::new();
    object.insert("reason".into(), json!(reason));
    object.insert("retryable".into(), json!(false));
    object.insert("repairable".into(), json!(true));
    if let Value::Object(map) = extra {
        for (key, value) in map {
            object.insert(key, value);
        }
    }
    ProtectionError::new(
        ProtectionErrorCode::CorruptProtection,
        PROTECTION_FILE,
        message,
    )
    .with_context(Value::Object(object))
}

fn inconsistent(
    reason: &str,
    message: impl Into<String>,
    extra: Value,
) -> ProtectionError {
    let mut object = Map::new();
    object.insert("reason".into(), json!(reason));
    object.insert("retryable".into(), json!(false));
    object.insert("repairable".into(), json!(true));
    if let Value::Object(map) = extra {
        for (key, value) in map {
            object.insert(key, value);
        }
    }
    ProtectionError::new(
        ProtectionErrorCode::ProtectionInconsistent,
        PROTECTION_FILE,
        message,
    )
    .with_context(Value::Object(object))
}

// ---------------------------------------------------------------------------
// Public request / response types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProtectionObjectInput {
    Clip {
        clip: String,
    },
    Range {
        clip: String,
        start_frame: i64,
        end_frame: i64,
    },
    TimelineRange {
        start_frame: i64,
        end_frame: i64,
    },
    Sentence {
        snapshot_id: String,
        clip: String,
        sentence: String,
    },
    WordRange {
        snapshot_id: String,
        clip: String,
        sentence: String,
        first: String,
        last_inclusive: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectionLockRequest {
    pub project_id: Uuid,
    pub expected_revision: String,
    pub request_id: String,
    pub object: ProtectionObjectInput,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectionLockOutcome {
    pub project_id: Uuid,
    pub revision_id: Uuid,
    pub request_id: String,
    pub lock_id: Uuid,
    pub replayed: bool,
    pub targets: Vec<ProtectionTarget>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectionUnlockOutcome {
    pub project_id: Uuid,
    pub revision_id: Uuid,
    pub request_id: String,
    pub unlocked_lock_id: Uuid,
    pub replayed: bool,
    pub targets: Vec<ProtectionTarget>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectionRepairOutcome {
    pub project_id: Uuid,
    pub had_protection: bool,
    pub repaired: bool,
    pub restored_from_backup: bool,
    pub repaired_revisions: Vec<Uuid>,
    pub pruned_orphan_revisions: Vec<Uuid>,
    pub checksum: Option<String>,
}

/// Opaque rollback snapshot captured before a sidecar write.
pub(crate) struct ProtectionRollback {
    dir: PathBuf,
    main: Option<Vec<u8>>,
    backup: Option<Vec<u8>>,
}

pub(crate) struct PreparedProtection {
    project_id: Uuid,
    child_state: RevisionProtectionState,
    /// Existing revisions seeded as legacy baseline when the sidecar is first
    /// created by a manual caption edit.
    baseline: Option<Vec<(Uuid, Option<Uuid>)>>,
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

pub fn parse_protection_lock_request_bytes(
    bytes: &[u8],
) -> Result<ProtectionLockRequest, ProtectionError> {
    serde_json::from_slice::<StrictJson>(bytes).map_err(|error| {
        let detail = error.to_string();
        let reason = if detail.contains("duplicate object key") {
            "duplicate_json_key"
        } else {
            "invalid_json"
        };
        invalid_request("$", "保护请求 JSON 无效", reason)
    })?;
    serde_json::from_slice::<ProtectionLockRequest>(bytes).map_err(|error| {
        invalid_request(
            "$",
            format!(
                "保护请求结构无效（{}）",
                bounded_serde_error_summary(&error, "invalid request structure")
            ),
            "invalid_structure",
        )
    })
}

// ---------------------------------------------------------------------------
// File loading / writing
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ProtectionFileChecksumView<'a> {
    schema_version: u32,
    project_id: Uuid,
    revisions: &'a BTreeMap<Uuid, RevisionProtectionState>,
    requests: &'a BTreeMap<String, ProtectionRequestRecord>,
}

fn compute_file_checksum(file: &ProtectionFile) -> Result<String, ProtectionError> {
    let view = ProtectionFileChecksumView {
        schema_version: file.schema_version,
        project_id: file.project_id,
        revisions: &file.revisions,
        requests: &file.requests,
    };
    let bytes = serde_json::to_vec(&view).map_err(|error| {
        ProtectionError::new(
            ProtectionErrorCode::Storage,
            PROTECTION_FILE,
            format!("无法序列化保护记录校验和：{error}"),
        )
    })?;
    Ok(sha256_hex(&bytes))
}

fn protect_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

fn protect_file_label(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(PROTECTION_FILE)
        .to_owned()
}

fn ensure_safe_protection_parent(dir: &Path) -> Result<(), ProtectionError> {
    let metadata = fs::symlink_metadata(dir).map_err(|error| {
        corrupt(
            "unsafe_parent_directory",
            format!("无法检查保护记录父目录（{}）", safe_io_error(&error)),
            json!({
                "repairable": false,
                "retryable": false,
                "detail": safe_io_error(&error),
            }),
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return Err(corrupt(
            "unsafe_parent_directory",
            "保护记录父路径不是真实普通目录（拒绝符号链接/非目录逃逸）",
            json!({
                "repairable": false,
                "retryable": false,
            }),
        ));
    }
    let canonical = fs::canonicalize(dir).map_err(|error| {
        corrupt(
            "unsafe_parent_directory",
            format!("无法解析保护记录父目录（{}）", safe_io_error(&error)),
            json!({
                "repairable": false,
                "retryable": false,
            }),
        )
    })?;
    if canonical != dir {
        return Err(corrupt(
            "unsafe_parent_path",
            "保护记录父路径包含符号链接或未规范化组件，拒绝读写",
            json!({
                "repairable": false,
                "retryable": false,
            }),
        ));
    }
    Ok(())
}

fn read_regular_optional(path: &Path) -> Result<Option<Vec<u8>>, ProtectionError> {
    let label = protect_file_label(path);
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(corrupt(
            "unreadable_file",
            format!("无法检查保护记录文件 {label}（{}）", safe_io_error(&error)),
            json!({
                "path": label,
                "repairable": false,
                "retryable": false,
                "detail": safe_io_error(&error),
            }),
        )),
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return Err(corrupt(
                    "invalid_file_type",
                    format!("{label} 不是普通文件（拒绝符号链接/目录/特殊文件）"),
                    json!({
                        "path": label,
                        "repairable": false,
                        "retryable": false,
                    }),
                ));
            }
            fs::read(path).map(Some).map_err(|error| {
                corrupt(
                    "unreadable_file",
                    format!("无法读取保护记录文件 {label}（{}）", safe_io_error(&error)),
                    json!({
                        "path": label,
                        "repairable": false,
                        "retryable": false,
                        "detail": safe_io_error(&error),
                    }),
                )
            })
        }
    }
}

fn structural_protection_error(
    reason: &str,
    legacy_reason: &str,
    message: impl Into<String>,
    schema_version: Value,
    extra: Value,
) -> ProtectionError {
    let mut context = Map::new();
    context.insert("reason".into(), json!(reason));
    context.insert("legacy_reason".into(), json!(legacy_reason));
    context.insert("repairable".into(), json!(false));
    context.insert("retryable".into(), json!(false));
    context.insert("future_format".into(), json!(true));
    context.insert("unmigratable".into(), json!(true));
    context.insert("repair_action".into(), json!("manual_repair_required"));
    context.insert("schema_version".into(), schema_version);
    if let Value::Object(map) = extra {
        for (key, value) in map {
            context.insert(key, value);
        }
    }
    ProtectionError::new(
        ProtectionErrorCode::CorruptProtection,
        PROTECTION_FILE,
        message,
    )
    .with_context(Value::Object(context))
}

fn backtick_identifier_after(detail: &str, marker: &str) -> Option<String> {
    let start = detail.find(marker)? + marker.len();
    let rest = &detail[start..];
    let end = rest.find('`')?;
    let raw = &rest[..end];
    if raw.is_empty() {
        None
    } else {
        Some(safe_key_preview(raw))
    }
}

fn unknown_field_from_message(detail: &str) -> Option<String> {
    backtick_identifier_after(detail, "unknown field `")
}

fn unknown_variant_from_message(detail: &str) -> Option<String> {
    backtick_identifier_after(detail, "unknown variant `")
}

fn annotate_protection_source(
    mut error: ProtectionError,
    source: &str,
    file: &str,
) -> ProtectionError {
    let mut context = match error.context {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    context.insert("source".into(), json!(source));
    context.insert("file".into(), json!(file));
    // Structural/future errors are never auto-downgraded or overwritten.
    if context
        .get("unmigratable")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        context.insert("repairable".into(), json!(false));
        context.insert("retryable".into(), json!(false));
    }
    error.context = Value::Object(context);
    error
}

fn is_unmigratable_protection_error(error: &ProtectionError) -> bool {
    error
        .context
        .get("unmigratable")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}


const MAX_PROTECTION_SCHEMA_REPR_LEN: usize = 64;
const MAX_PROTECTION_SCAN_DEPTH: usize = 128;

#[derive(Clone, Debug)]
struct RawSchemaValue {
    exact_current: bool,
    representation: Value,
    truncated: bool,
    kind: &'static str,
}

impl RawSchemaValue {
    fn safe_display(&self) -> String {
        match &self.representation {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            Value::Null => "null".to_string(),
            _ => "<value>".to_string(),
        }
    }
}

#[derive(Default)]
struct RawProtectionScan {
    duplicate_key: Option<String>,
    schema_values: Vec<RawSchemaValue>,
    top_level_unknown_field: Option<String>,
    numeric_out_of_range: bool,
    syntax_error: Option<String>,
    max_depth: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RawObjectState {
    ExpectKeyOrEnd,
    ExpectKey,
    ExpectColon,
    ExpectValue,
    ExpectCommaOrEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RawArrayState {
    ExpectValueOrEnd,
    ExpectValue,
    ExpectCommaOrEnd,
}

enum RawFrame {
    Object {
        is_top_level: bool,
        keys: HashSet<String>,
        state: RawObjectState,
        value_is_schema: bool,
    },
    Array {
        state: RawArrayState,
    },
}

struct RawProtectionScanner<'a> {
    bytes: &'a [u8],
    pos: usize,
    scan: RawProtectionScan,
}

fn safe_key_preview(key: &str) -> String {
    let mut output = String::new();
    let ellipsis = "...";
    let limit = MAX_PROTECTION_FIELD_NAME_BYTES;
    for ch in key.chars() {
        if output.len() + 1 + ellipsis.len() > limit {
            output.push_str(ellipsis);
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            output.push(ch);
        } else {
            output.push('?');
        }
    }
    if output.is_empty() {
        "<empty>".to_string()
    } else {
        output
    }
}

fn safe_numeric_token_preview(token: &[u8]) -> (String, bool) {
    let truncated = token.len() > MAX_PROTECTION_SCHEMA_REPR_LEN;
    let prefix_len = token.len().min(MAX_PROTECTION_SCHEMA_REPR_LEN);
    let mut text = String::with_capacity(prefix_len + 16);
    for byte in &token[..prefix_len] {
        let ch = if matches!(byte, b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E') {
            *byte as char
        } else {
            '?'
        };
        text.push(ch);
    }
    if truncated {
        text.push_str("...");
    }
    (text, truncated)
}

fn strict_json_integer_value(token: &[u8]) -> Option<Value> {
    if token.is_empty() {
        return None;
    }
    let text = std::str::from_utf8(token).ok()?;
    if text.len() > 32 || !text.is_ascii() {
        return None;
    }
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if digits.len() > 1 && digits.starts_with('0') {
        return None;
    }
    if negative {
        let value = text.parse::<i64>().ok()?;
        Some(json!(value))
    } else {
        let value = text.parse::<u64>().ok()?;
        Some(json!(value))
    }
}

fn raw_schema_value_for_token(token: &[u8]) -> RawSchemaValue {
    if token == b"1" {
        return RawSchemaValue {
            exact_current: true,
            representation: json!(1),
            truncated: false,
            kind: "number",
        };
    }
    let numeric = token
        .iter()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E'));
    if numeric {
        if let Some(value) = strict_json_integer_value(token) {
            RawSchemaValue {
                exact_current: false,
                representation: value,
                truncated: false,
                kind: "number",
            }
        } else {
            let (text, truncated) = safe_numeric_token_preview(token);
            RawSchemaValue {
                exact_current: false,
                representation: Value::String(text),
                truncated,
                kind: "number",
            }
        }
    } else {
        RawSchemaValue {
            exact_current: false,
            representation: Value::String("<invalid-token>".to_string()),
            truncated: false,
            kind: "invalid",
        }
    }
}

fn number_may_overflow(token: &[u8]) -> bool {
    let has_fraction_or_exp = token.iter().any(|byte| matches!(byte, b'.' | b'e' | b'E'));
    if !has_fraction_or_exp {
        let text = match std::str::from_utf8(token) {
            Ok(text) => text,
            Err(_) => return true,
        };
        if text.starts_with('-') {
            return text.parse::<i64>().is_err();
        }
        return text.parse::<u64>().is_err();
    }
    if token.len() > 512 {
        return token.iter().any(|byte| matches!(byte, b'1'..=b'9'));
    }
    let text = match std::str::from_utf8(token) {
        Ok(text) => text,
        Err(_) => return true,
    };
    match text.parse::<f64>() {
        Ok(value) => !value.is_finite(),
        Err(_) => true,
    }
}

impl<'a> RawProtectionScanner<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            scan: RawProtectionScan::default(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(
            self.peek(),
            Some(b' ' | b'\t' | b'\n' | b'\r')
        ) {
            self.pos += 1;
        }
    }

    fn read_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("truncated unicode escape".to_string());
        }
        let mut value = 0u16;
        for _ in 0..4 {
            let byte = self.bytes[self.pos];
            self.pos += 1;
            let nibble = match byte {
                b'0'..=b'9' => u16::from(byte - b'0'),
                b'a'..=b'f' => u16::from(byte - b'a') + 10,
                b'A'..=b'F' => u16::from(byte - b'A') + 10,
                _ => return Err("invalid unicode escape".to_string()),
            };
            value = (value << 4) | nibble;
        }
        Ok(value)
    }

    fn utf8_width(byte: u8) -> Result<usize, String> {
        match byte {
            0xC2..=0xDF => Ok(2),
            0xE0..=0xEF => Ok(3),
            0xF0..=0xF4 => Ok(4),
            _ => Err("invalid UTF-8 encoding".to_string()),
        }
    }

    fn scan_string(&mut self, decode: bool) -> Result<Option<String>, String> {
        if self.peek() != Some(b'"') {
            return Err("expected JSON string".to_string());
        }
        self.pos += 1;
        let mut output = decode.then(String::new);
        loop {
            let byte = match self.peek() {
                Some(byte) => byte,
                None => return Err("unterminated JSON string".to_string()),
            };
            if byte == b'"' {
                self.pos += 1;
                return Ok(output);
            }
            if byte < 0x20 {
                return Err("control character in JSON string".to_string());
            }
            if byte == b'\\' {
                self.pos += 1;
                let escape = match self.peek() {
                    Some(byte) => byte,
                    None => return Err("truncated JSON escape".to_string()),
                };
                self.pos += 1;
                let decoded = match escape {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\u{0008}',
                    b'f' => '\u{000c}',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'u' => {
                        let high = self.read_hex4()?;
                        let code = if (0xD800..=0xDBFF).contains(&high) {
                            if self.peek() != Some(b'\\') {
                                return Err("unpaired high surrogate".to_string());
                            }
                            self.pos += 1;
                            if self.peek() != Some(b'u') {
                                return Err("unpaired high surrogate".to_string());
                            }
                            self.pos += 1;
                            let low = self.read_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err("invalid low surrogate".to_string());
                            }
                            0x10000 + ((u32::from(high) - 0xD800) << 10) + (u32::from(low) - 0xDC00)
                        } else if (0xDC00..=0xDFFF).contains(&high) {
                            return Err("unpaired low surrogate".to_string());
                        } else {
                            u32::from(high)
                        };
                        char::from_u32(code)
                            .ok_or_else(|| "invalid unicode scalar".to_string())?
                    }
                    _ => return Err("invalid JSON escape".to_string()),
                };
                if let Some(output) = output.as_mut() {
                    output.push(decoded);
                }
                continue;
            }
            if byte < 0x80 {
                if let Some(output) = output.as_mut() {
                    output.push(byte as char);
                }
                self.pos += 1;
                continue;
            }
            let width = Self::utf8_width(byte)?;
            if self.pos + width > self.bytes.len() {
                return Err("truncated UTF-8 sequence in JSON string".to_string());
            }
            let slice = &self.bytes[self.pos..self.pos + width];
            let text = std::str::from_utf8(slice)
                .map_err(|_| "invalid UTF-8 sequence in JSON string".to_string())?;
            if let Some(output) = output.as_mut() {
                output.push_str(text);
            }
            self.pos += width;
        }
    }

    fn scan_literal(&mut self, literal: &[u8]) -> Result<(), String> {
        if self.bytes[self.pos..].starts_with(literal) {
            self.pos += literal.len();
            Ok(())
        } else {
            Err("invalid JSON literal".to_string())
        }
    }

    fn scan_number(&mut self) -> Result<(), String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err("leading zero in JSON number".to_string());
                }
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err("invalid JSON number".to_string()),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err("invalid JSON fraction".to_string());
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err("invalid JSON exponent".to_string());
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let token = &self.bytes[start..self.pos];
        if number_may_overflow(token) {
            self.scan.numeric_out_of_range = true;
        }
        Ok(())
    }

    fn scan_schema_loose_token(&mut self) -> Result<(), String> {
        let start = self.pos;
        while let Some(current) = self.peek() {
            if matches!(
                current,
                b' ' | b'\t' | b'\n' | b'\r' | b',' | b'}' | b']' | b':'
            ) {
                break;
            }
            self.pos += 1;
        }
        if self.pos == start {
            return Err("missing schema_version value".to_string());
        }
        let token = &self.bytes[start..self.pos];
        self.scan.schema_values.push(raw_schema_value_for_token(token));
        Ok(())
    }

    fn push_schema_metadata(&mut self, kind: &'static str, representation: Value) {
        self.scan.schema_values.push(RawSchemaValue {
            exact_current: false,
            representation,
            truncated: false,
            kind,
        });
    }

    fn start_value(&mut self, stack: &mut Vec<RawFrame>, schema_target: bool) -> Result<(), String> {
        self.skip_ws();
        let Some(byte) = self.peek() else {
            return Err("unexpected end of JSON input".to_string());
        };
        match byte {
            b'{' => {
                if schema_target {
                    self.push_schema_metadata("object", Value::String("<object>".to_string()));
                }
                self.pos += 1;
                stack.push(RawFrame::Object {
                    is_top_level: false,
                    keys: HashSet::new(),
                    state: RawObjectState::ExpectKeyOrEnd,
                    value_is_schema: false,
                });
                self.scan.max_depth = self.scan.max_depth.max(stack.len());
                Ok(())
            }
            b'[' => {
                if schema_target {
                    self.push_schema_metadata("array", Value::String("<array>".to_string()));
                }
                self.pos += 1;
                stack.push(RawFrame::Array {
                    state: RawArrayState::ExpectValueOrEnd,
                });
                self.scan.max_depth = self.scan.max_depth.max(stack.len());
                Ok(())
            }
            b'"' => {
                self.scan_string(false)?;
                if schema_target {
                    self.push_schema_metadata("string", Value::String("<string>".to_string()));
                }
                Ok(())
            }
            b't' => {
                self.scan_literal(b"true")?;
                if schema_target {
                    self.push_schema_metadata("boolean", Value::Bool(true));
                }
                Ok(())
            }
            b'f' => {
                self.scan_literal(b"false")?;
                if schema_target {
                    self.push_schema_metadata("boolean", Value::Bool(false));
                }
                Ok(())
            }
            b'n' => {
                self.scan_literal(b"null")?;
                if schema_target {
                    self.push_schema_metadata("null", Value::Null);
                }
                Ok(())
            }
            b'-' | b'0'..=b'9' => {
                if schema_target {
                    self.scan_schema_loose_token()
                } else {
                    self.scan_number()
                }
            }
            b',' | b'}' | b']' | b':' => Err(if schema_target {
                "missing schema_version value".to_string()
            } else {
                "unexpected character in JSON value".to_string()
            }),
            _ => {
                if schema_target {
                    self.scan_schema_loose_token()
                } else {
                    Err("unexpected character in JSON value".to_string())
                }
            }
        }
    }

    fn scan_frames(&mut self, stack: &mut Vec<RawFrame>) -> Result<(), String> {
        loop {
            if stack.is_empty() {
                return Ok(());
            }
            let idx = stack.len() - 1;
            if matches!(&stack[idx], RawFrame::Object { .. }) {
                let state = match &stack[idx] {
                    RawFrame::Object { state, .. } => *state,
                    _ => unreachable!(),
                };
                match state {
                    RawObjectState::ExpectKeyOrEnd | RawObjectState::ExpectKey => {
                        let allow_end = state == RawObjectState::ExpectKeyOrEnd;
                        self.skip_ws();
                        if allow_end && self.peek() == Some(b'}') {
                            self.pos += 1;
                            stack.pop();
                            continue;
                        }
                        if self.peek() != Some(b'"') {
                            return Err("expected JSON object key".to_string());
                        }
                        let key = self
                            .scan_string(true)?
                            .ok_or_else(|| "missing JSON object key".to_string())?;
                        let (is_top_level, duplicate) = match &mut stack[idx] {
                            RawFrame::Object {
                                is_top_level,
                                keys,
                                state,
                                value_is_schema,
                            } => {
                                let duplicate = !keys.insert(key.clone());
                                *value_is_schema = *is_top_level && key == "schema_version";
                                *state = RawObjectState::ExpectColon;
                                (*is_top_level, duplicate)
                            }
                            _ => unreachable!(),
                        };
                        if duplicate && self.scan.duplicate_key.is_none() {
                            self.scan.duplicate_key = Some(safe_key_preview(&key));
                        }
                        if is_top_level
                            && !matches!(
                                key.as_str(),
                                "schema_version"
                                    | "project_id"
                                    | "revisions"
                                    | "requests"
                                    | "checksum"
                            )
                            && self.scan.top_level_unknown_field.is_none()
                        {
                            self.scan.top_level_unknown_field = Some(safe_key_preview(&key));
                        }
                    }
                    RawObjectState::ExpectColon => {
                        self.skip_ws();
                        if self.peek() != Some(b':') {
                            return Err("expected ':' after JSON object key".to_string());
                        }
                        self.pos += 1;
                        if let Some(RawFrame::Object { state, .. }) = stack.get_mut(idx) {
                            *state = RawObjectState::ExpectValue;
                        }
                    }
                    RawObjectState::ExpectValue => {
                        let schema_target = match &stack[idx] {
                            RawFrame::Object {
                                value_is_schema, ..
                            } => *value_is_schema,
                            _ => false,
                        };
                        self.start_value(stack, schema_target)?;
                        if let Some(RawFrame::Object { state, .. }) = stack.get_mut(idx) {
                            *state = RawObjectState::ExpectCommaOrEnd;
                        }
                    }
                    RawObjectState::ExpectCommaOrEnd => {
                        self.skip_ws();
                        match self.peek() {
                            Some(b',') => {
                                self.pos += 1;
                                if let Some(RawFrame::Object { state, .. }) = stack.get_mut(idx) {
                                    *state = RawObjectState::ExpectKey;
                                }
                            }
                            Some(b'}') => {
                                self.pos += 1;
                                stack.pop();
                            }
                            _ => return Err("expected ',' or '}' in JSON object".to_string()),
                        }
                    }
                }
            } else {
                let state = match &stack[idx] {
                    RawFrame::Array { state } => *state,
                    _ => unreachable!(),
                };
                match state {
                    RawArrayState::ExpectValueOrEnd | RawArrayState::ExpectValue => {
                        let allow_end = state == RawArrayState::ExpectValueOrEnd;
                        self.skip_ws();
                        if allow_end && self.peek() == Some(b']') {
                            self.pos += 1;
                            stack.pop();
                            continue;
                        }
                        self.start_value(stack, false)?;
                        if let Some(RawFrame::Array { state }) = stack.get_mut(idx) {
                            *state = RawArrayState::ExpectCommaOrEnd;
                        }
                    }
                    RawArrayState::ExpectCommaOrEnd => {
                        self.skip_ws();
                        match self.peek() {
                            Some(b',') => {
                                self.pos += 1;
                                if let Some(RawFrame::Array { state }) = stack.get_mut(idx) {
                                    *state = RawArrayState::ExpectValue;
                                }
                            }
                            Some(b']') => {
                                self.pos += 1;
                                stack.pop();
                            }
                            _ => return Err("expected ',' or ']' in JSON array".to_string()),
                        }
                    }
                }
            }
        }
    }

    fn scan_document(&mut self) -> Result<(), String> {
        self.skip_ws();
        if self.pos >= self.bytes.len() {
            return Err("empty JSON document".to_string());
        }
        let mut stack = Vec::new();
        match self.peek() {
            Some(b'{') => {
                self.pos += 1;
                stack.push(RawFrame::Object {
                    is_top_level: true,
                    keys: HashSet::new(),
                    state: RawObjectState::ExpectKeyOrEnd,
                    value_is_schema: false,
                });
                self.scan.max_depth = self.scan.max_depth.max(1);
            }
            Some(b'[') => {
                self.pos += 1;
                stack.push(RawFrame::Array {
                    state: RawArrayState::ExpectValueOrEnd,
                });
                self.scan.max_depth = self.scan.max_depth.max(1);
            }
            _ => {
                self.start_value(&mut stack, false)?;
                return Ok(());
            }
        }
        self.scan_frames(&mut stack)
    }
}

fn scan_protection_raw(bytes: &[u8]) -> RawProtectionScan {
    let mut scanner = RawProtectionScanner::new(bytes);
    let mut has_bom = false;
    if scanner.bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        has_bom = true;
        scanner.pos = 3;
    }
    if let Err(error) = scanner.scan_document() {
        scanner.scan.syntax_error = Some(error);
    }
    if scanner.scan.syntax_error.is_none() {
        scanner.skip_ws();
        if scanner.pos != scanner.bytes.len() {
            scanner.scan.syntax_error = Some("trailing characters after JSON value".to_string());
        }
    }
    if has_bom && scanner.scan.syntax_error.is_none() {
        scanner.scan.syntax_error = Some("UTF-8 BOM is not accepted in JSON".to_string());
    }
    scanner.scan
}

fn unsupported_schema_version_error(field: &RawSchemaValue) -> ProtectionError {
    let representation = field.representation.clone();
    structural_protection_error(
        "unsupported_protection_schema",
        "unsupported_schema_version",
        format!(
            "不支持的保护记录 schema_version（类型 {}，值 {}；拒绝自动降级/覆盖）",
            field.kind,
            field.safe_display()
        ),
        representation.clone(),
        json!({
            "expected_schema_version": PROTECTION_SCHEMA_VERSION,
            "actual_schema_version": representation,
            "schema_version_kind": field.kind,
            "schema_version_truncated": field.truncated,
        }),
    )
}

fn unsupported_number_error(schema_version: Value) -> ProtectionError {
    structural_protection_error(
        "unsupported_protection_number",
        "invalid_structure",
        "保护记录包含超出可支持范围的 JSON 数值（拒绝自动降级/覆盖）",
        schema_version,
        json!({
            "number_out_of_range": true,
        }),
    )
}

fn unsupported_depth_error(schema_version: Value, max_depth: usize) -> ProtectionError {
    structural_protection_error(
        "unsupported_protection_depth",
        "invalid_structure",
        "保护记录 JSON 嵌套深度超出支持上限（拒绝自动降级/覆盖）",
        schema_version,
        json!({
            "max_depth": max_depth,
            "depth_limit": MAX_PROTECTION_SCAN_DEPTH,
        }),
    )
}

fn parse_protection_file(bytes: &[u8]) -> Result<ProtectionFile, ProtectionError> {
    let scan = scan_protection_raw(bytes);
    let scan_schema_version = scan
        .schema_values
        .first()
        .map(|value| value.representation.clone())
        .unwrap_or(Value::Null);

    if let Some(field) = &scan.duplicate_key {
        return Err(structural_protection_error(
            "duplicate_key",
            "duplicate_json_key",
            "保护记录包含重复 JSON 键（拒绝自动降级/覆盖）",
            scan_schema_version,
            json!({
                "duplicate_key": true,
                "duplicate_field": field,
                "detail": "duplicate object key",
            }),
        ));
    }
    if let Some(field) = scan.schema_values.iter().find(|value| !value.exact_current) {
        return Err(unsupported_schema_version_error(field));
    }
    if let Some(detail) = scan.syntax_error {
        return Err(corrupt(
            "invalid_json",
            format!("保护记录不是有效 JSON：{detail}"),
            json!({
                "schema_version": scan_schema_version,
                "future_format": false,
                "detail": detail,
            }),
        ));
    }
    if scan.max_depth > MAX_PROTECTION_SCAN_DEPTH {
        return Err(unsupported_depth_error(scan_schema_version, scan.max_depth));
    }
    if let Some(field) = &scan.top_level_unknown_field {
        return Err(structural_protection_error(
            "unknown_protection_field",
            "invalid_structure",
            "保护记录包含未知字段（拒绝自动降级/覆盖）",
            scan_schema_version,
            json!({
                "unknown_field": field,
            }),
        ));
    }
    if scan.numeric_out_of_range {
        return Err(unsupported_number_error(scan_schema_version));
    }

    // Defense in depth: the raw scanner already classified duplicate keys,
    // unrepresentable numbers, depth and raw schema_version tokens without
    // relying on serde numeric conversion. Keep StrictJson and typed parsing as
    // the authoritative schema/checksum validator for accepted current-schema JSON.
    serde_json::from_slice::<StrictJson>(bytes).map_err(|error| {
        let detail = error.to_string();
        if detail.contains("duplicate object key") {
            structural_protection_error(
                "duplicate_key",
                "duplicate_json_key",
                "保护记录包含重复 JSON 键（拒绝自动降级/覆盖）",
                scan_schema_version.clone(),
                json!({
                    "duplicate_key": true,
                    "detail": "duplicate object key",
                }),
            )
        } else if detail.contains("number out of range") {
            unsupported_number_error(scan_schema_version.clone())
        } else {
            corrupt(
                "invalid_json",
                "保护记录不是有效 JSON",
                json!({
                    "schema_version": scan_schema_version.clone(),
                    "future_format": false,
                    "detail": bounded_serde_error_summary(&error, "invalid JSON"),
                }),
            )
        }
    })?;

    let file: ProtectionFile = serde_json::from_slice(bytes).map_err(|error| {
        let detail = error.to_string();
        if detail.contains("unknown field") {
            let field = unknown_field_from_message(&detail)
                .unwrap_or_else(|| "<unknown>".to_string());
            structural_protection_error(
                "unknown_protection_field",
                "invalid_structure",
                "保护记录包含未知字段（拒绝自动降级/覆盖）",
                scan_schema_version.clone(),
                json!({
                    "unknown_field": field,
                    "detail": truncate_utf8_bytes(
                        &format!("unknown field: {field}"),
                        MAX_PROTECTION_ERROR_DETAIL_BYTES,
                    ),
                }),
            )
        } else if detail.contains("unknown variant") {
            let variant = unknown_variant_from_message(&detail)
                .unwrap_or_else(|| "<unknown>".to_string());
            structural_protection_error(
                "unknown_protection_enum",
                "invalid_structure",
                "保护记录包含未知枚举值（拒绝自动降级/覆盖）",
                scan_schema_version.clone(),
                json!({
                    "unknown_variant": variant,
                    "detail": truncate_utf8_bytes(
                        &format!("unknown variant: {variant}"),
                        MAX_PROTECTION_ERROR_DETAIL_BYTES,
                    ),
                }),
            )
        } else if detail.contains("number out of range") {
            unsupported_number_error(scan_schema_version.clone())
        } else {
            corrupt(
                "invalid_structure",
                "保护记录结构无效",
                json!({
                    "schema_version": scan_schema_version.clone(),
                    "future_format": false,
                    "detail": bounded_serde_error_summary(&error, "invalid structure"),
                }),
            )
        }
    })?;
    if file.schema_version != PROTECTION_SCHEMA_VERSION {
        return Err(structural_protection_error(
            "unsupported_protection_schema",
            "unsupported_schema_version",
            format!(
                "不支持的保护记录 schema_version {}（拒绝自动降级/覆盖）",
                file.schema_version
            ),
            scan_schema_version.clone(),
            json!({
                "expected_schema_version": PROTECTION_SCHEMA_VERSION,
                "actual_schema_version": file.schema_version,
                "schema_version": scan_schema_version,
            }),
        ));
    }
    for (revision_id, state) in &file.revisions {
        if state.revision_id != *revision_id {
            return Err(corrupt(
                "revision_state_key_mismatch",
                "保护记录键与内部 revision_id 不一致",
                json!({
                    "key_revision_id": revision_id,
                    "state_revision_id": state.revision_id,
                    "schema_version": scan_schema_version.clone(),
                    "future_format": false,
                }),
            ));
        }
        for lock in state.locks.iter().chain(state.local_locks.iter()) {
            if lock.project_id != file.project_id {
                return Err(corrupt(
                    "lock_project_mismatch",
                    "保护锁记录的 project_id 与文件不一致",
                    json!({
                        "lock_id": lock.lock_id,
                        "lock_project_id": lock.project_id,
                        "file_project_id": file.project_id,
                        "schema_version": scan_schema_version.clone(),
                        "future_format": false,
                    }),
                ));
            }
            if lock.revision_id != *revision_id && state.local_locks.iter().any(|l| l.lock_id == lock.lock_id)
            {
                return Err(corrupt(
                    "local_lock_revision_mismatch",
                    "本地锁记录的 revision_id 与所在版本不一致",
                    json!({
                        "lock_id": lock.lock_id,
                        "lock_revision_id": lock.revision_id,
                        "state_revision_id": revision_id,
                        "schema_version": scan_schema_version.clone(),
                        "future_format": false,
                    }),
                ));
            }
        }
        for edit in &state.manual_caption_edits {
            if edit.project_id != file.project_id {
                return Err(corrupt(
                    "manual_edit_project_mismatch",
                    "人工改字记录的 project_id 与文件不一致",
                    json!({
                        "edit_id": edit.edit_id,
                        "edit_project_id": edit.project_id,
                        "file_project_id": file.project_id,
                        "schema_version": scan_schema_version.clone(),
                        "future_format": false,
                    }),
                ));
            }
        }
    }
    let expected_checksum = compute_file_checksum(&file)?;
    if file.checksum != expected_checksum {
        return Err(corrupt(
            "checksum_mismatch",
            "保护记录校验和不一致",
            json!({
                "expected_checksum": expected_checksum,
                "actual_checksum": file.checksum,
                "schema_version": scan_schema_version,
                "future_format": false,
            }),
        ));
    }
    Ok(file)
}

fn no_valid_copy_error(
    main_error: Option<&ProtectionError>,
    backup_error: Option<&ProtectionError>,
) -> ProtectionError {
    let describe = |error: Option<&ProtectionError>| -> Value {
        match error {
            Some(error) => json!({
                "code": error.code.as_str(),
                "reason": error.context.get("reason").cloned().unwrap_or(Value::Null),
                "context": error.context,
            }),
            None => json!({"missing": true}),
        }
    };
    corrupt(
        "main_and_backup_corrupt",
        "保护记录主文件与备份均无有效可恢复副本，无法自动修复；保留原文件并要求人工修复",
        json!({
            "main_file": PROTECTION_FILE,
            "backup_file": PROTECTION_BACKUP_FILE,
            "main_error": describe(main_error),
            "backup_error": describe(backup_error),
            "repairable": false,
            "retryable": false,
            "repair_action": "manual_repair_required",
            "repaired": false,
            "main_preserved": true,
            "backup_preserved": true,
        }),
    )
}


fn mark_backup_recovery_error(mut error: ProtectionError) -> ProtectionError {
    if let Some(object) = error.context.as_object_mut() {
        object.insert("source".into(), json!(PROTECTION_BACKUP_FILE));
        object.insert("repairable".into(), json!(false));
        object.insert("retryable".into(), json!(false));
    }
    error
}

fn backup_recovery_check(
    backup: &ProtectionFile,
    project: &Project,
) -> Result<(), ProtectionError> {
    if backup.project_id != project.id {
        return Err(ProtectionError::new(
            ProtectionErrorCode::ProjectMismatch,
            PROTECTION_FILE,
            format!(
                "备份保护记录项目 {} 与项目 {} 不一致，无法自动恢复",
                backup.project_id, project.id
            ),
        )
        .with_context(json!({
            "reason": "protection_project_mismatch",
            "source": PROTECTION_BACKUP_FILE,
            "repairable": false,
            "retryable": false,
        })));
    }
    let missing_revisions: Vec<Uuid> = project
        .revisions
        .iter()
        .filter(|revision| !backup.revisions.contains_key(&revision.id))
        .map(|revision| revision.id)
        .collect();
    if !missing_revisions.is_empty() {
        return Err(ProtectionError::new(
            ProtectionErrorCode::UnrepairableProtection,
            PROTECTION_FILE,
            "备份保护记录缺少当前项目版本的完整状态，无法证明可安全恢复；保留主/备份原件并要求人工修复",
        )
        .with_context(json!({
            "reason": "stale_backup_missing_revision",
            "missing_revisions": missing_revisions,
            "source": PROTECTION_BACKUP_FILE,
            "repairable": false,
            "retryable": false,
        })));
    }
    build_expected_states(backup, project, true)
        .map(|_| ())
        .map_err(mark_backup_recovery_error)
}

fn read_main_file_for_project(
    dir: &Path,
    project: Option<&Project>,
) -> Result<Option<ProtectionFile>, ProtectionError> {
    ensure_safe_protection_parent(dir)?;
    let main_slot = read_regular_optional(&protect_path(dir, PROTECTION_FILE))?;
    let backup_slot = read_regular_optional(&protect_path(dir, PROTECTION_BACKUP_FILE))?;
    match (main_slot, backup_slot) {
        (None, None) => Ok(None),
        (Some(main_bytes), backup_opt) => match parse_protection_file(&main_bytes)
            .map_err(|error| annotate_protection_source(error, "main", PROTECTION_FILE))
        {
            Ok(main) => {
                if let Some(backup_bytes) = backup_opt {
                    match parse_protection_file(&backup_bytes).map_err(|error| {
                        annotate_protection_source(error, "backup", PROTECTION_BACKUP_FILE)
                    }) {
                        Ok(backup) => {
                            if main != backup {
                                return Err(corrupt(
                                    "main_backup_mismatch",
                                    "保护记录主文件与备份内容不一致，修复前拒绝有风险写入",
                                    json!({
                                        "main_checksum": main.checksum,
                                        "backup_checksum": backup.checksum,
                                        "main_file": PROTECTION_FILE,
                                        "backup_file": PROTECTION_BACKUP_FILE,
                                        "source": "main_and_backup",
                                        "repairable": false,
                                        "retryable": false,
                                    }),
                                ));
                            }
                        }
                        Err(backup_error) => {
                            // Future/unknown schema, unknown fields, duplicate
                            // keys or unknown enum values are never ordinary
                            // corruption: fail closed and preserve both files
                            // byte-for-byte instead of overwriting backup.
                            if is_unmigratable_protection_error(&backup_error) {
                                return Err(backup_error);
                            }
                            // Main is valid self-consistent regular file; an
                            // ordinary same-format corrupt/malformed regular
                            // backup is rebuilt by normal atomic commit/repair.
                        }
                    }
                }
                Ok(Some(main))
            }
            Err(main_error) => {
                if is_unmigratable_protection_error(&main_error) {
                    return Err(main_error);
                }
                let Some(backup_bytes) = backup_opt else {
                    return Err(no_valid_copy_error(Some(&main_error), None));
                };
                let backup = match parse_protection_file(&backup_bytes).map_err(|error| {
                    annotate_protection_source(error, "backup", PROTECTION_BACKUP_FILE)
                }) {
                    Ok(backup) => backup,
                    Err(backup_error) => {
                        if is_unmigratable_protection_error(&backup_error) {
                            return Err(backup_error);
                        }
                        return Err(no_valid_copy_error(Some(&main_error), Some(&backup_error)));
                    }
                };
                if let Some(project) = project
                    && let Err(recovery_error) = backup_recovery_check(&backup, project)
                {
                    return Err(recovery_error);
                }
                let mut context = match main_error.context {
                    Value::Object(map) => map,
                    _ => Map::new(),
                };
                context.insert("source".into(), json!("main"));
                context.insert("file".into(), json!(PROTECTION_FILE));
                context.insert("recoverable_from_backup".into(), json!(true));
                context.insert("backup_checksum".into(), json!(backup.checksum));
                context.insert("repairable".into(), json!(true));
                context.insert("retryable".into(), json!(false));
                Err(ProtectionError {
                    code: main_error.code,
                    path: main_error.path,
                    message: main_error.message,
                    context: Value::Object(context),
                    retryable: false,
                })
            }
        },
        (None, Some(backup_bytes)) => {
            let backup = match parse_protection_file(&backup_bytes).map_err(|error| {
                annotate_protection_source(error, "backup", PROTECTION_BACKUP_FILE)
            }) {
                Ok(backup) => backup,
                Err(backup_error) => {
                    if is_unmigratable_protection_error(&backup_error) {
                        return Err(backup_error);
                    }
                    return Err(no_valid_copy_error(None, Some(&backup_error)));
                }
            };
            if let Some(project) = project
                && let Err(recovery_error) = backup_recovery_check(&backup, project)
            {
                return Err(recovery_error);
            }
            Err(corrupt(
                "main_missing_backup_present",
                "保护记录主文件缺失但备份仍存在，修复前拒绝有风险写入",
                json!({
                    "main_file": PROTECTION_FILE,
                    "backup_file": PROTECTION_BACKUP_FILE,
                    "backup_checksum": backup.checksum,
                    "source": "backup",
                    "repairable": true,
                    "retryable": false,
                }),
            ))
        }
    }
}


fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), ProtectionError> {
    let dir = path.parent().ok_or_else(|| {
        ProtectionError::new(
            ProtectionErrorCode::Storage,
            PROTECTION_FILE,
            format!("保护记录路径缺少目录（{}）", protect_file_label(path)),
        )
    })?;
    ensure_safe_protection_parent(dir)?;
    if let Ok(meta) = fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.file_type().is_file())
    {
        return Err(corrupt(
            "invalid_file_type",
            format!("{} 不是可写普通文件", protect_file_label(path)),
            json!({"repairable": false, "retryable": false}),
        ));
    }
    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|error| {
        ProtectionError::new(
            ProtectionErrorCode::Storage,
            PROTECTION_FILE,
            format!("无法创建保护记录临时文件（{}）", safe_io_error(&error)),
        )
        .retryable(true)
    })?;
    temp.as_file_mut().write_all(bytes).map_err(|error| {
        ProtectionError::new(
            ProtectionErrorCode::Storage,
            PROTECTION_FILE,
            format!("无法写入保护记录（{}）", safe_io_error(&error)),
        )
        .retryable(true)
    })?;
    temp.as_file_mut().flush().map_err(|error| {
        ProtectionError::new(
            ProtectionErrorCode::Storage,
            PROTECTION_FILE,
            format!("无法刷新保护记录（{}）", safe_io_error(&error)),
        )
        .retryable(true)
    })?;
    temp.as_file().sync_all().map_err(|error| {
        ProtectionError::new(
            ProtectionErrorCode::Storage,
            PROTECTION_FILE,
            format!("无法同步保护记录（{}）", safe_io_error(&error)),
        )
        .retryable(true)
    })?;
    temp.persist(path).map_err(|error| {
        ProtectionError::new(
            ProtectionErrorCode::Storage,
            PROTECTION_FILE,
            format!("无法原子保存保护记录（{}）", safe_io_error(&error.error)),
        )
        .retryable(true)
    })?;
    Ok(())
}

fn capture_rollback(dir: &Path) -> Result<ProtectionRollback, ProtectionError> {
    let main = read_regular_optional(&protect_path(dir, PROTECTION_FILE))?;
    let backup = read_regular_optional(&protect_path(dir, PROTECTION_BACKUP_FILE))?;
    Ok(ProtectionRollback {
        dir: dir.to_path_buf(),
        main,
        backup,
    })
}

fn restore_rollback_bytes(rollback: &ProtectionRollback) -> Result<(), ProtectionError> {
    let main_path = protect_path(&rollback.dir, PROTECTION_FILE);
    let backup_path = protect_path(&rollback.dir, PROTECTION_BACKUP_FILE);
    match &rollback.main {
        Some(bytes) => atomic_write_bytes(&main_path, bytes)?,
        None => match fs::remove_file(&main_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(ProtectionError::new(
                    ProtectionErrorCode::Storage,
                    PROTECTION_FILE,
                    format!("无法回滚保护记录（{}）", safe_io_error(&error)),
                )
                .retryable(true));
            }
        },
    }
    match &rollback.backup {
        Some(bytes) => atomic_write_bytes(&backup_path, bytes)?,
        None => match fs::remove_file(&backup_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(ProtectionError::new(
                    ProtectionErrorCode::Storage,
                    PROTECTION_BACKUP_FILE,
                    format!("无法回滚保护备份（{}）", safe_io_error(&error)),
                )
                .retryable(true));
            }
        },
    }
    Ok(())
}

fn write_file_pair(dir: &Path, file: &ProtectionFile) -> Result<(), ProtectionError> {
    let mut with_checksum = file.clone();
    with_checksum.checksum = compute_file_checksum(&with_checksum)?;
    let mut bytes = serde_json::to_vec_pretty(&with_checksum).map_err(|error| {
        ProtectionError::new(
            ProtectionErrorCode::Storage,
            PROTECTION_FILE,
            format!("无法序列化保护记录：{error}"),
        )
    })?;
    bytes.push(b'\n');
    atomic_write_bytes(&protect_path(dir, PROTECTION_FILE), &bytes)?;
    atomic_write_bytes(&protect_path(dir, PROTECTION_BACKUP_FILE), &bytes)?;
    Ok(())
}

fn write_file_pair_with_rollback(
    dir: &Path,
    file: &ProtectionFile,
) -> Result<ProtectionRollback, ProtectionError> {
    let rollback = capture_rollback(dir)?;
    if let Err(error) = write_file_pair(dir, file) {
        let _ = restore_rollback_bytes(&rollback);
        return Err(error);
    }
    Ok(rollback)
}

// ---------------------------------------------------------------------------
// Geometry / projection helpers
// ---------------------------------------------------------------------------

fn speed_is_one(speed: f32) -> bool {
    (speed - 1.0).abs() < 1e-4
}

fn speeds_equal(left: f32, right: f32) -> bool {
    left == right || (left - right).abs() < 1e-6
}

fn timeline_offset_from_source(offset: i64, speed: f32) -> i64 {
    if speed_is_one(speed) || !speed.is_finite() || speed.abs() < 1e-9 {
        offset
    } else {
        ((offset as f64) / f64::from(speed)).round() as i64
    }
}

fn source_offset_from_timeline(offset: i64, speed: f32) -> i64 {
    if speed_is_one(speed) || !speed.is_finite() {
        offset
    } else {
        ((offset as f64) * f64::from(speed)).round() as i64
    }
}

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

#[derive(Clone, Copy)]
struct SpanMap {
    b_start: i64,
    b_end: i64,
    a_start: i64,
    a_end: i64,
    speed_changed: bool,
}

fn source_ranges_overlap(left_in: i64, left_out: i64, right_in: i64, right_out: i64) -> bool {
    left_in < right_out && right_in < left_out
}

fn build_span_maps(
    parent: &Revision,
    child: &Revision,
) -> (Vec<SpanMap>, HashSet<Uuid>) {
    let parent_by_id: HashMap<Uuid, &Clip> =
        parent.clips.iter().map(|clip| (clip.id, clip)).collect();
    let mut spans = Vec::new();
    let mut derived = HashSet::new();
    for child_clip in &child.clips {
        let origin = if let Some(parent_clip) = parent_by_id.get(&child_clip.id) {
            Some(*parent_clip)
        } else {
            let candidates: Vec<&Clip> = parent
                .clips
                .iter()
                .filter(|parent_clip| {
                    parent_clip.asset_id == child_clip.asset_id
                        && child_clip.in_frame >= parent_clip.in_frame
                        && child_clip.out_frame <= parent_clip.out_frame
                        && !child.clips.iter().any(|other| {
                            other.id == parent_clip.id
                                && other.asset_id == parent_clip.asset_id
                                && source_ranges_overlap(
                                    child_clip.in_frame,
                                    child_clip.out_frame,
                                    other.in_frame,
                                    other.out_frame,
                                )
                        })
                })
                .collect();
            if candidates.len() == 1 { Some(candidates[0]) } else { None }
        };
        let Some(old) = origin else {
            continue;
        };
        let src_start = child_clip.in_frame.max(old.in_frame);
        let src_end = child_clip.out_frame.min(old.out_frame);
        if src_start >= src_end {
            continue;
        }
        if old.speed <= 0.0 || child_clip.speed <= 0.0 {
            continue;
        }
        let b_start =
            old.start_frame + timeline_offset_from_source(src_start - old.in_frame, old.speed);
        let b_end = (old.start_frame + timeline_offset_from_source(src_end - old.in_frame, old.speed))
            .max(b_start + 1)
            .min(old.end_frame());
        let a_start = child_clip.start_frame
            + timeline_offset_from_source(src_start - child_clip.in_frame, child_clip.speed);
        let a_end = (child_clip.start_frame
            + timeline_offset_from_source(src_end - child_clip.in_frame, child_clip.speed))
        .max(a_start + 1)
        .min(child_clip.end_frame());
        derived.insert(child_clip.id);
        spans.push(SpanMap {
            b_start,
            b_end,
            a_start,
            a_end,
            speed_changed: !speeds_equal(old.speed, child_clip.speed),
        });
    }
    (spans, derived)
}

fn has_inserted_clip_between(
    parent: &Revision,
    child: &Revision,
    derived: &HashSet<Uuid>,
) -> bool {
    let derived_ranges: Vec<(i64, i64)> = child
        .clips
        .iter()
        .filter(|clip| derived.contains(&clip.id))
        .map(|clip| (clip.start_frame, clip.end_frame()))
        .collect();
    if derived_ranges.is_empty() {
        return false;
    }
    let min_start = derived_ranges.iter().map(|(s, _)| *s).min().unwrap_or(0);
    let max_end = derived_ranges.iter().map(|(_, e)| *e).max().unwrap_or(0);
    let _ = parent;
    child.clips.iter().any(|clip| {
        if derived.contains(&clip.id) {
            return false;
        }
        let start = clip.start_frame;
        let end = clip.end_frame();
        (start > 0 && start < max_end) || (start == 0 && min_start > 0 && end <= min_start)
    })
}

fn project_interval_full(
    start: i64,
    end: i64,
    spans: &[SpanMap],
    total: i64,
    bridge_insertions: bool,
) -> Option<(i64, i64)> {
    if start >= end || total <= 0 {
        return None;
    }
    // Require full coverage of the parent interval by surviving spans; a cut
    // through a manual caption or a speed change makes the projection unsafe.
    let mut coverage: Vec<(i64, i64)> = spans
        .iter()
        .filter_map(|span| {
            let s = start.max(span.b_start);
            let e = end.min(span.b_end);
            (s < e).then_some((s, e))
        })
        .collect();
    if coverage.is_empty() {
        return None;
    }
    coverage.sort_unstable();
    let mut cursor = start;
    let mut touched = false;
    for (s, e) in coverage {
        if s > cursor {
            return None;
        }
        if e > cursor {
            cursor = e;
            touched = true;
        }
    }
    if !touched || cursor < end {
        return None;
    }
    if spans.iter().any(|span| {
        span.speed_changed && start.max(span.b_start) < end.min(span.b_end)
    }) {
        return None;
    }
    let mut pieces: Vec<(i64, i64, i64)> = Vec::new();
    let mut prev_overlap: Option<(usize, i64)> = None;
    for (span_index, sp) in spans.iter().enumerate() {
        let ov_s = start.max(sp.b_start);
        let ov_e = end.min(sp.b_end);
        if ov_s >= ov_e {
            continue;
        }
        let b_len = sp.b_end.checked_sub(sp.b_start).filter(|&len| len > 0)?;
        let a_len = sp.a_end.checked_sub(sp.a_start).filter(|&len| len > 0)?;
        let m_s_offset = ov_s
            .checked_sub(sp.b_start)
            .and_then(|offset| map_span_offset(offset, b_len, a_len))?;
        let last_a_offset = a_len.checked_sub(1)?;
        let m_s = sp.a_start.checked_add(m_s_offset.min(last_a_offset))?;
        let m_e_offset = ov_e
            .checked_sub(sp.b_start)
            .and_then(|offset| map_span_offset(offset, b_len, a_len))?;
        let a_end = sp.a_start.checked_add(a_len)?;
        let min_m_e = m_s.checked_add(1)?;
        let m_e = sp
            .a_start
            .checked_add(m_e_offset)
            .map(|end| end.min(a_end).max(min_m_e))?;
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
    if pieces.len() != 1 {
        return None;
    }
    let (mut best_s, mut best_e, front_trim) = pieces.remove(0);
    if front_trim != 0 {
        return None;
    }
    best_s = best_s.clamp(0, total - 1);
    best_e = best_e.clamp(best_s + 1, total);
    (best_e > best_s).then_some((best_s, best_e))
}

fn caption_source_anchor(
    revision: &Revision,
    range: ProtectionRange,
) -> Option<CaptionSourceAnchor> {
    if !range.is_non_empty() {
        return None;
    }
    let clip = revision.clips.iter().find(|clip| {
        clip.start_frame <= range.start_frame && range.end_frame <= clip.end_frame()
    })?;
    let src_start =
        clip.in_frame + source_offset_from_timeline(range.start_frame - clip.start_frame, clip.speed);
    let src_end =
        clip.in_frame + source_offset_from_timeline(range.end_frame - clip.start_frame, clip.speed);
    let src_start = src_start.clamp(clip.in_frame, clip.out_frame);
    let src_end = src_end.clamp(src_start, clip.out_frame);
    if src_end <= src_start {
        return None;
    }
    Some(CaptionSourceAnchor {
        clip_id: clip.id,
        asset_id: clip.asset_id,
        source_id: clip.asset_id.to_string(),
        speed: clip.speed,
        source_range: ProtectionRange::new(src_start, src_end),
    })
}

fn deterministic_uuid(tag: &str) -> Uuid {
    let hex = sha256_hex(tag.as_bytes());
    let mut bytes = [0u8; 16];
    for index in 0..16 {
        let start = index * 2;
        bytes[index] = u8::from_str_radix(&hex[start..start + 2], 16).unwrap_or(0);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

// ---------------------------------------------------------------------------
// Target resolution
// ---------------------------------------------------------------------------

fn resolve_expected_revision(
    project: &Project,
    raw: &str,
) -> Result<Uuid, ProtectionError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || raw != raw.trim()
        || raw.len() > MAX_LABEL_LEN
        || raw.chars().any(char::is_control)
    {
        return Err(invalid_request(
            "$.expected_revision",
            "expected_revision 必须是固定版本号或版本 UUID",
            "invalid_expected_revision",
        ));
    }
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "current" | "latest" | "null" | "none" | "empty"
    ) {
        return Err(invalid_request(
            "$.expected_revision",
            "expected_revision 必须是固定版本号或版本 UUID，不能使用 current/latest 等浮动别名",
            "non_fixed_expected_revision",
        ));
    }
    project.resolve_revision_id(trimmed).map_err(|error| {
        ProtectionError::new(
            ProtectionErrorCode::RevisionNotFound,
            "$.expected_revision",
            format!("找不到指定版本「{trimmed}」"),
        )
        .with_context(json!({
            "reason": "revision_not_found",
            "expected_revision": raw,
            "detail": error.to_string(),
            "retryable": false,
        }))
    })
}

fn resolve_clip_in_revision<'a>(
    revision: &'a Revision,
    raw: &str,
) -> Result<&'a Clip, ProtectionError> {
    let id = project::resolve_clip_id(&revision.clips, raw).map_err(|error| {
        invalid_request(
            "$.object.clip",
            format!("找不到保护对象片段「{raw}」：{error}"),
            "unknown_clip",
        )
    })?;
    revision.clips.iter().find(|clip| clip.id == id).ok_or_else(|| {
        invalid_request(
            "$.object.clip",
            format!("找不到保护对象片段「{raw}」"),
            "unknown_clip",
        )
    })
}

fn clip_target_for_range(
    clip: &Clip,
    kind: ProtectionTargetKind,
    source_range: ProtectionRange,
    sentence_id: Option<String>,
    word_ids: Vec<String>,
    snapshot_id: Option<String>,
) -> ProtectionTarget {
    let timeline_start = clip.start_frame
        + timeline_offset_from_source(source_range.start_frame - clip.in_frame, clip.speed);
    let timeline_end = clip.start_frame
        + timeline_offset_from_source(source_range.end_frame - clip.in_frame, clip.speed);
    ProtectionTarget {
        kind,
        clip_id: clip.id,
        asset_id: clip.asset_id,
        source_id: clip.asset_id.to_string(),
        clip_source_in_frame: clip.in_frame,
        clip_source_out_frame: clip.out_frame,
        speed: clip.speed,
        source_range,
        timeline_range: ProtectionRange::new(timeline_start, timeline_end),
        sentence_id,
        word_ids,
        snapshot_id,
    }
}

fn timeline_range_to_source(
    clip: &Clip,
    start_frame: i64,
    end_frame: i64,
) -> Result<ProtectionRange, ProtectionError> {
    if start_frame < clip.start_frame || end_frame > clip.end_frame() || start_frame >= end_frame {
        return Err(invalid_request(
            "$.object",
            format!("保护区间 {start_frame}..{end_frame} 不在片段 {} 的时间线范围 {}..{} 内",
                clip.id, clip.start_frame, clip.end_frame()),
            "range_outside_clip",
        ));
    }
    let src_start =
        clip.in_frame + source_offset_from_timeline(start_frame - clip.start_frame, clip.speed);
    let src_end =
        clip.in_frame + source_offset_from_timeline(end_frame - clip.start_frame, clip.speed);
    let src_start = src_start.clamp(clip.in_frame, clip.out_frame - 1);
    let src_end = src_end.clamp(src_start + 1, clip.out_frame);
    let round_start = clip.start_frame
        + timeline_offset_from_source(src_start - clip.in_frame, clip.speed);
    let round_end =
        clip.start_frame + timeline_offset_from_source(src_end - clip.in_frame, clip.speed);
    if round_start != start_frame || round_end != end_frame {
        return Err(invalid_request(
            "$.object",
            "保护时间线范围在该倍速下无法精确往返到源帧边界",
            "non_integral_lock_range",
        )
        .with_context(json!({
            "reason": "non_integral_lock_range",
            "requested_timeline_range": [start_frame, end_frame],
            "roundtrip_timeline_range": [round_start, round_end],
            "clip_id": clip.id,
            "speed": clip.speed,
            "retryable": false,
        })));
    }
    Ok(ProtectionRange::new(src_start, src_end))
}

fn resolve_protection_targets(
    workspace: &Workspace,
    revision: &Revision,
    object: &ProtectionObjectInput,
) -> Result<Vec<ProtectionTarget>, ProtectionError> {
    match object {
        ProtectionObjectInput::Clip { clip } => {
            if clip.trim().is_empty() || clip.chars().any(char::is_control) {
                return Err(invalid_request("$.object.clip", "clip 不能为空", "invalid_clip"));
            }
            let clip = resolve_clip_in_revision(revision, clip)?;
            Ok(vec![clip_target_for_range(
                clip,
                ProtectionTargetKind::Clip,
                ProtectionRange::new(clip.in_frame, clip.out_frame),
                None,
                Vec::new(),
                None,
            )])
        }
        ProtectionObjectInput::Range {
            clip,
            start_frame,
            end_frame,
        } => {
            let clip = resolve_clip_in_revision(revision, clip)?;
            let source = timeline_range_to_source(clip, *start_frame, *end_frame)?;
            Ok(vec![clip_target_for_range(
                clip,
                ProtectionTargetKind::Range,
                source,
                None,
                Vec::new(),
                None,
            )])
        }
        ProtectionObjectInput::TimelineRange {
            start_frame,
            end_frame,
        } => {
            if *start_frame < 0 || *end_frame > revision.frames || start_frame >= end_frame {
                return Err(invalid_request(
                    "$.object",
                    format!("时间线保护范围 {start_frame}..{end_frame} 无效（版本共 {} 帧）", revision.frames),
                    "invalid_timeline_range",
                ));
            }
            let mut targets = Vec::new();
            for clip in &revision.clips {
                let from = (*start_frame).max(clip.start_frame);
                let to = (*end_frame).min(clip.end_frame());
                if from >= to {
                    continue;
                }
                let source = timeline_range_to_source(clip, from, to)?;
                targets.push(clip_target_for_range(
                    clip,
                    ProtectionTargetKind::Range,
                    source,
                    None,
                    Vec::new(),
                    None,
                ));
            }
            if targets.is_empty() {
                return Err(invalid_request(
                    "$.object",
                    "时间线保护范围没有覆盖任何主轨片段",
                    "empty_protection_range",
                ));
            }
            Ok(targets)
        }
        ProtectionObjectInput::Sentence {
            snapshot_id,
            clip,
            sentence,
        } => {
            let document = load_document_for_target(workspace, revision, snapshot_id)?;
            let clip_doc = find_document_clip(&document, clip)?;
            let sentence_doc = clip_doc
                .sentences
                .iter()
                .find(|item| item.sentence_id == sentence.trim())
                .ok_or_else(|| {
                    invalid_request(
                        "$.object.sentence",
                        format!("索引文稿中找不到句「{sentence}」"),
                        "unknown_sentence",
                    )
                })?;
            if sentence_doc.source_range.start_frame >= sentence_doc.source_range.end_frame || sentence_doc.degraded {
                return Err(invalid_request(
                    "$.object.sentence",
                    "该句已降级或没有可定位的源范围，不能建立保护投影",
                    "unprojectable_sentence",
                ));
            }
            let clip = revision
                .clips
                .iter()
                .find(|item| item.id == clip_doc.clip_uuid)
                .ok_or_else(|| {
                    invalid_request(
                        "$.object.clip",
                        "索引文稿引用的片段实例不在指定版本中",
                        "clip_instance_mismatch",
                    )
                })?;
            if clip.asset_id != clip_doc.asset_id {
                return Err(invalid_request(
                    "$.object",
                    "索引文稿的素材映射与版本片段不一致",
                    "asset_mapping_mismatch",
                ));
            }
            let source = ProtectionRange::new(
                sentence_doc.source_range.start_frame,
                sentence_doc.source_range.end_frame,
            );
            if !ProtectionRange::new(clip.in_frame, clip.out_frame).contains(source.start_frame, source.end_frame)
            {
                return Err(invalid_request(
                    "$.object.sentence",
                    "句源范围越出片段源区间",
                    "sentence_outside_clip",
                ));
            }
            Ok(vec![clip_target_for_range(
                clip,
                ProtectionTargetKind::Sentence,
                source,
                Some(sentence_doc.sentence_id.clone()),
                Vec::new(),
                Some(snapshot_id.clone()),
            )])
        }
        ProtectionObjectInput::WordRange {
            snapshot_id,
            clip,
            sentence,
            first,
            last_inclusive,
        } => {
            let document = load_document_for_target(workspace, revision, snapshot_id)?;
            let clip_doc = find_document_clip(&document, clip)?;
            let sentence_doc = clip_doc
                .sentences
                .iter()
                .find(|item| item.sentence_id == sentence.trim())
                .ok_or_else(|| {
                    invalid_request(
                        "$.object.sentence",
                        format!("索引文稿中找不到句「{sentence}」"),
                        "unknown_sentence",
                    )
                })?;
            let first_pos = sentence_doc
                .words
                .iter()
                .position(|word| word.word_id == first.trim())
                .ok_or_else(|| {
                    invalid_request(
                        "$.object.first",
                        format!("索引文稿中找不到词「{first}」"),
                        "unknown_word",
                    )
                })?;
            let last_pos = sentence_doc
                .words
                .iter()
                .position(|word| word.word_id == last_inclusive.trim())
                .ok_or_else(|| {
                    invalid_request(
                        "$.object.last_inclusive",
                        format!("索引文稿中找不到词「{last_inclusive}」"),
                        "unknown_word",
                    )
                })?;
            if first_pos > last_pos {
                return Err(invalid_request(
                    "$.object",
                    "词范围顺序颠倒",
                    "word_order_reversed",
                ));
            }
            if sentence_doc.degraded
                || sentence_doc.words[first_pos..=last_pos]
                    .iter()
                    .any(|word| word.degraded)
            {
                return Err(invalid_request(
                    "$.object",
                    "所选词包含降级/不可定位词，不能建立保护投影",
                    "unprojectable_word",
                ));
            }
            let word_ids: Vec<String> = sentence_doc.words[first_pos..=last_pos]
                .iter()
                .map(|word| word.word_id.clone())
                .collect();
            let source = ProtectionRange::new(
                sentence_doc.words[first_pos].source_range.start_frame,
                sentence_doc.words[last_pos].source_range.end_frame,
            );
            if !source.is_non_empty() {
                return Err(invalid_request(
                    "$.object",
                    "词范围源区间为空",
                    "empty_word_range",
                ));
            }
            let clip = revision
                .clips
                .iter()
                .find(|item| item.id == clip_doc.clip_uuid)
                .ok_or_else(|| {
                    invalid_request(
                        "$.object.clip",
                        "索引文稿引用的片段实例不在指定版本中",
                        "clip_instance_mismatch",
                    )
                })?;
            if clip.asset_id != clip_doc.asset_id
                || !ProtectionRange::new(clip.in_frame, clip.out_frame)
                    .contains(source.start_frame, source.end_frame)
            {
                return Err(invalid_request(
                    "$.object",
                    "词范围与版本片段源区间/素材不一致",
                    "word_outside_clip",
                ));
            }
            Ok(vec![clip_target_for_range(
                clip,
                ProtectionTargetKind::Word,
                source,
                Some(sentence_doc.sentence_id.clone()),
                word_ids,
                Some(snapshot_id.clone()),
            )])
        }
    }
}

fn load_document_for_target(
    workspace: &Workspace,
    revision: &Revision,
    snapshot_id: &str,
) -> Result<super::index::SpeechIndexDocument, ProtectionError> {
    let document = super::index::load_speech_index_document(workspace, snapshot_id).map_err(|error| {
        invalid_request(
            "$.object.snapshot_id",
            format!("无法载入保护对象引用的索引文稿：{}", error.message),
            "index_document_unavailable",
        )
        .with_context(json!({
            "reason": "index_document_unavailable",
            "snapshot_id": snapshot_id,
            "speech_error": error,
            "retryable": false,
        }))
    })?;
    if document.resolved_revision_id != revision.id {
        return Err(ProtectionError::new(
            ProtectionErrorCode::StaleRevision,
            "$.object.snapshot_id",
            format!(
                "索引文稿版本 {} 与目标版本 {} 不一致",
                document.resolved_revision_id, revision.id
            ),
        )
        .with_context(json!({
            "reason": "index_revision_mismatch",
            "snapshot_revision_id": document.resolved_revision_id,
            "target_revision_id": revision.id,
            "retryable": false,
        })));
    }
    Ok(document)
}

fn find_document_clip<'a>(
    document: &'a super::index::SpeechIndexDocument,
    raw: &str,
) -> Result<&'a super::index::SpeechIndexClipDocument, ProtectionError> {
    let trimmed = raw.trim();
    document
        .clips
        .iter()
        .find(|clip| {
            clip.clip_id == trimmed
                || clip.clip_uuid.to_string().eq_ignore_ascii_case(trimmed)
                || Uuid::parse_str(trimmed).ok() == Some(clip.clip_uuid)
        })
        .ok_or_else(|| {
            invalid_request(
                "$.object.clip",
                format!("索引文稿中找不到片段「{raw}」"),
                "unknown_index_clip",
            )
        })
}

// ---------------------------------------------------------------------------
// Projection / validation
// ---------------------------------------------------------------------------

fn lock_object_value(lock: &ProtectionLock, target: &ProtectionTarget, revision_id: Uuid) -> Value {
    json!({
        "lock_id": lock.lock_id,
        "lock_request_id": lock.request_id,
        "lock_revision_id": lock.revision_id,
        "revision_id": revision_id,
        "kind": target.kind,
        "clip_id": target.clip_id,
        "asset_id": target.asset_id,
        "source_id": target.source_id,
        "source_range": target.source_range,
        "timeline_range": target.timeline_range,
        "sentence_id": target.sentence_id,
        "word_ids": target.word_ids,
        "snapshot_id": target.snapshot_id,
    })
}

fn validate_and_project_lock(
    lock: &ProtectionLock,
    parent_revision: &Revision,
    child_revision: &Revision,
) -> Result<ProtectionLock, ProtectionError> {
    let mut projected_targets = Vec::with_capacity(lock.targets.len());
    let mut target_clip_ids = HashSet::new();
    for target in &lock.targets {
        let object = lock_object_value(lock, target, child_revision.id);
        let Some(child_clip) = child_revision.clips.iter().find(|clip| clip.id == target.clip_id) else {
            return Err(locked_region(
                "locked_clip_instance_missing",
                format!("保护对象绑定的片段实例 {} 在新版本中不存在", target.clip_id),
                object,
            ));
        };
        if child_clip.asset_id != target.asset_id
            || target.source_id != target.asset_id.to_string()
        {
            return Err(locked_region(
                "locked_source_changed",
                "保护对象引用的素材/来源在新版本中发生变化",
                object,
            ));
        }
        if !speeds_equal(child_clip.speed, target.speed) {
            return Err(locked_region(
                "locked_clip_speed_changed",
                "保护对象所在片段倍速发生变化，无法可靠投影",
                object,
            ));
        }
        match target.kind {
            ProtectionTargetKind::Clip => {
                if child_clip.in_frame != target.source_range.start_frame
                    || child_clip.out_frame != target.source_range.end_frame
                {
                    return Err(locked_region(
                        "locked_clip_modified",
                        "整段保护片段被裁切、拆分或替换",
                        object,
                    ));
                }
            }
            _ => {
                if !ProtectionRange::new(child_clip.in_frame, child_clip.out_frame)
                    .contains(target.source_range.start_frame, target.source_range.end_frame)
                {
                    return Err(locked_region(
                        "locked_source_range_removed",
                        "保护对象的源区间在新版本中被删除或裁切",
                        object,
                    ));
                }
            }
        }
        let new_tl_start = child_clip.start_frame
            + timeline_offset_from_source(
                target.source_range.start_frame - child_clip.in_frame,
                child_clip.speed,
            );
        let new_tl_end = child_clip.start_frame
            + timeline_offset_from_source(
                target.source_range.end_frame - child_clip.in_frame,
                child_clip.speed,
            );
        if new_tl_end <= new_tl_start
            || new_tl_start < child_clip.start_frame
            || new_tl_end > child_clip.end_frame()
        {
            return Err(locked_region(
                "locked_timeline_projection_invalid",
                "保护对象的源区间无法投影为有效时间线区间",
                object,
            ));
        }
        target_clip_ids.insert(child_clip.id);
        let mut next = target.clone();
        next.clip_source_in_frame = child_clip.in_frame;
        next.clip_source_out_frame = child_clip.out_frame;
        next.timeline_range = ProtectionRange::new(new_tl_start, new_tl_end);
        projected_targets.push(next);
    }
    if let Some(min_start) = projected_targets.iter().map(|t| t.timeline_range.start_frame).min()
        && let Some(max_end) = projected_targets.iter().map(|t| t.timeline_range.end_frame).max()
    {
        let parent_overall_start = lock
            .targets
            .iter()
            .map(|target| target.timeline_range.start_frame)
            .min()
            .unwrap_or(min_start);
        let parent_overall_end = lock
            .targets
            .iter()
            .map(|target| target.timeline_range.end_frame)
            .max()
            .unwrap_or(max_end);
        let parent_ids: HashSet<Uuid> =
            parent_revision.clips.iter().map(|item| item.id).collect();
        for clip in &child_revision.clips {
            if target_clip_ids.contains(&clip.id) || parent_ids.contains(&clip.id) {
                continue;
            }
            let overlaps_projected = clip.start_frame < max_end && min_start < clip.end_frame();
            let mut insertion_parent_point = None;
            for (parent_target, projected) in lock.targets.iter().zip(projected_targets.iter()) {
                if clip.end_frame() == projected.timeline_range.start_frame {
                    insertion_parent_point = Some(parent_target.timeline_range.start_frame);
                }
                if clip.start_frame == projected.timeline_range.end_frame {
                    insertion_parent_point = Some(parent_target.timeline_range.end_frame);
                }
            }
            let insertion_inside_parent_range = insertion_parent_point.is_some_and(|point| {
                point >= parent_overall_start && point < parent_overall_end
            });
            if overlaps_projected || insertion_inside_parent_range {
                let object = json!({
                    "lock_id": lock.lock_id,
                    "lock_request_id": lock.request_id,
                    "revision_id": child_revision.id,
                    "clip_id": clip.id,
                    "inserted_clip_timeline_range": [clip.start_frame, clip.end_frame()],
                    "locked_timeline_range": [min_start, max_end],
                    "parent_locked_timeline_range": [parent_overall_start, parent_overall_end],
                    "insertion_parent_point": insertion_parent_point,
                });
                return Err(locked_region(
                    "locked_range_inserted",
                    "新插入片段进入保护范围或遮挡保护区间起点，无法证明保护映射",
                    object,
                ));
            }
        }
    }
    Ok(ProtectionLock {
        targets: projected_targets,
        ..lock.clone()
    })
}

fn normalize_locks(mut locks: Vec<ProtectionLock>) -> Vec<ProtectionLock> {
    for lock in &mut locks {
        lock.targets.sort_by(|left, right| {
            (
                left.timeline_range.start_frame,
                left.timeline_range.end_frame,
                left.clip_id,
                left.kind as u8,
            )
                .cmp(&(
                    right.timeline_range.start_frame,
                    right.timeline_range.end_frame,
                    right.clip_id,
                    right.kind as u8,
                ))
        });
    }
    locks.sort_by_key(|lock| lock.lock_id);
    locks
}

fn normalize_manual_edits(mut edits: Vec<ManualCaptionEdit>) -> Vec<ManualCaptionEdit> {
    edits.sort_by_key(|edit| (edit.caption_id, edit.edit_id));
    edits
}

fn manual_edit_object(edit: &ManualCaptionEdit, child_revision: &Revision, actual: Option<Value>) -> Value {
    let mut object = json!({
        "edit_id": edit.edit_id,
        "edit_revision_id": edit.revision_id,
        "revision_id": child_revision.id,
        "caption_id": edit.caption_id,
        "expected_text": edit.text,
        "expected_timeline_range": edit.timeline_range,
        "transcript_asset": edit.transcript_asset,
        "source_anchor": edit.source_anchor,
    });
    if let Some(actual) = actual {
        object["actual"] = actual;
    }
    object
}

fn project_manual_caption_edits(
    parent_manual: &[ManualCaptionEdit],
    parent_revision: &Revision,
    child_revision: &Revision,
    spans: &[SpanMap],
    derived_child_ids: &HashSet<Uuid>,
    has_insertions: bool,
) -> Result<Vec<ManualCaptionEdit>, ProtectionError> {
    let clips_unchanged = parent_revision.clips == child_revision.clips;
    let mut projected = Vec::with_capacity(parent_manual.len());
    for edit in parent_manual {
        let actual_caption = child_revision
            .captions
            .iter()
            .find(|caption| caption.id == edit.caption_id);
        let Some(actual_caption) = actual_caption else {
            return Err(locked_region(
                "manual_caption_removed",
                format!("人工改写字幕 {} 在新版本中被删除", edit.caption_id),
                manual_edit_object(edit, child_revision, None),
            ));
        };
        if actual_caption.text != edit.text {
            return Err(locked_region(
                "manual_caption_overwritten",
                format!(
                    "拒绝覆盖人工改写字幕 {}：期望正文与记录一致",
                    edit.caption_id
                ),
                manual_edit_object(
                    edit,
                    child_revision,
                    Some(json!({"text": actual_caption.text})),
                ),
            ));
        }
        if actual_caption.transcript_asset != edit.transcript_asset {
            return Err(locked_region(
                "manual_caption_provenance_changed",
                "人工改写字幕的来源归属被改变",
                manual_edit_object(
                    edit,
                    child_revision,
                    Some(json!({"transcript_asset": actual_caption.transcript_asset})),
                ),
            ));
        }
        let actual_range =
            ProtectionRange::new(actual_caption.start_frame, actual_caption.end_frame);
        let expected_range = if clips_unchanged {
            Some((edit.timeline_range.start_frame, edit.timeline_range.end_frame))
        } else {
            project_interval_full(
                edit.timeline_range.start_frame,
                edit.timeline_range.end_frame,
                spans,
                child_revision.frames,
                has_insertions,
            )
        };
        let Some((exp_s, exp_e)) = expected_range else {
            return Err(locked_region(
                "manual_caption_projection_unprovable",
                format!("人工改写字幕 {} 的时间线范围无法完整投影到新版本", edit.caption_id),
                manual_edit_object(
                    edit,
                    child_revision,
                    Some(json!({
                        "timeline_range": actual_range,
                        "clip_speed_or_cut_changed": true,
                    })),
                ),
            ));
        };
        let expected_range = ProtectionRange::new(exp_s, exp_e);
        if actual_range != expected_range {
            return Err(locked_region(
                "manual_caption_moved_or_trimmed",
                format!("人工改写字幕 {} 的时间线范围被修改或间接裁切", edit.caption_id),
                manual_edit_object(
                    edit,
                    child_revision,
                    Some(json!({
                        "timeline_range": actual_range,
                        "expected_timeline_range": expected_range,
                    })),
                ),
            ));
        }
        if !clips_unchanged {
            for child_clip in &child_revision.clips {
                if derived_child_ids.contains(&child_clip.id) {
                    continue;
                }
                if child_clip.start_frame < expected_range.end_frame
                    && expected_range.start_frame < child_clip.end_frame()
                {
                    return Err(locked_region(
                        "manual_caption_insertion_unprovable",
                        format!("新插入片段穿过人工改写字幕 {} 的范围，拒绝静默改写", edit.caption_id),
                        manual_edit_object(
                            edit,
                            child_revision,
                            Some(json!({
                                "inserted_clip_id": child_clip.id,
                                "inserted_timeline_range": [child_clip.start_frame, child_clip.end_frame()],
                                "timeline_range": expected_range,
                            })),
                        ),
                    ));
                }
            }
        }
        let actual_anchor = caption_source_anchor(child_revision, actual_range);
        if let Some(expected_anchor) = &edit.source_anchor {
            let Some(actual_anchor) = actual_anchor.as_ref() else {
                return Err(locked_region(
                    "manual_caption_anchor_unprovable",
                    "人工改写字幕的片段/来源锚点在新版本中无法定位",
                    manual_edit_object(edit, child_revision, Some(json!({"timeline_range": actual_range}))),
                ));
            };
            if actual_anchor.clip_id != expected_anchor.clip_id
                || actual_anchor.asset_id != expected_anchor.asset_id
                || actual_anchor.source_id != expected_anchor.source_id
                || !speeds_equal(actual_anchor.speed, expected_anchor.speed)
                || actual_anchor.source_range != expected_anchor.source_range
            {
                return Err(locked_region(
                    "manual_caption_anchor_changed",
                    "人工改写字幕绑定的片段实例/来源/源区间发生变化",
                    manual_edit_object(
                        edit,
                        child_revision,
                        Some(json!({
                            "timeline_range": actual_range,
                            "source_anchor": actual_anchor,
                            "expected_source_anchor": expected_anchor,
                        })),
                    ),
                ));
            }
        }
        projected.push(ManualCaptionEdit {
            timeline_range: actual_range,
            source_anchor: if edit.source_anchor.is_some() {
                actual_anchor
            } else {
                caption_source_anchor(child_revision, actual_range)
            },
            ..edit.clone()
        });
    }
    Ok(projected)
}

fn new_manual_edits_for_child(
    parent_revision: Option<&Revision>,
    child_revision: &Revision,
    existing_manual_ids: &HashSet<Uuid>,
    project_id: Uuid,
) -> Vec<ManualCaptionEdit> {
    let Some(parent_revision) = parent_revision else {
        return Vec::new();
    };
    let parent_by_id: HashMap<Uuid, &project::Caption> = parent_revision
        .captions
        .iter()
        .map(|caption| (caption.id, caption))
        .collect();
    let mut edits = Vec::new();
    for caption in &child_revision.captions {
        if existing_manual_ids.contains(&caption.id) {
            continue;
        }
        let Some(parent_caption) = parent_by_id.get(&caption.id) else {
            continue;
        };
        if parent_caption.text == caption.text {
            continue;
        }
        let range = ProtectionRange::new(caption.start_frame, caption.end_frame);
        let edit_id = deterministic_uuid(&format!(
            "cutline-manual-caption:{}:{}:{}:{}",
            child_revision.id, caption.id, caption.text, caption.transcript_asset.map(|id| id.to_string()).unwrap_or_default()
        ));
        edits.push(ManualCaptionEdit {
            edit_id,
            project_id,
            revision_id: child_revision.id,
            caption_id: caption.id,
            transcript_asset: caption.transcript_asset,
            text: caption.text.clone(),
            timeline_range: range,
            source_anchor: caption_source_anchor(child_revision, range),
        });
    }
    edits
}

fn validate_local_lock_targets(
    lock: &ProtectionLock,
    revision: &Revision,
) -> Result<ProtectionLock, ProtectionError> {
    let mut normalized = lock.clone();
    for target in &mut normalized.targets {
        let Some(clip) = revision.clips.iter().find(|clip| clip.id == target.clip_id) else {
            return Err(local_lock_invalid(lock, target, revision, "local_lock_clip_missing"));
        };
        if clip.asset_id != target.asset_id || target.source_id != target.asset_id.to_string() {
            return Err(local_lock_invalid(lock, target, revision, "local_lock_source_mismatch"));
        }
        if !speeds_equal(clip.speed, target.speed) {
            return Err(local_lock_invalid(lock, target, revision, "local_lock_speed_mismatch"));
        }
        if target.kind == ProtectionTargetKind::Clip {
            if target.source_range
                != ProtectionRange::new(clip.in_frame, clip.out_frame)
            {
                return Err(local_lock_invalid(lock, target, revision, "local_lock_clip_range_mismatch"));
            }
        } else if !ProtectionRange::new(clip.in_frame, clip.out_frame)
            .contains(target.source_range.start_frame, target.source_range.end_frame)
        {
            return Err(local_lock_invalid(lock, target, revision, "local_lock_source_outside_clip"));
        }
        let tl_s = clip.start_frame
            + timeline_offset_from_source(
                target.source_range.start_frame - clip.in_frame,
                clip.speed,
            );
        let tl_e = clip.start_frame
            + timeline_offset_from_source(
                target.source_range.end_frame - clip.in_frame,
                clip.speed,
            );
        if target.timeline_range != ProtectionRange::new(tl_s, tl_e) {
            return Err(local_lock_invalid(lock, target, revision, "local_lock_timeline_mismatch"));
        }
        target.clip_source_in_frame = clip.in_frame;
        target.clip_source_out_frame = clip.out_frame;
    }
    Ok(normalized)
}

fn validate_local_lock(
    lock: &ProtectionLock,
    revision: &Revision,
    project_id: Uuid,
) -> Result<ProtectionLock, ProtectionError> {
    if lock.project_id != project_id || lock.revision_id != revision.id {
        return Err(inconsistent(
            "local_lock_identity_mismatch",
            "本地锁记录的项目/版本身份不一致",
            json!({
                "lock_id": lock.lock_id,
                "lock_project_id": lock.project_id,
                "lock_revision_id": lock.revision_id,
                "expected_project_id": project_id,
                "expected_revision_id": revision.id,
            }),
        ));
    }
    validate_local_lock_targets(lock, revision)
}

fn local_lock_invalid(
    lock: &ProtectionLock,
    target: &ProtectionTarget,
    revision: &Revision,
    reason: &str,
) -> ProtectionError {
    ProtectionError::new(
        ProtectionErrorCode::UnrepairableProtection,
        PROTECTION_FILE,
        "本地保护锁锚定的对象与所在版本不一致，无法自动修复",
    )
    .with_context(json!({
        "reason": reason,
        "repairable": false,
        "retryable": false,
        "lock_id": lock.lock_id,
        "revision_id": revision.id,
        "clip_id": target.clip_id,
        "source_range": target.source_range,
        "timeline_range": target.timeline_range,
    }))
}

fn derive_child_state(
    project_id: Uuid,
    parent_state: Option<&RevisionProtectionState>,
    parent_revision: Option<&Revision>,
    child_revision: &Revision,
    capture_manual: bool,
    local_locks: Vec<ProtectionLock>,
    local_unlocks: Vec<Uuid>,
) -> Result<RevisionProtectionState, ProtectionError> {
    let (spans, derived_child_ids) = match parent_revision {
        Some(parent) => build_span_maps(parent, child_revision),
        None => (Vec::new(), HashSet::new()),
    };
    let has_insertions = parent_revision.is_some_and(|parent| {
        has_inserted_clip_between(parent, child_revision, &derived_child_ids)
    });
    let mut projected_locks = Vec::new();
    let mut projected_manual = Vec::new();
    if let Some(parent_state) = parent_state {
        let Some(parent_revision) = parent_revision else {
            return Err(inconsistent(
                "parent_revision_missing",
                "父版保护状态存在但项目中找不到父版本",
                json!({"child_revision_id": child_revision.id}),
            ));
        };
        for lock in &parent_state.locks {
            projected_locks.push(validate_and_project_lock(lock, parent_revision, child_revision)?);
        }
        projected_manual = project_manual_caption_edits(
            &parent_state.manual_caption_edits,
            parent_revision,
            child_revision,
            &spans,
            &derived_child_ids,
            has_insertions,
        )?;
    } else if parent_revision.is_some() {
        return Err(inconsistent(
            "parent_state_missing",
            "项目父版本缺少保护状态记录",
            json!({
                "parent_revision_id": parent_revision.map(|r| r.id),
                "child_revision_id": child_revision.id,
            }),
        ));
    }
    let unlock_set: HashSet<Uuid> = local_unlocks.iter().copied().collect();
    projected_locks.retain(|lock| !unlock_set.contains(&lock.lock_id));
    let existing_manual_ids: HashSet<Uuid> = projected_manual
        .iter()
        .map(|edit| edit.caption_id)
        .collect();
    if capture_manual {
        projected_manual.extend(new_manual_edits_for_child(
            parent_revision,
            child_revision,
            &existing_manual_ids,
            project_id,
        ));
    }
    let mut normalized_local_locks = Vec::with_capacity(local_locks.len());
    for lock in local_locks {
        if unlock_set.contains(&lock.lock_id) {
            continue;
        }
        let validated = validate_local_lock(&lock, child_revision, project_id)?;
        if let Some(existing) = projected_locks.iter().find(|item| item.lock_id == lock.lock_id) {
            return Err(inconsistent(
                "local_lock_duplicate_id",
                "本地锁 id 与父版投影锁重复",
                json!({"lock_id": existing.lock_id, "revision_id": child_revision.id}),
            ));
        }
        normalized_local_locks.push(validated.clone());
        projected_locks.push(validated);
    }
    let mut normalized_unlocks: Vec<Uuid> = local_unlocks;
    normalized_unlocks.sort_unstable();
    normalized_unlocks.dedup();
    normalized_local_locks.sort_by_key(|lock| lock.lock_id);
    Ok(RevisionProtectionState {
        revision_id: child_revision.id,
        parent: child_revision.parent,
        manual_capture_enabled: capture_manual,
        locks: normalize_locks(projected_locks),
        manual_caption_edits: normalize_manual_edits(projected_manual),
        local_locks: normalized_local_locks,
        local_unlocks: normalized_unlocks,
    })
}

// ---------------------------------------------------------------------------
// Consistency / repair
// ---------------------------------------------------------------------------

struct ExpectedBuild {
    states: BTreeMap<Uuid, RevisionProtectionState>,
    missing: Vec<Uuid>,
    mismatched: Vec<Uuid>,
    orphans: Vec<Uuid>,
}

fn revision_order(project: &Project) -> Vec<&Revision> {
    let mut revisions: Vec<&Revision> = project.revisions.iter().collect();
    revisions.sort_by_key(|revision| (revision.number, revision.id));
    revisions
}

fn build_expected_states(
    file: &ProtectionFile,
    project: &Project,
    tolerance: bool,
) -> Result<ExpectedBuild, ProtectionError> {
    let mut states: BTreeMap<Uuid, RevisionProtectionState> = BTreeMap::new();
    let mut missing = Vec::new();
    let mut mismatched = Vec::new();
    let mut missing_ids: HashSet<Uuid> = HashSet::new();
    let mut missing_ancestors: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    let known: HashSet<Uuid> = project.revisions.iter().map(|revision| revision.id).collect();
    let mut orphans: Vec<Uuid> = file
        .revisions
        .keys()
        .filter(|id| !known.contains(id))
        .copied()
        .collect();
    orphans.sort_unstable();
    for revision in revision_order(project) {
        let existing = file.revisions.get(&revision.id);
        let is_missing = existing.is_none();
        if is_missing {
            missing.push(revision.id);
            missing_ids.insert(revision.id);
            if tolerance {
                let request_records: Vec<&ProtectionRequestRecord> = file
                    .requests
                    .values()
                    .filter(|record| record.revision_id == revision.id)
                    .collect();
                if !request_records.is_empty() {
                    let lock_ids: Vec<Uuid> = request_records
                        .iter()
                        .map(|record| record.lock_id)
                        .collect();
                    let mut context = Map::new();
                    context.insert("reason".into(), json!("missing_revision_has_protection_requests"));
                    context.insert("repairable".into(), json!(false));
                    context.insert("retryable".into(), json!(false));
                    context.insert("revision_id".into(), json!(revision.id));
                    context.insert("request_ids".into(), json!(
                        request_records
                            .iter()
                            .filter_map(|record| file
                                .requests
                                .iter()
                                .find(|(_, value)| *value == *record)
                                .map(|(request_id, _)| request_id.clone()))
                            .collect::<Vec<_>>()
                    ));
                    context.insert("lock_ids".into(), json!(lock_ids));
                    return Err(ProtectionError::new(
                        ProtectionErrorCode::UnrepairableProtection,
                        PROTECTION_FILE,
                        format!(
                            "版本 {} 的保护状态缺失且仍有关联锁/解锁请求记录，无法证明可安全重建；保留原记录并要求人工修复",
                            revision.id
                        ),
                    )
                    .with_context(Value::Object(context)));
                }
            }
        }
        let mut inherited_missing = revision
            .parent
            .and_then(|parent_id| missing_ancestors.get(&parent_id).cloned())
            .unwrap_or_default();
        if let Some(parent_id) = revision.parent
            && missing_ids.contains(&parent_id)
            && !inherited_missing.contains(&parent_id)
        {
            inherited_missing.push(parent_id);
        }
        let local_locks = existing.map(|state| state.local_locks.clone()).unwrap_or_default();
        let local_unlocks = existing.map(|state| state.local_unlocks.clone()).unwrap_or_default();
        let capture = existing
            .map(|state| state.manual_capture_enabled)
            .unwrap_or_else(|| revision.parent.is_some());
        let parent_revision = match revision.parent {
            Some(parent_id) => Some(project.revision(parent_id).map_err(|_| {
                corrupt(
                    "revision_parent_missing",
                    format!("项目版本 {} 的父版本 {} 不存在", revision.id, parent_id),
                    json!({
                        "revision_id": revision.id,
                        "parent_id": parent_id,
                        "repairable": false,
                    }),
                )
            })?),
            None => None,
        };
        let parent_state = revision
            .parent
            .and_then(|parent_id| states.get(&parent_id));
        let derived = derive_child_state(
            file.project_id,
            parent_state,
            parent_revision,
            revision,
            capture,
            local_locks,
            local_unlocks,
        )
        .map_err(|error| {
            if error.code == ProtectionErrorCode::LockedRegion {
                let mut context = match error.context {
                    Value::Object(map) => map,
                    _ => Map::new(),
                };
                context.insert("reason".into(), json!(context
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("projection_unprovable")));
                context.insert("repairable".into(), json!(false));
                context.insert("retryable".into(), json!(false));
                context.insert("projection_failure".into(), json!(true));
                context.insert("existing_revision_id".into(), json!(revision.id));
                return ProtectionError::new(
                    ProtectionErrorCode::UnrepairableProtection,
                    PROTECTION_FILE,
                    format!(
                        "既有版本 {} 无法满足保护投影，保留原内容并拒绝自动修复：{}",
                        revision.id, error.message
                    ),
                )
                .with_context(Value::Object(context));
            }
            error
        })?;
        if let Some(existing) = existing
            && existing != &derived
        {
            mismatched.push(revision.id);
            if tolerance {
                let derived_lock_ids: HashSet<Uuid> =
                    derived.locks.iter().map(|lock| lock.lock_id).collect();
                let extra_locks: Vec<Uuid> = existing
                    .locks
                    .iter()
                    .filter(|lock| !derived_lock_ids.contains(&lock.lock_id))
                    .map(|lock| lock.lock_id)
                    .collect();
                let derived_manual_ids: HashSet<Uuid> = derived
                    .manual_caption_edits
                    .iter()
                    .map(|edit| edit.edit_id)
                    .collect();
                let extra_manual: Vec<Uuid> = existing
                    .manual_caption_edits
                    .iter()
                    .filter(|edit| !derived_manual_ids.contains(&edit.edit_id))
                    .map(|edit| edit.edit_id)
                    .collect();
                if !inherited_missing.is_empty()
                    && (!extra_locks.is_empty() || !extra_manual.is_empty())
                {
                    let mut context = Map::new();
                    context.insert(
                        "reason".into(),
                        json!("missing_ancestor_state_would_drop_saved_protection"),
                    );
                    context.insert("repairable".into(), json!(false));
                    context.insert("retryable".into(), json!(false));
                    context.insert("revision_id".into(), json!(revision.id));
                    context.insert("missing_ancestor_revisions".into(), json!(inherited_missing));
                    context.insert("saved_lock_ids".into(), json!(extra_locks));
                    context.insert("saved_manual_edit_ids".into(), json!(extra_manual));
                    return Err(ProtectionError::new(
                        ProtectionErrorCode::UnrepairableProtection,
                        PROTECTION_FILE,
                        format!(
                            "版本 {} 的已保存保护依赖缺失的祖先状态，无法证明可安全丢弃；保留原记录并要求人工修复",
                            revision.id
                        ),
                    )
                    .with_context(Value::Object(context)));
                }
                if !extra_locks.is_empty() || !extra_manual.is_empty() {
                    let mut context = Map::new();
                    context.insert(
                        "reason".into(),
                        json!("existing_state_contains_unexplained_protection"),
                    );
                    context.insert("repairable".into(), json!(false));
                    context.insert("retryable".into(), json!(false));
                    context.insert("revision_id".into(), json!(revision.id));
                    context.insert("saved_lock_ids".into(), json!(extra_locks));
                    context.insert("saved_manual_edit_ids".into(), json!(extra_manual));
                    return Err(ProtectionError::new(
                        ProtectionErrorCode::UnrepairableProtection,
                        PROTECTION_FILE,
                        format!(
                            "版本 {} 的保护状态含无法由父链/本地操作解释的既有保护，拒绝自动删除",
                            revision.id
                        ),
                    )
                    .with_context(Value::Object(context)));
                }
            }
        }
        let mut descendant_missing_chain = inherited_missing;
        if is_missing {
            descendant_missing_chain.push(revision.id);
        }
        missing_ancestors.insert(revision.id, descendant_missing_chain);
        states.insert(revision.id, derived);
    }
    Ok(ExpectedBuild {
        states,
        missing,
        mismatched,
        orphans,
    })
}

fn ensure_consistent(file: &ProtectionFile, project: &Project) -> Result<(), ProtectionError> {
    if file.project_id != project.id {
        return Err(ProtectionError::new(
            ProtectionErrorCode::ProjectMismatch,
            PROTECTION_FILE,
            format!(
                "保护记录项目 {} 与当前项目 {} 不一致",
                file.project_id, project.id
            ),
        )
        .with_context(json!({
            "reason": "protection_project_mismatch",
            "protection_project_id": file.project_id,
            "project_id": project.id,
            "retryable": false,
        })));
    }
    let expected = build_expected_states(file, project, false)?;
    if !expected.missing.is_empty()
        || !expected.mismatched.is_empty()
        || !expected.orphans.is_empty()
    {
        let repair_probe = build_expected_states(file, project, true);
        let (repairable, blocked_code, blocked_reason) = match &repair_probe {
            Ok(_) => (true, Value::Null, Value::Null),
            Err(error) => (
                false,
                json!(error.code.as_str()),
                json!(error
                    .context
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or(error.code.as_str())),
            ),
        };
        return Err(inconsistent(
            "protection_state_inconsistent",
            "保护记录与项目版本链不一致，修复前拒绝有风险写入",
            json!({
                "missing_revisions": expected.missing,
                "mismatched_revisions": expected.mismatched,
                "orphan_revisions": expected.orphans,
                "repairable": repairable,
                "repair_blocked_code": blocked_code,
                "repair_blocked_reason": blocked_reason,
            }),
        ));
    }
    Ok(())
}

fn rebuild_states(
    file: &ProtectionFile,
    project: &Project,
) -> Result<(BTreeMap<Uuid, RevisionProtectionState>, Vec<Uuid>), ProtectionError> {
    let expected = build_expected_states(file, project, true)?;
    Ok((expected.states, expected.orphans))
}

// ---------------------------------------------------------------------------
// Public reads
// ---------------------------------------------------------------------------

pub fn load_protection_file(
    workspace: &Workspace,
) -> Result<Option<ProtectionFile>, ProtectionError> {
    let project = read_project_manifest(&workspace.dir).ok();
    read_main_file_for_project(&workspace.dir, project.as_ref())
}

pub fn protection_state_for_revision(
    workspace: &Workspace,
    revision_id: Uuid,
) -> Result<Option<RevisionProtectionState>, ProtectionError> {
    let project = read_project_manifest(&workspace.dir).ok();
    let file = read_main_file_for_project(&workspace.dir, project.as_ref())?;
    Ok(file.and_then(|file| file.revisions.get(&revision_id).cloned()))
}

pub fn validate_protection_consistency(
    workspace: &Workspace,
    project: &Project,
) -> Result<Option<ProtectionFile>, ProtectionError> {
    let Some(file) = read_main_file_for_project(&workspace.dir, Some(project))? else {
        return Ok(None);
    };
    ensure_consistent(&file, project)?;
    Ok(Some(file))
}

// ---------------------------------------------------------------------------
// Sync hooks used by commit/publish/store paths
// ---------------------------------------------------------------------------

pub(crate) fn prepare_child_sync(
    workspace_dir: &Path,
    project: &Project,
    child: &Revision,
) -> Result<Option<PreparedProtection>, ProtectionError> {
    let existing_file = read_main_file_for_project(workspace_dir, Some(project))?;
    let parent_revision = child.parent.map(|id| {
        project.revision(id).map_err(|_| {
            ProtectionError::new(
                ProtectionErrorCode::RevisionNotFound,
                "revision.parent",
                format!("找不到子版本 {} 的父版本 {id}", child.id),
            )
        })
    });
    let parent_revision = match parent_revision {
        Some(Ok(revision)) => Some(revision),
        Some(Err(error)) => return Err(error),
        None => None,
    };
    if let Some(file) = existing_file {
        if file.project_id != project.id {
            return Err(ProtectionError::new(
                ProtectionErrorCode::ProjectMismatch,
                PROTECTION_FILE,
                "保护记录项目与当前项目不一致",
            )
            .with_context(json!({
                "reason": "protection_project_mismatch",
                "protection_project_id": file.project_id,
                "project_id": project.id,
                "retryable": false,
            })));
        }
        ensure_consistent(&file, project)?;
        let parent_state = child
            .parent
            .and_then(|parent_id| file.revisions.get(&parent_id));
        if child.parent.is_some() && parent_state.is_none() {
            return Err(inconsistent(
                "parent_state_missing",
                "父版本缺少保护状态，无法校验子版本投影",
                json!({"parent_id": child.parent, "child_id": child.id}),
            ));
        }
        let child_state = derive_child_state(
            project.id,
            parent_state,
            parent_revision,
            child,
            true,
            Vec::new(),
            Vec::new(),
        )?;
        return Ok(Some(PreparedProtection {
            project_id: project.id,
            child_state,
            baseline: None,
        }));
    }
    // No sidecar: legacy/no-protection projects keep zero-overhead behavior
    // unless this child introduces a manual caption text change.
    let manual_edits = new_manual_edits_for_child(
        parent_revision,
        child,
        &HashSet::new(),
        project.id,
    );
    if manual_edits.is_empty() {
        return Ok(None);
    }
    let empty_parent_state = parent_revision.map(|revision| RevisionProtectionState {
        revision_id: revision.id,
        parent: revision.parent,
        manual_capture_enabled: false,
        locks: Vec::new(),
        manual_caption_edits: Vec::new(),
        local_locks: Vec::new(),
        local_unlocks: Vec::new(),
    });
    let child_state = derive_child_state(
        project.id,
        empty_parent_state.as_ref(),
        parent_revision,
        child,
        true,
        Vec::new(),
        Vec::new(),
    )?;
    let baseline = project
        .revisions
        .iter()
        .map(|revision| (revision.id, revision.parent))
        .collect();
    Ok(Some(PreparedProtection {
        project_id: project.id,
        child_state,
        baseline: Some(baseline),
    }))
}

pub(crate) fn commit_prepared_sync(
    workspace_dir: &Path,
    prepared: &PreparedProtection,
) -> Result<ProtectionRollback, ProtectionError> {
    let current_project = read_project_manifest(workspace_dir)?;
    let existing = read_main_file_for_project(workspace_dir, Some(&current_project))?;
    let mut file = if let Some(file) = existing {
        if file.project_id != prepared.project_id {
            return Err(ProtectionError::new(
                ProtectionErrorCode::ProjectMismatch,
                PROTECTION_FILE,
                "保护记录项目与提交项目不一致",
            ));
        }
        file
    } else {
        let mut revisions = BTreeMap::new();
        if let Some(baseline) = &prepared.baseline {
            for (revision_id, parent) in baseline {
                revisions.insert(
                    *revision_id,
                    RevisionProtectionState {
                        revision_id: *revision_id,
                        parent: *parent,
                        manual_capture_enabled: false,
                        locks: Vec::new(),
                        manual_caption_edits: Vec::new(),
                        local_locks: Vec::new(),
                        local_unlocks: Vec::new(),
                    },
                );
            }
        } else {
            for revision in &current_project.revisions {
                revisions.insert(
                    revision.id,
                    RevisionProtectionState {
                        revision_id: revision.id,
                        parent: revision.parent,
                        manual_capture_enabled: false,
                        locks: Vec::new(),
                        manual_caption_edits: Vec::new(),
                        local_locks: Vec::new(),
                        local_unlocks: Vec::new(),
                    },
                );
            }
        }
        ProtectionFile {
            schema_version: PROTECTION_SCHEMA_VERSION,
            project_id: prepared.project_id,
            revisions,
            requests: BTreeMap::new(),
            checksum: String::new(),
        }
    };
    if let Some(existing) = file.revisions.get(&prepared.child_state.revision_id) {
        if existing != &prepared.child_state {
            // Commit is already authoritative; replace the projected state with
            // the freshly validated child state so replay/consistency converges.
            file.revisions
                .insert(prepared.child_state.revision_id, prepared.child_state.clone());
        }
    } else {
        file.revisions
            .insert(prepared.child_state.revision_id, prepared.child_state.clone());
    }
    file.schema_version = PROTECTION_SCHEMA_VERSION;
    file.checksum = compute_file_checksum(&file)?;
    write_file_pair_with_rollback(workspace_dir, &file)
}

pub(crate) fn rollback_prepared_sync(
    workspace_dir: &Path,
    rollback: &ProtectionRollback,
) -> Result<(), ProtectionError> {
    let _ = workspace_dir;
    restore_rollback_bytes(rollback)
}

/// Read-only precheck for entry points that plan before enqueueing (manual
/// `/edits`). It validates the exact planned revision against the current
/// persisted protection state without touching disk.
pub fn validate_planned_child(
    workspace: &Workspace,
    project: &Project,
    child: &Revision,
) -> Result<(), ProtectionError> {
    prepare_child_sync(&workspace.dir, project, child).map(|_| ())
}

// ---------------------------------------------------------------------------
// Lock / unlock / repair operations
// ---------------------------------------------------------------------------

fn read_project_manifest(dir: &Path) -> Result<Project, ProtectionError> {
    let path = dir.join("project.json");
    let bytes = fs::read(&path).map_err(|error| {
        ProtectionError::new(
            ProtectionErrorCode::Storage,
            "project.json",
            format!("无法读取项目清单（{}）", safe_io_error(&error)),
        )
        .retryable(true)
    })?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
        ProtectionError::new(
            ProtectionErrorCode::CorruptProtection,
            "project.json",
            format!(
                "项目清单不是有效 JSON（{}）",
                bounded_serde_error_summary(&error, "invalid JSON")
            ),
        )
        .with_context(json!({"reason": "project_manifest_corrupt", "retryable": false}))
    })?;
    serde_json::from_value(value).map_err(|error| {
        ProtectionError::new(
            ProtectionErrorCode::CorruptProtection,
            "project.json",
            format!(
                "项目清单结构无效（{}）",
                bounded_serde_error_summary(&error, "invalid structure")
            ),
        )
        .with_context(json!({"reason": "project_manifest_invalid", "retryable": false}))
    })
}

fn validate_request_id(request_id: &str) -> Result<(), ProtectionError> {
    session::validate_request_id(request_id).map_err(|error| {
        invalid_request(
            "$.request_id",
            format!("request_id 无效：{error}"),
            "invalid_request_id",
        )
    })
}

fn canonicalize_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for key in keys {
                out.insert(key.clone(), canonicalize_value(&map[key]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_value).collect()),
        other => other.clone(),
    }
}

fn request_digest(
    kind: ProtectionRequestKind,
    request: &ProtectionLockRequest,
    revision_id: Uuid,
) -> Result<String, ProtectionError> {
    let value = serde_json::to_value(request).map_err(|error| {
        ProtectionError::new(
            ProtectionErrorCode::InvalidRequest,
            "$",
            format!("无法规范化保护请求：{error}"),
        )
    })?;
    let canonical = json!({
        "kind": kind,
        "revision_id": revision_id,
        "project_id": request.project_id,
        "request_id": request.request_id,
        "object": canonicalize_value(&value["object"].clone()),
    });
    let bytes = serde_json::to_vec(&canonical).map_err(|error| {
        ProtectionError::new(
            ProtectionErrorCode::InvalidRequest,
            "$",
            format!("无法序列化规范化保护请求：{error}"),
        )
    })?;
    Ok(sha256_hex(&bytes))
}

fn target_semantic_key(target: &ProtectionTarget) -> (u8, Uuid, Uuid, String, i64, i64, u32) {
    (
        target.kind as u8,
        target.clip_id,
        target.asset_id,
        target.source_id.clone(),
        target.source_range.start_frame,
        target.source_range.end_frame,
        target.speed.to_bits(),
    )
}

fn semantic_keys_match(left: &[ProtectionTarget], right: &[ProtectionTarget]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut left_keys: Vec<_> = left.iter().map(target_semantic_key).collect();
    let mut right_keys: Vec<_> = right.iter().map(target_semantic_key).collect();
    left_keys.sort();
    right_keys.sort();
    if left_keys.len() != right_keys.len() {
        return false;
    }
    left_keys.iter().zip(right_keys.iter()).all(|(l, r)| {
        l.0 == r.0
            && l.1 == r.1
            && l.2 == r.2
            && l.3 == r.3
            && l.4 == r.4
            && l.5 == r.5
            && speeds_equal(f32::from_bits(l.6), f32::from_bits(r.6))
    })
}

fn targets_match_semantic(left: &[ProtectionTarget], right: &[ProtectionTarget]) -> bool {
    semantic_keys_match(left, right)
}

fn targets_equivalent(left: &[ProtectionTarget], right: &[ProtectionTarget]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut left_sorted: Vec<&ProtectionTarget> = left.iter().collect();
    let mut right_sorted: Vec<&ProtectionTarget> = right.iter().collect();
    left_sorted.sort_by_key(|target| {
        (
            target.timeline_range.start_frame,
            target.timeline_range.end_frame,
            target.clip_id,
            target.source_range.start_frame,
            target.source_range.end_frame,
            target.kind as u8,
        )
    });
    right_sorted.sort_by_key(|target| {
        (
            target.timeline_range.start_frame,
            target.timeline_range.end_frame,
            target.clip_id,
            target.source_range.start_frame,
            target.source_range.end_frame,
            target.kind as u8,
        )
    });
    left_sorted == right_sorted
}

fn ensure_existing_consistent_for_command(
    workspace: &Workspace,
) -> Result<(Project, Option<ProtectionFile>), ProtectionError> {
    let project = read_project_manifest(&workspace.dir)?;
    let file = read_main_file_for_project(&workspace.dir, Some(&project))?;
    if let Some(file) = &file {
        ensure_consistent(file, &project)?;
    }
    Ok((project, file))
}

fn initial_file_for_project(project: &Project) -> ProtectionFile {
    let mut revisions = BTreeMap::new();
    for revision in &project.revisions {
        revisions.insert(
            revision.id,
            RevisionProtectionState {
                revision_id: revision.id,
                parent: revision.parent,
                manual_capture_enabled: false,
                locks: Vec::new(),
                manual_caption_edits: Vec::new(),
                local_locks: Vec::new(),
                local_unlocks: Vec::new(),
            },
        );
    }
    ProtectionFile {
        schema_version: PROTECTION_SCHEMA_VERSION,
        project_id: project.id,
        revisions,
        requests: BTreeMap::new(),
        checksum: String::new(),
    }
}

fn derive_all_states_for_command(
    file: &ProtectionFile,
    project: &Project,
) -> Result<BTreeMap<Uuid, RevisionProtectionState>, ProtectionError> {
    let mut states: BTreeMap<Uuid, RevisionProtectionState> = BTreeMap::new();
    for revision in revision_order(project) {
        let existing = file.revisions.get(&revision.id).ok_or_else(|| {
            inconsistent(
                "missing_revision_state",
                format!("保护记录缺少版本 {} 的状态", revision.id),
                json!({"revision_id": revision.id}),
            )
        })?;
        let parent_revision = match revision.parent {
            Some(parent_id) => Some(project.revision(parent_id).map_err(|_| {
                corrupt(
                    "revision_parent_missing",
                    format!("版本 {} 的父版本 {} 不存在", revision.id, parent_id),
                    json!({"revision_id": revision.id, "parent_id": parent_id, "repairable": false}),
                )
            })?),
            None => None,
        };
        let parent_state = revision
            .parent
            .and_then(|parent_id| states.get(&parent_id));
        let derived = derive_child_state(
            project.id,
            parent_state,
            parent_revision,
            revision,
            existing.manual_capture_enabled,
            existing.local_locks.clone(),
            existing.local_unlocks.clone(),
        )?;
        states.insert(revision.id, derived);
    }
    Ok(states)
}

async fn acquire_control_locks(
    workspace: &Workspace,
) -> Result<(tokio::sync::OwnedMutexGuard<()>, tokio::sync::OwnedMutexGuard<()>), ProtectionError> {
    let directory_guard = session::lock_protection_directory(&workspace.dir).await;
    let writer_guard = workspace.acquire().map_err(|_| {
        ProtectionError::new(
            ProtectionErrorCode::StoreLocked,
            "$",
            "当前项目的写入锁正被其他写入占用",
        )
        .with_context(json!({
            "reason": "writer_busy",
            "retryable": true,
        }))
        .retryable(true)
    })?;
    Ok((directory_guard, writer_guard))
}

pub async fn lock_protection(
    workspace: &Workspace,
    request: ProtectionLockRequest,
) -> Result<ProtectionLockOutcome, ProtectionError> {
    validate_request_id(&request.request_id)?;
    if request.request_id.len() > MAX_LABEL_LEN {
        return Err(invalid_request(
            "$.request_id",
            "request_id 过长",
            "invalid_request_id",
        ));
    }
    let (_directory_guard, _writer_guard) = acquire_control_locks(workspace).await?;
    let (project, existing_file) = ensure_existing_consistent_for_command(workspace)?;
    if request.project_id != project.id {
        return Err(ProtectionError::new(
            ProtectionErrorCode::ProjectMismatch,
            "$.project_id",
            format!(
                "请求项目 {} 与工作区项目 {} 不一致",
                request.project_id, project.id
            ),
        )
        .with_context(json!({
            "reason": "project_mismatch",
            "requested_project_id": request.project_id,
            "project_id": project.id,
            "retryable": false,
        })));
    }
    let revision_id = resolve_expected_revision(&project, &request.expected_revision)?;
    let revision = project.revision(revision_id).map_err(|_| {
        ProtectionError::new(
            ProtectionErrorCode::RevisionNotFound,
            "$.expected_revision",
            format!("找不到指定版本 {revision_id}"),
        )
    })?;
    let mut file = existing_file.unwrap_or_else(|| initial_file_for_project(&project));
    let digest = request_digest(ProtectionRequestKind::Lock, &request, revision_id)?;
    if let Some(existing) = file.requests.get(&request.request_id) {
        if existing.kind == ProtectionRequestKind::Lock
            && existing.revision_id == revision_id
            && existing.canonical_digest == digest
        {
            return Ok(ProtectionLockOutcome {
                project_id: project.id,
                revision_id,
                request_id: request.request_id,
                lock_id: existing.lock_id,
                replayed: true,
                targets: existing.targets.clone(),
            });
        }
        return Err(ProtectionError::new(
            ProtectionErrorCode::RequestConflict,
            "$.request_id",
            format!("request_id「{}」已用于不同的保护请求", request.request_id),
        )
        .with_context(json!({
            "reason": "request_id_reused_with_different_content",
            "request_id": request.request_id,
            "existing_kind": existing.kind,
            "existing_revision_id": existing.revision_id,
            "retryable": false,
        })));
    }
    let targets = resolve_protection_targets(workspace, revision, &request.object)?;
    let state = file.revisions.get(&revision_id).cloned().ok_or_else(|| {
        inconsistent(
            "missing_revision_state",
            "目标版本缺少保护状态",
            json!({"revision_id": revision_id}),
        )
    })?;
    if let Some(existing) = state
        .locks
        .iter()
        .find(|lock| targets_equivalent(&lock.targets, &targets))
    {
        return Err(ProtectionError::new(
            ProtectionErrorCode::AlreadyLocked,
            "$.object",
            format!(
                "该保护对象已被锁定（lock_id {}，request_id {}）",
                existing.lock_id, existing.request_id
            ),
        )
        .with_context(json!({
            "reason": "already_locked",
            "existing_lock_id": existing.lock_id,
            "existing_request_id": existing.request_id,
            "revision_id": revision_id,
            "targets": existing.targets,
            "retryable": false,
        })));
    }
    let lock_id = Uuid::new_v4();
    let lock = ProtectionLock {
        lock_id,
        project_id: project.id,
        revision_id,
        request_id: request.request_id.clone(),
        targets: targets.clone(),
    };
    let mut updated_state = state;
    updated_state.local_locks.push(lock);
    updated_state.local_locks = normalize_locks(updated_state.local_locks);
    file.revisions.insert(revision_id, updated_state);
    let states = derive_all_states_for_command(&file, &project)?;
    file.revisions = states;
    file.requests.insert(
        request.request_id.clone(),
        ProtectionRequestRecord {
            kind: ProtectionRequestKind::Lock,
            revision_id,
            canonical_digest: digest,
            lock_id,
            targets: targets.clone(),
        },
    );
    file.checksum = compute_file_checksum(&file)?;
    let _rollback = write_file_pair_with_rollback(&workspace.dir, &file)?;
    Ok(ProtectionLockOutcome {
        project_id: project.id,
        revision_id,
        request_id: request.request_id,
        lock_id,
        replayed: false,
        targets,
    })
}

fn ambiguous_unlock(candidates: &[&ProtectionLock], revision_id: Uuid) -> ProtectionError {
    let lock_ids: Vec<Uuid> = candidates.iter().map(|lock| lock.lock_id).collect();
    ProtectionError::new(
        ProtectionErrorCode::RequestConflict,
        "$.object",
        "解锁对象匹配到多把保护锁，无法确定要解锁的锁",
    )
    .with_context(json!({
        "reason": "ambiguous_unlock_target",
        "revision_id": revision_id,
        "candidate_lock_ids": lock_ids,
        "retryable": false,
    }))
}

pub async fn unlock_protection(
    workspace: &Workspace,
    request: ProtectionLockRequest,
) -> Result<ProtectionUnlockOutcome, ProtectionError> {
    validate_request_id(&request.request_id)?;
    if request.request_id.len() > MAX_LABEL_LEN {
        return Err(invalid_request(
            "$.request_id",
            "request_id 过长",
            "invalid_request_id",
        ));
    }
    let (_directory_guard, _writer_guard) = acquire_control_locks(workspace).await?;
    let project = read_project_manifest(&workspace.dir)?;
    let Some(mut file) = read_main_file_for_project(&workspace.dir, Some(&project))? else {
        return Err(ProtectionError::new(
            ProtectionErrorCode::NotLocked,
            "$.object",
            "项目没有保护记录，无法解锁",
        )
        .with_context(json!({
            "reason": "not_locked",
            "request_id": request.request_id,
            "retryable": false,
        })));
    };
    ensure_consistent(&file, &project)?;
    if request.project_id != project.id {
        return Err(ProtectionError::new(
            ProtectionErrorCode::ProjectMismatch,
            "$.project_id",
            format!(
                "请求项目 {} 与工作区项目 {} 不一致",
                request.project_id, project.id
            ),
        )
        .with_context(json!({
            "reason": "project_mismatch",
            "requested_project_id": request.project_id,
            "project_id": project.id,
            "retryable": false,
        })));
    }
    let revision_id = resolve_expected_revision(&project, &request.expected_revision)?;
    let revision = project.revision(revision_id).map_err(|_| {
        ProtectionError::new(
            ProtectionErrorCode::RevisionNotFound,
            "$.expected_revision",
            format!("找不到指定版本 {revision_id}"),
        )
    })?;
    let digest = request_digest(ProtectionRequestKind::Unlock, &request, revision_id)?;
    if let Some(existing) = file.requests.get(&request.request_id) {
        if existing.kind == ProtectionRequestKind::Unlock
            && existing.revision_id == revision_id
            && existing.canonical_digest == digest
        {
            return Ok(ProtectionUnlockOutcome {
                project_id: project.id,
                revision_id,
                request_id: request.request_id,
                unlocked_lock_id: existing.lock_id,
                replayed: true,
                targets: existing.targets.clone(),
            });
        }
        return Err(ProtectionError::new(
            ProtectionErrorCode::RequestConflict,
            "$.request_id",
            format!("request_id「{}」已用于不同的保护请求", request.request_id),
        )
        .with_context(json!({
            "reason": "request_id_reused_with_different_content",
            "request_id": request.request_id,
            "existing_kind": existing.kind,
            "existing_revision_id": existing.revision_id,
            "retryable": false,
        })));
    }
    let targets = resolve_protection_targets(workspace, revision, &request.object)?;
    let state = file.revisions.get(&revision_id).cloned().ok_or_else(|| {
        inconsistent(
            "missing_revision_state",
            "目标版本缺少保护状态",
            json!({"revision_id": revision_id}),
        )
    })?;
    let exact_candidates: Vec<&ProtectionLock> = state
        .locks
        .iter()
        .filter(|lock| targets_equivalent(&lock.targets, &targets))
        .collect();
    let active = if exact_candidates.len() == 1 {
        exact_candidates[0].clone()
    } else if exact_candidates.len() > 1 {
        return Err(ambiguous_unlock(&exact_candidates, revision_id));
    } else {
        let semantic_candidates: Vec<&ProtectionLock> = state
            .locks
            .iter()
            .filter(|lock| targets_match_semantic(&lock.targets, &targets))
            .collect();
        if semantic_candidates.len() == 1 {
            semantic_candidates[0].clone()
        } else if semantic_candidates.len() > 1 {
            return Err(ambiguous_unlock(&semantic_candidates, revision_id));
        } else {
            return Err(ProtectionError::new(
                ProtectionErrorCode::NotLocked,
                "$.object",
                "指定的保护对象在当前版本没有被锁定",
            )
            .with_context(json!({
                "reason": "not_locked",
                "revision_id": revision_id,
                "request_id": request.request_id,
                "targets": targets,
                "retryable": false,
            })));
        }
    };
    let mut updated_state = state;
    if let Some(position) = updated_state
        .local_locks
        .iter()
        .position(|lock| lock.lock_id == active.lock_id)
    {
        updated_state.local_locks.remove(position);
    } else {
        updated_state.local_unlocks.push(active.lock_id);
        updated_state.local_unlocks.sort_unstable();
        updated_state.local_unlocks.dedup();
    }
    file.revisions.insert(revision_id, updated_state);
    let states = derive_all_states_for_command(&file, &project)?;
    file.revisions = states;
    file.requests.insert(
        request.request_id.clone(),
        ProtectionRequestRecord {
            kind: ProtectionRequestKind::Unlock,
            revision_id,
            canonical_digest: digest,
            lock_id: active.lock_id,
            targets: active.targets.clone(),
        },
    );
    file.checksum = compute_file_checksum(&file)?;
    let _rollback = write_file_pair_with_rollback(&workspace.dir, &file)?;
    Ok(ProtectionUnlockOutcome {
        project_id: project.id,
        revision_id,
        request_id: request.request_id,
        unlocked_lock_id: active.lock_id,
        replayed: false,
        targets: active.targets,
    })
}

fn annotate_repair_preserved(mut error: ProtectionError) -> ProtectionError {
    if let Some(context) = error.context.as_object_mut() {
        context.insert("repaired".into(), json!(false));
        context.insert("main_preserved".into(), json!(true));
        context.insert("backup_preserved".into(), json!(true));
    }
    error
}

pub async fn repair_protection(
    workspace: &Workspace,
) -> Result<ProtectionRepairOutcome, ProtectionError> {
    let (_directory_guard, _writer_guard) = acquire_control_locks(workspace).await?;
    ensure_safe_protection_parent(&workspace.dir)?;
    let project = read_project_manifest(&workspace.dir)?;
    let main_path = protect_path(&workspace.dir, PROTECTION_FILE);
    let backup_path = protect_path(&workspace.dir, PROTECTION_BACKUP_FILE);
    // Unified non-following regular-file reads: any existing main/backup that
    // is a symlink/directory/special/unreadable file fails closed and is
    // preserved untouched (no overwrite/delete).
    let main_slot = read_regular_optional(&main_path)?;
    let backup_slot = read_regular_optional(&backup_path)?;
    if main_slot.is_none() && backup_slot.is_none() {
        return Ok(ProtectionRepairOutcome {
            project_id: project.id,
            had_protection: false,
            repaired: false,
            restored_from_backup: false,
            repaired_revisions: Vec::new(),
            pruned_orphan_revisions: Vec::new(),
            checksum: None,
        });
    }
    let mut restored_from_backup = false;
    let main_was_missing = main_slot.is_none();
    let backup_was_missing = backup_slot.is_none();
    let mut backup_was_corrupt = false;
    let file = match (main_slot, backup_slot) {
        (Some(main_bytes), backup_opt) => match parse_protection_file(&main_bytes)
            .map_err(|error| annotate_protection_source(error, "main", PROTECTION_FILE))
        {
            Ok(main_file) => {
                if let Some(backup_bytes) = backup_opt {
                    match parse_protection_file(&backup_bytes).map_err(|error| {
                        annotate_protection_source(error, "backup", PROTECTION_BACKUP_FILE)
                    }) {
                        Ok(backup_file) => {
                            if main_file != backup_file {
                                return Err(ProtectionError::new(
                                    ProtectionErrorCode::UnrepairableProtection,
                                    PROTECTION_FILE,
                                    "保护记录主文件与备份内容不一致，无法证明应丢弃哪一份，保留原件并要求人工修复",
                                )
                                .with_context(json!({
                                    "reason": "main_backup_mismatch",
                                    "main_checksum": main_file.checksum,
                                    "backup_checksum": backup_file.checksum,
                                    "source": "main_and_backup",
                                    "repairable": false,
                                    "retryable": false,
                                })));
                            }
                        }
                        Err(backup_error) => {
                            if is_unmigratable_protection_error(&backup_error) {
                                return Err(annotate_repair_preserved(backup_error));
                            }
                            // Ordinary same-format backup corruption may be
                            // rebuilt from the valid authoritative main.
                            backup_was_corrupt = true;
                        }
                    }
                }
                main_file
            }
            Err(main_error) => {
                if is_unmigratable_protection_error(&main_error) {
                    return Err(annotate_repair_preserved(main_error));
                }
                let Some(backup_bytes) = backup_opt else {
                    return Err(no_valid_copy_error(Some(&main_error), None));
                };
                let backup_file = match parse_protection_file(&backup_bytes).map_err(|error| {
                    annotate_protection_source(error, "backup", PROTECTION_BACKUP_FILE)
                }) {
                    Ok(backup_file) => backup_file,
                    Err(backup_error) => {
                        if is_unmigratable_protection_error(&backup_error) {
                            return Err(annotate_repair_preserved(backup_error));
                        }
                        return Err(no_valid_copy_error(Some(&main_error), Some(&backup_error)));
                    }
                };
                backup_recovery_check(&backup_file, &project)?;
                restored_from_backup = true;
                backup_file
            }
        },
        (None, Some(backup_bytes)) => {
            let backup = match parse_protection_file(&backup_bytes).map_err(|error| {
                annotate_protection_source(error, "backup", PROTECTION_BACKUP_FILE)
            }) {
                Ok(backup) => backup,
                Err(backup_error) => {
                    if is_unmigratable_protection_error(&backup_error) {
                        return Err(annotate_repair_preserved(backup_error));
                    }
                    return Err(no_valid_copy_error(None, Some(&backup_error)));
                }
            };
            backup_recovery_check(&backup, &project)?;
            restored_from_backup = true;
            backup
        }
        (None, None) => unreachable!(),
    };
    if file.project_id != project.id {
        return Err(ProtectionError::new(
            ProtectionErrorCode::ProjectMismatch,
            PROTECTION_FILE,
            format!(
                "保护记录项目 {} 与项目 {} 不一致，无法自动修复",
                file.project_id, project.id
            ),
        )
        .with_context(json!({
            "reason": "protection_project_mismatch",
            "repairable": false,
            "retryable": false,
        })));
    }
    let (states, orphans) = rebuild_states(&file, &project)?;
    let repaired_revisions: Vec<Uuid> = project
        .revisions
        .iter()
        .filter_map(|revision| {
            let changed = file.revisions.get(&revision.id) != states.get(&revision.id);
            changed.then_some(revision.id)
        })
        .collect();
    let mut next = file.clone();
    let needs_write = restored_from_backup
        || main_was_missing
        || backup_was_missing
        || backup_was_corrupt
        || !repaired_revisions.is_empty()
        || !orphans.is_empty();
    if needs_write {
        next.revisions = states;
        next.schema_version = PROTECTION_SCHEMA_VERSION;
        next.checksum = compute_file_checksum(&next)?;
        write_file_pair_with_rollback(&workspace.dir, &next)?;
    }
    let repaired = needs_write;
    let _ = backup_was_corrupt;
    Ok(ProtectionRepairOutcome {
        project_id: project.id,
        had_protection: true,
        repaired,
        restored_from_backup,
        repaired_revisions,
        pruned_orphan_revisions: orphans,
        checksum: Some(next.checksum),
    })
}

// ---------------------------------------------------------------------------
// Small helpers used by callers / tests
// ---------------------------------------------------------------------------

/// True when the project has an explicit persisted protection file. Absence
/// keeps all legacy no-lock projects on their original read/write path.
pub fn has_protection_file(workspace: &Workspace) -> bool {
    protect_path(&workspace.dir, PROTECTION_FILE).is_file()
}

/// Re-export a stable helper for API layers to report whether an error is a
/// repairable consistency/corruption issue.
pub fn is_repairable_protection_error(error: &ProtectionError) -> bool {
    error
        .context
        .get("repairable")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Extract the canonical speech error shape for T29 callers.
pub fn speech_error_context(error: &ProtectionError) -> Value {
    let mut context = match &error.context {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    context
        .entry("protection_code")
        .or_insert_with(|| json!(error.code.as_str()));
    context
        .entry("path")
        .or_insert_with(|| json!(error.path));
    context
        .entry("retryable")
        .or_insert_with(|| json!(error.retryable));
    Value::Object(context)
}

/// Deterministic helper used for tests/report examples.
pub fn protection_checksum(file: &ProtectionFile) -> Result<String, ProtectionError> {
    compute_file_checksum(file)
}
