//! Per-session bounded job registry for long-running MCP operations.
//!
//! Jobs are isolated to one `McpServer` instance, use unpredictable UUID ids,
//! and keep structured state (`queued`/`running`/`completed`/`failed`/
//! `cancelled`) with timestamps, result or error. Cancellation is synchronous
//! and idempotent: a completed/failed job is never rewritten, repeated cancel
//! keeps the original `finished_at`, and a cancelled job discards late results.
//!
//! Resource boundaries:
//! - At most `max_jobs` entries (default [`DEFAULT_MAX_JOBS`] = 64). Inserting
//!   when full evicts the oldest terminal job first; if every entry is active,
//!   submission fails with structured `job_limit_exceeded`.
//! - Job results larger than `max_result_bytes` (default
//!   [`DEFAULT_MAX_JOB_RESULT_BYTES`] = 8 MiB) are not stored: the job becomes
//!   `failed` with `error.code = "result_too_large"` and a timestamp.
//! - Panics while executing a job are caught and mark the job `failed` with
//!   `error.code = "internal"`, never leaving it stuck `running`.

use std::{
    collections::HashMap,
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::mcp::{
    catch_unwind_future,
    protocol::json_size_within,
    tools::{ERR_INTERNAL, ERR_JOB_LIMIT_EXCEEDED, ERR_RESULT_TOO_LARGE, ToolError},
};

pub const DEFAULT_MAX_JOBS: usize = 64;
pub const DEFAULT_MAX_JOB_RESULT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug)]
struct JobData {
    state: JobState,
    tool: &'static str,
    created_at: u64,
    started_at: Option<u64>,
    finished_at: Option<u64>,
    result: Option<Value>,
    error: Option<ToolError>,
}

#[derive(Debug)]
struct JobEntry {
    id: String,
    seq: u64,
    data: Mutex<JobData>,
    cancel: CancellationToken,
    abort: Mutex<Option<tokio::task::AbortHandle>>,
}

impl JobEntry {
    fn view(&self) -> Value {
        let data = lock(&self.data);
        json!({
            "job_id": self.id,
            "tool": data.tool,
            "state": data.state.as_str(),
            "created_at": data.created_at,
            "started_at": data.started_at,
            "finished_at": data.finished_at,
            "result": data.result.clone(),
            "error": data.error.as_ref().map(|error| json!({
                "code": error.code,
                "message": error.message,
            })),
        })
    }
}

pub struct JobManager {
    jobs: Mutex<HashMap<String, Arc<JobEntry>>>,
    max_jobs: usize,
    max_result_bytes: usize,
    next_seq: AtomicU64,
}

impl Default for JobManager {
    fn default() -> Self {
        Self::new()
    }
}

impl JobManager {
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_MAX_JOBS, DEFAULT_MAX_JOB_RESULT_BYTES)
    }

    pub fn with_limits(max_jobs: usize, max_result_bytes: usize) -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            max_jobs: max_jobs.max(1),
            max_result_bytes: max_result_bytes.max(1),
            next_seq: AtomicU64::new(0),
        }
    }

    pub fn len(&self) -> usize {
        lock(&self.jobs).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Spawn a background job and return its initial structured view.
    pub fn submit<F, Fut>(&self, tool: &'static str, make_task: F) -> Result<Value, ToolError>
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Value, ToolError>> + Send + 'static,
    {
        let id = Uuid::new_v4().to_string();
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let entry = Arc::new(JobEntry {
            id: id.clone(),
            seq,
            data: Mutex::new(JobData {
                state: JobState::Queued,
                tool,
                created_at: now_ms(),
                started_at: None,
                finished_at: None,
                result: None,
                error: None,
            }),
            cancel: CancellationToken::new(),
            abort: Mutex::new(None),
        });

        {
            let mut jobs = lock(&self.jobs);
            // Evict the oldest terminal job first; active jobs are never evicted.
            while jobs.len() >= self.max_jobs {
                let victim = jobs
                    .iter()
                    .filter_map(|(entry_id, candidate)| {
                        let data = lock(&candidate.data);
                        if data.state.is_active() {
                            None
                        } else {
                            Some((
                                data.finished_at.unwrap_or(data.created_at),
                                candidate.seq,
                                entry_id.clone(),
                            ))
                        }
                    })
                    .min_by_key(|(finished_at, seq, _)| (*finished_at, *seq))
                    .map(|(_, _, entry_id)| entry_id);
                match victim {
                    Some(victim) => {
                        jobs.remove(&victim);
                    }
                    None => break,
                }
            }
            if jobs.len() >= self.max_jobs {
                return Err(ToolError::new(
                    ERR_JOB_LIMIT_EXCEEDED,
                    format!("任务数量已达上限（最多 {} 个）", self.max_jobs),
                ));
            }
            jobs.insert(id, Arc::clone(&entry));
        }

        let task_entry = Arc::clone(&entry);
        let max_result_bytes = self.max_result_bytes;
        let handle = tokio::spawn(async move {
            {
                let mut data = lock(&task_entry.data);
                if data.state != JobState::Queued {
                    return;
                }
                data.state = JobState::Running;
                data.started_at = Some(now_ms());
            }
            let task_cancel = task_entry.cancel.clone();
            let result = match catch_unwind_future(async move { make_task(task_cancel).await }).await {
                Ok(result) => result,
                Err(_) => Err(ToolError::new(ERR_INTERNAL, "后台任务发生内部错误")),
            };
            let mut data = lock(&task_entry.data);
            if data.state == JobState::Cancelled {
                return;
            }
            data.finished_at = Some(now_ms());
            match result {
                Ok(value) => {
                    if json_size_within(&value, max_result_bytes) {
                        data.state = JobState::Completed;
                        data.result = Some(value);
                    } else {
                        data.state = JobState::Failed;
                        data.error = Some(ToolError::new(
                            ERR_RESULT_TOO_LARGE,
                            format!("任务结果超过最大限制（{max_result_bytes} 字节）"),
                        ));
                    }
                }
                Err(error) => {
                    data.state = JobState::Failed;
                    data.error = Some(error);
                }
            }
        });
        *lock(&entry.abort) = Some(handle.abort_handle());
        Ok(entry.view())
    }

    pub fn status(&self, job_id: &str) -> Option<Value> {
        let entry = lock(&self.jobs).get(job_id).cloned()?;
        Some(entry.view())
    }

    /// Cancel an active job. Repeated calls and calls on finished jobs are
    /// idempotent and return the unchanged state.
    pub fn cancel(&self, job_id: &str) -> Option<Value> {
        let entry = lock(&self.jobs).get(job_id).cloned()?;
        {
            let mut data = lock(&entry.data);
            if data.state.is_active() {
                data.state = JobState::Cancelled;
                data.finished_at = Some(now_ms());
            }
        }
        entry.cancel.cancel();
        Some(entry.view())
    }

    /// Cancel every active job and abort their tasks (used when stdio EOF ends
    /// the server session). Jobs remain queryable as cancelled until drop.
    pub fn shutdown(&self) {
        let entries: Vec<Arc<JobEntry>> = lock(&self.jobs).values().cloned().collect();
        for entry in entries {
            {
                let mut data = lock(&entry.data);
                if data.state.is_active() {
                    data.state = JobState::Cancelled;
                    data.finished_at = Some(now_ms());
                }
            }
            entry.cancel.cancel();
            if let Some(abort) = lock(&entry.abort).take() {
                abort.abort();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    async fn wait_terminal(manager: &JobManager, job_id: &str) -> Value {
        for _ in 0..200 {
            if let Some(status) = manager.status(job_id)
                && matches!(status["state"].as_str(), Some("completed" | "failed" | "cancelled"))
            {
                return status;
            }
            tokio::task::yield_now().await;
        }
        panic!("job {job_id} did not reach terminal state");
    }

    #[tokio::test]
    async fn cancelled_job_discards_late_result_and_repeat_cancel_is_idempotent() {
        let manager = Arc::new(JobManager::new());
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let started_tx = Mutex::new(Some(started_tx));
        let initial = manager
            .submit("test_tool", move |cancel| async move {
                if let Some(tx) = lock(&started_tx).take() {
                    let _ = tx.send(());
                }
                tokio::select! {
                    _ = cancel.cancelled() => Err(ToolError::cancelled()),
                    _ = release_rx => Ok(json!({"should": "not be stored"})),
                }
            })
            .expect("submit");
        let job_id = initial["job_id"].as_str().expect("job id").to_string();
        started_rx.await.expect("job started");

        let cancelled = manager.cancel(&job_id).expect("cancel known job");
        assert_eq!(cancelled["state"], "cancelled");
        let finished_at = cancelled["finished_at"].clone();
        assert!(finished_at.is_u64());
        assert_eq!(cancelled["result"], Value::Null);
        assert_eq!(cancelled["error"], Value::Null);

        let repeated = manager.cancel(&job_id).expect("repeat cancel");
        assert_eq!(repeated["state"], "cancelled");
        assert_eq!(repeated["finished_at"], finished_at);

        let _ = release_tx.send(());
        tokio::task::yield_now().await;
        let status = manager.status(&job_id).expect("status");
        assert_eq!(status["state"], "cancelled");
        assert_eq!(status["result"], Value::Null);
        assert!(manager.status(&Uuid::new_v4().to_string()).is_none());
    }

    #[tokio::test]
    async fn completed_job_keeps_result_and_ignores_cancel() {
        let manager = Arc::new(JobManager::new());
        let initial = manager
            .submit("test_tool", |_cancel| async { Ok(json!({"result": 42})) })
            .expect("submit");
        let job_id = initial["job_id"].as_str().expect("job id").to_string();
        for _ in 0..100 {
            if let Some(status) = manager.status(&job_id)
                && status["state"] == "completed"
            {
                assert_eq!(status["result"]["result"], 42);
                let finished_at = status["finished_at"].clone();
                let cancelled = manager.cancel(&job_id).expect("cancel finished");
                assert_eq!(cancelled["state"], "completed");
                assert_eq!(cancelled["finished_at"], finished_at);
                assert_eq!(cancelled["result"]["result"], 42);
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("job did not complete");
    }

    #[tokio::test]
    async fn panicking_job_becomes_failed_with_error_and_finished_at() {
        let manager = JobManager::new();
        let initial = manager
            .submit("panic_tool", |_cancel| async move {
                panic!("injected job panic");
                #[allow(unreachable_code)]
                Ok(json!({}))
            })
            .expect("submit");
        let job_id = initial["job_id"].as_str().unwrap().to_string();
        let status = wait_terminal(&manager, &job_id).await;
        assert_eq!(status["state"], "failed");
        assert_eq!(status["error"]["code"], ERR_INTERNAL);
        assert!(status["error"]["message"].as_str().is_some_and(|text| !text.is_empty()));
        assert_eq!(status["result"], Value::Null);
        assert!(status["started_at"].is_u64());
        assert!(status["finished_at"].is_u64());
    }

    #[tokio::test]
    async fn oversized_job_result_fails_instead_of_storing_and_482k_result_fits_default() {
        let small = JobManager::with_limits(8, 1024);
        let initial = small
            .submit("large_tool", |_cancel| async {
                Ok(json!({"blob": "x".repeat(4096)}))
            })
            .expect("submit");
        let job_id = initial["job_id"].as_str().unwrap().to_string();
        let status = wait_terminal(&small, &job_id).await;
        assert_eq!(status["state"], "failed");
        assert_eq!(status["error"]["code"], ERR_RESULT_TOO_LARGE);
        assert_eq!(status["result"], Value::Null);
        assert!(status["finished_at"].is_u64());

        // Existing large-ish results (~482 KiB) keep working under defaults (8 MiB).
        let default_manager = JobManager::new();
        let initial = default_manager
            .submit("default_large", |_cancel| async {
                Ok(json!({"content": "y".repeat(482 * 1024)}))
            })
            .expect("submit");
        let job_id = initial["job_id"].as_str().unwrap().to_string();
        let status = wait_terminal(&default_manager, &job_id).await;
        assert_eq!(status["state"], "completed");
        assert_eq!(
            status["result"]["content"].as_str().unwrap().len(),
            482 * 1024
        );
    }

    #[tokio::test]
    async fn job_table_evicts_oldest_terminal_and_rejects_when_all_active() {
        let manager = JobManager::with_limits(2, 8 * 1024 * 1024);
        let mut ids = Vec::new();
        for index in 0..2 {
            let initial = manager
                .submit("done_tool", move |_cancel| async move { Ok(json!({"index": index})) })
                .expect("submit under limit");
            let id = initial["job_id"].as_str().unwrap().to_string();
            let status = wait_terminal(&manager, &id).await;
            assert_eq!(status["state"], "completed");
            ids.push(id);
        }
        assert_eq!(manager.len(), 2);

        // Third submission evicts the oldest completed job.
        let initial = manager
            .submit("third_tool", |_cancel| async { Ok(json!({"index": 2})) })
            .expect("submit evicts terminal");
        let third_id = initial["job_id"].as_str().unwrap().to_string();
        assert_eq!(wait_terminal(&manager, &third_id).await["state"], "completed");
        assert_eq!(manager.len(), 2);
        assert!(manager.status(&ids[0]).is_none(), "oldest terminal job should be evicted");
        assert!(manager.status(&ids[1]).is_some());
        assert!(manager.status(&third_id).is_some());

        // All-active table rejects new jobs without evicting active work.
        let active_manager = JobManager::with_limits(2, 1024 * 1024);
        let mut active_ids = Vec::new();
        for _ in 0..2 {
            let initial = active_manager
                .submit("blocked_tool", |cancel| async move {
                    cancel.cancelled().await;
                    Err(ToolError::cancelled())
                })
                .expect("active submit under limit");
            active_ids.push(initial["job_id"].as_str().unwrap().to_string());
        }
        let rejected = active_manager
            .submit("rejected_tool", |_cancel| async { Ok(json!({})) })
            .expect_err("all-active table must reject");
        assert_eq!(rejected.code, ERR_JOB_LIMIT_EXCEEDED);
        assert_eq!(active_manager.len(), 2);
        for id in &active_ids {
            assert!(active_manager.status(id).is_some(), "active job must not be evicted");
            assert_eq!(active_manager.cancel(id).unwrap()["state"], "cancelled");
        }
        // After cancellation, terminal entries can be evicted again.
        let replacement = active_manager
            .submit("replacement", |_cancel| async { Ok(json!({})) })
            .expect("terminal eviction frees capacity");
        let replacement_id = replacement["job_id"].as_str().unwrap().to_string();
        assert_eq!(wait_terminal(&active_manager, &replacement_id).await["state"], "completed");
    }
}
