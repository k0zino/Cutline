//! T09-B stdio MCP server and shared tool definitions.
//!
//! `cutline mcp serve [--data <dir>] [--verbose]` speaks newline-delimited
//! JSON-RPC 2.0 over stdin/stdout. The tool list and argument validation come
//! from one definition in [`tools`], reusing the T09-A application layer
//! (`project_open`/`project_locate`/`inspect_project`) and read-only render
//! exporters (`export_timeline`) without Pi session tokens, an HTTP server, or
//! `CUTLINE_URL`/`CUTLINE_INTERNAL_TOKEN`/`CUTLINE_PROJECT_ID`.
//!
//! Media/edit workflow is exposed only through the restricted action-based
//! `project_task` tool (open/import/view_frames/transcribe/apply_edit/preview/
//! export plus job_status/job_cancel), never as arbitrary shell/read/write
//! tools. Ordinary `apply_edit` goes through the B01 single-commit
//! application transaction (explicit fixed parent, request_id ledger replay
//! and top-level commit credential) and binds preview generation to the
//! committed revision UUID through the B02 worker entry points.
//!
//! Protocol notes for reviewers:
//! - Objects without an `id` are notifications and never produce responses
//!   (including malformed notifications); JSON parse failures return `-32700`.
//! - JSON-RPC batch arrays are accepted only after `initialize` negotiates
//!   `2025-03-26` or `2024-11-05`; `2025-06-18`/uninitialized/unknown reject arrays.
//! - Default transport limits live in [`server::TransportConfig`]
//!   (2 MiB input line, 32 MiB output JSON value excluding trailing newline,
//!   8 MiB job result, 64 jobs); tests can inject smaller limits via
//!   `McpServer::with_handler_and_config`.
//! - Known low-risk boundaries (no protocol behavior change):
//!   - panics are caught and turned into structured `-32603`/failed-job state,
//!     but Rust's default panic hook may still print panic text to stderr;
//!     stdout remains protocol JSON only;
//!   - `process` quiet/verbose diagnostics use a task-local scope on the request
//!     task; independent `tokio::spawn` tasks (such as future media jobs) do
//!     not inherit it and must re-enter the scope explicitly;
//!   - there is no total cap yet on batch element count, in-flight request count
//!     or stdout queue size (individual line/output/job-result/job-table bounds
//!     are enforced; future hardening should add these capacity limits).

pub mod jobs;
pub mod protocol;
pub mod server;
pub mod tools;

use std::{
    any::Any,
    future::Future,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    task::{Context, Poll},
};

pub use server::{
    DEFAULT_MAX_INPUT_LINE_BYTES, DEFAULT_MAX_JOB_RESULT_BYTES, DEFAULT_MAX_JOBS,
    DEFAULT_MAX_OUTPUT_BYTES, McpServer, TransportConfig,
};
pub use tools::{ApplicationHandler, ToolCall, ToolError, ToolFuture, ToolHandler};

/// Poll a future while catching panics thrown during any poll. The future is
/// dropped after a panic, so request/job state can be finalized as failed.
struct CatchUnwindFuture<F> {
    future: Pin<Box<F>>,
}

impl<F: Future> Future for CatchUnwindFuture<F> {
    type Output = Result<F::Output, Box<dyn Any + Send>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let future = &mut self.as_mut().get_mut().future;
        match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Err(payload) => Poll::Ready(Err(payload)),
        }
    }
}

/// Await a future and convert a panic during polling into `Err(payload)`.
pub(crate) async fn catch_unwind_future<F: Future>(future: F) -> Result<F::Output, Box<dyn Any + Send>> {
    CatchUnwindFuture { future: Box::pin(future) }.await
}
