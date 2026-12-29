//! Real preview generation worker for committed revisions.
//!
//! The worker accepts only an already committed `revision_id` plus an
//! `Arc<Workspace>`. It never creates revisions and never calls
//! `save_revision_only` or `Workspace::publish`; it uses the existing
//! `PreviewTaskCoordinator` (`submit`/`retry`/`run_task`) and
//! `render::stage` to install only preview media for that revision.
//!
//! Ownership: a revision-scoped lease file (`.preview-leases/<revision>.lock`)
//! is held while a worker owns a generation. A task left `Pending`/`Generating`
//! can be reclaimed only while that lease is free, which is positive evidence
//! that no live worker owns it. If another live worker holds the lease, this
//! worker never starts a duplicate generation or steals the active task.
//!
//! Production callers (B03/C05) must enter through this worker or its free
//! functions. The low-level `PreviewTaskCoordinator` methods remain public for
//! explicit tests/recovery (including the historic manual-fail recovery flow)
//! and do not acquire a revision lease themselves; mixing direct coordinator
//! starts with worker recovery is outside the ownership guarantee.

use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    future::Future,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    audio,
    media::Engines,
    preview_tasks::{
        PreviewTask, PreviewTaskCoordinator, PreviewTaskHandle, PreviewTaskOutcome,
        PreviewTaskState, SystemClock, TaskClock, is_regular_file,
        preview_swap_artifacts_exist, reconcile_preview_storage,
    },
    project::{PreviewError, PreviewState, Project, Revision},
    render,
    store::Workspace,
};

pub const PREVIEW_ABANDONED_CODE: &str = "preview_worker_terminated";
pub const PREVIEW_CANCELLED_CODE: &str = "preview_cancelled";
pub const PREVIEW_RENDER_FAILED_CODE: &str = "render_failed";

const LEASE_DIR: &str = ".preview-leases";
const LEASE_WAIT: Duration = Duration::from_millis(200);

static IN_PROCESS_LEASES: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewRunOutcome {
    Generated,
    Retried,
    Cached,
    Active,
    Failed,
    Cancelled,
    Observed,
}

/// Result of a worker operation or a read-only state inspection.
///
/// `state` is one of the five persisted lifecycle states
/// (`saved`/`pending`/`generating`/`playable`/`failed`). `video_path` and
/// `size_bytes` are present only when the state is actually playable and the
/// file exists; `preview_elapsed_ms` and `commit_elapsed_ms` are separate
/// measured timings keyed by the immutable `revision_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewReport {
    pub revision_id: Uuid,
    pub revision_number: usize,
    pub state: PreviewState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<PreviewError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    pub outcome: PreviewRunOutcome,
}

impl PreviewReport {
    pub fn is_playable(&self) -> bool {
        self.state == PreviewState::Playable
            && self.error.is_none()
            && self.video_path.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GenerationMode {
    Generate,
    Retry,
}

/// Owns a revision-scoped preview generation lease.
struct RevisionLease {
    key: PathBuf,
    _file: File,
}

impl RevisionLease {
    fn try_acquire(workspace: &Workspace, revision_id: Uuid) -> anyhow::Result<Option<Self>> {
        let directory = workspace.dir.join(LEASE_DIR);
        fs::create_dir_all(&directory).context("无法创建预览任务租约目录")?;
        let path = directory.join(format!("{revision_id}.lock"));
        let inserted = {
            let mut held = IN_PROCESS_LEASES
                .get_or_init(|| Mutex::new(HashSet::new()))
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            held.insert(path.clone())
        };
        if !inserted {
            return Ok(None);
        }
        let mut file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) => {
                remove_in_process_lease(&path);
                return Err(error).context("无法打开预览任务租约文件");
            }
        };
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                remove_in_process_lease(&path);
                return Ok(None);
            }
            Err(error) => {
                remove_in_process_lease(&path);
                anyhow::bail!("无法锁定预览任务租约文件：{error}");
            }
        }
        // Best-effort diagnostics for the current owner; the OS lock is authoritative.
        let metadata = serde_json::json!({
            "revision_id": revision_id.to_string(),
            "pid": std::process::id(),
            "acquired_at_ms": SystemClock.now_ms(),
        });
        let _ = file.set_len(0);
        let _ = file.write_all(metadata.to_string().as_bytes());
        let _ = file.flush();
        Ok(Some(Self { key: path, _file: file }))
    }
}

impl Drop for RevisionLease {
    fn drop(&mut self) {
        remove_in_process_lease(&self.key);
        // Dropping `_file` releases the OS file lock; a crashed process has its
        // lock released by the operating system as well.
    }
}

fn remove_in_process_lease(key: &Path) {
    let mut held = IN_PROCESS_LEASES
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    held.remove(key);
}

#[derive(Clone)]
pub struct PreviewWorker {
    workspace: Arc<Workspace>,
    clock: Arc<dyn TaskClock>,
}

impl PreviewWorker {
    pub fn new(workspace: Arc<Workspace>) -> Self {
        Self::with_clock(workspace, Arc::new(SystemClock))
    }

    pub fn with_clock(workspace: Arc<Workspace>, clock: Arc<dyn TaskClock>) -> Self {
        Self { workspace, clock }
    }

    pub fn workspace(&self) -> &Arc<Workspace> {
        &self.workspace
    }

    fn coordinator(&self) -> PreviewTaskCoordinator {
        PreviewTaskCoordinator::with_clock(self.workspace.clone(), self.clock.clone())
    }

    /// Read-only status inspection for one committed revision.
    pub async fn inspect(&self, revision_id: Uuid) -> anyhow::Result<PreviewReport> {
        build_report(&self.workspace, revision_id, PreviewRunOutcome::Observed).await
    }

    /// First generation or cache hit for a committed revision.
    ///
    /// - `Playable` with an existing `preview.mp4` returns immediately as
    ///   `Cached` (no task, no FFmpeg, timings untouched).
    /// - `Saved` submits and runs a new generation.
    /// - A `Playable` task whose file disappeared is retried.
    /// - An existing active task with no live owner (free revision lease) is
    ///   reclaimed as `preview_worker_terminated` and retried; a live owner
    ///   blocks a duplicate and returns `Active`.
    /// - An explicit prior `Failed` attempt is reported as `Failed` without
    ///   auto-retrying; use [`PreviewWorker::retry`] for that.
    pub async fn generate(
        &self,
        engines: &Engines,
        revision_id: Uuid,
    ) -> anyhow::Result<PreviewReport> {
        self.generate_cancellable(engines, revision_id, CancellationToken::new()).await
    }

    pub async fn generate_cancellable(
        &self,
        engines: &Engines,
        revision_id: Uuid,
        cancel: CancellationToken,
    ) -> anyhow::Result<PreviewReport> {
        let workspace = self.workspace.clone();
        self.run_generation(
            revision_id,
            GenerationMode::Generate,
            cancel,
            move |_handle| {
                let workspace = workspace.clone();
                async move {
                    stage_revision(engines, &workspace, revision_id)
                        .await
                        .map_err(render_error)
                }
            },
        )
        .await
    }

    /// Explicit retry for a failed preview (or a playable record whose file
    /// disappeared). The revision UUID and count stay unchanged; only a new
    /// task generation is created.
    pub async fn retry(
        &self,
        engines: &Engines,
        revision_id: Uuid,
    ) -> anyhow::Result<PreviewReport> {
        self.retry_cancellable(engines, revision_id, CancellationToken::new()).await
    }

    pub async fn retry_cancellable(
        &self,
        engines: &Engines,
        revision_id: Uuid,
        cancel: CancellationToken,
    ) -> anyhow::Result<PreviewReport> {
        let workspace = self.workspace.clone();
        self.run_generation(
            revision_id,
            GenerationMode::Retry,
            cancel,
            move |_handle| {
                let workspace = workspace.clone();
                async move {
                    stage_revision(engines, &workspace, revision_id)
                        .await
                        .map_err(render_error)
                }
            },
        )
        .await
    }

    /// Generate with a caller-supplied local generator. Used by deterministic
    /// fault-injection tests and embedders that already produce a staged
    /// `preview.mp4`/`poster.jpg` directory.
    pub async fn generate_with_generator<F, Fut>(
        &self,
        revision_id: Uuid,
        cancel: CancellationToken,
        generator: F,
    ) -> anyhow::Result<PreviewReport>
    where
        F: FnOnce(PreviewTaskHandle) -> Fut,
        Fut: Future<Output = Result<tempfile::TempDir, PreviewError>>,
    {
        self.run_generation(revision_id, GenerationMode::Generate, cancel, generator).await
    }

    /// Retry with a caller-supplied local generator.
    pub async fn retry_with_generator<F, Fut>(
        &self,
        revision_id: Uuid,
        cancel: CancellationToken,
        generator: F,
    ) -> anyhow::Result<PreviewReport>
    where
        F: FnOnce(PreviewTaskHandle) -> Fut,
        Fut: Future<Output = Result<tempfile::TempDir, PreviewError>>,
    {
        self.run_generation(revision_id, GenerationMode::Retry, cancel, generator).await
    }

    /// Reconcile every `Pending`/`Generating` task whose revision lease is
    /// free (no live owner) into `Failed`/`preview_worker_terminated`.
    /// Revisions with a live lease are left untouched. No preview files,
    /// revisions, turns, or `current` are changed.
    pub async fn recover_abandoned(&self) -> anyhow::Result<Vec<PreviewTask>> {
        let snapshot = self.workspace.snapshot().await;
        let candidates: Vec<Uuid> = snapshot.revisions.iter().map(|rev| rev.id).collect();
        let known_revision_ids = candidates.clone();
        let mut recovered = Vec::new();
        for revision_id in candidates {
            let active = snapshot
                .preview_tasks
                .get(&revision_id)
                .is_some_and(|task| task.state.is_active());
            if !active
                && !preview_swap_artifacts_exist(
                    &self.workspace,
                    revision_id,
                    &known_revision_ids,
                )
            {
                continue;
            }
            // Wait briefly for CLOEXEC child-spawn leaks of the lock fd to
            // close; a truly live owner still holds the lease past this window.
            let deadline = Instant::now() + LEASE_WAIT;
            let lease = loop {
                if let Some(lease) = RevisionLease::try_acquire(&self.workspace, revision_id)? {
                    break Some(lease);
                }
                if Instant::now() >= deadline {
                    break None;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            };
            let Some(_lease) = lease else {
                continue;
            };
            // Restore/clean interrupted swap artifacts while holding the
            // revision lease, before settling the task record.
            if let Err(error) = reconcile_preview_storage(&self.workspace, revision_id).await {
                eprintln!("Cutline: 无法对账预览替换目录 {revision_id}: {error:#}");
            }
            let coordinator = self.coordinator();
            let Some(task) = coordinator.task(revision_id).await else {
                continue;
            };
            if !task.state.is_active() {
                continue;
            }
            if coordinator.fail(task.handle(), abandoned_error()).await? == PreviewTaskOutcome::Applied
                && let Some(updated) = coordinator.task(revision_id).await
            {
                recovered.push(updated);
            }
        }
        Ok(recovered)
    }

    async fn run_generation<F, Fut>(
        &self,
        revision_id: Uuid,
        mode: GenerationMode,
        cancel: CancellationToken,
        generator: F,
    ) -> anyhow::Result<PreviewReport>
    where
        F: FnOnce(PreviewTaskHandle) -> Fut,
        Fut: Future<Output = Result<tempfile::TempDir, PreviewError>>,
    {
        {
            let snapshot = self.workspace.snapshot().await;
            let _revision = snapshot
                .revision(revision_id)
                .with_context(|| format!("找不到已提交的剪辑版本：{revision_id}"))?;
        }
        if cancel.is_cancelled() {
            anyhow::bail!("预览生成已取消");
        }

        let preview_path = preview_video_path(&self.workspace, revision_id);
        let initial_status = self.workspace.preview_status(revision_id).await?;
        let initial_ready = initial_status.is_playable() && is_regular_file(&preview_path);
        if initial_ready {
            // Committed-state reconciliation only cleans leftover backup/marker
            // artifacts and never rolls back the committed destination.
            reconcile_preview_storage(&self.workspace, revision_id).await?;
            let rechecked = self.workspace.preview_status(revision_id).await?;
            if rechecked.is_playable() && is_regular_file(&preview_path) {
                return match mode {
                    GenerationMode::Generate => {
                        build_report(&self.workspace, revision_id, PreviewRunOutcome::Cached).await
                    }
                    GenerationMode::Retry => anyhow::bail!("该版本预览已可播放，无需重试"),
                };
            }
        }

        let _lease = match self.acquire_lease_or_report(revision_id).await? {
            Ok(lease) => lease,
            Err(report) => return Ok(report),
        };

        let coordinator = self.coordinator();
        // Under the revision lease, restore an interrupted uncommitted swap
        // (backup -> destination) or discard an uncommitted new install before
        // inspecting task state or starting another generation.
        reconcile_preview_storage(&self.workspace, revision_id).await?;
        let snapshot = self.workspace.snapshot().await;
        let file_exists = is_regular_file(&preview_path);
        let status = snapshot.preview_status(revision_id, file_exists)?;
        if status.is_playable() && file_exists {
            return match mode {
                GenerationMode::Generate => {
                    build_report(&self.workspace, revision_id, PreviewRunOutcome::Cached).await
                }
                GenerationMode::Retry => anyhow::bail!("该版本预览已可播放，无需重试"),
            };
        }

        // We own the revision lease, so any active task is ownerless evidence
        // (the previous process exited or its in-process lease was dropped).
        let mut recovered_abandoned = false;
        if let Some(active) = snapshot
            .preview_tasks
            .get(&revision_id)
            .filter(|task| task.state.is_active())
            .cloned()
        {
            if coordinator.fail(active.handle(), abandoned_error()).await?
                == PreviewTaskOutcome::Applied
            {
                recovered_abandoned = true;
            }
        }

        let snapshot = self.workspace.snapshot().await;
        let file_exists = is_regular_file(&preview_path);
        let status = snapshot.preview_status(revision_id, file_exists)?;
        let existing_task = snapshot.preview_tasks.get(&revision_id).cloned();

        let (task, planned_outcome) = match mode {
            GenerationMode::Generate => {
                if status.is_playable() && file_exists {
                    return build_report(&self.workspace, revision_id, PreviewRunOutcome::Cached)
                        .await;
                }
                if recovered_abandoned {
                    (
                        coordinator.retry(revision_id).await?,
                        PreviewRunOutcome::Retried,
                    )
                } else if status.state == PreviewState::Saved {
                    (
                        coordinator.submit(revision_id).await?,
                        PreviewRunOutcome::Generated,
                    )
                } else if status.state == PreviewState::Failed
                    && existing_task.as_ref().is_some_and(|task| {
                        task.state == PreviewTaskState::Playable && !file_exists
                    })
                {
                    (
                        coordinator.retry(revision_id).await?,
                        PreviewRunOutcome::Retried,
                    )
                } else if status.state == PreviewState::Failed {
                    return build_report(&self.workspace, revision_id, PreviewRunOutcome::Failed)
                        .await;
                } else {
                    // Pending/Generating without a stored task record (legacy
                    // project state): submit a fresh task rather than staying
                    // stuck forever.
                    (
                        coordinator.submit(revision_id).await?,
                        PreviewRunOutcome::Generated,
                    )
                }
            }
            GenerationMode::Retry => {
                let retryable = recovered_abandoned
                    || status.state == PreviewState::Failed
                    || existing_task.as_ref().is_some_and(|task| {
                        task.state == PreviewTaskState::Failed
                            || (task.state == PreviewTaskState::Playable && !file_exists)
                    });
                anyhow::ensure!(retryable, "只有失败的预览任务可以重试");
                (
                    coordinator.retry(revision_id).await?,
                    PreviewRunOutcome::Retried,
                )
            }
        };

        let cancel_for_generator = cancel.clone();
        let run_result = coordinator
            .run_task(task.handle(), |handle| {
                let future = generator(handle);
                let cancel = cancel_for_generator.clone();
                async move {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err(PreviewError::new(
                            PREVIEW_CANCELLED_CODE,
                            "预览生成已取消",
                        )),
                        result = future => result,
                    }
                }
            })
            .await;

        let report = build_report(&self.workspace, revision_id, planned_outcome).await?;
        match report.state {
            PreviewState::Playable => Ok(report),
            PreviewState::Failed => {
                let cancelled = report
                    .error
                    .as_ref()
                    .is_some_and(|error| error.code == PREVIEW_CANCELLED_CODE);
                let mut report = report;
                report.outcome = if cancelled {
                    PreviewRunOutcome::Cancelled
                } else {
                    PreviewRunOutcome::Failed
                };
                Ok(report)
            }
            PreviewState::Pending | PreviewState::Generating => match run_result {
                Ok(PreviewTaskOutcome::Stale) => {
                    anyhow::bail!("预览任务在生成过程中被替换，未写入结果")
                }
                Err(error) => Err(error).context("预览任务未能完成"),
                Ok(PreviewTaskOutcome::Applied) => {
                    let mut report = report;
                    report.outcome = PreviewRunOutcome::Active;
                    Ok(report)
                }
            },
            PreviewState::Saved => Ok(report),
        }
    }

    /// Acquire the revision lease, distinguishing a truly active owner from a
    /// transient lease hold (for example a just-forked child that inherited a
    /// CLOEXEC fd and closes it at exec). An active `Pending`/`Generating`
    /// owner returns immediately as `Active`; non-active states are re-checked
    /// until the lease is free or the bounded wait expires.
    async fn acquire_lease_or_report(
        &self,
        revision_id: Uuid,
    ) -> anyhow::Result<Result<RevisionLease, PreviewReport>> {
        let deadline = Instant::now() + LEASE_WAIT;
        loop {
            if let Some(lease) = RevisionLease::try_acquire(&self.workspace, revision_id)? {
                return Ok(Ok(lease));
            }
            let report =
                build_report(&self.workspace, revision_id, PreviewRunOutcome::Observed).await?;
            if matches!(report.state, PreviewState::Pending | PreviewState::Generating) {
                let mut report = report;
                report.outcome = PreviewRunOutcome::Active;
                return Ok(Err(report));
            }
            if Instant::now() >= deadline {
                let mut report = report;
                report.outcome = match report.state {
                    PreviewState::Playable => PreviewRunOutcome::Cached,
                    PreviewState::Failed => PreviewRunOutcome::Failed,
                    PreviewState::Saved => {
                        anyhow::bail!("该版本预览正由另一个任务占用，尚未出现可读取状态")
                    }
                    PreviewState::Pending | PreviewState::Generating => {
                        PreviewRunOutcome::Active
                    }
                };
                return Ok(Err(report));
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

fn abandoned_error() -> PreviewError {
    PreviewError::new(
        PREVIEW_ABANDONED_CODE,
        "预览任务所属进程已退出，任务已回收，可重新生成",
    )
}

fn render_error(error: anyhow::Error) -> PreviewError {
    PreviewError::new(PREVIEW_RENDER_FAILED_CODE, format!("{error:#}"))
}

/// Build the read-only project view passed to `render::stage`.
///
/// Only the target revision and its immediate parent remain visible, and
/// `project.current` is pinned to the parent only when that parent can safely
/// back the existing audio-remix reuse path (visually identical, playable,
/// with `preview.mp4`, `poster.jpg` and any required original stem present).
/// The live `project.current` cursor and unrelated older revisions are never
/// read or followed. This mirrors the current `render::stage`/`reuse::stage`
/// read contract; any D01 change to those shared files must re-review and
/// re-run the preview worker/version lifecycle tests.
pub fn stage_view(
    workspace: &Workspace,
    project: &Project,
    revision_id: Uuid,
) -> anyhow::Result<Project> {
    let revision = project.revision(revision_id)?.clone();
    let mut view = project.clone();
    view.revisions = project
        .revisions
        .iter()
        .filter(|candidate| {
            candidate.id == revision.id || Some(candidate.id) == revision.parent
        })
        .cloned()
        .collect();
    view.current = revision.parent.and_then(|parent_id| {
        let parent = project.revision(parent_id).ok()?;
        if !parent.visual_equals(&revision) {
            return None;
        }
        let dir = workspace.revision_dir(parent_id);
        if !is_regular_file(&dir.join("preview.mp4")) || !is_regular_file(&dir.join("poster.jpg")) {
            return None;
        }
        let status = project.preview_status(parent_id, true).ok()?;
        if !status.is_playable() {
            return None;
        }
        if let Some(stem) = audio::original(&dir, project, parent)
            && !is_regular_file(&stem)
        {
            return None;
        }
        Some(parent_id)
    });
    Ok(view)
}

/// Stage the preview media for one committed revision without creating a
/// revision or changing `current`. The returned temp directory is meant to be
/// passed to `PreviewTaskCoordinator::complete` (or the worker entry points).
pub async fn stage_revision(
    engines: &Engines,
    workspace: &Workspace,
    revision_id: Uuid,
) -> anyhow::Result<tempfile::TempDir> {
    let project = workspace.snapshot().await;
    let revision = project.revision(revision_id)?.clone();
    let view = stage_view(workspace, &project, revision_id)?;
    render::stage(engines, workspace, &view, &revision).await
}

async fn build_report(
    workspace: &Workspace,
    revision_id: Uuid,
    outcome: PreviewRunOutcome,
) -> anyhow::Result<PreviewReport> {
    let snapshot = workspace.snapshot().await;
    let revision = snapshot.revision(revision_id)?;
    let video_path = preview_video_path(workspace, revision_id);
    let metadata = fs::symlink_metadata(&video_path)
        .ok()
        .filter(|metadata| metadata.file_type().is_file());
    let exists = metadata.is_some();
    let status = snapshot.preview_status(revision_id, exists)?;
    let playable = status.is_playable() && exists;
    let task = snapshot.preview_tasks.get(&revision_id);
    let timing = snapshot.timings.get(&revision_id);
    Ok(PreviewReport {
        revision_id,
        revision_number: revision.number,
        state: status.state,
        error: status.error,
        task_id: task.map(|task| task.task_id),
        generation: task.map(|task| task.generation),
        preview_elapsed_ms: timing
            .and_then(|timing| timing.preview_elapsed_ms)
            .or_else(|| task.and_then(|task| task.preview_elapsed_ms)),
        commit_elapsed_ms: timing.and_then(|timing| timing.commit_elapsed_ms),
        video_path: playable.then_some(video_path),
        size_bytes: if playable {
            metadata.map(|metadata| metadata.len())
        } else {
            None
        },
        outcome,
    })
}

/// Path of a revision's preview movie (regardless of whether it exists).
pub fn preview_video_path(workspace: &Workspace, revision_id: Uuid) -> PathBuf {
    workspace.revision_dir(revision_id).join("preview.mp4")
}

/// Existing audition source (preview movie or preserved original audio stem)
/// for a playable revision, reusing the same file layout as `audio::trial_audio`.
pub fn audition_audio_source(
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
) -> Option<PathBuf> {
    let path = audio::original(
        &workspace.revision_dir(revision.id),
        project,
        revision,
    )?;
    is_regular_file(&path).then_some(path)
}

/// Async convenience wrapper for downstream audition code (C05).
pub async fn audition_audio_source_for_revision(
    workspace: &Workspace,
    revision_id: Uuid,
) -> anyhow::Result<Option<PathBuf>> {
    let project = workspace.snapshot().await;
    let revision = project.revision(revision_id)?;
    Ok(audition_audio_source(workspace, &project, revision))
}

/// Read-only preview status report keyed by committed revision id.
pub async fn inspect_preview(
    workspace: &Workspace,
    revision_id: Uuid,
) -> anyhow::Result<PreviewReport> {
    build_report(workspace, revision_id, PreviewRunOutcome::Observed).await
}

/// Generate (or return the cached playable preview of) one committed revision.
pub async fn generate_preview(
    engines: &Engines,
    workspace: Arc<Workspace>,
    revision_id: Uuid,
) -> anyhow::Result<PreviewReport> {
    PreviewWorker::new(workspace)
        .generate(engines, revision_id)
        .await
}

pub async fn generate_preview_cancellable(
    engines: &Engines,
    workspace: Arc<Workspace>,
    revision_id: Uuid,
    cancel: CancellationToken,
) -> anyhow::Result<PreviewReport> {
    PreviewWorker::new(workspace)
        .generate_cancellable(engines, revision_id, cancel)
        .await
}

/// Idempotent ensure-preview entry for callers such as C05 audition code.
pub async fn ensure_preview(
    engines: &Engines,
    workspace: Arc<Workspace>,
    revision_id: Uuid,
) -> anyhow::Result<PreviewReport> {
    generate_preview(engines, workspace, revision_id).await
}

/// Explicitly retry preview generation for a failed revision (or a playable
/// revision whose file disappeared). Never creates a new revision.
pub async fn retry_preview(
    engines: &Engines,
    workspace: Arc<Workspace>,
    revision_id: Uuid,
) -> anyhow::Result<PreviewReport> {
    PreviewWorker::new(workspace)
        .retry(engines, revision_id)
        .await
}

pub async fn retry_preview_cancellable(
    engines: &Engines,
    workspace: Arc<Workspace>,
    revision_id: Uuid,
    cancel: CancellationToken,
) -> anyhow::Result<PreviewReport> {
    PreviewWorker::new(workspace)
        .retry_cancellable(engines, revision_id, cancel)
        .await
}

/// Reconcile active preview tasks that have no live owner lease.
pub async fn recover_abandoned_previews(
    workspace: Arc<Workspace>,
) -> anyhow::Result<Vec<PreviewTask>> {
    PreviewWorker::new(workspace).recover_abandoned().await
}
