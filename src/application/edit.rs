//! Ordinary-edit application layer and one-time revision transaction.
//!
//! ## Lock order (K1/K2)
//!
//! Legacy Pi / manual edit entry points retain their existing flow:
//! `use_tool -> parse ApplyEditPayload -> expand high-level ops ->
//! plan_base -> auto captions -> render::stage -> Workspace::publish`.
//! `Workspace::publish` only takes the asynchronous state mutex inside
//! `Workspace::update` and appends a revision; it does not use the T07 commit
//! ledger.
//!
//! The new external ordinary-edit transaction is:
//!
//! 1. `parse_edit_request` validates `project_id`, `request_id`, an explicit
//!    fixed `expected_revision` (JSON `null` only for an empty timeline) and
//!    the edit payload against an immutable project snapshot. No locks are
//!    held and no turn/version is created.
//! 2. `session::preflight_commit` takes only the per-directory commit lock
//!    briefly, reads the disk-authoritative `project.json` plus the shared T07
//!    ledger/journal (`load_commit_state`), and answers exact replay or
//!    same-ID conflict before any expensive work. The workspace writer lock is
//!    **not** acquired here. A replay may perform the same best-effort
//!    journal/index repair as T07 (never touching `project.json` or a
//!    revision), so replay still succeeds while an unrelated writer is busy.
//! 3. Preparation (`expand_high_level_ops`, `plan_base`, transcript loading,
//!    auto-caption generation) uses only the immutable snapshot. No writer or
//!    state lock is held across awaits. The snapshot's cursor is checked
//!    against the fixed parent before preparation so a racing commit maps to
//!    `parent_conflict`, never `invalid_edit`. Replays never reach this stage,
//!    so they do not transcribe, plan, create a turn, render, or extract
//!    proofs.
//! 4. `session::commit_revision` is the single commit path. It acquires the
//!    per-directory lock and then the workspace writer lock (never the reverse
//!    order), re-runs the same ledger checks, and invokes the synchronous build
//!    closure while holding both locks. The closure re-validates the fixed
//!    parent, project identity, assets/sounds/artwork/rate/revisions (plan
//!    dependencies), referenced assets, workspace writer exclusion (held by
//!    T07) and the planned revision identity/number against the
//!    disk-authoritative project, then returns the prepared revision.
//! 5. Only after the revision is durable does preview generation run. It is
//!    bound to the committed revision UUID and installs `revisions/<uuid>/`
//!    without calling the legacy `Workspace::publish` (so a revision can never
//!    be created twice). Preview state is persisted in `Project.previews`
//!    using the existing five states (`saved`, `pending`, `generating`,
//!    `playable`, `failed`); a preview failure after commit returns an error
//!    carrying the durable commit credential and leaves the version saved.
//!
//! A caller must never hold `Workspace::acquire()` across a new
//! `submit_edit` / `commit_revision` call; doing so makes T07 return
//! `workspace_busy`. Replaying an already-committed `request_id` does not
//! acquire the writer lock at all.
//!
//! ## Content normalization
//!
//! Canonical commit content includes the stable operation type
//! (`apply_edit`), the real project id, the resolved fixed parent UUID (or
//! null) and the payload with `project_id`/`request_id`/`expected_revision`/
//! `proof`/`compact` removed. Object key order is irrelevant (T07 canonical
//! JSON sorts keys), array order is preserved, and JSON `null` for any
//! optional field (top-level or nested operation/caption/overlay/mix/move
//! target) is equivalent to omitting it.
//!
//! Deterministic normalization rules:
//! - Defaults for append/insert/set_clip, overlay/caption/cue ops, mix,
//!   high-level segment/silence cuts and auto-captions are filled to their
//!   effective values; omitted `clear_transition:false`/`clear_highlight:false`
//!   are dropped; role aliases (`sfx`/`effect`, `ambient`/`ambience`) and
//!   overlay track `0` -> `1` match planning.
//! - Overridden/ignored fields are removed according to final edit semantics:
//!   `set_clip.clear_transition:true` ignores `transition_in`;
//!   `caption_ops.patch.clear_highlight:true` ignores `highlight` (and
//!   `highlight:""` canonicalizes to `clear_highlight:true`); top-level
//!   `source_gain_db` / `duck_music` override `mix.source_gain_db` /
//!   `mix.duck_music`; `trim_silences.asset_id` is ignored when a fixed parent
//!   timeline exists (the expander analyzes the current timeline audio).
//! - ID/reference tokens (asset/clip/sound/overlay/caption/source references,
//!   `move.after_clip_id`) are trimmed; UUID spellings canonicalize to
//!   lowercase hyphenated UUIDs, while short aliases canonicalize to trimmed
//!   ASCII lowercase (matching `Project::resolve_*_id`). Alias and UUID
//!   spellings are not collapsed into one token because batch-relative `cN`
//!   aliases can change meaning after earlier operations; the resolved fixed
//!   `expected_revision` is always the parent UUID. `OverlayInput.id` only
//!   accepts a trimmed UUID (other strings behave like omitted/random in
//!   `into_overlay`).
//! - Empty `captions`/`overlays` arrays remain distinct from omission because
//!   they carry clear semantics; omitted empty `operations`/`*_ops` arrays are
//!   dropped. All array orders remain meaningful.
//!
//! Invariant: two requests with the same `(operation, project_id, fixed
//! parent, canonical payload)` have identical effective edit intent under the
//! above rules and replay the original revision; any effective value,
//! operation/array order, target, or clear-vs-preserve difference remains a
//! different canonical payload and therefore conflicts under the same
//! `request_id`. Fields whose behaviour depends on earlier operations (for
//! example first-clip transition kind rewrites or batch-relative alias
//! resolution) are left as authored and still validated under the commit
//! lock.
//!
//! ## Error mapping
//!
//! Parse/validation failures map to `invalid_request` (or `project_mismatch`,
//! `revision_not_found`). Planning/preparation rejections map to
//! `invalid_edit` and write nothing. T07 errors map to `parent_conflict`,
//! `request_conflict`, `workspace_busy`, `corrupt_ledger` or `storage`.
//! Preview failure after a durable commit maps to `preview_failed` with
//! `commit: Some(...)` on the error. Replaying the same `request_id` returns
//! the original revision with `replayed = true` and the current preview state.

use std::{
    collections::HashMap,
    fmt,
    fs,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
    time::Instant,
};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    agent::Provider,
    audio,
    media::{self, Engines},
    project::{
        self, Caption, Edit, Operation, PreviewError, PreviewState, PreviewStatus, Project,
        Revision, Turn,
    },
    session::{self, CommitError, CommitOutcome, CommitPrecheck, CommitRequest},
    store::Workspace,
    subtitles::{self, AutoCaptionsRequest},
    transcribe::Transcript,
};

// ---------------------------------------------------------------------------
// Public application result / error types
// ---------------------------------------------------------------------------

/// Durable commit credential returned on success, replay and post-commit
/// preview failure. Serializes to the K1 `commit` object shape.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditCommitCredential {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub committed: bool,
    pub revision_id: Uuid,
    pub revision_number: usize,
    pub replayed: bool,
    pub preview_state: PreviewState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_error: Option<PreviewError>,
}

impl EditCommitCredential {
    fn new(
        request_id: Option<String>,
        outcome: CommitOutcome,
        preview_state: PreviewState,
        preview_error: Option<PreviewError>,
    ) -> Self {
        Self {
            request_id,
            committed: true,
            revision_id: outcome.revision_id,
            revision_number: outcome.revision_number,
            replayed: outcome.replayed,
            preview_state,
            preview_error,
        }
    }
}

/// Presentation content of an edit result (compatible with the legacy
/// compact/JSON output).
#[derive(Clone, Debug, PartialEq)]
pub enum EditApplicationContent {
    CompactText(String),
    Json(Value),
}

/// Successful (or replayed) ordinary edit result. Commit identity and preview
/// state are carried separately from presentation so callers can return the
/// commit credential even if later proof/reply work fails.
#[derive(Clone)]
pub struct EditApplicationOutcome {
    pub commit: EditCommitCredential,
    pub project: Project,
    pub revision: Revision,
    pub summary: String,
    pub content: EditApplicationContent,
    pub proof_frames: Vec<i64>,
    pub warnings: Vec<String>,
    /// Optional JPEG storyboard strip for proof frames (only generated on a
    /// freshly committed preview, never on replay).
    pub proof_jpeg: Option<Vec<u8>>,
}

impl fmt::Debug for EditApplicationOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EditApplicationOutcome")
            .field("commit", &self.commit)
            .field("project_id", &self.project.id)
            .field("revision_id", &self.revision.id)
            .field("revision_number", &self.revision.number)
            .field("summary", &self.summary)
            .field("proof_frames", &self.proof_frames)
            .field("warnings", &self.warnings)
            .field("has_proof_jpeg", &self.proof_jpeg.is_some())
            .finish()
    }
}

/// Structured application error with stable machine-readable code.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EditApplicationError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<EditCommitCredential>,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub details: Value,
}

impl EditApplicationError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            commit: None,
            retryable: false,
            details: Value::Null,
        }
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    pub fn with_commit(mut self, commit: EditCommitCredential) -> Self {
        self.commit = Some(commit);
        self
    }
}

impl fmt::Display for EditApplicationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for EditApplicationError {}

impl From<&EditApplicationError> for crate::application::ApplicationError {
    fn from(error: &EditApplicationError) -> Self {
        // ApplicationError uses &'static str; map to a stable static code.
        let code = match error.code.as_str() {
            "invalid_request" => "invalid_request",
            "project_mismatch" => "project_mismatch",
            "revision_not_found" => "revision_not_found",
            "parent_conflict" => "parent_conflict",
            "request_conflict" => "request_conflict",
            "workspace_busy" => "workspace_busy",
            "corrupt_ledger" => "corrupt_ledger",
            "preview_failed" => "preview_failed",
            "invalid_edit" => "invalid_edit",
            "edit_dependency_changed" => "edit_dependency_changed",
            "storage" => "storage",
            _ => "internal",
        };
        crate::application::ApplicationError::new(code, error.message.clone())
    }
}

/// Options for the new ordinary-edit application function. Ordinary edits
/// render a playable preview by default; `render_preview = false` commits only
/// and leaves preview state `saved`, which is useful for pure project paths
/// and for testing commit/preview separation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditExecutionOptions {
    pub render_preview: bool,
}

impl Default for EditExecutionOptions {
    fn default() -> Self {
        Self {
            render_preview: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Legacy payload / proof types shared with the Pi entry point
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProofMode {
    #[default]
    Changed,
    Overview,
    None,
}

fn default_pad_frames() -> i64 { 3 }
fn default_min_quiet_ms() -> u32 { 450 }
fn default_pad_ms() -> u32 { 80 }

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SegmentCutRequest {
    pub(crate) asset_id: Option<String>,
    pub(crate) segments: Vec<usize>,
    #[serde(default = "default_pad_frames")]
    pub(crate) pad_frames: i64,
    #[serde(default)]
    pub(crate) punch_in: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TrimSilencesRequest {
    pub(crate) asset_id: Option<String>,
    #[serde(default = "default_min_quiet_ms")]
    pub(crate) min_quiet_ms: u32,
    #[serde(default = "default_pad_ms")]
    pub(crate) pad_ms: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApplyEditPayload {
    pub(crate) expected_revision: Option<String>,
    #[serde(default)]
    pub(crate) operations: Vec<Operation>,
    pub(crate) keep_segments: Option<SegmentCutRequest>,
    pub(crate) cut_segments: Option<SegmentCutRequest>,
    pub(crate) trim_silences: Option<TrimSilencesRequest>,
    pub(crate) auto_captions: Option<AutoCaptionsRequest>,
    pub(crate) mix: Option<project::MixInput>,
    #[serde(default)]
    pub(crate) cue_ops: Vec<audio::CueOp>,
    pub(crate) source_gain_db: Option<f32>,
    pub(crate) duck_music: Option<bool>,
    pub(crate) canvas: Option<project::Canvas>,
    pub(crate) overlays: Option<Vec<project::OverlayInput>>,
    #[serde(default)]
    pub(crate) overlay_ops: Vec<project::OverlayOp>,
    pub(crate) captions: Option<Vec<Caption>>,
    #[serde(default)]
    pub(crate) caption_ops: Vec<project::CaptionOp>,
    #[serde(default)]
    pub(crate) proof: ProofMode,
    #[serde(default)]
    pub(crate) compact: bool,
}

/// Legacy Pi/internal parse path: preserve compact-mode omitted
/// `expected_revision` behavior (current when timeline exists, null when empty)
/// and strict unknown-field rejection, while reusing the shared payload type.
pub(crate) fn parse_legacy_edit_arguments(
    mut arguments: Value,
    project: &Project,
) -> anyhow::Result<ApplyEditPayload> {
    if arguments.get("expected_revision").is_none() {
        if arguments.get("compact").and_then(Value::as_bool) == Some(true) {
            arguments["expected_revision"] = match project.current {
                Some(_) => json!("current"),
                None => Value::Null,
            };
        } else {
            anyhow::bail!("需要指定 expected_revision，空时间线请使用 null");
        }
    }
    serde_json::from_value(arguments)
        .map_err(|err| anyhow::anyhow!("剪辑操作或参数不符合工具定义：{err}"))
}

impl ApplyEditPayload {
    pub(crate) fn into_edit(mut self) -> Edit {
        Edit {
            expected_revision: self.expected_revision.take(),
            operations: std::mem::take(&mut self.operations),
            mix: self.mix.take(),
            cue_ops: std::mem::take(&mut self.cue_ops),
            source_gain_db: self.source_gain_db,
            duck_music: self.duck_music,
            canvas: self.canvas,
            overlays: self.overlays.take(),
            overlay_ops: std::mem::take(&mut self.overlay_ops),
            captions: self.captions.take(),
            caption_ops: std::mem::take(&mut self.caption_ops),
        }
    }
}

// ---------------------------------------------------------------------------
// Shared edit planning helpers (used by both Pi legacy and the new transaction)
// ---------------------------------------------------------------------------

pub async fn ensure_asset_transcript(
    engines: &Engines,
    provider: &Provider,
    workspace: &Workspace,
    project: &Project,
    asset_id: Uuid,
) -> anyhow::Result<Transcript> {
    let asset = project.asset(asset_id)?;
    anyhow::ensure!(
        asset.has_audio,
        "素材 {} 不含原声音轨，无法按台词剪辑",
        project.asset_alias(asset_id)
    );
    let rate = project.rate.context("工程还没有帧率")?;
    crate::transcribe::transcribe(
        engines,
        provider,
        &workspace.source_path(asset),
        &workspace.asset_transcript_path(asset_id),
        &workspace.dir,
        rate,
        asset.frames,
        None,
        false,
    )
    .await
}

pub(crate) async fn expand_high_level_ops(
    engines: &Engines,
    provider: &Provider,
    workspace: &Workspace,
    project: &Project,
    payload: &mut ApplyEditPayload,
) -> anyhow::Result<()> {
    if (payload.keep_segments.is_some() || payload.cut_segments.is_some())
        && let Some(prev) = project.current()
    {
        let mut clears: Vec<Operation> = prev
            .clips
            .iter()
            .map(|c| Operation::Remove {
                clip_id: c.id.to_string(),
            })
            .collect();
        clears.append(&mut payload.operations);
        payload.operations = clears;
    }

    if let Some(keep) = payload.keep_segments.take() {
        anyhow::ensure!(!keep.segments.is_empty(), "keep_segments 至少需要 1 个台词段号");
        let aid = match keep.asset_id.as_deref() {
            Some(raw) => project.resolve_asset_id(raw)?,
            None => project.assets.first().context("工程还没有视频素材")?.id,
        };
        let asset = project.asset(aid)?;
        let alias = project.asset_alias(aid);
        let tr = ensure_asset_transcript(engines, provider, workspace, project, aid).await?;
        let pad = keep.pad_frames.clamp(0, 60);
        for (idx, seg_id) in keep.segments.iter().copied().enumerate() {
            let seg = tr
                .segments
                .iter()
                .find(|s| s.id == seg_id)
                .with_context(|| format!("在 {alias} 的转写中找不到第 #{seg_id} 段台词"))?;
            let in_f = (seg.start_frame - pad).clamp(0, asset.frames - 1);
            let out_f = (seg.end_frame + pad).clamp(in_f + 1, asset.frames);
            let scale = if keep.punch_in && idx % 2 == 1 { 1.12 } else { 1.0 };
            payload.operations.push(Operation::Append {
                asset_id: alias.clone(),
                in_frame: in_f,
                out_frame: out_f,
                scale,
                focus_x: 50,
                focus_y: if keep.punch_in { 44 } else { 50 },
                speed: 1.0,
                gain_db: 0.0,
                transition_in: None,
            });
        }
    }

    if let Some(cut) = payload.cut_segments.take() {
        anyhow::ensure!(!cut.segments.is_empty(), "cut_segments 至少需要 1 个台词段号");
        let aid = match cut.asset_id.as_deref() {
            Some(raw) => project.resolve_asset_id(raw)?,
            None => project.assets.first().context("工程还没有视频素材")?.id,
        };
        let asset = project.asset(aid)?;
        let alias = project.asset_alias(aid);
        let tr = ensure_asset_transcript(engines, provider, workspace, project, aid).await?;
        let pad = cut.pad_frames.clamp(0, 60);
        let mut excluded: Vec<(i64, i64)> = Vec::new();
        for seg_id in cut.segments {
            let seg = tr
                .segments
                .iter()
                .find(|s| s.id == seg_id)
                .with_context(|| format!("在 {alias} 的转写中找不到第 #{seg_id} 段台词"))?;
            let s = (seg.start_frame + pad).min(seg.end_frame - 1).max(0);
            let e = (seg.end_frame - pad).max(s + 1).min(asset.frames);
            excluded.push((s, e));
        }
        excluded.sort_unstable();
        if let Some(rev) = project.current() {
            let mut tl_ranges = Vec::new();
            for clip in rev.clips.iter().filter(|c| c.asset_id == aid) {
                for &(es, ee) in &excluded {
                    let ov_s = es.max(clip.in_frame);
                    let ov_e = ee.min(clip.out_frame);
                    if ov_s < ov_e {
                        let ts = clip.start_frame
                            + ((ov_s - clip.in_frame) as f64 / f64::from(clip.speed)).round() as i64;
                        let te = (clip.start_frame
                            + ((ov_e - clip.in_frame) as f64 / f64::from(clip.speed)).round()
                                as i64)
                            .max(ts + 1)
                            .min(clip.end_frame());
                        tl_ranges.push(project::FrameSpan {
                            start_frame: ts,
                            end_frame: te,
                        });
                    }
                }
            }
            if !tl_ranges.is_empty() {
                payload.operations.insert(0, Operation::RemoveRanges { ranges: tl_ranges });
            }
        } else {
            let mut cursor = 0;
            for (es, ee) in excluded {
                if cursor < es {
                    payload.operations.push(Operation::Append {
                        asset_id: alias.clone(),
                        in_frame: cursor,
                        out_frame: es,
                        scale: 1.0,
                        focus_x: 50,
                        focus_y: 50,
                        speed: 1.0,
                        gain_db: 0.0,
                        transition_in: None,
                    });
                }
                cursor = cursor.max(ee);
            }
            if cursor < asset.frames {
                payload.operations.push(Operation::Append {
                    asset_id: alias,
                    in_frame: cursor,
                    out_frame: asset.frames,
                    scale: 1.0,
                    focus_x: 50,
                    focus_y: 50,
                    speed: 1.0,
                    gain_db: 0.0,
                    transition_in: None,
                });
            }
        }
    }

    if let Some(trim) = payload.trim_silences.take() {
        let rate = project.rate.context("工程还没有帧率")?;
        let fps = rate.native_fps();
        let min_q = trim.min_quiet_ms.max(150);
        let pad_ms = trim.pad_ms.min(min_q / 3);

        if let Some(rev) = project.current() {
            let dry = audio::original(&workspace.revision_dir(rev.id), project, rev)
                .context("当前时间线不含原声，无法自动裁切静音")?;
            let analysis = audio::analyze(engines, &dry, 0, 600_000).await?;
            let mut ranges = Vec::new();
            for (qs, qe) in analysis.quiet_ms {
                if qe.saturating_sub(qs) >= min_q {
                    let cs = qs + pad_ms;
                    let ce = qe.saturating_sub(pad_ms);
                    if ce > cs {
                        let fs = ((f64::from(cs) / 1000.0) * fps).round() as i64;
                        let fe = ((f64::from(ce) / 1000.0) * fps).round() as i64;
                        let fs = fs.clamp(0, rev.frames - 1);
                        let fe = fe.clamp(fs + 1, rev.frames);
                        if fe > fs && !(fs == 0 && fe == rev.frames) {
                            ranges.push(project::FrameSpan {
                                start_frame: fs,
                                end_frame: fe,
                            });
                        }
                    }
                }
            }
            if !ranges.is_empty() {
                payload.operations.insert(0, Operation::RemoveRanges { ranges });
            }
        } else {
            let aid = match trim.asset_id.as_deref() {
                Some(raw) => project.resolve_asset_id(raw)?,
                None => project.assets.first().context("工程还没有视频素材")?.id,
            };
            let asset = project.asset(aid)?;
            let alias = project.asset_alias(aid);
            let analysis = audio::analyze(engines, &workspace.source_path(asset), 0, 600_000).await?;
            let mut quiet_frames: Vec<(i64, i64)> = Vec::new();
            for (qs, qe) in analysis.quiet_ms {
                if qe.saturating_sub(qs) >= min_q {
                    let cs = qs + pad_ms;
                    let ce = qe.saturating_sub(pad_ms);
                    if ce > cs {
                        let fs = (((f64::from(cs) / 1000.0) * fps).round() as i64)
                            .clamp(0, asset.frames - 1);
                        let fe = (((f64::from(ce) / 1000.0) * fps).round() as i64)
                            .clamp(fs + 1, asset.frames);
                        quiet_frames.push((fs, fe));
                    }
                }
            }
            quiet_frames.sort_unstable();
            let mut cursor = 0;
            for (qs, qe) in quiet_frames {
                if cursor < qs {
                    payload.operations.push(Operation::Append {
                        asset_id: alias.clone(),
                        in_frame: cursor,
                        out_frame: qs,
                        scale: 1.0,
                        focus_x: 50,
                        focus_y: 50,
                        speed: 1.0,
                        gain_db: 0.0,
                        transition_in: None,
                    });
                }
                cursor = cursor.max(qe);
            }
            if cursor < asset.frames {
                payload.operations.push(Operation::Append {
                    asset_id: alias,
                    in_frame: cursor,
                    out_frame: asset.frames,
                    scale: 1.0,
                    focus_x: 50,
                    focus_y: 50,
                    speed: 1.0,
                    gain_db: 0.0,
                    transition_in: None,
                });
            }
        }
    }
    Ok(())
}

pub(crate) async fn preload_transcripts_for_revision(
    engines: &Engines,
    provider: &Provider,
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
) -> anyhow::Result<HashMap<Uuid, Transcript>> {
    let mut transcripts = HashMap::new();
    for clip in &revision.clips {
        if !transcripts.contains_key(&clip.asset_id)
            && project.asset(clip.asset_id).is_ok_and(|asset| asset.has_audio)
        {
            let transcript =
                ensure_asset_transcript(engines, provider, workspace, project, clip.asset_id)
                    .await?;
            transcripts.insert(clip.asset_id, transcript);
        }
    }
    Ok(transcripts)
}

pub(crate) fn apply_generated_captions(
    project: &Project,
    revision: &mut Revision,
    transcripts: &HashMap<Uuid, Transcript>,
    spec: &AutoCaptionsRequest,
) -> anyhow::Result<()> {
    let captions = subtitles::generate(revision, transcripts, spec)?;
    if let Some(prev) = project.current() {
        if prev.clips == revision.clips && prev.captions != captions {
            revision.focus_frame = project::first_caption_change(&prev.captions, &captions);
        }
        revision.captions = captions;
        anyhow::ensure!(
            !prev.visual_equals(revision) || prev.mix != revision.mix,
            "字幕已是最新，时间线没有变化"
        );
    } else {
        revision.captions = captions;
    }
    Ok(())
}

/// Extract quality warnings through the existing project checker.
pub fn quality_warnings(revision: &Revision) -> Vec<String> {
    project::check_quality_warnings(revision)
}

/// Diff-aware visual proof frame selection (unchanged legacy algorithm).
pub fn select_proof_frames(prev: Option<&Revision>, revision: &Revision, mode: ProofMode) -> Vec<i64> {
    if revision.frames <= 0 || mode == ProofMode::None {
        return Vec::new();
    }
    let last = revision.frames - 1;
    if mode == ProofMode::Overview {
        let count = 8usize.min(revision.frames as usize);
        let mut frames: Vec<i64> = if count == 1 {
            vec![0]
        } else {
            (0..count)
                .map(|i| (i as i64 * last) / (count as i64 - 1))
                .collect()
        };
        frames.sort_unstable();
        frames.dedup();
        return frames;
    }

    let mut picks = Vec::new();
    let mut push = |f: i64| {
        let clamped = f.clamp(0, last);
        if !picks.contains(&clamped) && picks.len() < 8 {
            picks.push(clamped);
        }
    };

    push(revision.focus_frame);
    if revision.focus_frame > 0 {
        push(revision.focus_frame - 1);
    }

    // Check changed/new cut points across all spine clips.
    let prev_cuts: std::collections::HashSet<(Uuid, i64)> = prev
        .map(|p| p.clips.iter().skip(1).map(|c| (c.asset_id, c.in_frame)).collect())
        .unwrap_or_default();
    let changed_cuts: Vec<i64> = revision
        .clips
        .iter()
        .skip(1)
        .filter(|c| !prev_cuts.contains(&(c.asset_id, c.in_frame)))
        .map(|c| c.start_frame)
        .collect();
    for cut_f in spread_sample(&changed_cuts, 3) {
        if cut_f > 0 {
            push(cut_f - 1);
        }
        push(cut_f);
    }

    // Check changed/new multi-track overlays across all tracks.
    let changed_ovs: Vec<i64> = revision
        .overlays
        .iter()
        .filter(|ov| prev.is_none_or(|p| !p.overlays.contains(ov)))
        .map(|ov| (ov.start_frame + ov.end_frame) / 2)
        .collect();
    for f in spread_sample(&changed_ovs, 2) {
        push(f);
    }

    // Check changed/new captions spread across start, middle, and end.
    let previous_caps: HashMap<_, _> = prev
        .into_iter()
        .flat_map(|r| r.captions.iter().map(|c| (c.id, c)))
        .collect();
    let changed_caps: Vec<i64> = revision
        .captions
        .iter()
        .filter(|cap| previous_caps.get(&cap.id) != Some(cap))
        .map(|cap| (cap.start_frame + cap.end_frame) / 2)
        .collect();
    for f in spread_sample(&changed_caps, 3) {
        push(f);
    }

    push(0);
    push(last);
    picks.sort_unstable();
    picks.dedup();
    picks.truncate(8);
    picks
}

fn spread_sample(items: &[i64], max_picks: usize) -> Vec<i64> {
    if items.len() <= max_picks {
        return items.to_vec();
    }
    if max_picks <= 1 {
        return vec![items[items.len() / 2]];
    }
    (0..max_picks)
        .map(|i| items[(i * (items.len() - 1)) / (max_picks - 1)])
        .collect()
}

pub(crate) enum EditResultContent {
    CompactText(String),
    Json(Value),
}

pub(crate) struct EditResultView {
    pub(crate) summary: String,
    pub(crate) content: EditResultContent,
    pub(crate) proof_frames: Vec<i64>,
    pub(crate) warnings: Vec<String>,
}

/// Shared presentation builder so legacy Pi and external application results are
/// byte-for-byte compatible (summary, compact digest, JSON body, proof frames
/// and quality warnings).
pub(crate) fn render_edit_result(
    project: &Project,
    prev: Option<&Revision>,
    revision: &Revision,
    proof_mode: ProofMode,
    compact: bool,
) -> EditResultView {
    let visual_changed = prev.is_none_or(|previous| !previous.visual_equals(revision));
    let proof_frames = if visual_changed && proof_mode != ProofMode::None {
        select_proof_frames(prev, revision, proof_mode)
    } else {
        Vec::new()
    };
    let warnings = quality_warnings(revision);
    let summary = format!(
        "第 {} 版 · {} 帧{}{} · 已检查音画",
        revision.number,
        revision.frames,
        if revision.overlays.is_empty() {
            String::new()
        } else {
            format!(" · {} 轨画面", revision.track_count())
        },
        if revision.captions.is_empty() {
            String::new()
        } else {
            format!(" · {} 字幕", revision.captions.len())
        },
    );
    let content = if compact {
        let mut body = crate::application::inspect::format_revision_digest(project, revision);
        if !proof_frames.is_empty() {
            use std::fmt::Write as _;
            let _ = writeln!(body, "Proof frames: {:?}", proof_frames);
        }
        if !warnings.is_empty() {
            use std::fmt::Write as _;
            let _ = writeln!(body, "Warnings: {}", warnings.join("；"));
        }
        EditResultContent::CompactText(body.trim_end().to_owned())
    } else {
        EditResultContent::Json(json!({
            "ok": true,
            "verified": true,
            "revision": revision,
            "proof_frames": proof_frames,
            "warnings": warnings,
        }))
    };
    EditResultView {
        summary,
        content,
        proof_frames,
        warnings,
    }
}

// ---------------------------------------------------------------------------
// Request parsing and canonical content normalization
// ---------------------------------------------------------------------------

struct ParsedEditRequest {
    request_id: Option<String>,
    parent: Option<Uuid>,
    payload: ApplyEditPayload,
    canonical_content: Value,
    proof_mode: ProofMode,
    compact: bool,
}

fn invalid_request(message: impl Into<String>) -> EditApplicationError {
    EditApplicationError::new("invalid_request", message)
}

fn invalid_edit(message: impl Into<String>) -> EditApplicationError {
    EditApplicationError::new("invalid_edit", message)
}

fn parse_edit_request(
    input: &Value,
    project: &Project,
) -> Result<ParsedEditRequest, EditApplicationError> {
    let Some(object) = input.as_object() else {
        return Err(invalid_request("apply_edit 需要 input 对象"));
    };

    let request_id = match object.get("request_id") {
        None => None,
        Some(Value::String(raw)) => {
            session::validate_request_id(raw).map_err(|error| {
                EditApplicationError::new(
                    "invalid_request",
                    format!("request_id 无效：{error}"),
                )
                .details(json!({"reason": "invalid_request_id"}))
            })?;
            Some(raw.clone())
        }
        Some(_) => {
            return Err(invalid_request("request_id 必须是字符串"));
        }
    };

    let project_id = match object.get("project_id") {
        None => None,
        Some(Value::String(raw)) => {
            let parsed = Uuid::parse_str(raw.trim()).map_err(|_| {
                invalid_request(format!("project_id {raw:?} 不是有效 UUID"))
                    .details(json!({"reason": "invalid_project_uuid"}))
            })?;
            if parsed != project.id {
                return Err(EditApplicationError::new(
                    "project_mismatch",
                    format!("project_id {parsed} 与当前项目 {} 不一致", project.id),
                )
                .details(json!({
                    "expected_project_id": project.id,
                    "actual_project_id": parsed,
                })));
            }
            Some(parsed)
        }
        Some(_) => {
            return Err(invalid_request("project_id 必须是 UUID 字符串"));
        }
    };
    if request_id.is_some() && project_id.is_none() {
        return Err(invalid_request(
            "带 request_id 时必须同时提供 project_id",
        )
        .details(json!({"reason": "missing_project_id"})));
    }

    let parent = match object.get("expected_revision") {
        None => {
            return Err(invalid_request(
                "需要显式提供 expected_revision；已有父版请给固定版本号或 UUID，空时间线请使用 JSON null",
            )
            .details(json!({"reason": "missing_expected_revision"})));
        }
        Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "null" | "none" | "empty" | "current" | "latest"
                )
            {
                return Err(invalid_request(
                    "expected_revision 必须是固定的版本号、版本 UUID 或 JSON null；不接受空值或 current/latest 等浮动别名",
                )
                .details(json!({
                    "reason": "non_fixed_expected_revision",
                    "expected_revision": raw,
                })));
            }
            let resolved = project.resolve_revision_id(raw).map_err(|error| {
                EditApplicationError::new(
                    "revision_not_found",
                    format!("找不到请求指定的父版本「{raw}」：{error}"),
                )
                .details(json!({"reason": "revision_not_found", "expected_revision": raw}))
            })?;
            Some(resolved)
        }
        Some(_) => {
            return Err(invalid_request(
                "expected_revision 必须是固定的版本号、版本 UUID 或 JSON null",
            ));
        }
    };

    let mut payload_value = input.clone();
    if let Some(map) = payload_value.as_object_mut() {
        map.remove("project_id");
        map.remove("request_id");
    }
    let mut payload: ApplyEditPayload = serde_json::from_value(payload_value).map_err(|error| {
        invalid_request(format!("剪辑操作或参数不符合工具定义：{error}"))
    })?;
    payload.expected_revision = parent.map(|id| id.to_string());
    let proof_mode = payload.proof;
    let compact = payload.compact;
    let canonical_content = canonical_edit_content(input, project.id, parent);

    Ok(ParsedEditRequest {
        request_id,
        parent,
        payload,
        canonical_content,
        proof_mode,
        compact,
    })
}

fn normalize_optional_object(value: Value) -> Value {
    match value {
        Value::Object(mut object) => {
            object.retain(|_, item| !item.is_null());
            Value::Object(object)
        }
        other => other,
    }
}

fn normalize_float_field(object: &mut Map<String, Value>, key: &str, default: f64) {
    let Some(value) = object.get(key) else {
        object.insert(key.to_owned(), json!(default));
        return;
    };
    if let Some(number) = value.as_f64() {
        object.insert(key.to_owned(), json!(number));
    }
}

fn fill_default(object: &mut Map<String, Value>, key: &str, default: Value) {
    if !object.contains_key(key) {
        object.insert(key.to_owned(), default);
    }
}

/// Canonical token for fields resolved by the project alias/UUID helpers:
/// trim, canonical lowercase hyphenated UUID when parseable, otherwise trimmed
/// ASCII lowercase alias (matching `Project::resolve_*_id` alias parsing).
/// Alias tokens are deliberately not resolved against the mutable project here
/// because batch-relative `cN` aliases can change meaning after earlier
/// operations; fixed-parent semantics are still enforced by planning and the
/// lock-time dependency check.
fn canonical_reference_id(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.parse::<Uuid>() {
        Ok(id) => id.to_string(),
        Err(_) => trimmed.to_ascii_lowercase(),
    }
}

fn normalize_reference_id_value(value: &Value) -> Value {
    match value.as_str() {
        Some(raw) => json!(canonical_reference_id(raw)),
        None => value.clone(),
    }
}

fn normalize_reference_id_field(object: &mut Map<String, Value>, key: &str) {
    if let Some(value) = object.get(key) {
        let normalized = normalize_reference_id_value(value);
        object.insert(key.to_owned(), normalized);
    }
}

fn normalize_uuid_text_field(object: &mut Map<String, Value>, key: &str) {
    if let Some(Value::String(raw)) = object.get(key)
        && let Ok(id) = raw.trim().parse::<Uuid>()
    {
        object.insert(key.to_owned(), json!(id.to_string()));
    }
}

fn normalize_track_field(object: &mut Map<String, Value>) {
    if let Some(track) = object.get("track").and_then(Value::as_u64) {
        object.insert("track".to_owned(), json!(track.max(1)));
    }
}

fn normalize_operation(value: Value) -> Value {
    let mut object = match normalize_optional_object(value) {
        Value::Object(object) => object,
        other => return other,
    };
    let op = object
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    match op.as_str() {
        "append" | "insert_source" => {
            fill_default(&mut object, "scale", json!(1.0));
            fill_default(&mut object, "focus_x", json!(50));
            fill_default(&mut object, "focus_y", json!(50));
            fill_default(&mut object, "speed", json!(1.0));
            fill_default(&mut object, "gain_db", json!(0.0));
            for (key, default) in [("scale", 1.0), ("speed", 1.0), ("gain_db", 0.0)] {
                normalize_float_field(&mut object, key, default);
            }
        }
        "move" => {
            // Plan treats absent, null, blank and the literal "null" as "move to front";
            // other targets resolve like clip aliases/UUIDs.
            let remove_after = match object.get("after_clip_id") {
                None => true,
                Some(Value::String(raw)) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() || trimmed == "null" {
                        true
                    } else {
                        object.insert(
                            "after_clip_id".into(),
                            json!(canonical_reference_id(trimmed)),
                        );
                        false
                    }
                }
                Some(_) => false,
            };
            if remove_after {
                object.remove("after_clip_id");
            }
        }
        "set_clip" => {
            // clear_transition:true overrides/ignores transition_in in plan_base.
            match object.get("clear_transition").and_then(Value::as_bool) {
                Some(true) => {
                    object.remove("transition_in");
                }
                Some(false) => {
                    object.remove("clear_transition");
                }
                None => {}
            }
            for (key, default) in [("scale", 1.0), ("speed", 1.0), ("gain_db", 0.0)] {
                if object.contains_key(key) {
                    normalize_float_field(&mut object, key, default);
                }
            }
        }
        _ => {}
    }
    for key in ["asset_id", "clip_id", "sound_id"] {
        if object.contains_key(key) {
            normalize_reference_id_field(&mut object, key);
        }
    }
    Value::Object(object)
}

fn normalize_source(mut source: Value) -> Value {
    if let Some(object) = source.as_object_mut() {
        if object.get("kind").and_then(Value::as_str) == Some("asset") {
            fill_default(object, "in_frame", json!(0));
        }
        normalize_reference_id_field(object, "id");
    }
    source
}

fn normalize_overlay_input(value: Value) -> Value {
    let mut object = match normalize_optional_object(value) {
        Value::Object(object) => object,
        other => return other,
    };
    // OverlayInput.id only accepts a UUID (after trim); other strings are
    // ignored by into_overlay and generate a fresh random UUID just like None.
    if let Some(Value::String(raw)) = object.get("id").cloned() {
        let trimmed = raw.trim();
        match trimmed.parse::<Uuid>() {
            Ok(id) => {
                object.insert("id".into(), json!(id.to_string()));
            }
            Err(_) => {
                object.remove("id");
            }
        }
    }
    fill_default(&mut object, "track", json!(1));
    fill_default(&mut object, "mode", json!("full"));
    fill_default(&mut object, "x", json!(72));
    fill_default(&mut object, "y", json!(8));
    fill_default(&mut object, "width_pct", json!(24));
    fill_default(&mut object, "opacity", json!(100));
    fill_default(&mut object, "fade_frames", json!(0));
    fill_default(&mut object, "scale", json!(1.0));
    fill_default(&mut object, "focus_x", json!(50));
    fill_default(&mut object, "focus_y", json!(50));
    fill_default(&mut object, "speed", json!(1.0));
    fill_default(&mut object, "gain_db", json!(-96.0));
    if let Some(source) = object.remove("source") {
        object.insert("source".into(), normalize_source(source));
    }
    normalize_track_field(&mut object);
    for (key, default) in [("scale", 1.0), ("speed", 1.0), ("gain_db", -96.0)] {
        normalize_float_field(&mut object, key, default);
    }
    Value::Object(object)
}

fn normalize_overlay_op(value: Value) -> Value {
    let mut object = match normalize_optional_object(value) {
        Value::Object(object) => object,
        other => return other,
    };
    match object.get("op").and_then(Value::as_str).unwrap_or_default() {
        "add" => {
            fill_default(&mut object, "track", json!(1));
            fill_default(&mut object, "mode", json!("full"));
            fill_default(&mut object, "x", json!(72));
            fill_default(&mut object, "y", json!(8));
            fill_default(&mut object, "width_pct", json!(24));
            fill_default(&mut object, "opacity", json!(100));
            fill_default(&mut object, "fade_frames", json!(0));
            fill_default(&mut object, "scale", json!(1.0));
            fill_default(&mut object, "focus_x", json!(50));
            fill_default(&mut object, "focus_y", json!(50));
            fill_default(&mut object, "speed", json!(1.0));
            fill_default(&mut object, "gain_db", json!(-96.0));
            if let Some(source) = object.remove("source") {
                object.insert("source".into(), normalize_source(source));
            }
            normalize_track_field(&mut object);
            for (key, default) in [("scale", 1.0), ("speed", 1.0), ("gain_db", -96.0)] {
                normalize_float_field(&mut object, key, default);
            }
        }
        "patch" => {
            for (key, default) in [("scale", 1.0), ("speed", 1.0), ("gain_db", -96.0)] {
                if object.contains_key(key) {
                    normalize_float_field(&mut object, key, default);
                }
            }
            normalize_track_field(&mut object);
            if let Some(source) = object.remove("source") {
                object.insert("source".into(), normalize_source(source));
            }
            normalize_reference_id_field(&mut object, "id");
        }
        "remove" => {
            normalize_reference_id_field(&mut object, "id");
        }
        _ => {}
    }
    Value::Object(object)
}

fn normalize_caption_input(value: Value) -> Value {
    let mut object = match normalize_optional_object(value) {
        Value::Object(object) => object,
        other => return other,
    };
    normalize_uuid_text_field(&mut object, "id");
    normalize_uuid_text_field(&mut object, "transcript_asset");
    fill_default(&mut object, "style", json!("subtitle"));
    fill_default(&mut object, "position", json!("bottom"));
    fill_default(&mut object, "color", json!("white"));
    fill_default(&mut object, "size", json!(100));
    Value::Object(object)
}

fn normalize_role_field(object: &mut Map<String, Value>) {
    let Some(Value::String(raw)) = object.get("role") else {
        return;
    };
    let normalized = match raw.trim().to_ascii_lowercase().as_str() {
        "music" => "music",
        "effect" | "sfx" => "effect",
        "ambience" | "ambient" => "ambience",
        _ => raw.as_str(),
    };
    if normalized != raw {
        object.insert("role".into(), json!(normalized));
    }
}

fn normalize_caption_op(value: Value) -> Value {
    let mut object = match normalize_optional_object(value) {
        Value::Object(object) => object,
        other => return other,
    };
    match object.get("op").and_then(Value::as_str).unwrap_or_default() {
        "add" => {
            fill_default(&mut object, "style", json!("subtitle"));
            fill_default(&mut object, "position", json!("bottom"));
            fill_default(&mut object, "color", json!("white"));
            fill_default(&mut object, "size", json!(100));
        }
        "patch" => {
            if object
                .get("clear_highlight")
                .and_then(Value::as_bool)
                == Some(false)
            {
                object.remove("clear_highlight");
            }
            if object.get("clear_highlight").and_then(Value::as_bool) == Some(true) {
                object.remove("highlight");
            } else if object
                .get("highlight")
                .and_then(Value::as_str)
                .is_some_and(str::is_empty)
            {
                // `highlight: ""` and `clear_highlight: true` both clear it.
                object.remove("highlight");
                object.insert("clear_highlight".into(), json!(true));
            }
            normalize_reference_id_field(&mut object, "id");
        }
        "remove" => {
            normalize_reference_id_field(&mut object, "id");
        }
        _ => {}
    }
    Value::Object(object)
}

fn normalize_cue_op(value: Value) -> Value {
    let mut object = match normalize_optional_object(value) {
        Value::Object(object) => object,
        other => return other,
    };
    match object.get("op").and_then(Value::as_str).unwrap_or_default() {
        "add" => {
            fill_default(&mut object, "in_ms", json!(0));
            fill_default(&mut object, "sync_ms", json!(0));
            fill_default(&mut object, "fade_in_ms", json!(0));
            fill_default(&mut object, "fade_out_ms", json!(0));
            normalize_float_field(&mut object, "gain_db", 0.0);
            normalize_role_field(&mut object);
            normalize_reference_id_field(&mut object, "sound_id");
        }
        "patch" => {
            if object.contains_key("gain_db") {
                normalize_float_field(&mut object, "gain_db", 0.0);
            }
            normalize_role_field(&mut object);
        }
        _ => {}
    }
    Value::Object(object)
}

fn normalize_mix(value: Value) -> Value {
    let Some(mut object) = value
        .as_object()
        .cloned()
        .map(|object| {
            object
                .into_iter()
                .filter(|(_, item)| !item.is_null())
                .collect::<Map<_, _>>()
        })
    else {
        return value;
    };
    if object.get("cues").is_some_and(|cues| {
        cues.is_null() || cues.as_array().is_some_and(Vec::is_empty)
    }) {
        object.remove("cues");
    }
    if let Some(Value::Array(cues)) = object.get_mut("cues") {
        for cue in cues {
            if let Some(cue_object) = cue.as_object_mut() {
                cue_object.retain(|_, item| !item.is_null());
                fill_default(cue_object, "in_ms", json!(0));
                fill_default(cue_object, "sync_ms", json!(0));
                fill_default(cue_object, "fade_in_ms", json!(0));
                fill_default(cue_object, "fade_out_ms", json!(0));
                normalize_float_field(cue_object, "gain_db", 0.0);
                normalize_role_field(cue_object);
                normalize_reference_id_field(cue_object, "sound_id");
            }
        }
    }
    // Inside MixInput absent and explicit defaults both become 0.0 / false.
    if object
        .get("source_gain_db")
        .and_then(Value::as_f64)
        .is_some_and(|value| value == 0.0)
    {
        object.remove("source_gain_db");
    }
    if object.get("source_gain_db").is_some() {
        normalize_float_field(&mut object, "source_gain_db", 0.0);
        if object
            .get("source_gain_db")
            .and_then(Value::as_f64)
            .is_some_and(|value| value == 0.0)
        {
            object.remove("source_gain_db");
        }
    }
    if object.get("duck_music").and_then(Value::as_bool) == Some(false) {
        object.remove("duck_music");
    }
    Value::Object(object)
}

fn normalize_segment_cut(value: Value) -> Value {
    let Some(mut object) = value.as_object().cloned() else {
        return value;
    };
    if object.get("asset_id").is_some_and(Value::is_null) {
        object.remove("asset_id");
    }
    normalize_reference_id_field(&mut object, "asset_id");
    fill_default(&mut object, "pad_frames", json!(3));
    if object.get("punch_in").and_then(Value::as_bool) == Some(false) {
        object.remove("punch_in");
    }
    Value::Object(object)
}

fn normalize_trim_silences(value: Value, has_current_timeline: bool) -> Value {
    let Some(mut object) = value.as_object().cloned() else {
        return value;
    };
    if object.get("asset_id").is_some_and(Value::is_null) {
        object.remove("asset_id");
    }
    normalize_reference_id_field(&mut object, "asset_id");
    if has_current_timeline {
        // expand_high_level_ops analyzes the current revision's original audio
        // whenever a current timeline exists; asset_id is ignored in that branch.
        object.remove("asset_id");
    }
    fill_default(&mut object, "min_quiet_ms", json!(450));
    fill_default(&mut object, "pad_ms", json!(80));
    Value::Object(object)
}

fn normalize_auto_captions(value: Value) -> Value {
    let Some(mut object) = value.as_object().cloned() else {
        return value;
    };
    fill_default(&mut object, "mode", json!("merge"));
    fill_default(&mut object, "max_chars", json!(18));
    fill_default(&mut object, "style", json!("subtitle"));
    fill_default(&mut object, "position", json!("bottom"));
    fill_default(&mut object, "color", json!("white"));
    if object.get("size").is_some_and(Value::is_null) {
        object.remove("size");
    }
    if object
        .get("highlight_keywords")
        .is_some_and(|value| value.is_null() || value.as_array().is_some_and(Vec::is_empty))
    {
        object.remove("highlight_keywords");
    }
    if let Some(highlight) = object.get("size")
        && highlight.as_u64() == Some(100)
    {
        object.remove("size");
    }
    Value::Object(object)
}

fn canonical_edit_content(input: &Value, project_id: Uuid, parent: Option<Uuid>) -> Value {
    let source = input.as_object().expect("validated input object");
    let mut payload = Map::new();
    for (key, value) in source {
        if matches!(
            key.as_str(),
            "project_id" | "request_id" | "expected_revision" | "proof" | "compact"
        ) {
            continue;
        }
        let normalized = match key.as_str() {
            "operations" => match value {
                Value::Array(items) => {
                    Value::Array(items.iter().cloned().map(normalize_operation).collect())
                }
                other => other.clone(),
            },
            "caption_ops" => match value {
                Value::Array(items) => {
                    Value::Array(items.iter().cloned().map(normalize_caption_op).collect())
                }
                other => other.clone(),
            },
            "overlay_ops" => match value {
                Value::Array(items) => {
                    Value::Array(items.iter().cloned().map(normalize_overlay_op).collect())
                }
                other => other.clone(),
            },
            "cue_ops" => match value {
                Value::Array(items) => {
                    Value::Array(items.iter().cloned().map(normalize_cue_op).collect())
                }
                other => other.clone(),
            },
            "overlays" => match value {
                Value::Array(items) => {
                    Value::Array(items.iter().cloned().map(normalize_overlay_input).collect())
                }
                other => other.clone(),
            },
            "captions" => match value {
                Value::Array(items) => {
                    Value::Array(items.iter().cloned().map(normalize_caption_input).collect())
                }
                other => other.clone(),
            },
            "mix" => normalize_mix(value.clone()),
            "keep_segments" | "cut_segments" => normalize_segment_cut(value.clone()),
            "trim_silences" => normalize_trim_silences(value.clone(), parent.is_some()),
            "auto_captions" => normalize_auto_captions(value.clone()),
            "source_gain_db" => {
                if let Some(number) = value.as_f64() {
                    json!(number)
                } else {
                    value.clone()
                }
            }
            _ => value.clone(),
        };
        // Absent/null/empty collection defaults are equivalent for these fields.
        if matches!(
            key.as_str(),
            "operations" | "caption_ops" | "overlay_ops" | "cue_ops"
        ) {
            if normalized.is_null()
                || normalized.as_array().is_some_and(Vec::is_empty)
            {
                continue;
            }
        }
        // Every optional field treats JSON null as omitted. Non-null empty
        // arrays (notably captions/overlays) remain distinct because they have
        // clear semantics.
        if normalized.is_null() {
            continue;
        }
        payload.insert(key.clone(), normalized);
    }

    // Top-level source_gain_db / duck_music are applied after MixInput::into_mix
    // and override the corresponding mix fields. Remove those overridden fields
    // from canonical content; the rest of mix (cues etc.) still matters, and a
    // present-but-default mix remains distinct from an omitted mix.
    let override_gain = payload.contains_key("source_gain_db");
    let override_duck = payload.contains_key("duck_music");
    if override_gain || override_duck {
        if let Some(Value::Object(mix)) = payload.get_mut("mix") {
            if override_gain {
                mix.remove("source_gain_db");
            }
            if override_duck {
                mix.remove("duck_music");
            }
        }
    }

    json!({
        "operation": "apply_edit",
        "project_id": project_id,
        "expected_revision": parent,
        "payload": Value::Object(payload),
    })
}

// ---------------------------------------------------------------------------
// Main transaction
// ---------------------------------------------------------------------------

fn protection_to_edit_error(
    error: crate::application::speech::protection::ProtectionError,
) -> EditApplicationError {
    use crate::application::speech::protection::ProtectionErrorCode;
    let code = match error.code {
        ProtectionErrorCode::StoreLocked => "workspace_busy",
        ProtectionErrorCode::ProjectMismatch => "project_mismatch",
        ProtectionErrorCode::RevisionNotFound => "revision_not_found",
        ProtectionErrorCode::StaleRevision => "parent_conflict",
        ProtectionErrorCode::RequestConflict => "request_conflict",
        ProtectionErrorCode::InvalidRequest => "invalid_request",
        ProtectionErrorCode::Storage => "storage",
        ProtectionErrorCode::LockedRegion
        | ProtectionErrorCode::AlreadyLocked
        | ProtectionErrorCode::NotLocked
        | ProtectionErrorCode::CorruptProtection
        | ProtectionErrorCode::ProtectionInconsistent
        | ProtectionErrorCode::UnrepairableProtection => "invalid_edit",
    };
    let reason = error
        .context
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or(error.code.as_str())
        .to_owned();
    let object = error.context.get("object").cloned().unwrap_or(Value::Null);
    let repairable = error
        .context
        .get("repairable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let protection_kind = if reason.starts_with("manual_caption_") {
        "manual_caption"
    } else {
        match error.code {
            ProtectionErrorCode::LockedRegion
            | ProtectionErrorCode::AlreadyLocked
            | ProtectionErrorCode::NotLocked => "locked_region",
            ProtectionErrorCode::CorruptProtection => "record_corrupt",
            ProtectionErrorCode::ProtectionInconsistent => "record_inconsistent",
            ProtectionErrorCode::UnrepairableProtection => "record_unrepairable",
            ProtectionErrorCode::StoreLocked => "store_busy",
            _ => "protection_error",
        }
    };
    let repair_action = match error.code {
        ProtectionErrorCode::CorruptProtection => {
            if repairable {
                "post_protections_repair"
            } else {
                "manual_repair_required"
            }
        }
        ProtectionErrorCode::ProtectionInconsistent => {
            if repairable {
                "post_protections_repair"
            } else {
                "manual_repair_required"
            }
        }
        ProtectionErrorCode::UnrepairableProtection => "manual_repair_required",
        ProtectionErrorCode::StoreLocked => "retry_later",
        ProtectionErrorCode::LockedRegion
        | ProtectionErrorCode::AlreadyLocked
        | ProtectionErrorCode::NotLocked => {
            if reason.starts_with("manual_caption_") {
                "manual_caption_protected"
            } else {
                "unlock_or_edit_outside_protection"
            }
        }
        _ => "none",
    };
    let lock_id = object
        .get("lock_id")
        .or_else(|| error.context.get("lock_id"))
        .and_then(Value::as_str)
        .and_then(|raw| Uuid::parse_str(raw.trim()).ok())
        .map(|id| id.to_string());
    let source = error
        .context
        .get("source")
        .and_then(Value::as_str)
        .filter(|source| matches!(*source, "main" | "backup" | "main_and_backup"))
        .map(str::to_owned);
    let schema_version = error
        .context
        .get("schema_version")
        .filter(|value| {
            value.is_i64()
                || value.is_u64()
                || value.is_boolean()
                || value.is_null()
                || value
                    .as_str()
                    .is_some_and(|text| text.len() <= 128)
        })
        .cloned();
    let expected_schema_version = error
        .context
        .get("expected_schema_version")
        .filter(|value| value.is_i64() || value.is_u64())
        .cloned();
    let future_format = error
        .context
        .get("future_format")
        .and_then(Value::as_bool);
    let unmigratable = error
        .context
        .get("unmigratable")
        .and_then(Value::as_bool);
    let details = json!({
        "reason": reason,
        "protection_code": error.code.as_str(),
        "protection_kind": protection_kind,
        "protection_path": error.path,
        "lock_id": lock_id,
        "repairable": repairable,
        "repair_action": repair_action,
        "source": source,
        "schema_version": schema_version,
        "expected_schema_version": expected_schema_version,
        "future_format": future_format,
        "unmigratable": unmigratable,
        "object": object,
        "protection": error.context,
        "retryable": error.retryable,
    });
    let mut mapped = EditApplicationError::new(code, error.message).details(details);
    if error.retryable {
        mapped = mapped.retryable(true);
    }
    mapped
}

fn map_commit_error(error: CommitError) -> EditApplicationError {
    match error {
        CommitError::InvalidRequest(message) => {
            EditApplicationError::new("invalid_request", format!("提交请求无效：{message}"))
                .details(json!({"reason": "commit_request_invalid"}))
        }
        CommitError::ParentConflict { expected, current } => EditApplicationError::new(
            "parent_conflict",
            "版本已变化：请求的父版本不是项目当前版本",
        )
        .details(json!({
            "reason": "parent_conflict",
            "expected_parent": expected,
            "current_parent": current,
        })),
        CommitError::RequestConflict { request_id } => EditApplicationError::new(
            "request_conflict",
            format!("request_id「{request_id}」已用于不同的请求内容或父版本"),
        )
        .details(json!({
            "reason": "request_id_reused_with_different_content",
            "request_id": request_id,
        })),
        CommitError::WriterBusy => EditApplicationError::new(
            "workspace_busy",
            "当前项目的写入锁正被其他写入占用",
        )
        .retryable(true)
        .details(json!({"reason": "writer_busy"})),
        CommitError::CorruptLedger(message) => EditApplicationError::new(
            "corrupt_ledger",
            format!("提交去重记录损坏：{message}"),
        )
        .details(json!({"reason": "corrupt_commit_state", "retryable": false})),
        CommitError::Protection(error) => protection_to_edit_error(error),
        CommitError::Storage(error) => {
            EditApplicationError::new("storage", format!("提交版本失败：{error:#}"))
                .details(json!({"reason": "commit_storage_error", "retryable": false}))
        }
    }
}

async fn preview_credential_state(
    workspace: &Workspace,
    revision_id: Uuid,
) -> Result<(PreviewState, Option<PreviewError>), EditApplicationError> {
    let status = workspace
        .preview_status(revision_id)
        .await
        .map_err(|error| EditApplicationError::new("storage", format!("读取预览状态失败：{error:#}")))?;
    Ok((status.state, status.error))
}

fn edit_outcome_from_project(
    project: Project,
    revision_id: Uuid,
    credential: EditCommitCredential,
    proof_mode: ProofMode,
    compact: bool,
    proof_jpeg: Option<Vec<u8>>,
) -> Result<EditApplicationOutcome, EditApplicationError> {
    let revision = project
        .revisions
        .iter()
        .find(|revision| revision.id == revision_id)
        .cloned()
        .ok_or_else(|| {
            EditApplicationError::new(
                "storage",
                format!("版本 {revision_id} 已提交但无法在项目清单中读回"),
            )
            .with_commit(credential.clone())
        })?;
    let previous = revision
        .parent
        .and_then(|parent| project.revisions.iter().find(|item| item.id == parent).cloned());
    let view = render_edit_result(&project, previous.as_ref(), &revision, proof_mode, compact);
    let content = match view.content {
        EditResultContent::CompactText(text) => EditApplicationContent::CompactText(text),
        EditResultContent::Json(value) => EditApplicationContent::Json(value),
    };
    Ok(EditApplicationOutcome {
        commit: credential,
        project,
        revision,
        summary: view.summary,
        content,
        proof_frames: view.proof_frames,
        warnings: view.warnings,
        proof_jpeg,
    })
}

struct PreparedPreview {
    dir: tempfile::TempDir,
    destination_existed: bool,
}

fn prepare_preview_dir(staged: &Path, destination: &Path) -> anyhow::Result<PreparedPreview> {
    let parent = destination.parent().context("预览目录缺少父目录")?;
    fs::create_dir_all(parent).context("无法创建版本目录")?;
    let destination_existed = destination.exists();
    if destination_existed {
        anyhow::ensure!(destination.is_dir(), "预览安装目标不是目录");
    }
    let dir = tempfile::Builder::new()
        .prefix(".preview-install-")
        .tempdir_in(parent)?;
    if destination_existed {
        copy_tree(destination, dir.path())?;
    }
    for entry in fs::read_dir(staged)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let target = dir.path().join(entry.file_name());
        if file_type.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if file_type.is_file() {
            if target.exists() {
                let metadata = fs::symlink_metadata(&target)?;
                anyhow::ensure!(
                    metadata.file_type().is_file(),
                    "预览安装目标不是普通文件：{}",
                    entry.file_name().to_string_lossy()
                );
                fs::remove_file(&target)?;
            }
            copy_file_synced(&entry.path(), &target)?;
        }
    }
    if let Ok(directory) = fs::File::open(dir.path()) {
        let _ = directory.sync_all();
    }
    Ok(PreparedPreview {
        dir,
        destination_existed,
    })
}

fn copy_tree(source: &Path, target: &Path) -> anyhow::Result<()> {
    if !target.exists() {
        fs::create_dir(target)?;
    }
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let destination = target.join(entry.file_name());
        if file_type.is_dir() {
            copy_tree(&entry.path(), &destination)?;
        } else if file_type.is_file() {
            copy_file_synced(&entry.path(), &destination)?;
        } else {
            anyhow::bail!(
                "预览目录包含不支持的文件类型：{}",
                entry.file_name().to_string_lossy()
            );
        }
    }
    Ok(())
}

fn copy_file_synced(source: &Path, target: &Path) -> anyhow::Result<()> {
    let mut input = fs::File::open(source)?;
    let mut output = fs::File::create(target)?;
    io::copy(&mut input, &mut output)?;
    output.sync_all()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn install_playable_preview(
    workspace: &Workspace,
    revision_id: Uuid,
    staged: tempfile::TempDir,
    elapsed_ms: Option<u64>,
) -> anyhow::Result<()> {
    let destination = workspace.revision_dir(revision_id);
    let prepared = prepare_preview_dir(staged.path(), &destination)?;
    let PreparedPreview {
        dir: prepared_dir,
        destination_existed,
    } = prepared;
    let mut installed = false;
    let mut backup: Option<PathBuf> = None;
    let result = workspace
        .update(|project| {
            project.revision(revision_id)?;
            anyhow::ensure!(
                destination.exists() == destination_existed,
                "预览目录在安装期间发生变化"
            );
            if destination_existed {
                let backup_path = destination
                    .parent()
                    .context("预览目录缺少父目录")?
                    .join(format!(".preview-backup-{}", Uuid::new_v4()));
                fs::rename(&destination, &backup_path).context("无法备份旧预览目录")?;
                if let Err(error) = fs::rename(prepared_dir.path(), &destination) {
                    let _ = fs::rename(&backup_path, &destination);
                    return Err(error).context("无法安装新预览目录");
                }
                backup = Some(backup_path);
            } else {
                fs::rename(prepared_dir.path(), &destination).context("无法安装预览目录")?;
            }
            installed = true;
            project.set_preview_status(revision_id, PreviewStatus::playable())?;
            if let Some(elapsed) = elapsed_ms {
                let _ = project.set_preview_elapsed_ms(revision_id, elapsed);
            }
            Ok(())
        })
        .await;
    match result {
        Ok(()) => {
            let _ = prepared_dir.keep();
            if let Some(backup) = backup {
                let _ = fs::remove_dir_all(backup);
            }
            Ok(())
        }
        Err(error) => {
            if installed {
                let _ = fs::remove_dir_all(&destination);
                if let Some(backup) = backup {
                    let _ = fs::rename(&backup, &destination);
                }
            }
            Err(error)
        }
    }
}

/// Render and install a preview bound only to an already-committed revision.
/// Never appends a revision or calls `Workspace::publish`.
async fn render_committed_preview(
    workspace: &Workspace,
    engines: &Engines,
    parent_project: &Project,
    revision: &Revision,
) -> Result<u64, PreviewError> {
    let revision_id = revision.id;
    workspace
        .update(|project| project.set_preview_status(revision_id, PreviewStatus::pending()))
        .await
        .map_err(|error| {
            PreviewError::new(
                "preview_state_failed",
                format!("无法记录预览排队状态：{error:#}"),
            )
        })?;
    workspace
        .update(|project| project.set_preview_status(revision_id, PreviewStatus::generating()))
        .await
        .map_err(|error| {
            PreviewError::new(
                "preview_state_failed",
                format!("无法记录预览生成状态：{error:#}"),
            )
        })?;
    let started = Instant::now();
    let staged = crate::render::stage(engines, workspace, parent_project, revision)
        .await
        .map_err(|error| {
            PreviewError::new(
                "preview_render_failed",
                format!("未能生成试看：{error:#}"),
            )
        })?;
    let elapsed_ms =
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    install_playable_preview(workspace, revision_id, staged, Some(elapsed_ms))
        .await
        .map_err(|error| {
            PreviewError::new(
                "preview_install_failed",
                format!("无法安装预览：{error:#}"),
            )
        })?;
    Ok(elapsed_ms)
}

#[derive(Clone, PartialEq)]
struct EditDependencies {
    project_id: Uuid,
    rate: Option<crate::time::Rate>,
    assets: Value,
    sounds: Value,
    artwork: Value,
    revisions: Value,
}

fn capture_dependencies(project: &Project) -> anyhow::Result<EditDependencies> {
    Ok(EditDependencies {
        project_id: project.id,
        rate: project.rate,
        assets: serde_json::to_value(&project.assets)?,
        sounds: serde_json::to_value(&project.sounds)?,
        artwork: serde_json::to_value(&project.artwork)?,
        revisions: serde_json::to_value(&project.revisions)?,
    })
}

fn validate_revision_references(
    project: &Project,
    revision: &Revision,
) -> anyhow::Result<()> {
    for clip in &revision.clips {
        project.asset(clip.asset_id)?;
    }
    for overlay in &revision.overlays {
        match &overlay.source {
            project::OverlaySource::Asset { id, .. } => {
                project.asset(*id)?;
            }
            project::OverlaySource::Image { id } => {
                anyhow::ensure!(
                    project.artwork.iter().any(|item| item.id == *id),
                    "找不到叠画图片素材"
                );
            }
        }
    }
    for cue in &revision.mix.cues {
        project.sound(cue.sound_id)?;
    }
    Ok(())
}

/// Strict application-layer ordinary edit with fixed parent identity,
/// request_id replay, single T07 commit and separated preview state.
///
/// This is the function B03's external `project_task(action="apply_edit")`
/// should call. It never acquires `Workspace::acquire()` itself; callers must
/// not hold the writer lock across this await.
pub async fn submit_edit(
    workspace: &Workspace,
    engines: &Engines,
    provider: &Provider,
    input: &Value,
) -> Result<EditApplicationOutcome, EditApplicationError> {
    submit_edit_with_options(workspace, engines, provider, input, EditExecutionOptions::default())
        .await
}

pub async fn submit_edit_with_options(
    workspace: &Workspace,
    engines: &Engines,
    provider: &Provider,
    input: &Value,
    options: EditExecutionOptions,
) -> Result<EditApplicationOutcome, EditApplicationError> {
    // Immutable snapshot for request parsing/resolution only; no lock is held
    // beyond this clone.
    let parse_snapshot = workspace.snapshot().await;
    let parsed = parse_edit_request(input, &parse_snapshot)?;

    let business_request_id = parsed.request_id.clone();
    let ledger_request_id = business_request_id
        .clone()
        .unwrap_or_else(|| format!("internal-edit-{}", Uuid::new_v4()));
    let commit_request = CommitRequest::new(
        ledger_request_id,
        parsed.parent,
        parsed.canonical_content.clone(),
    );

    // Step 1: same-ID preflight before any transcription/planning. Replays are
    // answered from the shared T07 ledger without taking the workspace writer
    // lock; preflight persists only best-effort ledger repairs under the
    // directory lock. New requests still go through commit_revision below.
    match session::preflight_commit(workspace, &commit_request)
        .await
        .map_err(map_commit_error)?
    {
        CommitPrecheck::Replayed(outcome) => {
            let project = workspace.snapshot().await;
            let mut credential = EditCommitCredential::new(
                business_request_id,
                outcome,
                PreviewState::Saved,
                None,
            );
            match preview_credential_state(workspace, outcome.revision_id).await {
                Ok((state, error)) => {
                    credential.preview_state = state;
                    credential.preview_error = error;
                }
                Err(error) => return Err(error.with_commit(credential)),
            }
            return edit_outcome_from_project(
                project,
                outcome.revision_id,
                credential,
                parsed.proof_mode,
                parsed.compact,
                None,
            );
        }
        CommitPrecheck::New => {}
    }

    // Step 2: preparation against an immutable snapshot. No writer/state lock
    // is held across async transcription, audio analysis or rendering.
    let snapshot = workspace.snapshot().await;
    if snapshot.id != parse_snapshot.id {
        return Err(EditApplicationError::new(
            "project_mismatch",
            "项目身份在请求处理期间发生变化",
        ));
    }
    if snapshot.current != parsed.parent {
        // A concurrent commit may advance the cursor between preflight and
        // taking the preparation snapshot. Report an explainable conflict
        // instead of letting plan_base turn it into invalid_edit.
        return Err(EditApplicationError::new(
            "parent_conflict",
            "版本已变化：请求的父版本不是项目当前版本",
        )
        .details(json!({
            "reason": "parent_conflict",
            "expected_parent": parsed.parent,
            "current_parent": snapshot.current,
        })));
    }
    let mut payload = parsed.payload;
    expand_high_level_ops(engines, provider, workspace, &snapshot, &mut payload)
        .await
        .map_err(|error| invalid_edit(error.to_string()))?;
    let auto_captions = payload.auto_captions.take();
    let proof_mode = payload.proof;
    let compact = payload.compact;
    let expected_parent = parsed.parent;
    let turn = Turn::new(
        format!(
            "外部剪辑 {}",
            business_request_id
                .as_deref()
                .unwrap_or("(无请求号)")
        ),
        None,
        Some("apply-edit".into()),
    );
    let edit = payload.into_edit();
    let mut revision = project::plan_base(&snapshot, &turn, edit, auto_captions.is_some())
        .map_err(|error| invalid_edit(error.to_string()))?;
    if let Some(spec) = auto_captions.as_ref() {
        let transcripts =
            preload_transcripts_for_revision(engines, provider, workspace, &snapshot, &revision)
                .await
                .map_err(|error| invalid_edit(error.to_string()))?;
        apply_generated_captions(&snapshot, &mut revision, &transcripts, spec)
            .map_err(|error| invalid_edit(error.to_string()))?;
    }
    let dependencies = capture_dependencies(&snapshot)
        .map_err(|error| EditApplicationError::new("storage", format!("无法记录计划依赖：{error:#}")))?;
    let planned_revision = revision.clone();

    // Step 3: exactly one T07 commit. The synchronous build closure re-checks
    // parent/assets/sounds/artwork/rate/revisions/references against the
    // disk-authoritative project while T07 holds the directory and writer locks.
    let build_error_slot: Arc<StdMutex<Option<EditApplicationError>>> =
        Arc::new(StdMutex::new(None));
    let slot = build_error_slot.clone();
    let dependencies_for_build = dependencies.clone();
    let parent_for_build = expected_parent;
    let commit_started = Instant::now();
    let commit_outcome = session::commit_revision(
        workspace,
        CommitRequest::new(
            commit_request.request_id.clone(),
            commit_request.expected_parent,
            commit_request.content.clone(),
        ),
        move |disk_project| {
            if disk_project.id != dependencies_for_build.project_id {
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(
                        EditApplicationError::new("project_mismatch", "项目身份不一致")
                            .details(json!({"reason": "project_changed_before_commit"})),
                    );
                }
                return Err(anyhow::anyhow!("项目身份不一致"));
            }
            if disk_project.current != parent_for_build {
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(
                        EditApplicationError::new(
                            "parent_conflict",
                            "版本已变化：提交时父版本不是项目当前版本",
                        )
                        .details(json!({"reason": "parent_changed_before_commit"})),
                    );
                }
                return Err(anyhow::anyhow!("父版本已变化"));
            }
            match capture_dependencies(disk_project) {
                Ok(current) if current == dependencies_for_build => {}
                Ok(_) => {
                    if let Ok(mut guard) = slot.lock() {
                        *guard = Some(
                            EditApplicationError::new(
                                "edit_dependency_changed",
                                "项目素材、声音、画幅或时间线依赖在准备期间发生变化，请重试",
                            )
                            .details(json!({"reason": "plan_dependencies_changed"})),
                        );
                    }
                    return Err(anyhow::anyhow!("计划依赖已变化"));
                }
                Err(error) => {
                    if let Ok(mut guard) = slot.lock() {
                        *guard = Some(EditApplicationError::new(
                            "storage",
                            format!("无法校验计划依赖：{error:#}"),
                        ));
                    }
                    return Err(error);
                }
            }
            if let Err(error) = validate_revision_references(disk_project, &planned_revision) {
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(invalid_edit(format!(
                        "提交前再次校验素材失败：{error:#}"
                    )));
                }
                return Err(error);
            }
            if planned_revision.parent != parent_for_build {
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(invalid_edit("规划版本父级与请求父版本不一致"));
                }
                return Err(anyhow::anyhow!("规划版本父级不一致"));
            }
            if planned_revision.number != disk_project.revisions.len() + 1 {
                if let Ok(mut guard) = slot.lock() {
                    *guard = Some(invalid_edit("规划版本编号与项目版本数不一致"));
                }
                return Err(anyhow::anyhow!("规划版本编号不一致"));
            }
            Ok(planned_revision.clone())
        },
    )
    .await
    .map_err(|error| {
        if let Ok(guard) = build_error_slot.lock()
            && let Some(structured) = guard.clone()
        {
            return structured;
        }
        map_commit_error(error)
    })?;
    let commit_elapsed_ms = u64::try_from(commit_started.elapsed().as_millis()).unwrap_or(u64::MAX);

    // Step 4: commit is durable. Record commit timing (best-effort) and only
    // then generate/install preview bound to this revision UUID. A replay
    // that raced us must not render or extract proofs.
    let mut project_after = workspace.snapshot().await;
    if !project_after
        .revisions
        .iter()
        .any(|revision| revision.id == commit_outcome.revision_id)
    {
        project_after = workspace.snapshot().await;
    }
    if !commit_outcome.replayed {
        let revision_id = commit_outcome.revision_id;
        let _ = workspace
            .update(|project| project.set_commit_elapsed_ms(revision_id, commit_elapsed_ms))
            .await;
    }

    let mut credential = EditCommitCredential::new(
        business_request_id,
        commit_outcome,
        PreviewState::Saved,
        None,
    );
    match preview_credential_state(workspace, commit_outcome.revision_id).await {
        Ok((state, error)) => {
            credential.preview_state = state;
            credential.preview_error = error;
        }
        Err(error) => return Err(error.with_commit(credential)),
    }

    if commit_outcome.replayed {
        let project_after = if project_after
            .revisions
            .iter()
            .any(|revision| revision.id == commit_outcome.revision_id)
        {
            project_after
        } else {
            workspace.snapshot().await
        };
        return edit_outcome_from_project(
            project_after,
            commit_outcome.revision_id,
            credential,
            proof_mode,
            compact,
            None,
        );
    }

    // Locate the committed revision and its parent for preview rendering.
    let committed_revision = project_after
        .revisions
        .iter()
        .find(|revision| revision.id == commit_outcome.revision_id)
        .cloned()
        .ok_or_else(|| {
            EditApplicationError::new(
                "storage",
                format!(
                    "版本 {} 已提交但无法在项目清单中读回",
                    commit_outcome.revision_id
                ),
            )
            .with_commit(credential.clone())
        })?;
    let preview_parent_project = snapshot;

    let mut proof_jpeg = None;
    if options.render_preview {
        match render_committed_preview(
            workspace,
            engines,
            &preview_parent_project,
            &committed_revision,
        )
        .await
        {
            Ok(_) => {
                match preview_credential_state(workspace, commit_outcome.revision_id).await {
                    Ok((state, error)) => {
                        credential.preview_state = state;
                        credential.preview_error = error;
                    }
                    Err(error) => return Err(error.with_commit(credential)),
                }
                let view = render_edit_result(
                    &project_after,
                    committed_revision
                        .parent
                        .and_then(|parent| {
                            project_after
                                .revisions
                                .iter()
                                .find(|revision| revision.id == parent)
                        }),
                    &committed_revision,
                    proof_mode,
                    compact,
                );
                if !view.proof_frames.is_empty() {
                    let movie = workspace
                        .revision_dir(commit_outcome.revision_id)
                        .join("preview.mp4");
                    let tile_px = if compact { 240 } else { 320 };
                    if let Ok(strip) = media::storyboard_sized(
                        engines,
                        &movie,
                        &workspace.dir,
                        &view.proof_frames,
                        committed_revision.rate,
                        view.proof_frames.len().min(4),
                        tile_px,
                    )
                    .await
                    {
                        proof_jpeg = Some(strip);
                    }
                }
            }
            Err(preview_error) => {
                let _ = workspace
                    .update(|project| {
                        project.mark_preview_failed(
                            commit_outcome.revision_id,
                            preview_error.clone(),
                        )
                    })
                    .await;
                credential.preview_state = PreviewState::Failed;
                credential.preview_error = Some(preview_error.clone());
                return Err(EditApplicationError::new(
                    "preview_failed",
                    format!(
                        "版本 {} 已提交，但预览生成失败：{}",
                        commit_outcome.revision_id, preview_error.message
                    ),
                )
                .retryable(true)
                .details(json!({
                    "committed": true,
                    "revision_id": commit_outcome.revision_id,
                    "revision_number": commit_outcome.revision_number,
                    "request_id": credential.request_id,
                    "preview_error": preview_error,
                }))
                .with_commit(credential));
            }
        }
    } else {
        match preview_credential_state(workspace, commit_outcome.revision_id).await {
            Ok((state, error)) => {
                credential.preview_state = state;
                credential.preview_error = error;
            }
            Err(error) => return Err(error.with_commit(credential)),
        }
    }

    project_after = workspace.snapshot().await;
    edit_outcome_from_project(
        project_after,
        commit_outcome.revision_id,
        credential,
        proof_mode,
        compact,
        proof_jpeg,
    )
}

/// Query a durable ordinary-edit commit by business `request_id` without
/// preparing or rendering anything. Returns the credential with the current
/// preview state, or `None` if no committed record exists.
pub async fn lookup_edit_commit(
    workspace: &Workspace,
    request_id: &str,
) -> Result<Option<EditCommitCredential>, EditApplicationError> {
    let record = session::lookup_commit(workspace, request_id)
        .await
        .map_err(map_commit_error)?;
    let Some(record) = record else {
        return Ok(None);
    };
    let project = workspace.snapshot().await;
    if project
        .revisions
        .iter()
        .all(|revision| revision.id != record.revision_id)
    {
        return Err(EditApplicationError::new(
            "corrupt_ledger",
            format!("提交记录指向不存在的版本 {}", record.revision_id),
        ));
    }
    let (preview_state, preview_error) =
        preview_credential_state(workspace, record.revision_id).await?;
    Ok(Some(EditCommitCredential::new(
        Some(record.request_id),
        CommitOutcome {
            revision_id: record.revision_id,
            revision_number: record.revision_number,
            replayed: true,
        },
        preview_state,
        preview_error,
    )))
}
