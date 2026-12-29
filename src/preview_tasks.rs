//! Version-bound preview tasks and separate commit/preview timing (T08-B).
//!
//! This module is transport- and Pi-independent. The coordinator itself does
//! not invoke FFmpeg or any renderer: callers submit work for a specific
//! revision and either install a staged preview result through `complete` or
//! record a structured failure. The [`worker`] submodule connects the
//! coordinator to the real `render::stage` generator and manages preview
//! ownership/recovery; the default synchronous `agent::render` path is
//! intentionally unchanged.

pub mod worker;

use std::{
    any::Any,
    fs, io, io::Write as _,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    project::{PreviewError, PreviewState, PreviewStatus, Project, Revision},
    store::Workspace,
};

/// Injectable millisecond clock for deterministic task and timing tests.
pub trait TaskClock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// Wall-clock implementation used by default.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl TaskClock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewTaskState {
    Pending,
    Generating,
    Playable,
    Failed,
}

impl PreviewTaskState {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Generating)
    }
}

/// One preview generation bound to an immutable revision id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewTask {
    pub task_id: Uuid,
    pub revision_id: Uuid,
    pub generation: u64,
    pub state: PreviewTaskState,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<PreviewError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_elapsed_ms: Option<u64>,
}

impl PreviewTask {
    pub fn handle(&self) -> PreviewTaskHandle {
        PreviewTaskHandle {
            revision_id: self.revision_id,
            task_id: self.task_id,
            generation: self.generation,
        }
    }
}

/// Identity carried by callers to start/finish/retry a specific task generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewTaskHandle {
    pub revision_id: Uuid,
    pub task_id: Uuid,
    pub generation: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionTiming {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_elapsed_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewTaskOutcome {
    Applied,
    Stale,
}

/// Attribution and cleanup summary for one revision's preview swap recovery.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PreviewReconcileReport {
    pub restored_backup: bool,
    pub restored_legacy_backup: bool,
    pub discarded_uncommitted_preview: bool,
    pub removed_committed_backup: bool,
    pub removed_committed_legacy_backup: bool,
    pub removed_malformed_backups: usize,
    pub removed_markers: usize,
    pub removed_stale_installs: usize,
    pub removed_stale_temp_files: usize,
}

/// Persisted metadata for an in-progress atomic preview directory swap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewSwapMarker {
    revision_id: Uuid,
    task_id: Uuid,
    generation: u64,
    destination_existed: bool,
}

/// Coordinates persisted preview tasks against a `Workspace`.
///
/// All state changes are serialized through `Workspace::update` and persisted
/// with `project.json`. Late results for a replaced task generation or another
/// revision are rejected without touching files, `current`, or other versions.
///
/// This low-level type does not acquire a revision generation lease itself.
/// Production generation/retry/recovery callers (B03/C05) must enter through
/// `preview_tasks::worker`/`PreviewWorker`; direct `start`/`complete`/`run_task`
/// use remains a low-level test and explicit-recovery primitive, and its live
/// active tasks are not distinguishable from crashed ones by worker recovery.
pub struct PreviewTaskCoordinator {
    workspace: Arc<Workspace>,
    clock: Arc<dyn TaskClock>,
}

impl PreviewTaskCoordinator {
    pub fn new(workspace: Arc<Workspace>) -> Self {
        Self::with_clock(workspace, Arc::new(SystemClock))
    }

    pub fn with_clock(workspace: Arc<Workspace>, clock: Arc<dyn TaskClock>) -> Self {
        Self { workspace, clock }
    }

    pub fn workspace(&self) -> &Arc<Workspace> {
        &self.workspace
    }

    /// Latest task record for a revision, if any.
    pub async fn task(&self, revision_id: Uuid) -> Option<PreviewTask> {
        self.workspace
            .read(|project| project.preview_tasks.get(&revision_id).cloned())
            .await
    }

    /// Separate commit/preview timing record for a revision, if any.
    pub async fn timing(&self, revision_id: Uuid) -> Option<RevisionTiming> {
        self.workspace
            .read(|project| project.timings.get(&revision_id).cloned())
            .await
    }

    /// Save a revision without generating preview media and record only the
    /// measured commit duration (never preview generation time).
    pub async fn commit_revision_only(&self, revision: Revision) -> anyhow::Result<u64> {
        let revision_id = revision.id;
        let started = self.clock.now_ms();
        self.workspace.save_revision_only(revision).await?;
        let finished = self.clock.now_ms();
        let elapsed_ms = finished.saturating_sub(started);
        self.workspace
            .update(|project| project.set_commit_elapsed_ms(revision_id, elapsed_ms))
            .await?;
        Ok(elapsed_ms)
    }

    /// Create a new pending preview task bound only to `revision_id`.
    pub async fn submit(&self, revision_id: Uuid) -> anyhow::Result<PreviewTask> {
        let now = self.clock.now_ms();
        self.workspace
            .update(|project| {
                project.revision(revision_id)?;
                anyhow::ensure!(
                    project
                        .preview_tasks
                        .get(&revision_id)
                        .is_none_or(|task| !task.state.is_active()),
                    "该版本已有进行中的预览任务"
                );
                enqueue_task(project, revision_id, now)
            })
            .await
    }

    /// Retry a failed preview for the same revision with a new generation and
    /// task id. No revision is created or modified. A Playable task whose
    /// `preview.mp4` disappeared is also eligible for retry.
    pub async fn retry(&self, revision_id: Uuid) -> anyhow::Result<PreviewTask> {
        let now = self.clock.now_ms();
        let preview_path = self.workspace.revision_dir(revision_id).join("preview.mp4");
        self.workspace
            .update(|project| {
                project.revision(revision_id)?;
                let failed = match project.preview_tasks.get(&revision_id) {
                    Some(task) => match task.state {
                        PreviewTaskState::Failed => true,
                        PreviewTaskState::Playable => !is_regular_file(&preview_path),
                        PreviewTaskState::Pending | PreviewTaskState::Generating => false,
                    },
                    None => project
                        .previews
                        .get(&revision_id)
                        .is_some_and(|status| status.state == crate::project::PreviewState::Failed),
                };
                anyhow::ensure!(failed, "只有失败的预览任务可以重试");
                enqueue_task(project, revision_id, now)
            })
            .await
    }

    /// Move the latest task from Pending to Generating.
    pub async fn start(&self, handle: PreviewTaskHandle) -> anyhow::Result<PreviewTaskOutcome> {
        let now = self.clock.now_ms();
        self.workspace
            .update(|project| {
                let Some(task) = project.preview_tasks.get_mut(&handle.revision_id) else {
                    return Ok(PreviewTaskOutcome::Stale);
                };
                if !matches(task, handle) || task.state != PreviewTaskState::Pending {
                    return Ok(PreviewTaskOutcome::Stale);
                }
                task.state = PreviewTaskState::Generating;
                task.started_at_ms = Some(now);
                project.set_preview_status(handle.revision_id, PreviewStatus::generating())?;
                Ok(PreviewTaskOutcome::Applied)
            })
            .await
    }

    /// Record a structured failure for the latest active task generation.
    /// Revisions, `current`, turns, and other revisions' previews are untouched.
    pub async fn fail(
        &self,
        handle: PreviewTaskHandle,
        error: PreviewError,
    ) -> anyhow::Result<PreviewTaskOutcome> {
        let now = self.clock.now_ms();
        self.workspace
            .update(|project| apply_failure(project, handle, &error, now))
            .await
    }

    /// Install a staged preview for the latest active task generation and mark
    /// the bound revision Playable. Stale or late results return `Stale` without
    /// touching files, state, `current`, or other revisions. Completion failures
    /// (missing preview output or install I/O errors) mark the current matching
    /// task Failed so the caller can retry.
    pub async fn complete(
        &self,
        handle: PreviewTaskHandle,
        staged: tempfile::TempDir,
    ) -> anyhow::Result<PreviewTaskOutcome> {
        // Serialize preview directory replacement with recovery/other complete
        // operations on this workspace; no project state lock is held while
        // preparing the staged tree.
        let _swap_guard = self.workspace.preview_lock.lock().await;
        let current = self.task(handle.revision_id).await;
        match current {
            None => return Ok(PreviewTaskOutcome::Stale),
            Some(task) if !matches(&task, handle) => return Ok(PreviewTaskOutcome::Stale),
            Some(task) if task.state == PreviewTaskState::Pending => {
                anyhow::bail!("预览任务尚未开始")
            }
            Some(task) if task.state == PreviewTaskState::Generating => {}
            Some(_) => return Ok(PreviewTaskOutcome::Stale),
        }

        // Reconcile any interrupted prior swap before starting this install.
        if let Err(error) = reconcile_preview_storage_locked(&self.workspace, handle.revision_id).await {
            let preview_error = PreviewError::new("preview_install_failed", format!("{error:#}"));
            let now = self.clock.now_ms();
            return self.completion_failure(handle, preview_error, error, now).await;
        }

        let staged_movie = staged.path().join("preview.mp4");
        let valid_staged_movie = fs::symlink_metadata(&staged_movie)
            .is_ok_and(|metadata| metadata.file_type().is_file());
        if !valid_staged_movie {
            let message = "预览任务结果缺少普通文件 preview.mp4";
            let error = PreviewError::new("preview_output_missing", message);
            let now = self.clock.now_ms();
            return self
                .completion_failure(handle, error, anyhow::anyhow!(message), now)
                .await;
        }

        let destination = self.workspace.revision_dir(handle.revision_id);
        let PreparedPreview { dir: prepared_dir, destination_existed } =
            match prepare_preview_dir(staged.path(), &destination, handle.revision_id) {
                Ok(prepared) => prepared,
                Err(error) => {
                    let preview_error =
                        PreviewError::new("preview_install_failed", format!("{error:#}"));
                    let now = self.clock.now_ms();
                    return self
                        .completion_failure(handle, preview_error, error, now)
                        .await;
                }
            };
        let backup_path = preview_backup_path(&self.workspace, handle.revision_id);
        let marker_path = preview_swap_marker_path(&self.workspace, handle.revision_id);
        let marker = PreviewSwapMarker {
            revision_id: handle.revision_id,
            task_id: handle.task_id,
            generation: handle.generation,
            destination_existed,
        };
        if let Err(error) = write_swap_marker(&self.workspace, &marker) {
            let preview_error = PreviewError::new("preview_install_failed", format!("{error:#}"));
            let now = self.clock.now_ms();
            return self.completion_failure(handle, preview_error, error, now).await;
        }
        let now = self.clock.now_ms();
        let result = self
            .workspace
            .update(|project| {
                project.revision(handle.revision_id)?;
                let elapsed = {
                    let Some(task) = project.preview_tasks.get(&handle.revision_id) else {
                        return Ok(PreviewTaskOutcome::Stale);
                    };
                    if !matches(task, handle) {
                        return Ok(PreviewTaskOutcome::Stale);
                    }
                    match task.state {
                        PreviewTaskState::Pending => anyhow::bail!("预览任务尚未开始"),
                        PreviewTaskState::Generating => {}
                        PreviewTaskState::Playable | PreviewTaskState::Failed => {
                            return Ok(PreviewTaskOutcome::Stale);
                        }
                    }
                    let started = task.started_at_ms.context("预览任务缺少开始时间")?;
                    now.saturating_sub(started)
                };
                anyhow::ensure!(
                    (destination_existed && is_real_directory(&destination))
                        || (!destination_existed && !path_entry_exists(&destination)),
                    "预览目录在安装期间发生变化"
                );
                anyhow::ensure!(!path_entry_exists(&backup_path), "预览备份路径已存在");
                if destination_existed {
                    fs::rename(&destination, &backup_path).context("无法备份旧预览目录")?;
                    if let Err(error) = fs::rename(prepared_dir.path(), &destination) {
                        let _ = fs::rename(&backup_path, &destination);
                        return Err(error).context("无法安装新预览目录");
                    }
                } else {
                    fs::rename(prepared_dir.path(), &destination).context("无法安装预览目录")?;
                }
                if let Some(task) = project.preview_tasks.get_mut(&handle.revision_id) {
                    task.state = PreviewTaskState::Playable;
                    task.finished_at_ms = Some(now);
                    task.error = None;
                    task.preview_elapsed_ms = Some(elapsed);
                }
                project.set_preview_status(handle.revision_id, PreviewStatus::playable())?;
                project.set_preview_elapsed_ms(handle.revision_id, elapsed)?;
                Ok(PreviewTaskOutcome::Applied)
            })
            .await;

        match result {
            Ok(PreviewTaskOutcome::Applied) => {
                let _ = prepared_dir.keep();
                // Backup first, then marker; a crash between leaves the marker
                // for committed-state cleanup on the next reconciliation.
                let _ = remove_path(&backup_path);
                let _ = remove_path(&marker_path);
                Ok(PreviewTaskOutcome::Applied)
            }
            Ok(PreviewTaskOutcome::Stale) => {
                if let Err(error) =
                    reconcile_preview_storage_locked(&self.workspace, handle.revision_id).await
                {
                    eprintln!("Cutline: 清理过期预览安装失败: {error:#}");
                }
                Ok(PreviewTaskOutcome::Stale)
            }
            Err(error) => {
                if let Err(rollback_error) =
                    reconcile_preview_storage_locked(&self.workspace, handle.revision_id).await
                {
                    eprintln!("Cutline: 无法回滚预览安装: {rollback_error:#}");
                }
                let preview_error =
                    PreviewError::new("preview_install_failed", format!("{error:#}"));
                self.completion_failure(handle, preview_error, error, now).await
            }
        }
    }

    async fn completion_failure(
        &self,
        handle: PreviewTaskHandle,
        error: PreviewError,
        cause: anyhow::Error,
        now: u64,
    ) -> anyhow::Result<PreviewTaskOutcome> {
        let outcome = self
            .workspace
            .update(|project| apply_failure(project, handle, &error, now))
            .await?;
        match outcome {
            PreviewTaskOutcome::Applied => Err(cause),
            PreviewTaskOutcome::Stale => Ok(PreviewTaskOutcome::Stale),
        }
    }

    /// Run an injected preview generator for a submitted task. The generator is
    /// not called when the task is already stale; returned errors, panics, and
    /// completion failures become Failed records (including structured reason
    /// and measured preview duration).
    pub async fn run_task<F, Fut>(
        &self,
        handle: PreviewTaskHandle,
        generator: F,
    ) -> anyhow::Result<PreviewTaskOutcome>
    where
        F: FnOnce(PreviewTaskHandle) -> Fut,
        Fut: std::future::Future<Output = Result<tempfile::TempDir, PreviewError>>,
    {
        if self.start(handle).await? == PreviewTaskOutcome::Stale {
            return Ok(PreviewTaskOutcome::Stale);
        }
        let future = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            generator(handle)
        })) {
            Ok(future) => future,
            Err(payload) => return self.fail_panicked_generator(handle, payload).await,
        };
        match (CatchUnwind { future }).await {
            Ok(Ok(staged)) => self.complete(handle, staged).await,
            Ok(Err(error)) => self.fail(handle, error).await,
            Err(payload) => self.fail_panicked_generator(handle, payload).await,
        }
    }

    async fn fail_panicked_generator(
        &self,
        handle: PreviewTaskHandle,
        payload: Box<dyn Any + Send>,
    ) -> anyhow::Result<PreviewTaskOutcome> {
        let error = panic_error(payload);
        let outcome = self.fail(handle, error.clone()).await?;
        match outcome {
            PreviewTaskOutcome::Applied => Err(anyhow::anyhow!("{}", error.message)),
            PreviewTaskOutcome::Stale => Ok(PreviewTaskOutcome::Stale),
        }
    }
}

fn matches(task: &PreviewTask, handle: PreviewTaskHandle) -> bool {
    task.task_id == handle.task_id
        && task.revision_id == handle.revision_id
        && task.generation == handle.generation
}

fn enqueue_task(project: &mut Project, revision_id: Uuid, now: u64) -> anyhow::Result<PreviewTask> {
    let generation = project
        .preview_tasks
        .get(&revision_id)
        .map(|task| task.generation)
        .unwrap_or(0)
        .checked_add(1)
        .context("预览任务代次已耗尽")?;
    let task = PreviewTask {
        task_id: Uuid::new_v4(),
        revision_id,
        generation,
        state: PreviewTaskState::Pending,
        created_at_ms: now,
        started_at_ms: None,
        finished_at_ms: None,
        error: None,
        preview_elapsed_ms: None,
    };
    project.set_preview_status(revision_id, PreviewStatus::pending())?;
    project.clear_preview_elapsed_ms(revision_id)?;
    project.preview_tasks.insert(revision_id, task.clone());
    Ok(task)
}

/// Apply a failure only when the handle still matches the latest active task.
/// Task state, Project.previews, and timings are updated together.
fn apply_failure(
    project: &mut Project,
    handle: PreviewTaskHandle,
    error: &PreviewError,
    now: u64,
) -> anyhow::Result<PreviewTaskOutcome> {
    let elapsed = {
        let Some(task) = project.preview_tasks.get_mut(&handle.revision_id) else {
            return Ok(PreviewTaskOutcome::Stale);
        };
        if !matches(task, handle) || !task.state.is_active() {
            return Ok(PreviewTaskOutcome::Stale);
        }
        let elapsed = task.started_at_ms.map(|started| now.saturating_sub(started));
        task.state = PreviewTaskState::Failed;
        task.finished_at_ms = Some(now);
        task.error = Some(error.clone());
        task.preview_elapsed_ms = elapsed;
        elapsed
    };
    project.set_preview_status(handle.revision_id, PreviewStatus::failed(error.clone()))?;
    match elapsed {
        Some(elapsed) => project.set_preview_elapsed_ms(handle.revision_id, elapsed)?,
        None => project.clear_preview_elapsed_ms(handle.revision_id)?,
    }
    Ok(PreviewTaskOutcome::Applied)
}

struct CatchUnwind<F> {
    future: F,
}

impl<F: std::future::Future> std::future::Future for CatchUnwind<F> {
    type Output = Result<F::Output, Box<dyn Any + Send>>;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        // `future` is structurally pinned inside this wrapper and never moved.
        let future = unsafe { Pin::new_unchecked(&mut self.get_unchecked_mut().future) };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| future.poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

fn panic_error(payload: Box<dyn Any + Send>) -> PreviewError {
    let detail = payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "未知错误".into());
    PreviewError::new(
        "preview_generator_panicked",
        format!("预览生成器异常退出：{detail}"),
    )
}

/// Path of the revision-attributed backup directory used during a swap.
fn preview_backup_path(workspace: &Workspace, revision_id: Uuid) -> PathBuf {
    workspace
        .dir
        .join("revisions")
        .join(format!(".preview-backup-{revision_id}"))
}

/// Path of the revision-attributed swap marker JSON.
fn preview_swap_marker_path(workspace: &Workspace, revision_id: Uuid) -> PathBuf {
    workspace
        .dir
        .join("revisions")
        .join(format!(".preview-swap-{revision_id}.json"))
}

fn path_entry_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

pub(crate) fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
}

fn read_swap_marker(path: &Path, revision_id: Uuid) -> (Option<PreviewSwapMarker>, bool) {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return (None, false),
        Err(_) => return (None, true),
    };
    if !metadata.file_type().is_file() {
        return (None, true);
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return (None, true),
    };
    let marker = serde_json::from_slice::<PreviewSwapMarker>(&bytes)
        .ok()
        .filter(|marker| marker.revision_id == revision_id);
    (marker, true)
}

/// Whether this revision has any swap recovery artifacts that need
/// reconciliation (backup, marker, or revision-prefixed staging leftovers).
pub(crate) fn preview_swap_artifacts_exist(
    workspace: &Workspace,
    revision_id: Uuid,
    known_revision_ids: &[Uuid],
) -> bool {
    let parent = workspace.dir.join("revisions");
    if path_entry_exists(&preview_backup_path(workspace, revision_id))
        || path_entry_exists(&preview_swap_marker_path(workspace, revision_id))
    {
        return true;
    }
    let prefixes = [
        format!(".preview-install-{revision_id}-"),
        format!(".preview-marker-{revision_id}-"),
    ];
    let target_backup_name = format!(".preview-backup-{revision_id}");
    let single_revision_target = known_revision_ids.len() == 1;
    fs::read_dir(&parent).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if prefixes.iter().any(|prefix| name.starts_with(prefix)) {
                return true;
            }
            // Another revision's attributed backup is not this revision's
            // residue. Only an unambiguous single-revision legacy candidate
            // (real non-symlink directory) needs this revision's reconcile.
            if !single_revision_target || !name.starts_with(".preview-backup-") {
                return false;
            }
            if name == target_backup_name {
                return false;
            }
            let rest = &name[".preview-backup-".len()..];
            if rest
                .parse::<Uuid>()
                .ok()
                .is_some_and(|id| known_revision_ids.contains(&id))
            {
                return false;
            }
            is_real_directory(&entry.path())
        })
    })
}

fn write_swap_marker(
    workspace: &Workspace,
    marker: &PreviewSwapMarker,
) -> anyhow::Result<()> {
    let parent = workspace.dir.join("revisions");
    fs::create_dir_all(&parent)?;
    let path = preview_swap_marker_path(workspace, marker.revision_id);
    let mut temporary = tempfile::Builder::new()
        .prefix(&format!(".preview-marker-{}-", marker.revision_id))
        .tempfile_in(&parent)?;
    serde_json::to_writer(temporary.as_file_mut(), marker)?;
    temporary.as_file_mut().flush()?;
    temporary.as_file().sync_all()?;
    temporary.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

fn list_revision_entries(parent: &Path) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        out.push((
            entry.path(),
            entry.file_name().to_string_lossy().into_owned(),
        ));
    }
    Ok(out)
}

fn remove_path(path: &Path) -> anyhow::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn remove_matching_entries(parent: &Path, prefix: &str) -> anyhow::Result<usize> {
    let mut removed = 0;
    for (path, name) in list_revision_entries(parent)? {
        if name.starts_with(prefix) {
            remove_path(&path)?;
            removed += 1;
        }
    }
    Ok(removed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReconcileMode {
    /// Raw Pending/Generating or legacy project with no record: uncommitted
    /// replacement crash, restore the old backup and discard uncommitted installs.
    Uncommitted,
    /// Raw Playable/Saved: keep the destination (or its absence) untouched and
    /// only clean attributable leftovers (preserves preview_missing).
    Cleanup,
    /// Raw Failed: an explicit recovery may coexist with an uncommitted swap
    /// marker/backup; preserve/restore old playable bytes but never mark Playable.
    FailedPreserve,
}

/// Reconcile preview swap artifacts for a committed revision under the
/// workspace preview lock.
///
/// Raw persisted `Pending`/`Generating` (or a legacy project with no explicit
/// preview record) is an uncommitted swap and may restore an old backup. Raw
/// `Playable`/`Saved` keeps the destination (or its absence) untouched and only
/// cleans attributable leftovers, so a committed preview whose file disappeared
/// stays `preview_missing` and is regenerated as a new generation. Raw `Failed`
/// can legally coexist with an uncommitted swap backup after an explicit
/// `PreviewTaskCoordinator::fail`: attributable old playable bytes are restored
/// (or preserved untouched if unattributed/ambiguous) while the task state
/// remains Failed and never becomes playable.
///
/// Revision-attributed backups are always safe to inspect; legacy unattributed
/// real-directory `.preview-backup-*` candidates are adopted only when the
/// project has a single revision and either (a) the revision is the sole active
/// task (uncommitted rollback, even if the destination exists), (b) the
/// committed record is cleaned up (Playable/Saved), or (c) a Failed record has
/// no destination or a valid marker indicating an uncommitted replacement; and
/// exactly one candidate exists.
pub async fn reconcile_preview_storage(
    workspace: &Workspace,
    revision_id: Uuid,
) -> anyhow::Result<PreviewReconcileReport> {
    workspace.snapshot().await.revision(revision_id)?;
    let _guard = workspace.preview_lock.lock().await;
    reconcile_preview_storage_locked(workspace, revision_id).await
}

async fn reconcile_preview_storage_locked(
    workspace: &Workspace,
    revision_id: Uuid,
) -> anyhow::Result<PreviewReconcileReport> {
    let snapshot = workspace.snapshot().await;
    snapshot.revision(revision_id)?;
    let raw_preview_state = snapshot
        .preview_record(revision_id)
        .map(|status| status.state);
    // Distinguish an uncommitted replacement crash from a committed preview
    // whose media subsequently disappeared. Derived `preview_status` reports
    // `preview_missing` for the latter, so it must not be used to classify the
    // original state.
    let mode = match raw_preview_state {
        None | Some(PreviewState::Pending) | Some(PreviewState::Generating) => {
            ReconcileMode::Uncommitted
        }
        Some(PreviewState::Failed) => ReconcileMode::FailedPreserve,
        Some(PreviewState::Playable) | Some(PreviewState::Saved) => ReconcileMode::Cleanup,
    };
    let known_revision_ids: Vec<Uuid> = snapshot.revisions.iter().map(|rev| rev.id).collect();
    let active: Vec<&PreviewTask> = snapshot
        .preview_tasks
        .values()
        .filter(|task| task.state.is_active())
        .collect();
    // Legacy unattributed backups are only adopted when the project has a
    // single revision and the target is the sole active task (or for
    // committed cleanup); otherwise attribution would be ambiguous.
    let sole_active_task_is_target = known_revision_ids.len() == 1
        && active.len() == 1
        && active[0].revision_id == revision_id;
    reconcile_swap_files(
        workspace,
        revision_id,
        mode,
        &known_revision_ids,
        sole_active_task_is_target,
    )
}

fn reconcile_swap_files(
    workspace: &Workspace,
    revision_id: Uuid,
    mode: ReconcileMode,
    known_revision_ids: &[Uuid],
    sole_active_task_is_target: bool,
) -> anyhow::Result<PreviewReconcileReport> {
    let parent = workspace.dir.join("revisions");
    fs::create_dir_all(&parent)?;
    let destination = workspace.revision_dir(revision_id);
    let backup = preview_backup_path(workspace, revision_id);
    let marker_path = preview_swap_marker_path(workspace, revision_id);
    let (marker, marker_entry_exists) = read_swap_marker(&marker_path, revision_id);
    let destination_entry_exists = path_entry_exists(&destination);
    let target_backup_entry_exists = path_entry_exists(&backup);
    let target_backup_is_real_dir = is_real_directory(&backup);
    let target_backup_malformed = target_backup_entry_exists && !target_backup_is_real_dir;
    let single_revision_target = known_revision_ids.len() == 1;
    let target_backup_name = format!(".preview-backup-{revision_id}");
    let entries = list_revision_entries(&parent)?;
    // Only real, non-symlink directories count as legacy backup candidates;
    // malformed legacy entries are foreign/ambiguous and are never touched.
    let legacy_backups: Vec<PathBuf> = entries
        .iter()
        .filter_map(|(path, name)| {
            let rest = name.strip_prefix(".preview-backup-")?;
            if name == &target_backup_name {
                return None;
            }
            if rest
                .parse::<Uuid>()
                .ok()
                .is_some_and(|id| known_revision_ids.contains(&id))
            {
                return None;
            }
            is_real_directory(path).then(|| path.clone())
        })
        .collect();
    let install_prefix = format!(".preview-install-{revision_id}-");
    let marker_temp_prefix = format!(".preview-marker-{revision_id}-");
    let mut report = PreviewReconcileReport::default();

    if mode == ReconcileMode::Cleanup {
        if target_backup_entry_exists {
            remove_path(&backup)?;
            report.removed_committed_backup = true;
        }
        if single_revision_target && legacy_backups.len() == 1 {
            remove_path(&legacy_backups[0])?;
            report.removed_committed_legacy_backup = true;
        }
        if marker_entry_exists {
            remove_path(&marker_path)?;
            report.removed_markers += 1;
        }
        report.removed_stale_installs += remove_matching_entries(&parent, &install_prefix)?;
        report.removed_stale_temp_files += remove_matching_entries(&parent, &marker_temp_prefix)?;
        return Ok(report);
    }

    if mode == ReconcileMode::FailedPreserve {
        let marker_destination_existed = marker
            .as_ref()
            .is_some_and(|marker| marker.destination_existed);
        if target_backup_malformed {
            remove_path(&backup)?;
            report.removed_malformed_backups += 1;
        }
        let legacy_candidate = single_revision_target && legacy_backups.len() == 1;
        let restore_candidate = if target_backup_is_real_dir {
            Some((backup.clone(), false))
        } else if legacy_candidate {
            Some((legacy_backups[0].clone(), true))
        } else {
            None
        };
        if let Some((backup_path, legacy)) = restore_candidate {
            // An attributable target backup always belongs to this revision;
            // restore it over the destination (window 2) or create it there
            // (window 1) so old playable bytes are not lost. Unattributed
            // single-revision legacy backups are only restored when the
            // destination is missing or a valid marker proves it was moved.
            let should_restore = !legacy || !destination_entry_exists || marker_destination_existed;
            if should_restore {
                if destination_entry_exists {
                    remove_path(&destination)?;
                    report.discarded_uncommitted_preview = true;
                }
                fs::rename(&backup_path, &destination)
                    .context("无法恢复失败任务的旧预览备份")?;
                report.restored_backup = true;
                report.restored_legacy_backup = legacy;
            }
        } else if marker.as_ref().is_some_and(|marker| !marker.destination_existed)
            && destination_entry_exists
        {
            remove_path(&destination)?;
            report.discarded_uncommitted_preview = true;
        }
        if marker_entry_exists {
            remove_path(&marker_path)?;
            report.removed_markers += 1;
        }
        report.removed_stale_installs += remove_matching_entries(&parent, &install_prefix)?;
        report.removed_stale_temp_files += remove_matching_entries(&parent, &marker_temp_prefix)?;
        return Ok(report);
    }

    let chosen_backup = if target_backup_is_real_dir {
        Some((backup.clone(), false))
    } else if sole_active_task_is_target && legacy_backups.len() == 1 {
        Some((legacy_backups[0].clone(), true))
    } else {
        None
    };
    if target_backup_malformed {
        // The target-specific backup path is reserved for this revision; a
        // file or symlink there is malformed residue. Removing the entry via
        // remove_path never follows a symlink and never deletes foreign bytes.
        remove_path(&backup)?;
        report.removed_malformed_backups += 1;
    }
    if let Some((backup_path, legacy)) = chosen_backup {
        if destination_entry_exists {
            remove_path(&destination)?;
            report.discarded_uncommitted_preview = true;
        }
        fs::rename(&backup_path, &destination).context("无法恢复旧预览备份")?;
        report.restored_backup = true;
        report.restored_legacy_backup = legacy;
    } else if marker.as_ref().is_some_and(|marker| !marker.destination_existed)
        && destination_entry_exists
    {
        remove_path(&destination)?;
        report.discarded_uncommitted_preview = true;
    }
    if marker_entry_exists {
        remove_path(&marker_path)?;
        report.removed_markers += 1;
    }
    report.removed_stale_installs += remove_matching_entries(&parent, &install_prefix)?;
    report.removed_stale_temp_files += remove_matching_entries(&parent, &marker_temp_prefix)?;
    Ok(report)
}

struct PreparedPreview {
    dir: tempfile::TempDir,
    destination_existed: bool,
}

/// Build a complete replacement directory beside the revision directory while
/// holding no project state lock. The final state update swaps it into place.
fn prepare_preview_dir(
    staged: &Path,
    destination: &Path,
    revision_id: Uuid,
) -> anyhow::Result<PreparedPreview> {
    let parent = destination.parent().context("预览目录缺少父目录")?;
    fs::create_dir_all(parent).context("无法创建版本目录")?;
    let destination_existed = match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_dir() => true,
        Ok(_) => anyhow::bail!("预览安装目标不是真实目录"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    let dir = tempfile::Builder::new()
        .prefix(&format!(".preview-install-{revision_id}-"))
        .tempdir_in(parent)?;
    if destination_existed {
        copy_tree(destination, dir.path())?;
    }
    for entry in fs::read_dir(staged)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let target = dir.path().join(entry.file_name());
        if path_entry_exists(&target) {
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
    if let Ok(directory) = fs::File::open(dir.path()) {
        let _ = directory.sync_all();
    }
    Ok(PreparedPreview { dir, destination_existed })
}

fn copy_tree(source: &Path, target: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let destination = target.join(entry.file_name());
        if file_type.is_dir() {
            fs::create_dir(&destination)?;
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
