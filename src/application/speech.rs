//! T29 application-layer + durable sidecar for explicit speech Edit IR.
//!
//! This module is the smallest verifiable `Store`/application integration for
//! `cutline.speech.v1`:
//! - callers explicitly register a validated [`SpeechSnapshot`],
//!   [`SpeechTimingSnapshot`] and `source_id -> asset UUID` map for a real
//!   [`Workspace`]/[`Project`];
//! - registration and *new* submissions bind the explicit timing/geometry and
//!   mapping to the actual persisted Project revision (clip IDs via existing
//!   project aliases, source/timeline/speed/rate geometry, asset mapping and
//!   join boundaries); T07 idempotent replays skip the build closure, so later
//!   project asset/revision changes do not block replay or seam repair;
//! - edits are parsed strictly from JSON `Value` (T29-A), compiled with the
//!   full T29-A/B rules ([`compile_speech_request`]) and mapped to existing
//!   `project::Edit` operations via `to_project_edit_with_assets`;
//! - revisions are committed through T07-A [`crate::session::commit_revision`]
//!   keyed by `request_id`; the existing durable ledger/journal owns
//!   idempotency and same-ID/different-content rejection;
//! - seam/join records are persisted next to the project under the private
//!   `speech/` sidecar directory.
//!
//! Scope and explicit non-goals:
//! - no HTTP/Pi/MCP/UI wiring, no real transcription or transcript-index
//!   construction, no T10/T14/T08 integration;
//! - the project model still has no `locked`/`protected` fields. Locks and
//!   protected regions are enforced only through the registered snapshot by
//!   T29 validation/compile; this layer does not claim project-level locking;
//! - mapping coverage is explicit and strict: every source referenced by the
//!   snapshot/timing must be mapped to an asset UUID present in
//!   `project.assets`, unknown/extra mapping keys are rejected, and every main
//!   track clip's `source_id` mapping must equal that real revision clip's
//!   `asset_id` (including clips adjacent to a join/restore). Shot mappings
//!   must resolve to an existing project asset but may target any existing
//!   asset chosen explicitly by the caller.
//!
//! ## Project geometry binding
//!
//! `snapshot.clips` / `timing.clips` IDs are resolved against the actual
//! revision main-track clips using the project's existing clip alias rules
//! (`project::resolve_clip_id`: clip UUID or `cN`/`clipN`). Each timing clip
//! must resolve one-to-one and in the same main-track order as
//! `revision.clips` (no duplicates/missing clips and no positional fallback for
//! arbitrary unknown IDs). For each clip the binding requires exact equality
//! of `source_in_frame == clip.in_frame`, `source_out_frame == clip.out_frame`,
//! `timeline_start_frame == clip.start_frame`,
//! `timeline_end_frame == clip.start_frame + clip.duration()`,
//! `speed == clip.speed`, and mapped asset UUID == `clip.asset_id`; the last
//! timing clip end must equal `revision.frames`. `timing.rate` when present
//! must be rationally equal to `revision.rate` and `project.rate`; when absent
//! the project/revision rate is used (registration/submit reject missing or
//! mismatched project/revision rates). Join timing must sit between adjacent
//! revision clips with matching source boundaries, matching snapshot/join
//! sources, valid recoverable range and valid restore speed. Registration and
//! fresh submission (inside T07's build closure, against the disk-authoritative
//! Project) enforce this binding; T07 replay does not invoke the build closure.
//!
//! ## Sidecar persistence and security policy
//!
//! Files live under `<workspace.dir>/speech/`:
//! - `speech/indexes/<sha256(snapshot_id)>.json`: immutable index registration
//!   (schema_version, snapshot, timing, explicit mapping + digest, staleness
//!   observed at registration, checksum);
//! - `speech/revisions/<child_revision_uuid>.json`: committed speech revision
//!   links (request, request_id, parent/child revision, snapshot, mapping
//!   digest, compiled plan, operations summary, seam/join records, checksum).
//!
//! Snapshot IDs are mirrored into filenames only through SHA-256, so arbitrary
//! IDs (including `/`, `..`, spaces inside the ID or very long strings up to
//! the identifier limit) never escape `speech/indexes`. Identifier length is
//! limited to **256 UTF-8 bytes** ([`MAX_SPEECH_IDENTIFIER_LEN`]); empty,
//! padded or control-character IDs are rejected. Revision filenames use the
//! canonical UUID. Identifier validation errors from [`load_speech_index`] use
//! the path `snapshot_id`; request errors use `$.` paths, registration errors
//! use `snapshot.*`/`timing.*`/`asset_map` paths.
//!
//! Sidecar components are validated one by one from the workspace root with
//! `symlink_metadata`: existing components must be real (non-symlink)
//! directories owned by the workspace directory owner (Unix), must not be
//! group/world-writable, and must be owner-writable for writes; read-only
//! existing directories are respected (never chmod'ed) and fail with a
//! structured non-retryable `storage` error. Missing components are created
//! individually with mode `0700`; existing directories are never re-chmoded
//! (so an existing `0700` or `0755` directory keeps its mode, while `0500`
//! stays `0500` and cannot be written). A symlink component is rejected before
//! any child directory/file is created, so no writes happen through it. New
//! files are written via a same-directory temporary file + flush + `sync_all`
//! + atomic no-clobber persist with mode `0600`. Directory fsync after rename
//! is best-effort and ignores unsupported-directory-sync errors.
//!
//! All persisted JSON is parsed with a recursive duplicate-key rejecting
//! scanner, strict unknown-field checks on the record and nested plan/seam
//! types, and an explicit strict check for `timing.rate` object keys
//! (`num`/`den` only). SHA-256 checksums are an **integrity/corruption check,
//! not authentication**: anyone able to edit the file can recompute them.
//! Their serialization is deterministic (fixed struct field order and sorted
//! `BTreeMap` keys), not a general canonical-JSON claim. Loads also re-run
//! internal semantic consistency checks; e.g. a revision record stores the
//! original request and is validated by recompiling it against the bound index
//! and comparing the full plan (including operations/seams/joins), so
//! tampering with plan/operations/seam fields is rejected even if the checksum
//! is recomputed. Error messages/context use logical sidecar paths such as
//! `speech/revisions/<uuid>.json`, never absolute workspace paths.
//!
//! ## Idempotency and seam recovery
//!
//! `request_id` idempotency is owned exclusively by T07's
//! `session::commit_revision` (no second in-memory ledger). The commit content
//! is the normalized typed request JSON, so JSON key order/formatting do not
//! matter while edits order/content and parent revision do. Replaying the same
//! request returns the original revision with `replayed = true`; reusing the
//! ID with different content fails with `conflict` and writes nothing.
//!
//! A seam-record file is written only after the revision commit succeeds. The
//! revision uses an ephemeral planning `Turn` with a non-empty model marker so
//! `Revision.actor` is `"agent"` (not a fake human `"user"`); that ephemeral
//! Turn is not added to `project.turns` (T07 only merges revisions/current), so
//! `Revision.turn_id` is linked to audit data only through the revision sidecar
//! (request/request_id/snapshot/mapping digest). Full Turn audit linkage is
//! deferred to API/Pi integration and documented in the handoff.
//!
//! If seam file persistence fails after commit, the call returns a structured
//! error with `committed = true`, revision ID/number and `state`; only actual
//! storage write I/O failures are marked `retryable = true`. Corrupt records,
//! sidecar directory/symlink/layout problems and read-only directory policy
//! failures are `retryable = false`. Retrying the same `request_id` replays the
//! T07 outcome (without invoking the build closure / re-binding current
//! project assets) and recreates a missing seam record when the sidecar is
//! writable (`seams_repaired = true`) without creating another revision. A
//! truncated/corrupt seam record is reported as `corrupt_record` and is not
//! silently overwritten.
//!
//! ## Registration staleness
//!
//! Registration requires `snapshot.revision_id` to resolve to a revision that
//! already exists in the project (via the project's existing revision alias
//! rules: full UUID, `vN`, `rN`, `versionN`, `revN`; unstable `current`/`latest`
//! are rejected for the snapshot itself). Historical/stale snapshots are
//! allowed to be registered and are marked with `stale = true` when the
//! resolved revision is not `project.current` or when
//! `timing.current_revision_id` differs from `timing.revision_id` by exact
//! string comparison (T29's rule; e.g. `v1` vs the same revision UUID string
//! counts as stale/different). Timing geometry/identity is validated at
//! registration; freshness is enforced when an edit is compiled
//! (`stale_snapshot`) and when the parent commit is checked
//! (`stale_revision`). This mirrors T29's compile-time stale check.
//!
//! Loading an index validates self-consistency, project identity/revision
//! binding and assets/layout integrity; loading a revision record additionally
//! validates its parent/child revision existence, index cross-reference,
//! checksum/digest and full plan/operations/seam consistency. Geometry/asset
//! binding is deliberately not re-applied during load/replay so historical
//! replay can still repair seams after project assets change.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
    fs,
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::{
    project::{
        self, Operation as ProjectOperation, OverlayOp, OverlaySourceInput, Project, Revision,
        Turn,
    },
    session::{self, publish::sha256_hex, CommitError, CommitRequest},
    speech::{
        compile::validate_speech_timing_snapshot, compile_speech_request,
        parse_speech_request_value, CompiledSpeechPlan, SpeechCompileInput, SpeechEditError,
        SpeechEditErrorCode, SpeechEditRequest, SpeechFrameRange, SpeechJoinRecord,
        SpeechSeamRecord, SpeechSnapshot, SpeechTimingSnapshot, SPEECH_COMPILE_SCHEMA_V1,
        SPEECH_EDIT_SCHEMA_V1,
    },
    store::Workspace,
    time::Rate,
};

pub mod index;
pub mod natural;
pub mod protection;

pub const SPEECH_SIDECAR_ROOT: &str = "speech";
pub const SPEECH_INDEX_DIR: &str = "speech/indexes";
pub const SPEECH_REVISION_RECORD_DIR: &str = "speech/revisions";
pub const SPEECH_INDEX_SCHEMA_VERSION: u32 = 1;
pub const SPEECH_REVISION_SCHEMA_VERSION: u32 = 1;
/// Maximum identifier length in UTF-8 **bytes** (not Unicode scalar count).
pub const MAX_SPEECH_IDENTIFIER_LEN: usize = 256;

const ALLOWED_RESTORE_SPEED_MIN: f32 = 0.25;
const ALLOWED_RESTORE_SPEED_MAX: f32 = 4.0;

/// Structured application-layer error codes for speech registration/submission.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechApplicationErrorCode {
    InvalidRequest,
    InvalidSnapshot,
    InvalidTiming,
    UnknownSnapshot,
    SnapshotConflict,
    AssetMappingMissing,
    AssetMappingInvalid,
    ProjectMismatch,
    RevisionNotFound,
    StaleRevision,
    StaleSnapshot,
    LockedRegion,
    Conflict,
    StoreLocked,
    CorruptRecord,
    Storage,
    InvalidPlan,
}

impl SpeechApplicationErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::InvalidSnapshot => "invalid_snapshot",
            Self::InvalidTiming => "invalid_timing",
            Self::UnknownSnapshot => "unknown_snapshot",
            Self::SnapshotConflict => "snapshot_conflict",
            Self::AssetMappingMissing => "asset_mapping_missing",
            Self::AssetMappingInvalid => "asset_mapping_invalid",
            Self::ProjectMismatch => "project_mismatch",
            Self::RevisionNotFound => "revision_not_found",
            Self::StaleRevision => "stale_revision",
            Self::StaleSnapshot => "stale_snapshot",
            Self::LockedRegion => "locked_region",
            Self::Conflict => "conflict",
            Self::StoreLocked => "store_locked",
            Self::CorruptRecord => "corrupt_record",
            Self::Storage => "storage",
            Self::InvalidPlan => "invalid_plan",
        }
    }
}

impl fmt::Display for SpeechApplicationErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Serializable application error with stable code, path, message, context and
/// the original T29 error (code/path/message/context) when applicable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechApplicationError {
    pub code: SpeechApplicationErrorCode,
    pub path: String,
    pub message: String,
    pub context: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech_error: Option<SpeechEditError>,
}

impl SpeechApplicationError {
    pub fn new(
        code: SpeechApplicationErrorCode,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            path: path.into(),
            message: message.into(),
            context: Value::Object(Map::new()),
            speech_error: None,
        }
    }

    pub fn with_context(mut self, context: Value) -> Self {
        self.context = context;
        self
    }

    pub fn from_speech(error: SpeechEditError) -> Self {
        let code = match error.code {
            SpeechEditErrorCode::UnknownSnapshot => SpeechApplicationErrorCode::UnknownSnapshot,
            SpeechEditErrorCode::StaleSnapshot => SpeechApplicationErrorCode::StaleSnapshot,
            SpeechEditErrorCode::ProjectMismatch => SpeechApplicationErrorCode::ProjectMismatch,
            SpeechEditErrorCode::RevisionMismatch => SpeechApplicationErrorCode::StaleRevision,
            SpeechEditErrorCode::InvalidSnapshot => SpeechApplicationErrorCode::InvalidSnapshot,
            SpeechEditErrorCode::LockedRegion => SpeechApplicationErrorCode::LockedRegion,
            SpeechEditErrorCode::RequestIdConflict => SpeechApplicationErrorCode::Conflict,
            SpeechEditErrorCode::InvalidTiming
            | SpeechEditErrorCode::MissingTiming
            | SpeechEditErrorCode::TimingMismatch
            | SpeechEditErrorCode::InvalidSpeed
            | SpeechEditErrorCode::NonIntegralFrame
            | SpeechEditErrorCode::NoSourceMargin
            | SpeechEditErrorCode::NoRecoverableRange => SpeechApplicationErrorCode::InvalidTiming,
            _ => SpeechApplicationErrorCode::InvalidRequest,
        };
        Self {
            code,
            path: error.path.clone(),
            message: error.message.clone(),
            context: error.context.clone(),
            speech_error: Some(error),
        }
    }

    pub fn context_bool(&self, key: &str) -> Option<bool> {
        self.context.get(key).and_then(Value::as_bool)
    }
}

impl fmt::Display for SpeechApplicationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} at {}: {}",
            self.code, self.path, self.message
        )
    }
}

impl std::error::Error for SpeechApplicationError {}

/// Explicit caller-supplied registration input. The caller is responsible for
/// building a semantically coherent `SpeechSnapshot`/`SpeechTimingSnapshot`
/// (for example from an existing transcript index); this layer validates them
/// again against T29 rules and the concrete persisted project/revision before
/// persisting.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechIndexRegistration {
    pub snapshot: SpeechSnapshot,
    pub timing: SpeechTimingSnapshot,
    pub asset_map: BTreeMap<String, Uuid>,
    /// C02 trusted transcript/cache/engine fingerprint binding. Legacy manual
    /// registrations may omit this field (None) and keep prior behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<index::SpeechIndexBinding>,
}

impl SpeechIndexRegistration {
    pub fn new(
        snapshot: SpeechSnapshot,
        timing: SpeechTimingSnapshot,
        asset_map: BTreeMap<String, Uuid>,
    ) -> Self {
        Self {
            snapshot,
            timing,
            asset_map,
            binding: None,
        }
    }

    pub fn new_with_binding(
        snapshot: SpeechSnapshot,
        timing: SpeechTimingSnapshot,
        asset_map: BTreeMap<String, Uuid>,
        binding: index::SpeechIndexBinding,
    ) -> Self {
        Self {
            snapshot,
            timing,
            asset_map,
            binding: Some(binding),
        }
    }
}

fn invalid_request_json(
    detail: String,
    reason: &str,
    kind: &str,
) -> SpeechApplicationError {
    let speech = SpeechEditError::new(
        SpeechEditErrorCode::InvalidJson,
        "$",
        format!("JSON 解析失败：{detail}"),
    )
    .with_context(json!({
        "kind": kind,
        "reason": reason,
        "detail": detail,
    }));
    SpeechApplicationError::from_speech(speech)
}

fn strict_request_json(bytes: &[u8], kind: &str) -> Result<Value, SpeechApplicationError> {
    serde_json::from_slice::<StrictJson>(bytes).map_err(|error| {
        let detail = error.to_string();
        let reason = if detail.contains("duplicate object key") {
            "duplicate_json_key"
        } else {
            "invalid_json"
        };
        invalid_request_json(detail, reason, kind)
    })?;
    serde_json::from_slice::<Value>(bytes)
        .map_err(|error| invalid_request_json(error.to_string(), "invalid_json", kind))
}

/// Strictly parse a raw `cutline.speech.v1` JSON request body into a `Value`.
///
/// Duplicate object keys and invalid JSON are rejected before the value is
/// handed unchanged to [`submit_speech_edit_value`], which remains
/// authoritative for schema/unknown-field/semantic validation.
pub fn parse_speech_request_body(bytes: &[u8]) -> Result<Value, SpeechApplicationError> {
    strict_request_json(bytes, "speech_edit_request")
}

fn validate_registration_rate_value(value: &Value) -> Result<(), SpeechApplicationError> {
    let Some(rate) = value
        .get("timing")
        .and_then(|timing| timing.get("rate"))
    else {
        return Ok(());
    };
    if rate.is_null() {
        return Ok(());
    }
    let Some(object) = rate.as_object() else {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "timing.rate",
            "timing.rate 必须是包含 num 和 den 的对象",
        )
        .with_context(json!({
            "kind": "speech_index_registration",
            "reason": "invalid_rate",
        })));
    };
    for key in object.keys() {
        if key != "num" && key != "den" {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidRequest,
                "timing.rate",
                format!("timing.rate 包含未知字段「{key}」"),
            )
            .with_context(json!({
                "kind": "speech_index_registration",
                "reason": "unknown_rate_field",
                "field": key,
            })));
        }
    }
    if object.len() != 2 || !object.contains_key("num") || !object.contains_key("den") {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "timing.rate",
            "timing.rate 必须恰好包含 num 和 den",
        )
        .with_context(json!({
            "kind": "speech_index_registration",
            "reason": "invalid_rate",
        })));
    }
    Ok(())
}

/// Strictly parse a raw JSON body as a [`SpeechIndexRegistration`].
///
/// Invalid JSON, duplicate keys, unknown fields (including `timing.rate`
/// keys) and wrong types return structured `invalid_request` errors.
pub fn parse_speech_index_registration_body(
    bytes: &[u8],
) -> Result<SpeechIndexRegistration, SpeechApplicationError> {
    let value = strict_request_json(bytes, "speech_index_registration")?;
    validate_registration_rate_value(&value)?;
    serde_json::from_value::<SpeechIndexRegistration>(value).map_err(|error| {
        let detail = error.to_string();
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "$",
            format!("索引注册请求结构无效：{detail}"),
        )
        .with_context(json!({
            "kind": "speech_index_registration",
            "reason": "invalid_structure",
            "detail": detail,
        }))
    })
}

/// Result of an explicit index registration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechIndexRegistrationOutcome {
    pub snapshot_id: String,
    pub project_id: Uuid,
    pub revision_id: String,
    pub resolved_revision_id: Uuid,
    /// Staleness observed against the project at this call.
    pub stale: bool,
    /// `true` when an identical existing registration was returned unchanged.
    pub replayed: bool,
    pub asset_map_digest: String,
}

/// Persisted immutable index registration record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechIndexRecord {
    pub schema_version: u32,
    pub snapshot_id: String,
    pub project_id: String,
    pub revision_id: String,
    pub resolved_revision_id: Uuid,
    pub stale_at_registration: bool,
    pub snapshot: SpeechSnapshot,
    pub timing: SpeechTimingSnapshot,
    pub asset_map: BTreeMap<String, Uuid>,
    pub asset_map_digest: String,
    /// C02 trusted transcript/cache/engine binding. Absent for legacy records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<index::SpeechIndexBinding>,
    pub checksum: String,
}

#[derive(Serialize)]
struct SpeechIndexChecksumView<'a> {
    schema_version: u32,
    snapshot_id: &'a str,
    project_id: &'a str,
    revision_id: &'a str,
    resolved_revision_id: Uuid,
    stale_at_registration: bool,
    snapshot: &'a SpeechSnapshot,
    timing: &'a SpeechTimingSnapshot,
    asset_map: &'a BTreeMap<String, Uuid>,
    asset_map_digest: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    binding: Option<&'a index::SpeechIndexBinding>,
}

/// Serializable summary of the existing project operations produced for a
/// compiled speech batch (project::Operation itself is not Serialize).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechPlannedOperations {
    pub remove_ranges: Vec<SpeechFrameRange>,
    pub restores: Vec<SpeechPlannedRestore>,
    pub covers: Vec<SpeechPlannedCover>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechPlannedRestore {
    pub asset_id: Uuid,
    pub in_frame: i64,
    pub out_frame: i64,
    pub timeline_frame: i64,
    pub speed: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechPlannedCover {
    pub asset_id: Uuid,
    pub track: usize,
    pub start_frame: i64,
    pub end_frame: i64,
    pub in_frame: i64,
    pub speed: f32,
    pub gain_db: f32,
}

/// Persisted seam/join record file for one committed speech revision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechRevisionRecord {
    pub schema_version: u32,
    pub project_id: Uuid,
    pub request_id: String,
    pub snapshot_id: String,
    pub parent_revision: String,
    pub parent_revision_id: Uuid,
    pub revision_id: Uuid,
    pub revision_number: usize,
    pub asset_map: BTreeMap<String, Uuid>,
    pub asset_map_digest: String,
    pub request: SpeechEditRequest,
    pub plan: CompiledSpeechPlan,
    pub operations: SpeechPlannedOperations,
    pub seam_records: Vec<SpeechSeamRecord>,
    pub join_records: Vec<SpeechJoinRecord>,
    pub checksum: String,
}

#[derive(Serialize)]
struct SpeechRevisionChecksumView<'a> {
    schema_version: u32,
    project_id: Uuid,
    request_id: &'a str,
    snapshot_id: &'a str,
    parent_revision: &'a str,
    parent_revision_id: Uuid,
    revision_id: Uuid,
    revision_number: usize,
    asset_map: &'a BTreeMap<String, Uuid>,
    asset_map_digest: &'a str,
    request: &'a SpeechEditRequest,
    plan: &'a CompiledSpeechPlan,
    operations: &'a SpeechPlannedOperations,
    seam_records: &'a [SpeechSeamRecord],
    join_records: &'a [SpeechJoinRecord],
}

/// Result of a successful (or replayed/repaired) speech submission.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechSubmitOutcome {
    pub project_id: Uuid,
    pub request_id: String,
    pub snapshot_id: String,
    pub parent_revision: String,
    pub parent_revision_id: Uuid,
    pub revision_id: Uuid,
    pub revision_number: usize,
    pub current_revision_id: Option<Uuid>,
    pub version_count: usize,
    /// `true` when T07 returned the stored outcome for an earlier commit.
    pub replayed: bool,
    /// `true` when this replay recreated a missing seam record file.
    pub seams_repaired: bool,
    pub asset_map_digest: String,
    pub plan: CompiledSpeechPlan,
    pub operations: SpeechPlannedOperations,
    pub seam_records: Vec<SpeechSeamRecord>,
    pub join_records: Vec<SpeechJoinRecord>,
}

/// Filesystem path of the immutable index record for `snapshot_id`.
///
/// The filename is the SHA-256 digest of the complete snapshot ID, so path
/// separators/dots in the ID cannot escape the sidecar directory.
pub fn speech_index_path(workspace: &Workspace, snapshot_id: &str) -> PathBuf {
    workspace
        .dir
        .join(SPEECH_SIDECAR_ROOT)
        .join("indexes")
        .join(index_filename(snapshot_id))
}

/// Filesystem path of the seam/join record for a committed revision.
pub fn speech_revision_record_path(workspace: &Workspace, revision_id: Uuid) -> PathBuf {
    workspace
        .dir
        .join(SPEECH_SIDECAR_ROOT)
        .join("revisions")
        .join(revision_filename(revision_id))
}

fn index_filename(snapshot_id: &str) -> String {
    format!("{}.json", sha256_hex(snapshot_id.as_bytes()))
}

fn revision_filename(revision_id: Uuid) -> String {
    format!("{revision_id}.json")
}

fn speech_index_logical_path(snapshot_id: &str) -> String {
    format!("speech/indexes/{}", index_filename(snapshot_id))
}

fn speech_revision_logical_path(revision_id: Uuid) -> String {
    format!("speech/revisions/{}", revision_filename(revision_id))
}

fn identifier_problem(value: &str) -> Option<&'static str> {
    if value.trim().is_empty() {
        return Some("empty_id");
    }
    if value != value.trim() {
        return Some("padded_id");
    }
    if value.len() > MAX_SPEECH_IDENTIFIER_LEN {
        return Some("too_long");
    }
    if value.chars().any(char::is_control) {
        return Some("control_character");
    }
    None
}

fn invalid_snapshot_identifier(
    field: &str,
    value: &str,
    reason: &'static str,
) -> SpeechEditError {
    SpeechEditError::new(
        SpeechEditErrorCode::InvalidSnapshot,
        format!("snapshot.{field}"),
        format!("索引快照标识符 {field} 无效（{reason}）"),
    )
    .with_context(json!({
        "kind": "snapshot",
        "field": field,
        "value": value,
        "reason": reason,
    }))
}

fn invalid_timing_identifier(
    path: &str,
    kind: &str,
    value: &str,
    reason: &'static str,
) -> SpeechEditError {
    SpeechEditError::new(
        SpeechEditErrorCode::InvalidTiming,
        path,
        format!("时序快照 {kind} 标识符无效（{reason}）"),
    )
    .with_context(json!({
        "kind": kind,
        "id": value,
        "reason": reason,
    }))
}

fn register_snapshot_id<'a>(
    seen: &mut HashMap<&'a str, &'static str>,
    id: &'a str,
    kind: &'static str,
) -> Result<(), SpeechEditError> {
    if let Some(reason) = identifier_problem(id) {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::InvalidSnapshot,
            "snapshot",
            format!("索引快照 ID 无效：{kind} {id:?}（{reason}）"),
        )
        .with_context(json!({
            "kind": kind,
            "id": id,
            "reason": reason,
        })));
    }
    if let Some(previous_kind) = seen.get(id) {
        return Err(SpeechEditError::new(
            SpeechEditErrorCode::InvalidSnapshot,
            "snapshot",
            format!("索引快照 ID 冲突：{kind} {id} 与已有 {previous_kind} 同名"),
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

fn validate_snapshot_structure(snapshot: &SpeechSnapshot) -> Result<(), SpeechEditError> {
    for (field, value) in [
        ("snapshot_id", snapshot.snapshot_id.as_str()),
        ("project_id", snapshot.project_id.as_str()),
        ("revision_id", snapshot.revision_id.as_str()),
    ] {
        if let Some(reason) = identifier_problem(value) {
            return Err(invalid_snapshot_identifier(field, value, reason));
        }
    }
    let mut seen: HashMap<&str, &'static str> = HashMap::new();
    for clip in &snapshot.clips {
        register_snapshot_id(&mut seen, &clip.id, "clip")?;
        for sentence in &clip.sentences {
            register_snapshot_id(&mut seen, &sentence.id, "sentence")?;
            for word in &sentence.words {
                register_snapshot_id(&mut seen, &word.id, "word")?;
            }
        }
    }
    for join in &snapshot.joins {
        register_snapshot_id(&mut seen, &join.id, "join")?;
        for (field, value) in [
            ("left_source", join.left_source.as_str()),
            ("right_source", join.right_source.as_str()),
        ] {
            if let Some(reason) = identifier_problem(value) {
                return Err(SpeechEditError::new(
                    SpeechEditErrorCode::InvalidSnapshot,
                    "snapshot",
                    format!("索引快照无效：join {} 的 {field} 无效（{reason}）", join.id),
                )
                .with_context(json!({
                    "kind": "join",
                    "id": join.id,
                    "field": field,
                    "reason": reason,
                })));
            }
        }
    }
    for shot in &snapshot.shots {
        register_snapshot_id(&mut seen, &shot.id, "shot")?;
    }
    Ok(())
}

fn validate_timing_identifiers(timing: &SpeechTimingSnapshot) -> Result<(), SpeechEditError> {
    for (field, value) in [
        ("snapshot_id", timing.snapshot_id.as_str()),
        ("project_id", timing.project_id.as_str()),
        ("revision_id", timing.revision_id.as_str()),
    ] {
        if let Some(reason) = identifier_problem(value) {
            return Err(invalid_timing_identifier(
                &format!("timing.{field}"),
                field,
                value,
                reason,
            ));
        }
    }
    if let Some(current) = timing.current_revision_id.as_deref()
        && let Some(reason) = identifier_problem(current)
    {
        return Err(invalid_timing_identifier(
            "timing.current_revision_id",
            "current_revision",
            current,
            reason,
        ));
    }
    for (clip_index, clip) in timing.clips.iter().enumerate() {
        let clip_path = format!("timing.clips[{clip_index}]");
        for (field, value, kind) in [
            ("id", clip.id.as_str(), "clip"),
            ("source_id", clip.source_id.as_str(), "source"),
        ] {
            if let Some(reason) = identifier_problem(value) {
                return Err(invalid_timing_identifier(
                    &format!("{clip_path}.{field}"),
                    kind,
                    value,
                    reason,
                ));
            }
        }
        for (sentence_index, sentence) in clip.sentences.iter().enumerate() {
            let sentence_path = format!("{clip_path}.sentences[{sentence_index}]");
            if let Some(reason) = identifier_problem(&sentence.id) {
                return Err(invalid_timing_identifier(
                    &format!("{sentence_path}.id"),
                    "sentence",
                    &sentence.id,
                    reason,
                ));
            }
            for (word_index, word) in sentence.words.iter().enumerate() {
                if let Some(reason) = identifier_problem(&word.id) {
                    return Err(invalid_timing_identifier(
                        &format!("{sentence_path}.words[{word_index}].id"),
                        "word",
                        &word.id,
                        reason,
                    ));
                }
            }
        }
    }
    for (index, join) in timing.joins.iter().enumerate() {
        if let Some(reason) = identifier_problem(&join.id) {
            return Err(invalid_timing_identifier(
                &format!("timing.joins[{index}].id"),
                "join",
                &join.id,
                reason,
            ));
        }
    }
    for (index, shot) in timing.shots.iter().enumerate() {
        let path = format!("timing.shots[{index}]");
        for (field, value, kind) in [
            ("id", shot.id.as_str(), "shot"),
            ("asset_id", shot.asset_id.as_str(), "shot_asset"),
        ] {
            if let Some(reason) = identifier_problem(value) {
                return Err(invalid_timing_identifier(
                    &format!("{path}.{field}"),
                    kind,
                    value,
                    reason,
                ));
            }
        }
    }
    Ok(())
}

fn referenced_sources(
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
) -> BTreeSet<String> {
    let mut referenced = BTreeSet::new();
    for clip in &timing.clips {
        referenced.insert(clip.source_id.clone());
    }
    for shot in &timing.shots {
        referenced.insert(shot.asset_id.clone());
    }
    for join in &snapshot.joins {
        referenced.insert(join.left_source.clone());
        referenced.insert(join.right_source.clone());
    }
    referenced
}

fn validate_mapping_coverage(
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
    asset_map: &BTreeMap<String, Uuid>,
) -> Result<(), SpeechApplicationError> {
    for source_id in asset_map.keys() {
        if let Some(reason) = identifier_problem(source_id) {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::AssetMappingInvalid,
                "asset_map",
                format!("asset_map 的 source_id {source_id:?} 无效（{reason}）"),
            )
            .with_context(json!({
                "reason": "invalid_source_id",
                "source_id": source_id,
                "detail": reason,
            })));
        }
    }
    let referenced = referenced_sources(snapshot, timing);
    let missing: Vec<String> = referenced
        .iter()
        .filter(|source_id| !asset_map.contains_key(*source_id))
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::AssetMappingMissing,
            "asset_map",
            format!(
                "asset_map 缺少快照/时序引用的来源映射：{}",
                missing.join(", ")
            ),
        )
        .with_context(json!({
            "reason": "missing_source_mapping",
            "missing_source_ids": missing,
            "referenced_source_ids": referenced.iter().collect::<Vec<_>>(),
        })));
    }
    let extra: Vec<String> = asset_map
        .keys()
        .filter(|source_id| !referenced.contains(*source_id))
        .cloned()
        .collect();
    if !extra.is_empty() {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::AssetMappingInvalid,
            "asset_map",
            format!(
                "asset_map 包含快照/时序未引用的来源键：{}",
                extra.join(", ")
            ),
        )
        .with_context(json!({
            "reason": "unknown_source_id",
            "extra_source_ids": extra,
            "referenced_source_ids": referenced.iter().collect::<Vec<_>>(),
        })));
    }
    Ok(())
}

fn validate_mapping_for_project(
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
    asset_map: &BTreeMap<String, Uuid>,
    project: &Project,
) -> Result<(), SpeechApplicationError> {
    validate_mapping_coverage(snapshot, timing, asset_map)?;
    for (source_id, asset_id) in asset_map {
        if !project.assets.iter().any(|asset| asset.id == *asset_id) {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::AssetMappingInvalid,
                "asset_map",
                format!(
                    "asset_map 将来源 {source_id} 映射到项目中不存在的素材 UUID {asset_id}"
                ),
            )
            .with_context(json!({
                "reason": "asset_not_found",
                "source_id": source_id,
                "asset_id": asset_id,
            })));
        }
    }
    Ok(())
}

fn asset_map_digest(
    asset_map: &BTreeMap<String, Uuid>,
) -> Result<String, SpeechApplicationError> {
    let bytes = serde_json::to_vec(asset_map).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "asset_map",
            format!("无法规范化 asset_map：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed", "retryable": false}))
    })?;
    Ok(sha256_hex(&bytes))
}

fn validate_project_id(
    project: &Project,
    project_id: &str,
    path: &str,
) -> Result<Uuid, SpeechApplicationError> {
    let parsed = project_id.parse::<Uuid>().map_err(|_| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::ProjectMismatch,
            path,
            format!("project_id {project_id:?} 不是有效 UUID，无法匹配当前项目"),
        )
        .with_context(json!({
            "reason": "invalid_project_uuid",
            "expected_project_id": project.id,
            "actual_project_id": project_id,
        }))
    })?;
    if parsed != project.id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::ProjectMismatch,
            path,
            format!(
                "索引快照 project_id {parsed} 与当前项目 {} 不一致",
                project.id
            ),
        )
        .with_context(json!({
            "reason": "project_id_mismatch",
            "expected_project_id": project.id,
            "actual_project_id": parsed,
        })));
    }
    Ok(parsed)
}

fn resolve_stable_snapshot_revision_id(
    project: &Project,
    raw: &str,
    path: &str,
) -> Result<Uuid, SpeechApplicationError> {
    if matches!(raw.to_ascii_lowercase().as_str(), "current" | "latest") {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidSnapshot,
            path,
            format!("索引快照 revision_id 不能使用不稳定别名「{raw}」；请使用 UUID 或 vN/rN 等稳定别名"),
        )
        .with_context(json!({
            "reason": "unstable_revision_alias",
            "revision_id": raw,
        })));
    }
    project.resolve_revision_id(raw).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::RevisionNotFound,
            path,
            format!("找不到索引快照对应的剪辑版本「{raw}」"),
        )
        .with_context(json!({
            "reason": "revision_not_found",
            "revision_id": raw,
            "available_versions": project.revisions.len(),
            "detail": error.to_string(),
        }))
    })
}

fn resolve_submit_revision_id(
    project: &Project,
    raw: &str,
) -> Result<Uuid, SpeechApplicationError> {
    project.resolve_revision_id(raw).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::RevisionNotFound,
            "$.expected_revision",
            format!("找不到请求指定的父版本「{raw}」"),
        )
        .with_context(json!({
            "reason": "revision_not_found",
            "expected_revision": raw,
            "available_versions": project.revisions.len(),
            "detail": error.to_string(),
        }))
    })
}

fn apply_restore_clip_attributes(
    project: &Project,
    parent_revision_id: Uuid,
    asset_lookup: &HashMap<String, Uuid>,
    join_records: &[SpeechJoinRecord],
    edit: &mut project::Edit,
) -> Result<(), SpeechApplicationError> {
    let parent_revision = project.revision(parent_revision_id).map_err(|_| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::RevisionNotFound,
            "$.expected_revision",
            format!("找不到父版本 {parent_revision_id}"),
        )
        .with_context(json!({"reason": "revision_not_found", "revision_id": parent_revision_id}))
    })?;
    let join_assets: Vec<Option<Uuid>> = join_records
        .iter()
        .map(|join| {
            asset_lookup
                .get(&join.left_source)
                .copied()
                .or_else(|| join.left_source.parse::<Uuid>().ok())
        })
        .collect();
    let mut used_joins: HashSet<usize> = HashSet::new();
    for operation in &mut edit.operations {
        let ProjectOperation::InsertSource {
            asset_id,
            in_frame,
            out_frame,
            timeline_frame,
            speed,
            scale,
            focus_x,
            focus_y,
            gain_db,
            transition_in,
        } = operation
        else {
            continue;
        };
        let operation_asset = asset_id.parse::<Uuid>().map_err(|_| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidPlan,
                "$.operations",
                format!("恢复插入片段 asset_id「{asset_id}」不是规范素材 UUID"),
            )
            .with_context(json!({
                "reason": "restore_operation_asset_not_uuid",
                "asset_id": asset_id,
            }))
        })?;
        let operation_source = SpeechFrameRange::new(*in_frame, *out_frame);
        // Match by real join identity geometry, never by edit/operation array
        // position: compile sorts InsertSource operations by parent timeline
        // while join_records keep request edit order (including reverse order).
        let matches: Vec<usize> = join_records
            .iter()
            .enumerate()
            .filter_map(|(index, join)| {
                (join_assets[index] == Some(operation_asset)
                    && join.restored_source_range == operation_source
                    && join.timeline_insert_frame == *timeline_frame)
                    .then_some(index)
            })
            .collect();
        if matches.is_empty() {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidPlan,
                "$.operations",
                format!(
                    "恢复插入操作（asset {} 源 {:?} 时间线 {}）找不到匹配的 join 记录",
                    operation_asset, operation_source, timeline_frame
                ),
            )
            .with_context(json!({
                "reason": "restore_operation_join_not_found",
                "asset_id": operation_asset,
                "source_range": operation_source,
                "timeline_frame": timeline_frame,
                "join_count": join_records.len(),
            })));
        }
        if matches.len() > 1 {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidTiming,
                "$.operations",
                format!(
                    "恢复插入操作（asset {} 源 {:?} 时间线 {}）匹配到多个 join 记录，身份歧义",
                    operation_asset, operation_source, timeline_frame
                ),
            )
            .with_context(json!({
                "reason": "restore_operation_join_ambiguous",
                "asset_id": operation_asset,
                "source_range": operation_source,
                "timeline_frame": timeline_frame,
                "matching_join_indices": matches,
            })));
        }
        let join_index = matches[0];
        if !used_joins.insert(join_index) {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidTiming,
                "$.operations",
                format!(
                    "多个恢复插入操作重复匹配同一 join 记录 {}",
                    join_records[join_index].join_id
                ),
            )
            .with_context(json!({
                "reason": "restore_operation_join_duplicate",
                "join_index": join_index,
                "join_id": join_records[join_index].join_id,
            })));
        }
        let join = &join_records[join_index];
        let join_asset = join_assets[join_index].ok_or_else(|| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::AssetMappingMissing,
                format!("$.join_records[{join_index}].left_source"),
                format!("无法解析接缝来源 {}", join.left_source),
            )
            .with_context(json!({
                "reason": "unresolved_restore_asset",
                "join_id": join.join_id,
            }))
        })?;
        if (join.restore_speed - *speed).abs() > 1e-6 {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidTiming,
                format!("$.join_records[{join_index}]"),
                format!(
                    "恢复插入操作速度 {} 与 join {} restore_speed {} 不一致",
                    *speed, join.join_id, join.restore_speed
                ),
            )
            .with_context(json!({
                "reason": "restore_clip_speed_mismatch",
                "join_id": join.join_id,
                "operation_speed": *speed,
                "restore_speed": join.restore_speed,
            })));
        }
        let mut pair_matches = parent_revision.clips.windows(2).filter(|pair| {
            let left = &pair[0];
            let right = &pair[1];
            left.start_frame + left.duration() == join.parent_timeline_frame
                && right.start_frame == join.parent_timeline_frame
                && left.asset_id == join_asset
                && right.asset_id == join_asset
                && left.out_frame == join.restored_source_range.start_frame
                && right.in_frame == join.restored_source_range.end_frame
        });
        let pair = pair_matches.next().ok_or_else(|| {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidTiming,
                format!("$.join_records[{join_index}]"),
                format!("找不到接缝 {} 对应的父版本相邻片段", join.join_id),
            )
            .with_context(json!({
                "reason": "restore_clip_pair_not_found",
                "join_id": join.join_id,
                "parent_timeline_frame": join.parent_timeline_frame,
                "restored_source_range": join.restored_source_range,
            }))
        })?;
        if pair_matches.next().is_some() {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidTiming,
                format!("$.join_records[{join_index}]"),
                format!("接缝 {} 匹配到多个父版本相邻片段对", join.join_id),
            )
            .with_context(json!({
                "reason": "restore_clip_pair_ambiguous",
                "join_id": join.join_id,
            })));
        }
        let (left, right) = (&pair[0], &pair[1]);
        let attrs_equal = left.scale == right.scale
            && left.focus_x == right.focus_x
            && left.focus_y == right.focus_y
            && left.gain_db == right.gain_db
            && left.transition_in == right.transition_in
            && left.speed == right.speed;
        if !attrs_equal {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidTiming,
                format!("$.join_records[{join_index}]"),
                format!(
                    "接缝 {} 左右片段属性不一致，拒绝用默认值重置恢复片段",
                    join.join_id
                ),
            )
            .with_context(json!({
                "reason": "restore_clip_attributes_mismatch",
                "join_id": join.join_id,
                "left_scale": left.scale,
                "right_scale": right.scale,
                "left_focus_x": left.focus_x,
                "right_focus_x": right.focus_x,
                "left_focus_y": left.focus_y,
                "right_focus_y": right.focus_y,
                "left_gain_db": left.gain_db,
                "right_gain_db": right.gain_db,
                "left_transition": left.transition_in,
                "right_transition": right.transition_in,
                "left_speed": left.speed,
                "right_speed": right.speed,
            })));
        }
        if (left.speed - join.restore_speed).abs() > 1e-6
            || (left.speed - *speed).abs() > 1e-6
        {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidTiming,
                format!("$.join_records[{join_index}]"),
                format!("接缝 {} 恢复速度与父片段速度不一致", join.join_id),
            )
            .with_context(json!({
                "reason": "restore_clip_speed_mismatch",
                "join_id": join.join_id,
                "left_speed": left.speed,
                "restore_speed": join.restore_speed,
            })));
        }
        // Preserve every clip visual/audio attribute through the strict v1
        // InsertSource restore; never silently reset to compile defaults.
        *scale = left.scale;
        *focus_x = left.focus_x;
        *focus_y = left.focus_y;
        *gain_db = left.gain_db;
        *transition_in = left.transition_in;
        *speed = left.speed;
    }
    if used_joins.len() != join_records.len() {
        let unused: Vec<usize> = (0..join_records.len())
            .filter(|index| !used_joins.contains(index))
            .collect();
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidPlan,
            "$.join_records",
            "存在未转换为恢复插入操作的 join 记录",
        )
        .with_context(json!({
            "reason": "restore_join_unused",
            "unused_join_indices": unused,
            "join_count": join_records.len(),
            "used_join_count": used_joins.len(),
        })));
    }
    Ok(())
}

fn registration_staleness(
    project: &Project,
    resolved_revision_id: Uuid,
    timing: &SpeechTimingSnapshot,
) -> bool {
    project.current != Some(resolved_revision_id)
        || timing
            .current_revision_id
            .as_deref()
            .is_some_and(|current| current != timing.revision_id)
}

fn compute_index_checksum(record: &SpeechIndexRecord) -> Result<String, SpeechApplicationError> {
    let view = SpeechIndexChecksumView {
        schema_version: record.schema_version,
        snapshot_id: &record.snapshot_id,
        project_id: &record.project_id,
        revision_id: &record.revision_id,
        resolved_revision_id: record.resolved_revision_id,
        stale_at_registration: record.stale_at_registration,
        snapshot: &record.snapshot,
        timing: &record.timing,
        asset_map: &record.asset_map,
        asset_map_digest: &record.asset_map_digest,
        binding: record.binding.as_ref(),
    };
    let bytes = serde_json::to_vec(&view).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "speech_index",
            format!("无法序列化索引记录以计算校验和：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed", "retryable": false}))
    })?;
    Ok(sha256_hex(&bytes))
}

fn compute_revision_checksum(
    record: &SpeechRevisionRecord,
) -> Result<String, SpeechApplicationError> {
    let view = SpeechRevisionChecksumView {
        schema_version: record.schema_version,
        project_id: record.project_id,
        request_id: &record.request_id,
        snapshot_id: &record.snapshot_id,
        parent_revision: &record.parent_revision,
        parent_revision_id: record.parent_revision_id,
        revision_id: record.revision_id,
        revision_number: record.revision_number,
        asset_map: &record.asset_map,
        asset_map_digest: &record.asset_map_digest,
        request: &record.request,
        plan: &record.plan,
        operations: &record.operations,
        seam_records: &record.seam_records,
        join_records: &record.join_records,
    };
    let bytes = serde_json::to_vec(&view).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "speech_revision_record",
            format!("无法序列化接缝记录以计算校验和：{error}"),
        )
        .with_context(json!({"reason": "serialize_failed", "retryable": false}))
    })?;
    Ok(sha256_hex(&bytes))
}

fn corrupt_record(
    logical_path: &str,
    kind: &str,
    reason: &str,
    extra: Value,
) -> SpeechApplicationError {
    let mut context = Map::new();
    context.insert("kind".into(), json!(kind));
    context.insert("reason".into(), json!(reason));
    context.insert("file_path".into(), json!(logical_path));
    context.insert("retryable".into(), json!(false));
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            context.insert(key, value);
        }
    }
    SpeechApplicationError::new(
        SpeechApplicationErrorCode::CorruptRecord,
        kind,
        format!("已持久化的 {kind} 损坏或不一致（{reason}）：{logical_path}"),
    )
    .with_context(Value::Object(context))
}

fn sidecar_storage_error(
    operation: &str,
    logical_path: &str,
    reason: &str,
    message: impl Into<String>,
    extra: Value,
    retryable: bool,
) -> SpeechApplicationError {
    let mut context = Map::new();
    context.insert("operation".into(), json!(operation));
    context.insert("file_path".into(), json!(logical_path));
    context.insert("reason".into(), json!(reason));
    context.insert("retryable".into(), json!(retryable));
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            context.insert(key, value);
        }
    }
    SpeechApplicationError::new(
        SpeechApplicationErrorCode::Storage,
        "$",
        message.into(),
    )
    .with_context(Value::Object(context))
}

fn attach_context(mut error: SpeechApplicationError, extra: Value) -> SpeechApplicationError {
    let mut context = match error.context {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            context.insert(key, value);
        }
    }
    error.context = Value::Object(context);
    error
}

fn strict_json_value(
    bytes: &[u8],
    logical_path: &str,
    kind: &str,
) -> Result<Value, SpeechApplicationError> {
    serde_json::from_slice::<StrictJson>(bytes).map_err(|error| {
        let detail = error.to_string();
        let reason = if detail.contains("duplicate object key") {
            "duplicate_json_key"
        } else {
            "invalid_json"
        };
        corrupt_record(logical_path, kind, reason, json!({"detail": detail}))
    })?;
    serde_json::from_slice::<Value>(bytes).map_err(|error| {
        corrupt_record(
            logical_path,
            kind,
            "invalid_json",
            json!({"detail": error.to_string()}),
        )
    })
}

pub(crate) struct StrictJson;

impl<'de> Deserialize<'de> for StrictJson {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StrictJsonVisitor;

        impl<'de> serde::de::Visitor<'de> for StrictJsonVisitor {
            type Value = StrictJson;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("valid JSON without duplicate object keys")
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(StrictJson)
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(StrictJson)
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(StrictJson)
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(StrictJson)
            }

            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(StrictJson)
            }

            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(StrictJson)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StrictJson)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(StrictJson)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                StrictJson::deserialize(deserializer)
            }

            fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                while sequence.next_element::<StrictJson>()?.is_some() {}
                Ok(StrictJson)
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut seen: HashSet<String> = HashSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate object key: {key}"
                        )));
                    }
                    let _ = map.next_value::<StrictJson>()?;
                }
                Ok(StrictJson)
            }
        }

        deserializer.deserialize_any(StrictJsonVisitor)
    }
}

fn validate_strict_index_rate_value(
    value: &Value,
    logical_path: &str,
) -> Result<(), SpeechApplicationError> {
    let Some(rate) = value.get("timing").and_then(|timing| timing.get("rate")) else {
        return Ok(());
    };
    if rate.is_null() {
        return Ok(());
    }
    let Some(object) = rate.as_object() else {
        return Err(corrupt_record(
            logical_path,
            "speech_index",
            "invalid_rate",
            json!({"detail": "timing.rate must be an object or null"}),
        ));
    };
    for key in object.keys() {
        if key != "num" && key != "den" {
            return Err(corrupt_record(
                logical_path,
                "speech_index",
                "unknown_rate_field",
                json!({"field": key}),
            ));
        }
    }
    if object.len() != 2 || !object.contains_key("num") || !object.contains_key("den") {
        return Err(corrupt_record(
            logical_path,
            "speech_index",
            "invalid_rate",
            json!({"detail": "timing.rate must contain exactly num and den"}),
        ));
    }
    Ok(())
}

fn set_private_file_mode(
    file: &fs::File,
    logical_path: &str,
) -> Result<(), SpeechApplicationError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| {
                sidecar_storage_error(
                    "设置文件权限 0600",
                    logical_path,
                    "io_write_failed",
                    format!("设置文件权限 0600 失败（{logical_path}）：{error}"),
                    json!({"io_kind": format!("{:?}", error.kind())}),
                    true,
                )
            })?;
    }
    #[cfg(not(unix))]
    let _ = (file, logical_path);
    Ok(())
}

fn sync_directory_best_effort(dir: &Path) {
    #[cfg(unix)]
    if let Ok(file) = fs::File::open(dir) {
        let _ = file.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(unix)]
fn validate_existing_sidecar_dir_meta(
    logical_path: &str,
    metadata: &fs::Metadata,
    require_writable: bool,
    base_uid: Option<u32>,
) -> Result<(), SpeechApplicationError> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    if metadata.uid() != base_uid.unwrap_or(metadata.uid()) {
        return Err(sidecar_storage_error(
            "检查侧车目录",
            logical_path,
            "directory_owner_mismatch",
            format!("侧车目录 {logical_path} 的属主与工作区不一致，拒绝使用"),
            json!({"directory_uid": metadata.uid(), "workspace_uid": base_uid}),
            false,
        ));
    }
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o022 != 0 {
        return Err(sidecar_storage_error(
            "检查侧车目录",
            logical_path,
            "insecure_permissions",
            format!("侧车目录 {logical_path} 权限 {mode:o} 允许组/其他写入，拒绝使用"),
            json!({"mode": format!("{mode:o}")}),
            false,
        ));
    }
    if require_writable && mode & 0o200 == 0 {
        return Err(sidecar_storage_error(
            "检查侧车目录",
            logical_path,
            "directory_read_only",
            format!("侧车目录 {logical_path} 当前只读（权限 {mode:o}），拒绝自动改写权限"),
            json!({"mode": format!("{mode:o}")}),
            false,
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_existing_sidecar_dir_meta(
    logical_path: &str,
    _metadata: &fs::Metadata,
    _require_writable: bool,
    _base_uid: Option<u32>,
) -> Result<(), SpeechApplicationError> {
    let _ = logical_path;
    Ok(())
}

fn validate_sidecar_components(
    workspace_dir: &Path,
    components: &[&str],
    require_writable: bool,
    create_missing: bool,
) -> Result<Option<PathBuf>, SpeechApplicationError> {
    let mut current = workspace_dir.to_path_buf();
    #[cfg(unix)]
    let base_uid = {
        use std::os::unix::fs::MetadataExt as _;
        fs::symlink_metadata(workspace_dir)
            .ok()
            .map(|metadata| metadata.uid())
    };
    #[cfg(not(unix))]
    let base_uid: Option<u32> = None;

    for index in 0..components.len() {
        let component = components[index];
        let logical = components[..=index].join("/");
        let next = current.join(component);
        match fs::symlink_metadata(&next) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if !create_missing {
                    return Ok(None);
                }
                let created = {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::DirBuilderExt as _;
                        match fs::DirBuilder::new().mode(0o700).create(&next) {
                            Ok(()) => true,
                            Err(error) if error.kind() == ErrorKind::AlreadyExists => false,
                            Err(error) => {
                                return Err(sidecar_storage_error(
                                    "创建侧车目录",
                                    &logical,
                                    "io_write_failed",
                                    format!("创建侧车目录 {logical} 失败：{error}"),
                                    json!({"io_kind": format!("{:?}", error.kind())}),
                                    true,
                                ));
                            }
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        match fs::create_dir(&next) {
                            Ok(()) => true,
                            Err(error) if error.kind() == ErrorKind::AlreadyExists => false,
                            Err(error) => {
                                return Err(sidecar_storage_error(
                                    "创建侧车目录",
                                    &logical,
                                    "io_write_failed",
                                    format!("创建侧车目录 {logical} 失败：{error}"),
                                    json!({"io_kind": format!("{:?}", error.kind())}),
                                    true,
                                ));
                            }
                        }
                    }
                };
                let metadata = fs::symlink_metadata(&next).map_err(|error| {
                    sidecar_storage_error(
                        "检查侧车目录",
                        &logical,
                        "io_read_failed",
                        format!("检查侧车目录 {logical} 失败：{error}"),
                        json!({"io_kind": format!("{:?}", error.kind())}),
                        false,
                    )
                })?;
                if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                    return Err(sidecar_storage_error(
                        "检查侧车目录",
                        &logical,
                        "not_directory",
                        format!("侧车路径 {logical} 不是普通目录"),
                        json!({}),
                        false,
                    ));
                }
                if created {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt as _;
                        fs::set_permissions(&next, fs::Permissions::from_mode(0o700))
                            .map_err(|error| {
                                sidecar_storage_error(
                                    "设置侧车目录权限",
                                    &logical,
                                    "io_write_failed",
                                    format!("设置侧车目录 {logical} 权限 0700 失败：{error}"),
                                    json!({"io_kind": format!("{:?}", error.kind())}),
                                    true,
                                )
                            })?;
                    }
                } else {
                    validate_existing_sidecar_dir_meta(
                        &logical,
                        &metadata,
                        require_writable,
                        base_uid,
                    )?;
                }
            }
            Err(error) => {
                return Err(sidecar_storage_error(
                    "检查侧车目录",
                    &logical,
                    "io_read_failed",
                    format!("检查侧车目录 {logical} 失败：{error}"),
                    json!({"io_kind": format!("{:?}", error.kind())}),
                    false,
                ));
            }
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(sidecar_storage_error(
                        "检查侧车目录",
                        &logical,
                        "symlink_not_allowed",
                        format!("侧车路径 {logical} 不能是符号链接"),
                        json!({}),
                        false,
                    ));
                }
                if !metadata.file_type().is_dir() {
                    return Err(sidecar_storage_error(
                        "检查侧车目录",
                        &logical,
                        "not_directory",
                        format!("侧车路径 {logical} 已存在但不是目录"),
                        json!({}),
                        false,
                    ));
                }
                validate_existing_sidecar_dir_meta(
                    &logical,
                    &metadata,
                    require_writable,
                    base_uid,
                )?;
            }
        }
        current = next;
    }
    Ok(Some(current))
}

fn read_sidecar_bytes(
    workspace: &Workspace,
    components: &[&str],
    filename: &str,
    logical_path: &str,
    kind: &str,
) -> Result<Option<Vec<u8>>, SpeechApplicationError> {
    let Some(directory) = validate_sidecar_components(
        &workspace.dir,
        components,
        false,
        false,
    )?
    else {
        return Ok(None);
    };
    let path = directory.join(filename);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(sidecar_storage_error(
            "检查侧车文件",
            logical_path,
            "io_read_failed",
            format!("检查 {logical_path} 失败：{error}"),
            json!({"io_kind": format!("{:?}", error.kind())}),
            false,
        )),
        Ok(metadata) if !metadata.file_type().is_file() => Err(corrupt_record(
            logical_path,
            kind,
            "not_regular_file",
            json!({}),
        )),
        Ok(_) => fs::read(&path)
            .map(Some)
            .map_err(|error| {
                sidecar_storage_error(
                    "读取侧车文件",
                    logical_path,
                    "io_read_failed",
                    format!("读取 {logical_path} 失败：{error}"),
                    json!({"io_kind": format!("{:?}", error.kind())}),
                    false,
                )
            }),
    }
}

fn write_new_sidecar_json<T: Serialize>(
    workspace: &Workspace,
    components: &[&str],
    filename: &str,
    logical_path: &str,
    value: &T,
    kind: &str,
) -> Result<bool, SpeechApplicationError> {
    let directory = validate_sidecar_components(
        &workspace.dir,
        components,
        true,
        true,
    )?
    .expect("create=true must return a directory");
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| {
        sidecar_storage_error(
            "序列化",
            logical_path,
            "serialize_failed",
            format!("序列化 {kind} 失败：{error}"),
            json!({}),
            false,
        )
    })?;
    let mut temp = tempfile::Builder::new()
        .prefix(".speech-sidecar-")
        .tempfile_in(&directory)
        .map_err(|error| {
            sidecar_storage_error(
                &format!("创建 {kind} 临时文件"),
                logical_path,
                "io_write_failed",
                format!("创建 {kind} 临时文件失败（{logical_path}）：{error}"),
                json!({"io_kind": format!("{:?}", error.kind())}),
                true,
            )
        })?;
    let path = directory.join(filename);
    let write_error = |operation: &str, error: std::io::Error| {
        sidecar_storage_error(
            operation,
            logical_path,
            "io_write_failed",
            format!("{operation}失败（{logical_path}）：{error}"),
            json!({"io_kind": format!("{:?}", error.kind())}),
            true,
        )
    };
    temp.as_file_mut()
        .write_all(&bytes)
        .map_err(|error| write_error("写入临时文件", error))?;
    temp.as_file_mut()
        .write_all(b"\n")
        .map_err(|error| write_error("写入临时文件", error))?;
    temp.as_file_mut()
        .flush()
        .map_err(|error| write_error("刷新临时文件", error))?;
    temp.as_file()
        .sync_all()
        .map_err(|error| write_error("同步临时文件", error))?;
    set_private_file_mode(temp.as_file(), logical_path)?;
    match temp.persist_noclobber(&path) {
        Ok(_) => {
            sync_directory_best_effort(&directory);
            Ok(true)
        }
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(write_error("原子保存", error.error)),
    }
}

fn read_workspace_project(workspace: &Workspace) -> Result<Project, SpeechApplicationError> {
    let path = workspace.dir.join("project.json");
    let bytes = fs::read(&path).map_err(|error| {
        sidecar_storage_error(
            "读取项目清单",
            "project.json",
            "io_read_failed",
            format!("读取项目清单 project.json 失败：{error}"),
            json!({"io_kind": format!("{:?}", error.kind())}),
            false,
        )
    })?;
    serde_json::from_slice::<Project>(&bytes).map_err(|error| {
        corrupt_record(
            "project.json",
            "project_manifest",
            "invalid_json",
            json!({"detail": error.to_string()}),
        )
    })
}

fn rates_equal(left: Rate, right: Rate) -> bool {
    u64::from(left.num) * u64::from(right.den)
        == u64::from(right.num) * u64::from(left.den)
}

fn invalid_timing_app(
    path: impl Into<String>,
    message: impl Into<String>,
    reason: &str,
    extra: Value,
) -> SpeechApplicationError {
    let mut context = Map::new();
    context.insert("reason".into(), json!(reason));
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            context.insert(key, value);
        }
    }
    SpeechApplicationError::new(
        SpeechApplicationErrorCode::InvalidTiming,
        path,
        message,
    )
    .with_context(Value::Object(context))
}

fn asset_mapping_invalid_app(
    path: impl Into<String>,
    message: impl Into<String>,
    reason: &str,
    extra: Value,
) -> SpeechApplicationError {
    let mut context = Map::new();
    context.insert("reason".into(), json!(reason));
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            context.insert(key, value);
        }
    }
    SpeechApplicationError::new(
        SpeechApplicationErrorCode::AssetMappingInvalid,
        path,
        message,
    )
    .with_context(Value::Object(context))
}

fn asset_mapping_missing_app(
    path: impl Into<String>,
    message: impl Into<String>,
    reason: &str,
    extra: Value,
) -> SpeechApplicationError {
    let mut context = Map::new();
    context.insert("reason".into(), json!(reason));
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            context.insert(key, value);
        }
    }
    SpeechApplicationError::new(
        SpeechApplicationErrorCode::AssetMappingMissing,
        path,
        message,
    )
    .with_context(Value::Object(context))
}

fn validate_geometry_binding(
    project: &Project,
    revision: &Revision,
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
    asset_map: &BTreeMap<String, Uuid>,
) -> Result<(), SpeechApplicationError> {
    validate_mapping_for_project(snapshot, timing, asset_map, project)?;

    let Some(project_rate) = project.rate else {
        return Err(invalid_timing_app(
            "project.rate",
            "项目缺少帧率，无法绑定口播时序快照",
            "project_rate_missing",
            json!({"revision_id": revision.id}),
        ));
    };
    if !rates_equal(project_rate, revision.rate) {
        return Err(invalid_timing_app(
            "project.rate",
            "项目帧率与父版本帧率不一致",
            "revision_project_rate_mismatch",
            json!({
                "revision_id": revision.id,
                "project_rate": {"num": project_rate.num, "den": project_rate.den},
                "revision_rate": {"num": revision.rate.num, "den": revision.rate.den},
            }),
        ));
    }
    if let Some(timing_rate) = timing.rate {
        if !rates_equal(timing_rate, revision.rate) || !rates_equal(timing_rate, project_rate) {
            return Err(invalid_timing_app(
                "timing.rate",
                format!(
                    "时序快照帧率 {}/{} 与父版本/项目帧率 {}/{} 不一致",
                    timing_rate.num,
                    timing_rate.den,
                    revision.rate.num,
                    revision.rate.den
                ),
                "timing_rate_mismatch",
                json!({
                    "timing_rate": {"num": timing_rate.num, "den": timing_rate.den},
                    "revision_rate": {"num": revision.rate.num, "den": revision.rate.den},
                    "project_rate": {"num": project_rate.num, "den": project_rate.den},
                }),
            ));
        }
    }

    if snapshot.clips.len() != timing.clips.len() {
        return Err(invalid_timing_app(
            "snapshot.clips",
            format!(
                "索引快照片段数 {} 与时序快照片段数 {} 不一致",
                snapshot.clips.len(),
                timing.clips.len()
            ),
            "snapshot_timing_clip_count_mismatch",
            json!({
                "snapshot_clip_count": snapshot.clips.len(),
                "timing_clip_count": timing.clips.len(),
            }),
        ));
    }
    if timing.clips.len() != revision.clips.len() {
        return Err(invalid_timing_app(
            "timing.clips",
            format!(
                "时序快照主轨片段数 {} 与父版本主轨片段数 {} 不一致",
                timing.clips.len(),
                revision.clips.len()
            ),
            "revision_clip_count_mismatch",
            json!({
                "timing_clip_count": timing.clips.len(),
                "revision_clip_count": revision.clips.len(),
                "revision_id": revision.id,
            }),
        ));
    }

    let mut resolved_clip_ids: HashSet<Uuid> = HashSet::new();
    for (index, ((timing_clip, snapshot_clip), revision_clip)) in timing
        .clips
        .iter()
        .zip(snapshot.clips.iter())
        .zip(revision.clips.iter())
        .enumerate()
    {
        let path = format!("timing.clips[{index}]");
        let resolved_id = project::resolve_clip_id(&revision.clips, &timing_clip.id)
            .map_err(|error| {
                invalid_timing_app(
                    format!("{path}.id"),
                    format!(
                        "时序快照片段 ID {:?} 无法解析为父版本真实片段",
                        timing_clip.id
                    ),
                    "clip_id_not_in_revision",
                    json!({
                        "clip_index": index,
                        "timing_clip_id": timing_clip.id,
                        "revision_id": revision.id,
                        "detail": error.to_string(),
                    }),
                )
            })?;
        if resolved_id != revision_clip.id {
            return Err(invalid_timing_app(
                format!("{path}.id"),
                format!(
                    "时序快照片段 {} 解析为真实片段 {}，与父版本主轨顺序第 {} 个片段 {} 不一致",
                    timing_clip.id, resolved_id, index, revision_clip.id
                ),
                "clip_order_or_id_mismatch",
                json!({
                    "clip_index": index,
                    "timing_clip_id": timing_clip.id,
                    "resolved_clip_id": resolved_id,
                    "expected_revision_clip_id": revision_clip.id,
                    "snapshot_clip_id": snapshot_clip.id,
                }),
            ));
        }
        if !resolved_clip_ids.insert(resolved_id) {
            return Err(invalid_timing_app(
                format!("{path}.id"),
                format!("时序快照片段 ID 重复解析到同一真实片段 {resolved_id}"),
                "duplicate_resolved_clip_id",
                json!({"clip_index": index, "resolved_clip_id": resolved_id}),
            ));
        }
        if snapshot_clip.id != timing_clip.id {
            return Err(SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidSnapshot,
                format!("snapshot.clips[{index}].id"),
                format!(
                    "索引快照片段 ID {} 与时序快照片段 ID {} 不一致",
                    snapshot_clip.id, timing_clip.id
                ),
            )
            .with_context(json!({
                "reason": "snapshot_timing_clip_id_mismatch",
                "clip_index": index,
                "snapshot_clip_id": snapshot_clip.id,
                "timing_clip_id": timing_clip.id,
            })));
        }
        if timing_clip.source_in_frame != revision_clip.in_frame {
            return Err(invalid_timing_app(
                format!("{path}.source_in_frame"),
                format!(
                    "片段 {} 的 source_in_frame {} 与真实片段的 in_frame {} 不一致",
                    timing_clip.id, timing_clip.source_in_frame, revision_clip.in_frame
                ),
                "source_in_mismatch",
                json!({
                    "clip_index": index,
                    "clip_id": timing_clip.id,
                    "provided": timing_clip.source_in_frame,
                    "expected": revision_clip.in_frame,
                }),
            ));
        }
        if timing_clip.source_out_frame != revision_clip.out_frame {
            return Err(invalid_timing_app(
                format!("{path}.source_out_frame"),
                format!(
                    "片段 {} 的 source_out_frame {} 与真实片段的 out_frame {} 不一致",
                    timing_clip.id, timing_clip.source_out_frame, revision_clip.out_frame
                ),
                "source_out_mismatch",
                json!({
                    "clip_index": index,
                    "clip_id": timing_clip.id,
                    "provided": timing_clip.source_out_frame,
                    "expected": revision_clip.out_frame,
                }),
            ));
        }
        if timing_clip.timeline_start_frame != revision_clip.start_frame {
            return Err(invalid_timing_app(
                format!("{path}.timeline_start_frame"),
                format!(
                    "片段 {} 的 timeline_start_frame {} 与真实片段 start_frame {} 不一致",
                    timing_clip.id,
                    timing_clip.timeline_start_frame,
                    revision_clip.start_frame
                ),
                "timeline_start_mismatch",
                json!({
                    "clip_index": index,
                    "clip_id": timing_clip.id,
                    "provided": timing_clip.timeline_start_frame,
                    "expected": revision_clip.start_frame,
                }),
            ));
        }
        let expected_end = revision_clip
            .start_frame
            .checked_add(revision_clip.duration())
            .ok_or_else(|| {
                invalid_timing_app(
                    format!("{path}.timeline_end_frame"),
                    "真实片段时间线终点计算溢出",
                    "revision_timeline_overflow",
                    json!({"clip_index": index, "clip_id": timing_clip.id}),
                )
            })?;
        if timing_clip.timeline_end_frame != expected_end {
            return Err(invalid_timing_app(
                format!("{path}.timeline_end_frame"),
                format!(
                    "片段 {} 的 timeline_end_frame {} 与真实片段终点 {} 不一致",
                    timing_clip.id, timing_clip.timeline_end_frame, expected_end
                ),
                "timeline_end_mismatch",
                json!({
                    "clip_index": index,
                    "clip_id": timing_clip.id,
                    "provided": timing_clip.timeline_end_frame,
                    "expected": expected_end,
                }),
            ));
        }
        if timing_clip.speed != revision_clip.speed {
            return Err(invalid_timing_app(
                format!("{path}.speed"),
                format!(
                    "片段 {} 的 speed {} 与真实片段 speed {} 不一致",
                    timing_clip.id, timing_clip.speed, revision_clip.speed
                ),
                "speed_mismatch",
                json!({
                    "clip_index": index,
                    "clip_id": timing_clip.id,
                    "provided": timing_clip.speed,
                    "expected": revision_clip.speed,
                }),
            ));
        }
        let Some(mapped_asset) = asset_map.get(&timing_clip.source_id) else {
            return Err(asset_mapping_missing_app(
                "asset_map",
                format!("缺少来源 {} 的素材映射", timing_clip.source_id),
                "missing_source_mapping",
                json!({
                    "source_id": timing_clip.source_id,
                    "clip_index": index,
                    "clip_id": timing_clip.id,
                }),
            ));
        };
        if *mapped_asset != revision_clip.asset_id {
            return Err(asset_mapping_invalid_app(
                "asset_map",
                format!(
                    "来源 {} 映射到素材 {}，但真实片段 {} 使用素材 {}",
                    timing_clip.source_id, mapped_asset, timing_clip.id, revision_clip.asset_id
                ),
                "source_asset_mismatch",
                json!({
                    "source_id": timing_clip.source_id,
                    "clip_index": index,
                    "clip_id": timing_clip.id,
                    "mapped_asset_id": mapped_asset,
                    "actual_clip_asset_id": revision_clip.asset_id,
                }),
            ));
        }
    }

    let revision_total = revision
        .clips
        .last()
        .map(|clip| clip.start_frame + clip.duration())
        .unwrap_or(0);
    if revision_total != revision.frames {
        return Err(invalid_timing_app(
            "timing.clips",
            format!(
                "父版本片段总时长 {} 与 revision.frames {} 不一致",
                revision_total, revision.frames
            ),
            "revision_total_mismatch",
            json!({
                "revision_id": revision.id,
                "clip_total_frames": revision_total,
                "revision_frames": revision.frames,
            }),
        ));
    }
    let timing_total = timing
        .clips
        .last()
        .map(|clip| clip.timeline_end_frame)
        .unwrap_or(0);
    if timing_total != revision.frames {
        return Err(invalid_timing_app(
            "timing.clips",
            format!(
                "时序快照总时长 {} 与 revision.frames {} 不一致",
                timing_total, revision.frames
            ),
            "timeline_total_mismatch",
            json!({
                "revision_id": revision.id,
                "timing_total_frames": timing_total,
                "revision_frames": revision.frames,
            }),
        ));
    }

    for (index, shot) in timing.shots.iter().enumerate() {
        let path = format!("timing.shots[{index}].asset_id");
        let Some(mapped_asset) = asset_map.get(&shot.asset_id) else {
            return Err(asset_mapping_missing_app(
                path,
                format!("镜头 {} 的来源 {} 缺少素材映射", shot.id, shot.asset_id),
                "missing_shot_mapping",
                json!({
                    "shot_id": shot.id,
                    "source_id": shot.asset_id,
                }),
            ));
        };
        if !project.assets.iter().any(|asset| asset.id == *mapped_asset) {
            return Err(asset_mapping_invalid_app(
                path,
                format!(
                    "镜头 {} 的来源 {} 映射到项目中不存在的素材 {}",
                    shot.id, shot.asset_id, mapped_asset
                ),
                "shot_asset_not_found",
                json!({
                    "shot_id": shot.id,
                    "source_id": shot.asset_id,
                    "mapped_asset_id": mapped_asset,
                }),
            ));
        }
    }

    for (index, join) in timing.joins.iter().enumerate() {
        let path = format!("timing.joins[{index}]");
        let Some(snapshot_join) = snapshot.joins.iter().find(|item| item.id == join.id) else {
            return Err(invalid_timing_app(
                format!("{path}.id"),
                format!("时序快照接缝 {} 不在索引快照中", join.id),
                "join_not_in_snapshot",
                json!({"join_id": join.id}),
            ));
        };
        let left_index = timing
            .clips
            .iter()
            .position(|clip| clip.timeline_end_frame == join.timeline_frame);
        let Some(left_index) = left_index else {
            return Err(invalid_timing_app(
                format!("{path}.timeline_frame"),
                format!(
                    "接缝 {} 的 timeline_frame {} 不在任何主轨片段边界上",
                    join.id, join.timeline_frame
                ),
                "join_not_at_clip_boundary",
                json!({
                    "join_id": join.id,
                    "timeline_frame": join.timeline_frame,
                    "clip_boundaries": timing.clips.iter().map(|clip| clip.timeline_end_frame).collect::<Vec<_>>(),
                }),
            ));
        };
        if left_index + 1 >= timing.clips.len() {
            return Err(invalid_timing_app(
                format!("{path}.timeline_frame"),
                format!(
                    "接缝 {} 位于时间线末尾，缺少右侧相邻片段",
                    join.id
                ),
                "join_missing_right_clip",
                json!({
                    "join_id": join.id,
                    "timeline_frame": join.timeline_frame,
                    "clip_index": left_index,
                }),
            ));
        }
        let left_clip = &timing.clips[left_index];
        let right_clip = &timing.clips[left_index + 1];
        if right_clip.timeline_start_frame != join.timeline_frame {
            return Err(invalid_timing_app(
                format!("{path}.timeline_frame"),
                format!(
                    "接缝 {} 不位于相邻片段 {} 与 {} 之间",
                    join.id, left_clip.id, right_clip.id
                ),
                "join_not_between_adjacent_clips",
                json!({
                    "join_id": join.id,
                    "timeline_frame": join.timeline_frame,
                    "left_clip": left_clip.id,
                    "right_clip": right_clip.id,
                    "right_timeline_start": right_clip.timeline_start_frame,
                }),
            ));
        }
        if join.left_source_frame != left_clip.source_out_frame {
            return Err(invalid_timing_app(
                format!("{path}.left_source_frame"),
                format!(
                    "接缝 {} 的 left_source_frame {} 与左片段 {} 的 source_out_frame {} 不一致",
                    join.id, join.left_source_frame, left_clip.id, left_clip.source_out_frame
                ),
                "join_left_source_boundary_mismatch",
                json!({
                    "join_id": join.id,
                    "left_clip": left_clip.id,
                    "provided": join.left_source_frame,
                    "expected": left_clip.source_out_frame,
                }),
            ));
        }
        if join.right_source_frame != right_clip.source_in_frame {
            return Err(invalid_timing_app(
                format!("{path}.right_source_frame"),
                format!(
                    "接缝 {} 的 right_source_frame {} 与右片段 {} 的 source_in_frame {} 不一致",
                    join.id, join.right_source_frame, right_clip.id, right_clip.source_in_frame
                ),
                "join_right_source_boundary_mismatch",
                json!({
                    "join_id": join.id,
                    "right_clip": right_clip.id,
                    "provided": join.right_source_frame,
                    "expected": right_clip.source_in_frame,
                }),
            ));
        }
        if snapshot_join.left_source != left_clip.source_id {
            return Err(invalid_timing_app(
                format!("{path}.id"),
                format!(
                    "接缝 {} 的左侧来源 {} 与左片段来源 {} 不一致",
                    join.id, snapshot_join.left_source, left_clip.source_id
                ),
                "join_left_source_id_mismatch",
                json!({
                    "join_id": join.id,
                    "left_clip": left_clip.id,
                    "snapshot_left_source": snapshot_join.left_source,
                    "clip_source_id": left_clip.source_id,
                }),
            ));
        }
        if snapshot_join.right_source != right_clip.source_id {
            return Err(invalid_timing_app(
                format!("{path}.id"),
                format!(
                    "接缝 {} 的右侧来源 {} 与右片段来源 {} 不一致",
                    join.id, snapshot_join.right_source, right_clip.source_id
                ),
                "join_right_source_id_mismatch",
                json!({
                    "join_id": join.id,
                    "right_clip": right_clip.id,
                    "snapshot_right_source": snapshot_join.right_source,
                    "clip_source_id": right_clip.source_id,
                }),
            ));
        }
        if join.recoverable_source_start_frame < 0
            || join.recoverable_source_end_frame <= join.recoverable_source_start_frame
        {
            return Err(invalid_timing_app(
                format!("{path}.recoverable_source_start_frame"),
                format!("接缝 {} 的可恢复源区间为空或无效", join.id),
                "invalid_recoverable_range",
                json!({
                    "join_id": join.id,
                    "recoverable_source_start_frame": join.recoverable_source_start_frame,
                    "recoverable_source_end_frame": join.recoverable_source_end_frame,
                }),
            ));
        }
        if join.recoverable_source_start_frame > join.left_source_frame
            || join.recoverable_source_end_frame < join.right_source_frame
        {
            return Err(invalid_timing_app(
                format!("{path}.recoverable_source_start_frame"),
                format!(
                    "接缝 {} 的可恢复源区间 {}..{} 未覆盖缺口 {}..{}",
                    join.id,
                    join.recoverable_source_start_frame,
                    join.recoverable_source_end_frame,
                    join.left_source_frame,
                    join.right_source_frame
                ),
                "recoverable_range_does_not_cover_gap",
                json!({
                    "join_id": join.id,
                    "recoverable_source_start_frame": join.recoverable_source_start_frame,
                    "recoverable_source_end_frame": join.recoverable_source_end_frame,
                    "left_source_frame": join.left_source_frame,
                    "right_source_frame": join.right_source_frame,
                }),
            ));
        }
        if !join.restore_speed.is_finite()
            || !(ALLOWED_RESTORE_SPEED_MIN..=ALLOWED_RESTORE_SPEED_MAX)
                .contains(&join.restore_speed)
        {
            return Err(invalid_timing_app(
                format!("{path}.restore_speed"),
                format!("接缝 {} 的恢复倍速无效：{}", join.id, join.restore_speed),
                "invalid_restore_speed",
                json!({
                    "join_id": join.id,
                    "speed": join.restore_speed,
                    "min": ALLOWED_RESTORE_SPEED_MIN,
                    "max": ALLOWED_RESTORE_SPEED_MAX,
                }),
            ));
        }
    }

    Ok(())
}

fn validate_index_binding_to_project(
    project: &Project,
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
    asset_map: &BTreeMap<String, Uuid>,
    resolved_revision_id: Uuid,
) -> Result<Revision, SpeechApplicationError> {
    validate_project_id(project, &snapshot.project_id, "snapshot.project_id")?;
    let resolved = project.resolve_revision_id(&snapshot.revision_id).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::RevisionNotFound,
            "snapshot.revision_id",
            format!("找不到索引快照对应的剪辑版本「{}」", snapshot.revision_id),
        )
        .with_context(json!({
            "reason": "revision_not_found",
            "revision_id": snapshot.revision_id,
            "detail": error.to_string(),
        }))
    })?;
    if resolved != resolved_revision_id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::StaleRevision,
            "snapshot.revision_id",
            format!(
                "索引快照 revision_id「{}」当前解析为 {resolved}，与登记版本 {resolved_revision_id} 不一致",
                snapshot.revision_id
            ),
        )
        .with_context(json!({
            "reason": "resolved_revision_mismatch",
            "snapshot_revision_id": snapshot.revision_id,
            "resolved_revision_id": resolved,
            "registered_revision_id": resolved_revision_id,
        })));
    }
    let revision = project.revision(resolved_revision_id).map_err(|_| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::RevisionNotFound,
            "snapshot.revision_id",
            format!("项目中不存在索引快照登记的版本 {resolved_revision_id}"),
        )
        .with_context(json!({
            "reason": "revision_not_found",
            "revision_id": resolved_revision_id,
        }))
    })?;
    validate_geometry_binding(project, revision, snapshot, timing, asset_map)?;
    Ok(revision.clone())
}

fn validate_submit_binding(
    project: &Project,
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
    asset_map: &BTreeMap<String, Uuid>,
    expected_revision: &str,
    expected_parent_id: Uuid,
) -> Result<(), SpeechApplicationError> {
    validate_project_id(project, &snapshot.project_id, "snapshot.project_id")?;
    let snapshot_resolved = project.resolve_revision_id(&snapshot.revision_id).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::RevisionNotFound,
            "snapshot.revision_id",
            format!("找不到索引快照对应的剪辑版本「{}」", snapshot.revision_id),
        )
        .with_context(json!({
            "reason": "revision_not_found",
            "revision_id": snapshot.revision_id,
            "detail": error.to_string(),
        }))
    })?;
    if snapshot_resolved != expected_parent_id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::StaleRevision,
            "snapshot.revision_id",
            format!(
                "索引快照版本 {} 当前解析为 {snapshot_resolved}，与提交父版本 {expected_parent_id} 不一致",
                snapshot.revision_id
            ),
        )
        .with_context(json!({
            "reason": "snapshot_parent_mismatch",
            "snapshot_revision_id": snapshot.revision_id,
            "resolved_revision_id": snapshot_resolved,
            "expected_parent_id": expected_parent_id,
        })));
    }
    let request_resolved = project.resolve_revision_id(expected_revision).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::RevisionNotFound,
            "$.expected_revision",
            format!("找不到请求指定的父版本「{expected_revision}」"),
        )
        .with_context(json!({
            "reason": "revision_not_found",
            "expected_revision": expected_revision,
            "detail": error.to_string(),
        }))
    })?;
    if request_resolved != expected_parent_id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::StaleRevision,
            "$.expected_revision",
            format!(
                "请求父版本「{expected_revision}」解析为 {request_resolved}，与提交父版本 {expected_parent_id} 不一致"
            ),
        )
        .with_context(json!({
            "reason": "expected_parent_mismatch",
            "expected_revision": expected_revision,
            "resolved_revision_id": request_resolved,
            "expected_parent_id": expected_parent_id,
        })));
    }
    let revision = project.revision(expected_parent_id).map_err(|_| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::RevisionNotFound,
            "$.expected_revision",
            format!("项目中不存在父版本 {expected_parent_id}"),
        )
        .with_context(json!({
            "reason": "revision_not_found",
            "revision_id": expected_parent_id,
        }))
    })?;
    validate_geometry_binding(project, revision, snapshot, timing, asset_map)
}

fn validate_index_project_binding(
    project: &Project,
    record: &SpeechIndexRecord,
    logical_path: &str,
) -> Result<(), SpeechApplicationError> {
    let project_id = record.project_id.parse::<Uuid>().map_err(|_| {
        corrupt_record(
            logical_path,
            "speech_index",
            "invalid_project_id",
            json!({"project_id": record.project_id}),
        )
    })?;
    if project_id != project.id {
        return Err(corrupt_record(
            logical_path,
            "speech_index",
            "project_binding_mismatch",
            json!({
                "record_project_id": project_id,
                "workspace_project_id": project.id,
            }),
        ));
    }
    let resolved = project
        .resolve_revision_id(&record.revision_id)
        .map_err(|error| {
            corrupt_record(
                logical_path,
                "speech_index",
                "revision_not_found_in_project",
                json!({
                    "revision_id": record.revision_id,
                    "detail": error.to_string(),
                }),
            )
        })?;
    if resolved != record.resolved_revision_id {
        return Err(corrupt_record(
            logical_path,
            "speech_index",
            "resolved_revision_mismatch",
            json!({
                "revision_id": record.revision_id,
                "resolved_revision_id": resolved,
                "record_resolved_revision_id": record.resolved_revision_id,
            }),
        ));
    }
    if project.revision(record.resolved_revision_id).is_err() {
        return Err(corrupt_record(
            logical_path,
            "speech_index",
            "revision_not_found_in_project",
            json!({"revision_id": record.resolved_revision_id}),
        ));
    }
    if record.binding.is_some() {
        index::validate_binding_project(project, record, logical_path)?;
    }
    Ok(())
}

fn validate_index_record(
    record: &SpeechIndexRecord,
    logical_path: &str,
    expected_snapshot_id: Option<&str>,
) -> Result<(), SpeechApplicationError> {
    if record.schema_version != SPEECH_INDEX_SCHEMA_VERSION {
        return Err(corrupt_record(
            logical_path,
            "speech_index",
            "unsupported_schema_version",
            json!({
                "expected_schema_version": SPEECH_INDEX_SCHEMA_VERSION,
                "actual_schema_version": record.schema_version,
            }),
        ));
    }
    let expected_checksum = compute_index_checksum(record).map_err(|error| {
        corrupt_record(
            logical_path,
            "speech_index",
            "checksum_serialization_failed",
            json!({"detail": error.message}),
        )
    })?;
    if record.checksum != expected_checksum {
        return Err(corrupt_record(
            logical_path,
            "speech_index",
            "checksum_mismatch",
            json!({
                "expected_checksum": expected_checksum,
                "actual_checksum": record.checksum,
            }),
        ));
    }
    if record.binding.is_some() {
        index::validate_binding_self(record, logical_path)?;
    }
    if let Some(expected) = expected_snapshot_id
        && record.snapshot_id != expected
    {
        return Err(corrupt_record(
            logical_path,
            "speech_index",
            "snapshot_id_mismatch",
            json!({
                "expected_snapshot_id": expected,
                "actual_snapshot_id": record.snapshot_id,
            }),
        ));
    }
    if record.snapshot_id != record.snapshot.snapshot_id
        || record.project_id != record.snapshot.project_id
        || record.revision_id != record.snapshot.revision_id
    {
        return Err(corrupt_record(
            logical_path,
            "speech_index",
            "record_snapshot_envelope_mismatch",
            json!({
                "record_snapshot_id": record.snapshot_id,
                "snapshot_snapshot_id": record.snapshot.snapshot_id,
                "record_project_id": record.project_id,
                "snapshot_project_id": record.snapshot.project_id,
                "record_revision_id": record.revision_id,
                "snapshot_revision_id": record.snapshot.revision_id,
            }),
        ));
    }
    if let Err(error) = validate_snapshot_structure(&record.snapshot) {
        return Err(corrupt_record(
            logical_path,
            "speech_index",
            "invalid_snapshot",
            json!({"validation_error": error}),
        ));
    }
    if let Err(error) = validate_timing_identifiers(&record.timing) {
        return Err(corrupt_record(
            logical_path,
            "speech_index",
            "invalid_timing_identifiers",
            json!({"validation_error": error}),
        ));
    }
    if let Err(error) = validate_speech_timing_snapshot(&record.snapshot, &record.timing) {
        return Err(corrupt_record(
            logical_path,
            "speech_index",
            "invalid_timing_geometry",
            json!({"validation_error": error}),
        ));
    }
    if let Err(error) =
        validate_mapping_coverage(&record.snapshot, &record.timing, &record.asset_map)
    {
        return Err(corrupt_record(
            logical_path,
            "speech_index",
            "invalid_asset_map",
            json!({
                "source_code": error.code.as_str(),
                "detail": error.message,
                "source_context": error.context,
            }),
        ));
    }
    let expected_digest = asset_map_digest(&record.asset_map).map_err(|error| {
        corrupt_record(
            logical_path,
            "speech_index",
            "asset_map_digest_failed",
            json!({"detail": error.message}),
        )
    })?;
    if record.asset_map_digest != expected_digest {
        return Err(corrupt_record(
            logical_path,
            "speech_index",
            "asset_map_digest_mismatch",
            json!({
                "expected_asset_map_digest": expected_digest,
                "actual_asset_map_digest": record.asset_map_digest,
            }),
        ));
    }
    Ok(())
}

fn read_index_record_at(
    workspace: &Workspace,
    snapshot_id: &str,
) -> Result<Option<SpeechIndexRecord>, SpeechApplicationError> {
    let logical_path = speech_index_logical_path(snapshot_id);
    let Some(bytes) = read_sidecar_bytes(
        workspace,
        &["speech", "indexes"],
        &index_filename(snapshot_id),
        &logical_path,
        "speech_index",
    )?
    else {
        return Ok(None);
    };
    let value = strict_json_value(&bytes, &logical_path, "speech_index")?;
    validate_strict_index_rate_value(&value, &logical_path)?;
    let record: SpeechIndexRecord = serde_json::from_value(value).map_err(|error| {
        corrupt_record(
            &logical_path,
            "speech_index",
            "invalid_structure",
            json!({"detail": error.to_string()}),
        )
    })?;
    validate_index_record(&record, &logical_path, Some(snapshot_id))?;
    Ok(Some(record))
}

fn same_index_content(existing: &SpeechIndexRecord, incoming: &SpeechIndexRecord) -> bool {
    existing.schema_version == incoming.schema_version
        && existing.snapshot_id == incoming.snapshot_id
        && existing.project_id == incoming.project_id
        && existing.revision_id == incoming.revision_id
        && existing.resolved_revision_id == incoming.resolved_revision_id
        && existing.snapshot == incoming.snapshot
        && existing.timing == incoming.timing
        && existing.asset_map == incoming.asset_map
        && existing.asset_map_digest == incoming.asset_map_digest
        && existing.binding == incoming.binding
}

fn snapshot_conflict(
    existing: &SpeechIndexRecord,
    incoming: &SpeechIndexRecord,
) -> SpeechApplicationError {
    SpeechApplicationError::new(
        SpeechApplicationErrorCode::SnapshotConflict,
        "snapshot.snapshot_id",
        format!(
            "索引快照 {} 已注册且内容不同；拒绝覆盖原快照",
            existing.snapshot_id
        ),
    )
    .with_context(json!({
        "reason": "snapshot_content_conflict",
        "snapshot_id": existing.snapshot_id,
        "existing_checksum": existing.checksum,
        "incoming_checksum": incoming.checksum,
        "existing_revision_id": existing.revision_id,
        "incoming_revision_id": incoming.revision_id,
        "existing_asset_map_digest": existing.asset_map_digest,
        "incoming_asset_map_digest": incoming.asset_map_digest,
    }))
}

/// Explicitly register a speech index snapshot, timing geometry and asset map.
///
/// The workspace's persisted `project.json` identity must equal the supplied
/// `project.id` (the workspace project is the authoritative binding target).
/// The snapshot/timing/mapping must bind exactly to the referenced revision
/// geometry and assets (see module docs). The snapshot is persisted once per
/// `snapshot_id` (filenames are SHA-256 hashes). Re-registering identical
/// content returns `Ok` with `replayed = true` without touching the file;
/// different content returns `snapshot_conflict`; damaged existing files return
/// `corrupt_record` and are never overwritten.
pub fn register_speech_index(
    workspace: &Workspace,
    project: &Project,
    registration: SpeechIndexRegistration,
) -> Result<SpeechIndexRegistrationOutcome, SpeechApplicationError> {
    let SpeechIndexRegistration {
        snapshot,
        timing,
        asset_map,
        binding,
    } = registration;

    validate_snapshot_structure(&snapshot).map_err(SpeechApplicationError::from_speech)?;
    validate_timing_identifiers(&timing).map_err(SpeechApplicationError::from_speech)?;
    validate_speech_timing_snapshot(&snapshot, &timing)
        .map_err(SpeechApplicationError::from_speech)?;

    let workspace_project = read_workspace_project(workspace)?;
    if workspace_project.id != project.id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::ProjectMismatch,
            "$.project_id",
            format!(
                "传入项目 {} 与工作区持久化项目 {} 不一致，拒绝写入索引",
                project.id, workspace_project.id
            ),
        )
        .with_context(json!({
            "reason": "workspace_project_mismatch",
            "supplied_project_id": project.id,
            "workspace_project_id": workspace_project.id,
        })));
    }
    let project = &workspace_project;
    validate_project_id(project, &snapshot.project_id, "snapshot.project_id")?;
    let resolved_revision_id = resolve_stable_snapshot_revision_id(
        project,
        &snapshot.revision_id,
        "snapshot.revision_id",
    )?;
    let revision = validate_index_binding_to_project(
        project,
        &snapshot,
        &timing,
        &asset_map,
        resolved_revision_id,
    )?;
    let _ = revision;
    let digest = asset_map_digest(&asset_map)?;
    let stale = registration_staleness(project, resolved_revision_id, &timing);

    let mut record = SpeechIndexRecord {
        schema_version: SPEECH_INDEX_SCHEMA_VERSION,
        snapshot_id: snapshot.snapshot_id.clone(),
        project_id: snapshot.project_id.clone(),
        revision_id: snapshot.revision_id.clone(),
        resolved_revision_id,
        stale_at_registration: stale,
        snapshot,
        timing,
        asset_map,
        asset_map_digest: digest,
        binding,
        checksum: String::new(),
    };
    if let Some(binding) = record.binding.as_ref() {
        index::validate_new_registration_binding(binding, "speech_index")?;
        index::validate_binding_for_registration(project, &record)?;
    }
    record.checksum = compute_index_checksum(&record)?;

    if let Some(existing) = read_index_record_at(workspace, &record.snapshot_id)? {
        validate_index_project_binding(
            project,
            &existing,
            &speech_index_logical_path(&record.snapshot_id),
        )?;
        if same_index_content(&existing, &record) {
            return Ok(SpeechIndexRegistrationOutcome {
                snapshot_id: existing.snapshot_id,
                project_id: project.id,
                revision_id: existing.revision_id,
                resolved_revision_id: existing.resolved_revision_id,
                stale,
                replayed: true,
                asset_map_digest: existing.asset_map_digest,
            });
        }
        return Err(snapshot_conflict(&existing, &record));
    }

    let created = write_new_sidecar_json(
        workspace,
        &["speech", "indexes"],
        &index_filename(&record.snapshot_id),
        &speech_index_logical_path(&record.snapshot_id),
        &record,
        "speech_index",
    )?;
    if !created {
        let existing = read_index_record_at(workspace, &record.snapshot_id)?
            .ok_or_else(|| {
                sidecar_storage_error(
                    "读取并发的索引记录",
                    &speech_index_logical_path(&record.snapshot_id),
                    "missing_after_race",
                    "并发的索引记录在读取前消失",
                    json!({}),
                    false,
                )
            })?;
        validate_index_project_binding(
            project,
            &existing,
            &speech_index_logical_path(&record.snapshot_id),
        )?;
        if same_index_content(&existing, &record) {
            return Ok(SpeechIndexRegistrationOutcome {
                snapshot_id: existing.snapshot_id,
                project_id: project.id,
                revision_id: existing.revision_id,
                resolved_revision_id: existing.resolved_revision_id,
                stale,
                replayed: true,
                asset_map_digest: existing.asset_map_digest,
            });
        }
        return Err(snapshot_conflict(&existing, &record));
    }

    Ok(SpeechIndexRegistrationOutcome {
        snapshot_id: record.snapshot_id,
        project_id: project.id,
        revision_id: record.revision_id,
        resolved_revision_id: record.resolved_revision_id,
        stale,
        replayed: false,
        asset_map_digest: record.asset_map_digest,
    })
}

/// Load and rigorously validate a persisted index registration.
///
/// Returns `Ok(None)` only when no file/directory exists; malformed JSON,
/// duplicate keys, unknown fields/schema, checksum/digest mismatch, internal
/// inconsistency or project/revision identity mismatch return structured
/// errors. Geometry/asset binding is validated at registration and fresh
/// submission, deliberately not re-applied here so historical replay works
/// after later project changes.
pub fn load_speech_index(
    workspace: &Workspace,
    snapshot_id: &str,
) -> Result<Option<SpeechIndexRecord>, SpeechApplicationError> {
    if let Some(reason) = identifier_problem(snapshot_id) {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "snapshot_id",
            format!("snapshot_id 无效（{reason}）"),
        )
        .with_context(json!({
            "field": "snapshot_id",
            "reason": reason,
        })));
    }
    let record = read_index_record_at(workspace, snapshot_id)?;
    if let Some(record) = record {
        let project = read_workspace_project(workspace)?;
        validate_index_project_binding(
            &project,
            &record,
            &speech_index_logical_path(snapshot_id),
        )?;
        Ok(Some(record))
    } else {
        Ok(None)
    }
}

fn validate_revision_record_basic(
    record: &SpeechRevisionRecord,
    logical_path: &str,
    expected_revision_id: Option<Uuid>,
) -> Result<(), SpeechApplicationError> {
    if record.schema_version != SPEECH_REVISION_SCHEMA_VERSION {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "unsupported_schema_version",
            json!({
                "expected_schema_version": SPEECH_REVISION_SCHEMA_VERSION,
                "actual_schema_version": record.schema_version,
            }),
        ));
    }
    let expected_checksum = compute_revision_checksum(record).map_err(|error| {
        corrupt_record(
            logical_path,
            "speech_revision_record",
            "checksum_serialization_failed",
            json!({"detail": error.message}),
        )
    })?;
    if record.checksum != expected_checksum {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "checksum_mismatch",
            json!({
                "expected_checksum": expected_checksum,
                "actual_checksum": record.checksum,
            }),
        ));
    }
    if let Some(expected) = expected_revision_id
        && record.revision_id != expected
    {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "revision_id_mismatch",
            json!({
                "expected_revision_id": expected,
                "actual_revision_id": record.revision_id,
            }),
        ));
    }
    for (field, value) in [
        ("request_id", record.request_id.as_str()),
        ("snapshot_id", record.snapshot_id.as_str()),
        ("parent_revision", record.parent_revision.as_str()),
    ] {
        if let Some(reason) = identifier_problem(value) {
            return Err(corrupt_record(
                logical_path,
                "speech_revision_record",
                "invalid_identifier",
                json!({
                    "field": field,
                    "value": value,
                    "detail": reason,
                }),
            ));
        }
    }
    if record.revision_number == 0 || record.parent_revision_id == record.revision_id {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "invalid_revision_identity",
            json!({
                "revision_id": record.revision_id,
                "revision_number": record.revision_number,
                "parent_revision_id": record.parent_revision_id,
            }),
        ));
    }
    let plan = &record.plan;
    let plan_project_matches = plan.project_id.parse::<Uuid>().ok() == Some(record.project_id);
    let request_project_matches =
        record.request.project_id.parse::<Uuid>().ok() == Some(record.project_id);
    let request_envelope_matches = record.request.schema == SPEECH_EDIT_SCHEMA_V1
        && record.request.request_id == record.request_id
        && record.request.project_id == plan.project_id
        && record.request.expected_revision == record.parent_revision
        && record.request.index_snapshot == record.snapshot_id;
    if plan.schema != SPEECH_COMPILE_SCHEMA_V1
        || plan.request_id != record.request_id
        || plan.index_snapshot != record.snapshot_id
        || plan.parent_revision != record.parent_revision
        || plan.timing_revision != record.parent_revision
        || !plan_project_matches
        || !request_project_matches
        || !request_envelope_matches
        || plan.seam_records != record.seam_records
        || plan.join_records != record.join_records
        || record
            .seam_records
            .iter()
            .any(|seam| seam.parent_revision != record.parent_revision)
        || record
            .join_records
            .iter()
            .any(|join| join.parent_revision != record.parent_revision)
    {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "record_plan_mismatch",
            json!({
                "plan_schema": plan.schema,
                "plan_request_id": plan.request_id,
                "record_request_id": record.request_id,
                "plan_snapshot_id": plan.index_snapshot,
                "record_snapshot_id": record.snapshot_id,
                "plan_parent_revision": plan.parent_revision,
                "record_parent_revision": record.parent_revision,
                "request_envelope_matches": request_envelope_matches,
                "plan_project_matches": plan_project_matches,
                "request_project_matches": request_project_matches,
            }),
        ));
    }
    let expected_digest = asset_map_digest(&record.asset_map).map_err(|error| {
        corrupt_record(
            logical_path,
            "speech_revision_record",
            "asset_map_digest_failed",
            json!({"detail": error.message}),
        )
    })?;
    if record.asset_map_digest != expected_digest {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "asset_map_digest_mismatch",
            json!({
                "expected_asset_map_digest": expected_digest,
                "actual_asset_map_digest": record.asset_map_digest,
            }),
        ));
    }
    let asset_lookup: HashMap<String, Uuid> = record
        .asset_map
        .iter()
        .map(|(source_id, asset_id)| (source_id.clone(), *asset_id))
        .collect();
    let edit = record
        .plan
        .to_project_edit_with_assets(&asset_lookup)
        .map_err(|error| {
            corrupt_record(
                logical_path,
                "speech_revision_record",
                "operations_mapping_invalid",
                json!({"speech_error": error}),
            )
        })?;
    let expected_operations = planned_operations_from_edit(&edit).map_err(|error| {
        corrupt_record(
            logical_path,
            "speech_revision_record",
            "operations_derivation_failed",
            json!({"detail": error.message}),
        )
    })?;
    if record.operations != expected_operations {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "operations_mismatch_with_plan",
            json!({
                "expected_operations": expected_operations,
                "actual_operations": record.operations,
            }),
        ));
    }
    Ok(())
}

fn validate_revision_record_against_index(
    record: &SpeechRevisionRecord,
    index: &SpeechIndexRecord,
    logical_path: &str,
) -> Result<(), SpeechApplicationError> {
    if record.snapshot_id != index.snapshot_id
        || record.project_id.to_string()
            != index.project_id.parse::<Uuid>().map(|id| id.to_string()).unwrap_or_default()
        || record.parent_revision != index.revision_id
        || record.parent_revision_id != index.resolved_revision_id
        || record.asset_map != index.asset_map
        || record.asset_map_digest != index.asset_map_digest
    {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "index_binding_mismatch",
            json!({
                "record_snapshot_id": record.snapshot_id,
                "index_snapshot_id": index.snapshot_id,
                "record_project_id": record.project_id,
                "index_project_id": index.project_id,
                "record_parent_revision": record.parent_revision,
                "index_revision_id": index.revision_id,
                "record_parent_revision_id": record.parent_revision_id,
                "index_resolved_revision_id": index.resolved_revision_id,
            }),
        ));
    }
    let recompiled = compile_speech_request(
        &record.request,
        &SpeechCompileInput::new(&index.snapshot, &index.timing),
    )
    .map_err(|error| {
        corrupt_record(
            logical_path,
            "speech_revision_record",
            "request_recompile_failed",
            json!({"speech_error": error}),
        )
    })?;
    if recompiled != record.plan {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "plan_mismatch_with_request_and_index",
            json!({
                "recompiled_plan": recompiled,
                "stored_plan": record.plan,
            }),
        ));
    }
    if recompiled.seam_records != record.seam_records
        || recompiled.join_records != record.join_records
    {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "seam_records_mismatch_with_compiled_plan",
            json!({}),
        ));
    }
    Ok(())
}

fn validate_revision_project_binding(
    project: &Project,
    record: &SpeechRevisionRecord,
    index: &SpeechIndexRecord,
    logical_path: &str,
) -> Result<(), SpeechApplicationError> {
    if record.project_id != project.id {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "project_binding_mismatch",
            json!({
                "record_project_id": record.project_id,
                "workspace_project_id": project.id,
            }),
        ));
    }
    let revision = project.revision(record.revision_id).map_err(|_| {
        corrupt_record(
            logical_path,
            "speech_revision_record",
            "revision_not_found_in_project",
            json!({"revision_id": record.revision_id}),
        )
    })?;
    if revision.number != record.revision_number
        || revision.parent != Some(record.parent_revision_id)
    {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "revision_identity_mismatch",
            json!({
                "revision_id": record.revision_id,
                "record_revision_number": record.revision_number,
                "project_revision_number": revision.number,
                "record_parent_revision_id": record.parent_revision_id,
                "project_parent": revision.parent,
            }),
        ));
    }
    if project.revision(record.parent_revision_id).is_err() {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "parent_revision_not_found_in_project",
            json!({"parent_revision_id": record.parent_revision_id}),
        ));
    }
    let resolved_parent = project
        .resolve_revision_id(&record.parent_revision)
        .map_err(|error| {
            corrupt_record(
                logical_path,
                "speech_revision_record",
                "parent_revision_not_found_in_project",
                json!({
                    "parent_revision": record.parent_revision,
                    "detail": error.to_string(),
                }),
            )
        })?;
    if resolved_parent != record.parent_revision_id {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "parent_revision_resolution_mismatch",
            json!({
                "parent_revision": record.parent_revision,
                "resolved_parent_revision_id": resolved_parent,
                "record_parent_revision_id": record.parent_revision_id,
            }),
        ));
    }
    if index.resolved_revision_id != record.parent_revision_id {
        return Err(corrupt_record(
            logical_path,
            "speech_revision_record",
            "index_revision_binding_mismatch",
            json!({
                "index_resolved_revision_id": index.resolved_revision_id,
                "record_parent_revision_id": record.parent_revision_id,
            }),
        ));
    }
    Ok(())
}

fn read_revision_record_at(
    workspace: &Workspace,
    expected_revision_id: Uuid,
    index: &SpeechIndexRecord,
) -> Result<Option<SpeechRevisionRecord>, SpeechApplicationError> {
    let logical_path = speech_revision_logical_path(expected_revision_id);
    let Some(bytes) = read_sidecar_bytes(
        workspace,
        &["speech", "revisions"],
        &revision_filename(expected_revision_id),
        &logical_path,
        "speech_revision_record",
    )?
    else {
        return Ok(None);
    };
    let value = strict_json_value(&bytes, &logical_path, "speech_revision_record")?;
    let record: SpeechRevisionRecord = serde_json::from_value(value).map_err(|error| {
        corrupt_record(
            &logical_path,
            "speech_revision_record",
            "invalid_structure",
            json!({"detail": error.to_string()}),
        )
    })?;
    validate_revision_record_basic(&record, &logical_path, Some(expected_revision_id))?;
    validate_revision_record_against_index(&record, index, &logical_path)?;
    let project = read_workspace_project(workspace)?;
    validate_revision_project_binding(&project, &record, index, &logical_path)?;
    Ok(Some(record))
}

fn write_or_verify_revision_record(
    workspace: &Workspace,
    index: &SpeechIndexRecord,
    record: &SpeechRevisionRecord,
) -> Result<bool, SpeechApplicationError> {
    if let Some(existing) = read_revision_record_at(workspace, record.revision_id, index)? {
        if existing == *record {
            return Ok(false);
        }
        return Err(corrupt_record(
            &speech_revision_logical_path(record.revision_id),
            "speech_revision_record",
            "record_mismatch_with_compiled_plan",
            json!({
                "revision_id": record.revision_id,
                "request_id": record.request_id,
                "existing_request_id": existing.request_id,
                "existing_checksum": existing.checksum,
                "incoming_checksum": record.checksum,
            }),
        ));
    }
    let logical_path = speech_revision_logical_path(record.revision_id);
    let created = write_new_sidecar_json(
        workspace,
        &["speech", "revisions"],
        &revision_filename(record.revision_id),
        &logical_path,
        record,
        "speech_revision_record",
    )?;
    if !created {
        let existing = read_revision_record_at(workspace, record.revision_id, index)?
            .ok_or_else(|| {
                sidecar_storage_error(
                    "读取并发的接缝记录",
                    &logical_path,
                    "missing_after_race",
                    "并发的接缝记录在读取前消失",
                    json!({}),
                    false,
                )
            })?;
        if existing == *record {
            return Ok(false);
        }
        return Err(corrupt_record(
            &logical_path,
            "speech_revision_record",
            "record_mismatch_with_compiled_plan",
            json!({
                "revision_id": record.revision_id,
                "request_id": record.request_id,
                "existing_request_id": existing.request_id,
                "existing_checksum": existing.checksum,
                "incoming_checksum": record.checksum,
            }),
        ));
    }
    Ok(true)
}

/// Load and validate the persisted seam/join record for a committed revision.
///
/// Cross-checks the index sidecar, project/revision identity and full
/// plan/request/operations/seam consistency. It does not re-apply current
/// geometry/asset availability checks, so historical records remain readable
/// after later project asset changes.
pub fn load_revision_speech_records(
    workspace: &Workspace,
    revision_id: Uuid,
) -> Result<Option<SpeechRevisionRecord>, SpeechApplicationError> {
    let logical_path = speech_revision_logical_path(revision_id);
    let Some(bytes) = read_sidecar_bytes(
        workspace,
        &["speech", "revisions"],
        &revision_filename(revision_id),
        &logical_path,
        "speech_revision_record",
    )?
    else {
        return Ok(None);
    };
    let value = strict_json_value(&bytes, &logical_path, "speech_revision_record")?;
    let record: SpeechRevisionRecord = serde_json::from_value(value).map_err(|error| {
        corrupt_record(
            &logical_path,
            "speech_revision_record",
            "invalid_structure",
            json!({"detail": error.to_string()}),
        )
    })?;
    validate_revision_record_basic(&record, &logical_path, Some(revision_id))?;
    let index = read_index_record_at(workspace, &record.snapshot_id)?.ok_or_else(|| {
        corrupt_record(
            &logical_path,
            "speech_revision_record",
            "missing_index_binding",
            json!({"snapshot_id": record.snapshot_id}),
        )
    })?;
    let project = read_workspace_project(workspace)?;
    validate_index_project_binding(
        &project,
        &index,
        &speech_index_logical_path(&record.snapshot_id),
    )?;
    validate_revision_record_against_index(&record, &index, &logical_path)?;
    validate_revision_project_binding(&project, &record, &index, &logical_path)?;
    Ok(Some(record))
}

fn planned_operations_from_edit(
    edit: &project::Edit,
) -> Result<SpeechPlannedOperations, SpeechApplicationError> {
    let mut remove_ranges = Vec::new();
    let mut restores = Vec::new();
    for operation in &edit.operations {
        match operation {
            ProjectOperation::RemoveRanges { ranges } => {
                remove_ranges.extend(
                    ranges
                        .iter()
                        .map(|range| SpeechFrameRange::new(range.start_frame, range.end_frame)),
                );
            }
            ProjectOperation::InsertSource {
                asset_id,
                in_frame,
                out_frame,
                timeline_frame,
                speed,
                ..
            } => {
                let parsed = asset_id.parse::<Uuid>().map_err(|_| {
                    SpeechApplicationError::new(
                        SpeechApplicationErrorCode::InvalidPlan,
                        "$",
                        format!("生成的插入片段 asset_id 不是 UUID：{asset_id}"),
                    )
                    .with_context(json!({"reason": "invalid_planned_asset_uuid"}))
                })?;
                restores.push(SpeechPlannedRestore {
                    asset_id: parsed,
                    in_frame: *in_frame,
                    out_frame: *out_frame,
                    timeline_frame: *timeline_frame,
                    speed: *speed,
                });
            }
            _ => {
                return Err(SpeechApplicationError::new(
                    SpeechApplicationErrorCode::InvalidPlan,
                    "$",
                    "口播编译产生了非预期的项目操作变体",
                )
                .with_context(json!({"reason": "unexpected_project_operation"})));
            }
        }
    }
    let mut covers = Vec::new();
    for operation in &edit.overlay_ops {
        match operation {
            OverlayOp::Add {
                track,
                source: OverlaySourceInput::Asset { id, in_frame },
                start_frame,
                end_frame,
                speed,
                gain_db,
                ..
            } => {
                let parsed = id.parse::<Uuid>().map_err(|_| {
                    SpeechApplicationError::new(
                        SpeechApplicationErrorCode::InvalidPlan,
                        "$",
                        format!("生成的覆盖镜头 asset_id 不是 UUID：{id}"),
                    )
                    .with_context(json!({"reason": "invalid_planned_asset_uuid"}))
                })?;
                covers.push(SpeechPlannedCover {
                    asset_id: parsed,
                    track: *track,
                    start_frame: *start_frame,
                    end_frame: *end_frame,
                    in_frame: *in_frame,
                    speed: *speed,
                    gain_db: *gain_db,
                });
            }
            _ => {
                return Err(SpeechApplicationError::new(
                    SpeechApplicationErrorCode::InvalidPlan,
                    "$",
                    "口播编译产生了非预期的叠画操作变体",
                )
                .with_context(json!({"reason": "unexpected_overlay_operation"})));
            }
        }
    }
    Ok(SpeechPlannedOperations {
        remove_ranges,
        restores,
        covers,
    })
}

fn map_compile_asset_error(error: SpeechEditError) -> SpeechApplicationError {
    if error.code == SpeechEditErrorCode::UnsupportedCompile
        && error
            .context
            .get("reason")
            .and_then(Value::as_str)
            == Some("unresolved_source_asset")
    {
        let mut mapped = SpeechApplicationError::from_speech(error);
        mapped.code = SpeechApplicationErrorCode::AssetMappingMissing;
        return mapped;
    }
    SpeechApplicationError::from_speech(error)
}

fn sanitize_workspace_path(text: String, workspace_dir: &Path) -> String {
    let raw = workspace_dir.to_string_lossy();
    if raw.is_empty() {
        text
    } else {
        text.replace(raw.as_ref(), "$WORKSPACE")
    }
}

fn from_commit_error(error: CommitError, workspace_dir: &Path) -> SpeechApplicationError {
    match error {
        CommitError::InvalidRequest(message) => {
            let detail = sanitize_workspace_path(message, workspace_dir);
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::InvalidRequest,
                "$.request_id",
                format!("提交请求无效：{detail}"),
            )
            .with_context(json!({
                "reason": "commit_request_invalid",
                "detail": detail,
            }))
        }
        CommitError::ParentConflict { expected, current } => {
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::StaleRevision,
                "$.expected_revision",
                "版本已变化：请求的父版本不是项目当前版本",
            )
            .with_context(json!({
                "reason": "parent_conflict",
                "expected_parent": expected,
                "current_parent": current,
            }))
        }
        CommitError::RequestConflict { request_id } => SpeechApplicationError::new(
            SpeechApplicationErrorCode::Conflict,
            "$.request_id",
            format!("request_id「{request_id}」已用于不同的请求内容"),
        )
        .with_context(json!({
            "reason": "request_id_reused_with_different_content",
            "request_id": request_id,
        })),
        CommitError::WriterBusy => SpeechApplicationError::new(
            SpeechApplicationErrorCode::StoreLocked,
            "$",
            "当前项目的写入锁正被其他写入占用",
        )
        .with_context(json!({"reason": "writer_busy"})),
        CommitError::CorruptLedger(message) => {
            let detail = sanitize_workspace_path(message, workspace_dir);
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::CorruptRecord,
                "$",
                format!("提交去重记录损坏：{detail}"),
            )
            .with_context(json!({
                "kind": "commit_ledger_or_journal",
                "reason": "corrupt_commit_state",
                "detail": detail,
                "retryable": false,
            }))
        }
        CommitError::Protection(error) => {
            use protection::ProtectionErrorCode as Code;
            let code = match error.code {
                Code::LockedRegion => SpeechApplicationErrorCode::LockedRegion,
                Code::AlreadyLocked | Code::NotLocked => SpeechApplicationErrorCode::LockedRegion,
                Code::ProjectMismatch => SpeechApplicationErrorCode::ProjectMismatch,
                Code::RevisionNotFound => SpeechApplicationErrorCode::RevisionNotFound,
                Code::StaleRevision => SpeechApplicationErrorCode::StaleRevision,
                Code::RequestConflict => SpeechApplicationErrorCode::Conflict,
                Code::InvalidRequest => SpeechApplicationErrorCode::InvalidRequest,
                Code::StoreLocked => SpeechApplicationErrorCode::StoreLocked,
                Code::CorruptProtection
                | Code::ProtectionInconsistent
                | Code::UnrepairableProtection => SpeechApplicationErrorCode::CorruptRecord,
                Code::Storage => SpeechApplicationErrorCode::Storage,
            };
            let context = protection::speech_error_context(&error);
            let message = sanitize_workspace_path(error.message.clone(), workspace_dir);
            SpeechApplicationError::new(code, error.path.clone(), message).with_context(context)
        }
        CommitError::Storage(error) => {
            let detail = sanitize_workspace_path(format!("{error:#}"), workspace_dir);
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::Storage,
                "$",
                format!("提交版本失败：{detail}"),
            )
            .with_context(json!({
                "reason": "commit_storage_error",
                "detail": detail,
                "retryable": false,
            }))
        }
    }
}

/// Parse a JSON `Value` as `cutline.speech.v1`, compile it against the
/// registered index, plan it on the real project, and commit through T07.
///
/// Binding/asset validation for *new* submissions runs inside T07's build
/// closure against the disk-authoritative Project; T07 replays skip that
/// closure entirely, so replay/seam repair is not blocked by later asset or
/// revision changes. Structured closure errors are carried back out via a slot
/// and returned unchanged instead of being flattened to `storage`.
pub async fn submit_speech_edit_value(
    workspace: &Workspace,
    request_json: &Value,
) -> Result<SpeechSubmitOutcome, SpeechApplicationError> {
    submit_speech_edit_value_internal(workspace, request_json, None).await
}

/// Internal variant used by the natural-mode semantic execution layer to bind
/// the strict v1 `remove_words` request to stable candidate/analysis provenance
/// in the T07 commit content. The v1 request itself is still parsed, compiled
/// and bound exactly like [`submit_speech_edit_value`]; only the idempotency
/// content carries the additional provenance, so same request_id with a
/// different candidate/analysis conflicts even when the deleted word range is
/// identical. Default/legacy calls keep the original normalized request content.
pub(crate) async fn submit_speech_edit_value_with_metadata(
    workspace: &Workspace,
    request_json: &Value,
    provenance: Value,
) -> Result<SpeechSubmitOutcome, SpeechApplicationError> {
    submit_speech_edit_value_internal(workspace, request_json, Some(&provenance)).await
}

async fn submit_speech_edit_value_internal(
    workspace: &Workspace,
    request_json: &Value,
    commit_provenance: Option<&Value>,
) -> Result<SpeechSubmitOutcome, SpeechApplicationError> {
    let request =
        parse_speech_request_value(request_json).map_err(SpeechApplicationError::from_speech)?;
    let index = load_speech_index(workspace, &request.index_snapshot)?.ok_or_else(|| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::UnknownSnapshot,
            "$.index_snapshot",
            format!("找不到已注册的口播索引快照：{}", request.index_snapshot),
        )
        .with_context(json!({
            "reason": "unknown_snapshot",
            "requested": request.index_snapshot,
        }))
    })?;

    let compiled = compile_speech_request(
        &request,
        &SpeechCompileInput::new(&index.snapshot, &index.timing),
    )
    .map_err(SpeechApplicationError::from_speech)?;

    let pre_project = read_workspace_project(workspace)?;
    validate_project_id(&pre_project, &index.snapshot.project_id, "snapshot.project_id")?;
    let parent_revision_id =
        resolve_submit_revision_id(&pre_project, &request.expected_revision)?;
    if parent_revision_id != index.resolved_revision_id {
        return Err(SpeechApplicationError::new(
            SpeechApplicationErrorCode::StaleRevision,
            "$.expected_revision",
            format!(
                "请求父版本解析为 {parent_revision_id}，与索引快照登记的版本 {} 不一致",
                index.resolved_revision_id
            ),
        )
        .with_context(json!({
            "reason": "resolved_parent_mismatch",
            "expected_revision": request.expected_revision,
            "resolved_revision_id": parent_revision_id,
            "snapshot_resolved_revision_id": index.resolved_revision_id,
        })));
    }

    let asset_lookup: HashMap<String, Uuid> = index
        .asset_map
        .iter()
        .map(|(source_id, asset_id)| (source_id.clone(), *asset_id))
        .collect();
    let edit = compiled
        .to_project_edit_with_assets(&asset_lookup)
        .map_err(map_compile_asset_error)?;
    let operations = planned_operations_from_edit(&edit)?;
    let request_content = serde_json::to_value(&request).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::Storage,
            "$",
            format!("无法规范化口播请求内容：{error}"),
        )
        .with_context(json!({"reason": "request_serialize_failed", "retryable": false}))
    })?;
    let normalized_content = match commit_provenance {
        None => request_content,
        Some(provenance) => json!({
            "kind": "natural_remove_words",
            "parent_revision_id": parent_revision_id.to_string(),
            "request": request_content,
            "provenance": provenance,
        }),
    };

    let build_error_slot: Arc<StdMutex<Option<SpeechApplicationError>>> =
        Arc::new(StdMutex::new(None));
    let slot_for_build = build_error_slot.clone();
    let mut edit_for_build = edit;
    let restore_asset_lookup = asset_lookup.clone();
    let restore_join_records = compiled.join_records.clone();
    let turn_text = format!("speech edit {}", request.request_id);
    let binding_snapshot = index.snapshot.clone();
    let binding_timing = index.timing.clone();
    let binding_asset_map = index.asset_map.clone();
    let binding_expected_revision = request.expected_revision.clone();
    let freshness_record = index.clone();
    let freshness_workspace_dir = workspace.dir.clone();
    let verification_request = request.clone();
    let commit_request = CommitRequest::new(
        request.request_id.clone(),
        Some(parent_revision_id),
        normalized_content,
    );
    let commit_outcome = session::commit_revision(workspace, commit_request, move |disk_project| {
        if let Err(error) = validate_submit_binding(
            disk_project,
            &binding_snapshot,
            &binding_timing,
            &binding_asset_map,
            &binding_expected_revision,
            parent_revision_id,
        ) {
            if let Ok(mut slot) = slot_for_build.lock() {
                *slot = Some(error);
            }
            return Err(anyhow::anyhow!("口播绑定校验失败"));
        }
        if freshness_record.binding.is_some()
            && let Err(error) = index::verify_speech_index_freshness_sync(
                &freshness_workspace_dir,
                disk_project,
                &freshness_record,
            )
        {
            if let Ok(mut slot) = slot_for_build.lock() {
                *slot = Some(error);
            }
            return Err(anyhow::anyhow!("口播索引新鲜度校验失败"));
        }
        if let Err(error) = index::validate_bound_submission_edits(
            &freshness_workspace_dir,
            disk_project,
            &freshness_record,
            &verification_request,
        ) {
            if let Ok(mut slot) = slot_for_build.lock() {
                *slot = Some(error);
            }
            return Err(anyhow::anyhow!("口播绑定词安全校验失败"));
        }
        if let Err(error) = apply_restore_clip_attributes(
            disk_project,
            parent_revision_id,
            &restore_asset_lookup,
            &restore_join_records,
            &mut edit_for_build,
        ) {
            if let Ok(mut slot) = slot_for_build.lock() {
                *slot = Some(error);
            }
            return Err(anyhow::anyhow!("口播恢复片段属性校验失败"));
        }
        let turn = Turn::new(turn_text, None, Some("speech-edit-ir".into()));
        match project::plan(disk_project, &turn, edit_for_build) {
            Ok(revision) => Ok(revision),
            Err(error) => {
                let detail = format!("{error:#}");
                if let Ok(mut slot) = slot_for_build.lock() {
                    *slot = Some(
                        SpeechApplicationError::new(
                            SpeechApplicationErrorCode::InvalidPlan,
                            "$",
                            format!("无法在项目上执行已编译的口播编辑：{detail}"),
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
            None => from_commit_error(error, &workspace.dir),
        }
    })?;

    let mut project_after = workspace.snapshot().await;
    if !project_after
        .revisions
        .iter()
        .any(|revision| revision.id == commit_outcome.revision_id)
    {
        project_after = read_workspace_project(workspace)?;
    }
    let revision = project_after
        .revisions
        .iter()
        .find(|revision| revision.id == commit_outcome.revision_id)
        .ok_or_else(|| {
            attach_context(
                SpeechApplicationError::new(
                    SpeechApplicationErrorCode::Storage,
                    "$",
                    format!(
                        "版本 {} 已提交但无法在项目清单中读回",
                        commit_outcome.revision_id
                    ),
                ),
                json!({
                    "committed": true,
                    "revision_id": commit_outcome.revision_id,
                    "revision_number": commit_outcome.revision_number,
                    "request_id": request.request_id,
                    "retryable": false,
                }),
            )
        })?;
    if revision.number != commit_outcome.revision_number
        || revision.parent != Some(parent_revision_id)
    {
        return Err(attach_context(
            SpeechApplicationError::new(
                SpeechApplicationErrorCode::Storage,
                "$",
                format!(
                    "已提交版本 {} 的编号/父版本与提交结果不一致",
                    commit_outcome.revision_id
                ),
            ),
            json!({
                "committed": true,
                "revision_id": commit_outcome.revision_id,
                "revision_number": commit_outcome.revision_number,
                "project_revision_number": revision.number,
                "parent_revision_id": parent_revision_id,
                "project_parent": revision.parent,
                "request_id": request.request_id,
                "retryable": false,
            }),
        ));
    }

    let mut revision_record = SpeechRevisionRecord {
        schema_version: SPEECH_REVISION_SCHEMA_VERSION,
        project_id: pre_project.id,
        request_id: request.request_id.clone(),
        snapshot_id: request.index_snapshot.clone(),
        parent_revision: request.expected_revision.clone(),
        parent_revision_id,
        revision_id: commit_outcome.revision_id,
        revision_number: commit_outcome.revision_number,
        asset_map: index.asset_map.clone(),
        asset_map_digest: index.asset_map_digest.clone(),
        request: request.clone(),
        plan: compiled.clone(),
        operations: operations.clone(),
        seam_records: compiled.seam_records.clone(),
        join_records: compiled.join_records.clone(),
        checksum: String::new(),
    };
    revision_record.checksum = compute_revision_checksum(&revision_record).map_err(|error| {
        let retryable = error.context_bool("retryable").unwrap_or(false);
        attach_context(
            error,
            json!({
                "committed": true,
                "revision_id": commit_outcome.revision_id,
                "revision_number": commit_outcome.revision_number,
                "request_id": request.request_id,
                "retryable": retryable,
            }),
        )
    })?;

    let wrote_new_record = match write_or_verify_revision_record(workspace, &index, &revision_record)
    {
        Ok(created) => created,
        Err(mut error) => {
            let retryable = error.code == SpeechApplicationErrorCode::Storage
                && error.context_bool("retryable").unwrap_or(false);
            let state_message = if retryable {
                error.message = format!(
                    "版本 {} 已提交，但接缝记录写入失败（可用同一 request_id 重试恢复）：{}",
                    commit_outcome.revision_id, error.message
                );
                "revision_committed_seam_write_failed"
            } else if error.code == SpeechApplicationErrorCode::CorruptRecord {
                "revision_committed_seam_record_corrupt"
            } else {
                "revision_committed_seam_record_unavailable"
            };
            return Err(attach_context(
                error,
                json!({
                    "committed": true,
                    "revision_id": commit_outcome.revision_id,
                    "revision_number": commit_outcome.revision_number,
                    "request_id": request.request_id,
                    "retryable": retryable,
                    "state": state_message,
                }),
            ));
        }
    };

    Ok(SpeechSubmitOutcome {
        project_id: pre_project.id,
        request_id: request.request_id,
        snapshot_id: request.index_snapshot,
        parent_revision: request.expected_revision,
        parent_revision_id,
        revision_id: commit_outcome.revision_id,
        revision_number: commit_outcome.revision_number,
        current_revision_id: project_after.current,
        version_count: project_after.revisions.len(),
        replayed: commit_outcome.replayed,
        seams_repaired: commit_outcome.replayed && wrote_new_record,
        asset_map_digest: index.asset_map_digest,
        plan: compiled,
        operations,
        seam_records: revision_record.seam_records,
        join_records: revision_record.join_records,
    })
}

/// Typed convenience wrapper around [`submit_speech_edit_value`]. The typed
/// request is normalized to JSON and passed through the same strict parse /
/// compile / commit path so both entry points share identical behavior.
pub async fn submit_speech_edit(
    workspace: &Workspace,
    request: SpeechEditRequest,
) -> Result<SpeechSubmitOutcome, SpeechApplicationError> {
    let value = serde_json::to_value(&request).map_err(|error| {
        SpeechApplicationError::new(
            SpeechApplicationErrorCode::InvalidRequest,
            "$",
            format!("无法序列化口播请求：{error}"),
        )
        .with_context(json!({"reason": "request_serialize_failed"}))
    })?;
    submit_speech_edit_value(workspace, &value).await
}
