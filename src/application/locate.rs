//! Standalone project location and `inspect` application operations (T09-A).
//!
//! These operations run in a fresh CLI process with an explicit workspace
//! folder and data directory. They never read `CUTLINE_URL`,
//! `CUTLINE_INTERNAL_TOKEN`, `CUTLINE_PROJECT_ID`, start an HTTP server, or
//! depend on an active Pi turn. The existing Pi session-token checks in
//! `src/api.rs` remain untouched.
//!
//! ## Data directory resolution
//!
//! 1. Explicit `--data <dir>` (non-blank; expanded with [`expand_cli_path`],
//!    which preserves leading/trailing spaces and only expands `~` / `~/` /
//!    `~\` prefixes and relative paths against the current working directory).
//! 2. Non-empty `CUTLINE_DATA` environment variable (raw path, same as
//!    `main.rs`; an empty value means unset, a whitespace-only value is
//!    rejected with `invalid_arguments` instead of creating a blank directory).
//! 3. Default `data` relative to the current working directory (the
//!    non-desktop server default in `main.rs`).
//!
//! `Locate` and `inspect` do not create the data directory when it (or its
//! `projects/` subdirectory) does not exist; they return `project_not_found`
//! without touching disk. `open` creates the data directory through
//! `Store::open_quiet` only after the workspace directory has been authorized.
//!
//! ## Workspace directory authorization
//!
//! `<folder>` is mandatory and blank input (`trim().is_empty()`) is rejected
//! (never falls back to the current directory or home). A non-blank argument is
//! expanded with [`expand_cli_path`] so genuine leading/trailing spaces in a
//! directory name are preserved; it then goes through canonicalization and
//! `workspace_sync::validate_workspace_dir`. Rejected cases share the stable
//! error code `unauthorized_directory`:
//!
//! - path missing / cannot be canonicalized / cannot be accessed;
//! - path is a regular file, not a directory;
//! - filesystem root;
//! - the data directory itself or any descendant after symlink
//!   canonicalization (including relative paths and symlinks that resolve
//!   inside the data directory);
//! - any other rule enforced by `validate_workspace_dir`.
//!
//! The returned `workspace_dir` is always the canonical path. Relative input
//! paths are expanded against the current working directory, and `~` follows
//! `platform::home_dir`. Binding lookup uses `Store::find_by_workspace_dir`
//! with that canonical path, matching the canonical `workspace_dir` written by
//! the API and `bind_startup_workspace`.
//!
//! ## Open/create semantics
//!
//! `open_project` reuses an existing binding (syncing with `bind_dir = None`
//! so an unchanged empty directory does not rewrite `project.json`). Otherwise
//! it creates a project named from the folder's basename, binds it with
//! `sync_workspace_locked(..., Some(workspace_dir))`, and reports
//! `created = true`. `locate_project` and `inspect_project_at` never create a
//! project, never scan/sync, and never create the data directory.
//!
//! ## Store lock, owner routing and two layers (B07/K4)
//!
//! Operations are split into two layers:
//!
//! - **Existing Store/Workspace layer** ([`locate_project_with_store`],
//!   [`inspect_project_with_store`], [`open_project_with_store`]): runs directly
//!   against a live [`Store`]/[`Workspace`] already owned by the desktop/local
//!   service or MCP process. It never calls `Store::open`, never creates the
//!   data directory, and therefore never takes `.lock` again or triggers
//!   interrupted-running-turn recovery. The owner transport
//!   (`src/session/transport/owner.rs`) calls these functions for read-only
//!   requests; B08 can build write operations on the same layer.
//! - **Standalone layer** ([`locate_project`], [`inspect_project_at`],
//!   [`open_project`]): resolves/authorizes the CLI path and opens
//!   `Store::open_quiet` itself. `open` always stays standalone here (B08 owns
//!   write routing). Read-only `locate`/`inspect` first try the standalone
//!   store; if `.lock` is held they wait a bounded time and continuously
//!   rediscover the owner endpoint for the same data directory through the
//!   trusted local channel. If the owner answers, its live Store/Workspace is
//!   used without a second `Store::open`; if `.lock` is released meanwhile the
//!   standalone path is used. If the lock remains and no trustworthy owner is
//!   reachable, the existing `store_locked` error is preserved (when no
//!   endpoint exists/is reachable); unsafe/occupied/mismatched endpoints return
//!   their structured endpoint error instead.
//!
//! `Store::open_quiet` takes the exclusive `.lock` file in the data directory
//! (and may create it / recover an interrupted `running` turn exactly like
//! `Store::open`) but suppresses sibling-project warnings so CLI stdout/stderr
//! stay pure JSON. The owner path never opens the store again, so a running
//! turn in the live service is never recovered/written by an external read.

use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    application::{
        ApplicationError,
        inspect::{self, InspectProjectContent, InspectProjectRequest, ProjectContext},
    },
    media::Engines,
    platform,
    project::Project,
    session::{
        lease::{LeaseError, WorkspaceLease},
        transport::{
            TransportError,
            owner::{
                ERR_DATA_DIR_MISMATCH, ERR_OWNER_BUSY, ERR_OWNER_IDENTITY_MISMATCH,
                ERR_OWNER_SHUTDOWN, ERR_OWNER_TIMEOUT, ERR_OWNER_UNAVAILABLE,
                ERR_PROTOCOL_VERSION_MISMATCH, OwnerClient, OwnerError, PinnedWorkspaceLease,
            },
        },
    },
    store::{STORE_LOCKED_CONTEXT, Store},
    time::Rate,
    workspace_sync,
};

pub const ERR_INVALID_ARGUMENTS: &str = "invalid_arguments";
pub const ERR_UNAUTHORIZED_DIRECTORY: &str = "unauthorized_directory";
pub const ERR_PROJECT_NOT_FOUND: &str = "project_not_found";
pub const ERR_PROJECT_MISMATCH: &str = "project_mismatch";
pub const ERR_STORE_LOCKED: &str = "store_locked";
pub const ERR_STORE_OPEN: &str = "store_open";
pub const ERR_WORKSPACE_SYNC: &str = "workspace_sync";
pub const ERR_WORKSPACE_BUSY: &str = "workspace_busy";
pub const ERR_WORKSPACE_STALE: &str = "workspace_stale";
pub const ERR_WORKSPACE_LEASE: &str = "workspace_lease_error";
pub const ERR_INTERNAL: &str = "internal";
pub const ERR_ENDPOINT_UNSAFE: &str = "endpoint_unsafe";
pub const ERR_ENDPOINT_BUSY: &str = "endpoint_busy";
pub const ERR_ENDPOINT_PATH_TOO_LONG: &str = "endpoint_path_too_long";
pub const ERR_SERVER_UNAVAILABLE: &str = "server_unavailable";
pub const ERR_TIMEOUT: &str = "timeout";
pub const ERR_DISCONNECTED: &str = "disconnected";
pub const ERR_PROTOCOL_ERROR: &str = "protocol_error";
pub const ERR_DATA_DIR_UNAVAILABLE: &str = "data_dir_unavailable";
pub const ERR_UNSUPPORTED_PLATFORM: &str = "unsupported_platform";
pub const ERR_IO: &str = "io_error";
pub const ERR_OWNER: &str = "owner_error";

const READ_REDISCOVERY_TIMEOUT: Duration = Duration::from_millis(600);
const READ_REDISCOVERY_POLL: Duration = Duration::from_millis(20);
const OWNER_CONNECT_TIMEOUT: Duration = Duration::from_millis(300);

/// Stable summary of a project's current revision (`null` when no revision exists).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionSummary {
    pub id: Uuid,
    pub number: usize,
}

/// Stable project summary shared by open/locate/inspect and the future MCP layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub id: Uuid,
    pub name: String,
    pub workspace_dir: PathBuf,
    pub version_count: usize,
    pub current_revision: Option<RevisionSummary>,
    /// Present only for `project.open` (`true` when the project was created).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<bool>,
}

impl ProjectSummary {
    pub fn from_project(project: &Project, workspace_dir: &Path, created: Option<bool>) -> Self {
        let current_revision = project.current().map(|revision| RevisionSummary {
            id: revision.id,
            number: revision.number,
        });
        Self {
            id: project.id,
            name: project.name.clone(),
            workspace_dir: workspace_dir.to_path_buf(),
            version_count: project.revisions.len(),
            current_revision,
            created,
        }
    }
}

/// Result of locating an already-bound project without scanning or creating anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectLocation {
    pub project: ProjectSummary,
    pub data_dir: PathBuf,
}

/// Result of opening (locating or creating + binding) an explicit workspace folder.
#[derive(Debug, Clone)]
pub struct OpenOutcome {
    pub project: ProjectSummary,
    pub data_dir: PathBuf,
}

/// CLI-facing options for the read-only inspect operation.
#[derive(Debug, Clone, Default)]
pub struct InspectOptions {
    pub compact: bool,
    /// Only `"json"` is supported when provided (matches `inspect_project`'s `detail`).
    pub detail: Option<String>,
    /// Optional expected project id; mismatch fails with `project_mismatch`.
    pub expected_project: Option<Uuid>,
}

/// Result of executing the read-only inspect application operation.
#[derive(Debug, Clone)]
pub struct InspectOutcome {
    pub project: ProjectSummary,
    pub data_dir: PathBuf,
    pub summary: String,
    pub content: InspectProjectContent,
}

fn invalid_arguments(message: impl Into<String>) -> ApplicationError {
    ApplicationError::new(ERR_INVALID_ARGUMENTS, message)
}

fn project_not_found() -> ApplicationError {
    ApplicationError::new(ERR_PROJECT_NOT_FOUND, "当前数据目录中没有绑定到此工作区的项目")
}

fn unauthorized(message: impl Into<String>) -> ApplicationError {
    ApplicationError::new(ERR_UNAUTHORIZED_DIRECTORY, message)
}

/// Expand a CLI path while preserving the original argument bytes.
///
/// Unlike `workspace_sync::expand_user_path` (which trims leading/trailing
/// whitespace), this keeps the raw path so real directories such as `padded `
/// are not silently rewritten to `padded`. Only these rules apply:
/// - exact `~` -> home directory (when known);
/// - raw prefix `~/` or `~\` -> home joined with the untouched remainder;
/// - relative path -> current working directory joined with the untouched path;
/// - absolute path -> used as-is.
///
/// Callers remain responsible for rejecting blank input via `trim().is_empty()`.
pub fn expand_cli_path(raw: &str) -> PathBuf {
    if raw == "~"
        && let Some(home) = platform::home_dir()
    {
        return home;
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = platform::home_dir()
    {
        return home.join(rest);
    }
    let path = PathBuf::from(raw);
    if path.is_relative()
        && let Ok(cwd) = env::current_dir()
    {
        return cwd.join(path);
    }
    path
}

/// Resolve the data directory for a CLI invocation (see module docs for precedence).
pub fn resolve_data_dir(explicit: Option<&str>) -> Result<PathBuf, ApplicationError> {
    if let Some(raw) = explicit {
        if raw.trim().is_empty() {
            return Err(invalid_arguments("--data 参数值不能为空"));
        }
        return Ok(expand_cli_path(raw));
    }
    if let Some(value) = env::var_os("CUTLINE_DATA").filter(|value| !value.is_empty()) {
        if value.to_str().is_some_and(|text| text.trim().is_empty()) {
            return Err(invalid_arguments("CUTLINE_DATA 不能只包含空白字符"));
        }
        return Ok(PathBuf::from(value));
    }
    Ok(PathBuf::from("data"))
}

/// Authorize an explicitly supplied workspace folder and return its canonical path.
///
/// The folder argument must be non-blank. The rules mirror
/// `workspace_sync::validate_workspace_dir`, with stable error messages and the
/// single error code `unauthorized_directory` for every rejected path.
pub fn authorize_workspace_dir(folder_raw: &str, data_dir: &Path) -> Result<PathBuf, ApplicationError> {
    if folder_raw.trim().is_empty() {
        return Err(invalid_arguments("缺少工作区目录参数"));
    }
    let expanded = expand_cli_path(folder_raw);
    let canon = workspace_sync::clean_canonical_path(&expanded)
        .map_err(|_| unauthorized("工作区目录不存在或无法访问"))?;
    if !canon.is_dir() {
        return Err(unauthorized("工作区目录不是文件夹"));
    }
    if canon.parent().is_none() {
        return Err(unauthorized("不能将磁盘根目录设为剪辑工作区"));
    }
    if let Ok(canon_data) = workspace_sync::clean_canonical_path(data_dir)
        && canon.starts_with(&canon_data)
    {
        return Err(unauthorized("不能将 Cutline 数据目录或其子目录设为剪辑工作区"));
    }
    // Re-run the existing shared validator so CLI rules cannot drift from API/startup rules.
    workspace_sync::validate_workspace_dir(&expanded, data_dir)
        .map_err(|_| unauthorized("工作区目录未获授权"))?;
    Ok(canon)
}

fn is_store_lock_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.to_string().contains(STORE_LOCKED_CONTEXT))
}

fn store_locked_error() -> ApplicationError {
    ApplicationError::new(ERR_STORE_LOCKED, "Cutline 数据目录正被另一个进程使用")
}

fn store_open_error() -> ApplicationError {
    ApplicationError::new(ERR_STORE_OPEN, "无法打开 Cutline 数据目录")
}

fn open_store(data_dir: &Path) -> Result<Store, ApplicationError> {
    Store::open_quiet(data_dir).map_err(|error| {
        if is_store_lock_error(&error) {
            store_locked_error()
        } else {
            store_open_error()
        }
    })
}

/// Validate an existing data directory for read-only operations without creating it.
fn ensure_existing_data_dir(data_dir: &Path) -> Result<(), ApplicationError> {
    if !data_dir.exists() {
        return Err(project_not_found());
    }
    if !data_dir.is_dir() {
        return Err(store_open_error());
    }
    if !data_dir.join("projects").is_dir() {
        return Err(project_not_found());
    }
    Ok(())
}

enum ReadAccess {
    Standalone(Store),
    Owner(OwnerClient),
}

fn owner_error_retryable(error: &OwnerError) -> bool {
    match error {
        OwnerError::Transport(TransportError::ServerUnavailable { .. })
        | OwnerError::Transport(TransportError::EndpointBusy { .. })
        | OwnerError::Transport(TransportError::Timeout { .. })
        | OwnerError::Transport(TransportError::Disconnected { .. }) => true,
        OwnerError::Transport(TransportError::Io { source, .. }) => matches!(
            source.kind(),
            std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::ConnectionRefused
        ),
        OwnerError::Remote(error) => matches!(
            error.code.as_str(),
            ERR_OWNER_UNAVAILABLE | ERR_OWNER_SHUTDOWN | ERR_OWNER_BUSY
        ),
        _ => false,
    }
}

fn static_owner_code(code: &str) -> &'static str {
    match code {
        ERR_INVALID_ARGUMENTS => ERR_INVALID_ARGUMENTS,
        ERR_UNAUTHORIZED_DIRECTORY => ERR_UNAUTHORIZED_DIRECTORY,
        ERR_PROJECT_NOT_FOUND => ERR_PROJECT_NOT_FOUND,
        ERR_PROJECT_MISMATCH => ERR_PROJECT_MISMATCH,
        ERR_STORE_LOCKED => ERR_STORE_LOCKED,
        ERR_STORE_OPEN => ERR_STORE_OPEN,
        ERR_WORKSPACE_SYNC => ERR_WORKSPACE_SYNC,
        ERR_WORKSPACE_BUSY => ERR_WORKSPACE_BUSY,
        ERR_WORKSPACE_STALE => ERR_WORKSPACE_STALE,
        ERR_WORKSPACE_LEASE => ERR_WORKSPACE_LEASE,
        ERR_INTERNAL => ERR_INTERNAL,
        ERR_ENDPOINT_UNSAFE => ERR_ENDPOINT_UNSAFE,
        ERR_ENDPOINT_BUSY => ERR_ENDPOINT_BUSY,
        ERR_ENDPOINT_PATH_TOO_LONG => ERR_ENDPOINT_PATH_TOO_LONG,
        ERR_SERVER_UNAVAILABLE => ERR_SERVER_UNAVAILABLE,
        ERR_TIMEOUT => ERR_TIMEOUT,
        ERR_DISCONNECTED => ERR_DISCONNECTED,
        ERR_PROTOCOL_ERROR => ERR_PROTOCOL_ERROR,
        ERR_PROTOCOL_VERSION_MISMATCH => ERR_PROTOCOL_VERSION_MISMATCH,
        ERR_DATA_DIR_MISMATCH => ERR_DATA_DIR_MISMATCH,
        ERR_OWNER_IDENTITY_MISMATCH => ERR_OWNER_IDENTITY_MISMATCH,
        ERR_DATA_DIR_UNAVAILABLE => ERR_DATA_DIR_UNAVAILABLE,
        ERR_UNSUPPORTED_PLATFORM => ERR_UNSUPPORTED_PLATFORM,
        ERR_IO => ERR_IO,
        ERR_OWNER_BUSY => ERR_OWNER_BUSY,
        ERR_OWNER_SHUTDOWN => ERR_OWNER_SHUTDOWN,
        ERR_OWNER_UNAVAILABLE => ERR_OWNER_UNAVAILABLE,
        ERR_OWNER_TIMEOUT => ERR_OWNER_TIMEOUT,
        "response_too_large" => "response_too_large",
        "line_too_large" => "line_too_large",
        "unknown_method" => "unknown_method",
        "invalid_request" => ERR_INVALID_ARGUMENTS,
        _ => ERR_OWNER,
    }
}

fn transport_owner_error(transport: &TransportError) -> ApplicationError {
    match transport {
        TransportError::EndpointUnsafe { .. } => {
            ApplicationError::new(ERR_ENDPOINT_UNSAFE, "本地 Cutline 服务端点不安全")
        }
        TransportError::EndpointBusy { .. } => {
            ApplicationError::new(ERR_ENDPOINT_BUSY, "本地 Cutline 服务端点已被占用")
        }
        TransportError::EndpointPathTooLong { .. } => {
            ApplicationError::new(ERR_ENDPOINT_PATH_TOO_LONG, "本地 Cutline 服务端点路径过长")
        }
        TransportError::ServerUnavailable { .. } => {
            ApplicationError::new(ERR_SERVER_UNAVAILABLE, "本地 Cutline 服务不可用")
        }
        TransportError::Timeout { .. } => {
            ApplicationError::new(ERR_TIMEOUT, "本地 Cutline 服务请求超时")
        }
        TransportError::Disconnected { .. } => {
            ApplicationError::new(ERR_DISCONNECTED, "本地 Cutline 服务连接已断开")
        }
        TransportError::Protocol { .. } => {
            ApplicationError::new(ERR_PROTOCOL_ERROR, "本地 Cutline 服务协议错误")
        }
        TransportError::Rpc { error } => ApplicationError::new(
            static_owner_code(&error.code),
            error.message.clone(),
        ),
        TransportError::InvalidConfig(_) | TransportError::InvalidRequest(_) => {
            ApplicationError::new(ERR_INVALID_ARGUMENTS, "本机服务通道请求参数无效")
        }
        TransportError::Unsupported { .. } => {
            ApplicationError::new(ERR_UNSUPPORTED_PLATFORM, "当前平台不支持本机服务通道")
        }
        TransportError::Io { .. } => {
            ApplicationError::new(ERR_IO, "本地 Cutline 服务通信失败")
        }
    }
}

pub(crate) fn map_owner_error(error: &OwnerError) -> ApplicationError {
    match error {
        OwnerError::Transport(transport) => transport_owner_error(transport),
        OwnerError::EndpointUnsafe { .. } => {
            ApplicationError::new(ERR_ENDPOINT_UNSAFE, "本地 Cutline 服务端点不安全")
        }
        OwnerError::DataDirUnavailable { .. } => {
            ApplicationError::new(ERR_DATA_DIR_UNAVAILABLE, "无法访问 Cutline 数据目录")
        }
        OwnerError::WorkspaceBusy { .. } => {
            ApplicationError::new(ERR_WORKSPACE_BUSY, "工作区已被另一个 Cutline 所有者占用")
        }
        OwnerError::WorkspaceStale { .. } => {
            ApplicationError::new(ERR_WORKSPACE_STALE, "工作区路径已被替换或旧租约已失效")
        }
        OwnerError::WorkspaceLease { .. } => {
            ApplicationError::new(ERR_WORKSPACE_LEASE, "无法取得工作区独占租约")
        }
        OwnerError::Remote(rpc) => {
            ApplicationError::new(static_owner_code(&rpc.code), rpc.message.clone())
        }
        OwnerError::Protocol { code, message } => {
            ApplicationError::new(static_owner_code(code), message.clone())
        }
        OwnerError::InvalidConfig(_) => {
            ApplicationError::new(ERR_INVALID_ARGUMENTS, "本机服务通道配置无效")
        }
        OwnerError::Unsupported { .. } => {
            ApplicationError::new(ERR_UNSUPPORTED_PLATFORM, "当前平台不支持本机服务通道")
        }
        OwnerError::Thread(_) => {
            ApplicationError::new(ERR_OWNER, "本机服务通道启动失败")
        }
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn geteuid() -> u32;
}

/// Read-only standalone access must not serve a workspace whose exclusive
/// owner lease is currently held by another service/data directory. Probing
/// validates the existing `.cutline` directory/lease file metadata and uses
/// the existing lock file only when it already exists; it never creates,
/// truncates or rewrites `.cutline` files. A missing lease file means no
/// service owner holds that workspace.
/// Public-within-crate read-only probe used by API Clear/manage paths to avoid
/// touching a workspace currently owned by another service without creating
/// `.cutline` files.
pub(crate) fn ensure_workspace_available(workspace_dir: &Path) -> Result<(), ApplicationError> {
    ensure_workspace_not_owned_for_read(workspace_dir)
}

fn ensure_workspace_not_owned_for_read(workspace_dir: &Path) -> Result<(), ApplicationError> {
    let lease_dir = workspace_dir.join(crate::session::lease::LEASE_DIR);
    let dir_metadata = match fs::symlink_metadata(&lease_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => {
            return Err(ApplicationError::new(
                ERR_WORKSPACE_LEASE,
                "无法检查工作区独占租约",
            ));
        }
    };
    if dir_metadata.file_type().is_symlink() || !dir_metadata.file_type().is_dir() {
        return Err(ApplicationError::new(
            ERR_WORKSPACE_LEASE,
            "工作区租约目录不安全",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let euid = unsafe { geteuid() };
        let mode = dir_metadata.permissions().mode() & 0o777;
        if dir_metadata.uid() != euid || mode != 0o700 {
            return Err(ApplicationError::new(
                ERR_WORKSPACE_LEASE,
                "工作区租约目录权限或属主不安全",
            ));
        }
    }
    let path = WorkspaceLease::lease_path(workspace_dir);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => {
            return Err(ApplicationError::new(
                ERR_WORKSPACE_LEASE,
                "无法检查工作区独占租约",
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(ApplicationError::new(
            ERR_WORKSPACE_LEASE,
            "工作区租约路径不安全",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let euid = unsafe { geteuid() };
        let mode = metadata.permissions().mode() & 0o777;
        if metadata.uid() != euid || metadata.nlink() > 1 || mode & 0o077 != 0 {
            return Err(ApplicationError::new(
                ERR_WORKSPACE_LEASE,
                "工作区租约文件权限或属主不安全",
            ));
        }
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|_| ApplicationError::new(ERR_WORKSPACE_LEASE, "无法检查工作区独占租约"))?;
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(())
        }
        Err(fs::TryLockError::WouldBlock) => Err(ApplicationError::new(
            ERR_WORKSPACE_BUSY,
            "工作区已被另一个 Cutline 所有者占用",
        )),
        Err(fs::TryLockError::Error(_)) => Err(ApplicationError::new(
            ERR_WORKSPACE_LEASE,
            "无法检查工作区独占租约",
        )),
    }
}

fn owner_discovery_failure(error: &OwnerError) -> ApplicationError {
    match error {
        OwnerError::Transport(TransportError::ServerUnavailable { .. })
        | OwnerError::Transport(TransportError::Disconnected { .. }) => store_locked_error(),
        other => map_owner_error(other),
    }
}

/// Acquire read access: standalone `Store::open_quiet` first, else bounded
/// wait/rediscovery of the owner endpoint for the same data directory.
async fn open_read_access(data_dir: &Path) -> Result<ReadAccess, ApplicationError> {
    let deadline = Instant::now() + READ_REDISCOVERY_TIMEOUT;
    let mut last_owner_error: Option<OwnerError> = None;
    loop {
        match Store::open_quiet(data_dir) {
            Ok(store) => return Ok(ReadAccess::Standalone(store)),
            Err(error) if is_store_lock_error(&error) => {}
            Err(_) => return Err(store_open_error()),
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining <= READ_REDISCOVERY_POLL
            && let Some(previous) = &last_owner_error
        {
            return Err(owner_discovery_failure(previous));
        }
        let connect_timeout = if remaining.is_zero() {
            Duration::from_millis(1)
        } else {
            remaining.min(OWNER_CONNECT_TIMEOUT)
        };
        let owner_error = match OwnerClient::connect_with_timeout(data_dir, connect_timeout) {
            Ok(mut client) => {
                // The connect budget only bounds connect itself; ping and the
                // subsequent locate/inspect request share the same absolute
                // discovery deadline so slow-drip endpoints cannot extend it.
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    OwnerError::Transport(TransportError::Timeout {
                        operation: "read",
                        timeout_ms: 0,
                    })
                } else {
                    let ping_result = client
                        .set_timeout(remaining.max(Duration::from_millis(1)))
                        .and_then(|_| client.ping());
                    match ping_result {
                        Ok(_) => {
                            let remaining = deadline.saturating_duration_since(Instant::now());
                            if remaining.is_zero() {
                                return Err(owner_discovery_failure(&OwnerError::Transport(
                                    TransportError::Timeout {
                                        operation: "read",
                                        timeout_ms: 0,
                                    },
                                )));
                            }
                            if let Err(error) =
                                client.set_timeout(remaining.max(Duration::from_millis(1)))
                            {
                                return Err(map_owner_error(&error));
                            }
                            return Ok(ReadAccess::Owner(client));
                        }
                        Err(error) => error,
                    }
                }
            }
            Err(error) => error,
        };
        if !owner_error_retryable(&owner_error) {
            return Err(map_owner_error(&owner_error));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining <= READ_REDISCOVERY_POLL {
            // A final ping can exhaust the shared deadline. Preserve the
            // owner's explicit busy/shutdown/unavailable reply in that case.
            if matches!(
                owner_error,
                OwnerError::Transport(TransportError::Timeout { .. })
            ) && let Some(previous @ OwnerError::Remote(_)) = &last_owner_error
            {
                return Err(map_owner_error(previous));
            }
            return Err(owner_discovery_failure(&owner_error));
        }
        last_owner_error = Some(owner_error);
        tokio::time::sleep(READ_REDISCOVERY_POLL).await;
    }
}

fn workspace_title(workspace_dir: &Path) -> String {
    workspace_dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(|s| s.chars().filter(|c| !c.is_control()).take(64).collect::<String>())
        .unwrap_or_default()
}

async fn locate_project_bound(
    store: &Store,
    workspace_dir: &Path,
) -> Result<ProjectLocation, ApplicationError> {
    let workspace = store
        .find_by_workspace_dir(workspace_dir)
        .await
        .ok_or_else(project_not_found)?;
    let snapshot = workspace.snapshot().await;
    let project = ProjectSummary::from_project(&snapshot, workspace_dir, None);
    Ok(ProjectLocation {
        project,
        data_dir: store.data_dir().to_path_buf(),
    })
}

/// Locate an existing project using an already-open Store (existing-handle layer).
///
/// Never opens the store again, never creates the data directory or projects,
/// never scans/syncs and never triggers running-turn recovery.
pub async fn locate_project_with_store(
    store: &Store,
    folder_raw: &str,
) -> Result<ProjectLocation, ApplicationError> {
    let workspace_dir = authorize_workspace_dir(folder_raw, store.data_dir())?;
    locate_project_bound(store, &workspace_dir).await
}

/// Locate an existing project bound to the canonical workspace folder.
///
/// Standalone entrypoint: never creates a project, never scans or syncs
/// workspace files, and returns `project_not_found` when the folder is unbound
/// or the data directory has no projects yet. When `.lock` is held by a live
/// owner service with a trusted local endpoint, the read-only request is routed
/// to that service's existing Store/Workspace.
pub async fn locate_project(
    folder_raw: &str,
    data_dir: &Path,
) -> Result<ProjectLocation, ApplicationError> {
    let workspace_dir = authorize_workspace_dir(folder_raw, data_dir)?;
    ensure_existing_data_dir(data_dir)?;
    match open_read_access(data_dir).await? {
        ReadAccess::Standalone(store) => {
            ensure_workspace_not_owned_for_read(&workspace_dir)?;
            locate_project_bound(&store, &workspace_dir).await
        }
        ReadAccess::Owner(mut client) => {
            let canonical = workspace_dir.to_str().ok_or_else(|| {
                ApplicationError::new(ERR_INTERNAL, "工作区路径无法编码为本机请求")
            })?;
            let location = client.locate_project(canonical).map_err(|error| map_owner_error(&error))?;
            if location.project.workspace_dir != workspace_dir {
                return Err(ApplicationError::new(ERR_PROJECT_MISMATCH, "本机服务返回的工作区不匹配"));
            }
            Ok(location)
        }
    }
}

fn acquire_workspace_lease(workspace_dir: &Path) -> Result<PinnedWorkspaceLease, ApplicationError> {
    PinnedWorkspaceLease::acquire_for_path(workspace_dir).map_err(|error| match error {
        LeaseError::Busy { .. } => ApplicationError::new(
            ERR_WORKSPACE_BUSY,
            "工作区已被另一个 Cutline 进程占用",
        ),
        LeaseError::Io { .. } => ApplicationError::new(
            ERR_WORKSPACE_LEASE,
            "无法取得工作区独占租约",
        ),
    })
}

pub(crate) const WORKSPACE_SYNC_COMMITTED_FILE: &str = ".workspace-sync-committed";
const WORKSPACE_SYNC_RECEIPT_FILE: &str = ".workspace-sync-receipt";
const WORKSPACE_SYNC_MARKER_PREFIX: &str = "cutline.workspace-sync.v1 ";
const WORKSPACE_SYNC_LEGACY_MARKER: &[u8] = b"1\n";
#[cfg(all(unix, target_os = "macos"))]
const MARKER_O_NOFOLLOW: i32 = 0x0100;
#[cfg(all(unix, target_os = "linux"))]
const MARKER_O_NOFOLLOW: i32 = 0o400000;
#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
const MARKER_O_NOFOLLOW: i32 = 0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkspaceSyncFileState {
    Valid,
    LegacyCompatible,
    Missing,
    Damaged(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkerMode {
    Safe,
    GroupWritable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceSyncEvidence {
    marker: WorkspaceSyncFileState,
    receipt: WorkspaceSyncFileState,
}

impl WorkspaceSyncEvidence {
    pub(crate) fn committed(&self) -> bool {
        matches!(
            self.marker,
            WorkspaceSyncFileState::Valid | WorkspaceSyncFileState::LegacyCompatible
        ) || matches!(self.receipt, WorkspaceSyncFileState::Valid)
    }

    pub(crate) fn legacy_marker(&self) -> bool {
        matches!(self.marker, WorkspaceSyncFileState::LegacyCompatible)
    }

    pub(crate) fn anomaly(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let WorkspaceSyncFileState::Damaged(reason) = &self.marker {
            parts.push(format!("committed marker: {reason}"));
        }
        if let WorkspaceSyncFileState::Damaged(reason) = &self.receipt {
            parts.push(format!("commit receipt: {reason}"));
        }
        if matches!(self.marker, WorkspaceSyncFileState::Missing)
            && matches!(self.receipt, WorkspaceSyncFileState::Valid)
        {
            parts.push("committed marker 缺失，但 commit receipt 有效".into());
        }
        if matches!(self.marker, WorkspaceSyncFileState::Valid)
            && matches!(self.receipt, WorkspaceSyncFileState::Missing)
        {
            parts.push("commit receipt 缺失（不阻断兼容读取）".into());
        }
        if matches!(self.marker, WorkspaceSyncFileState::LegacyCompatible) {
            parts.push("检测到旧版同步完成标记，待安全升级".into());
        }
        if parts.is_empty() { None } else { Some(parts.join("; ")) }
    }

    pub(crate) fn unconfirmed_damage(&self) -> Option<String> {
        if self.committed() {
            return None;
        }
        match (&self.marker, &self.receipt) {
            (WorkspaceSyncFileState::Damaged(reason), _) => Some(reason.clone()),
            (_, WorkspaceSyncFileState::Damaged(reason)) => Some(reason.clone()),
            _ => None,
        }
    }

    pub(crate) fn cleanup_eligible(&self) -> bool {
        matches!(self.marker, WorkspaceSyncFileState::Valid)
            && matches!(
                self.receipt,
                WorkspaceSyncFileState::Valid | WorkspaceSyncFileState::Missing
            )
    }
}

fn workspace_marker_content(workspace: &crate::store::Workspace) -> Result<Vec<u8>, String> {
    let id = workspace
        .dir
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.parse::<Uuid>().ok())
        .ok_or_else(|| "项目数据目录无法确认项目 ID".to_owned())?;
    Ok(format!("{WORKSPACE_SYNC_MARKER_PREFIX}{id}\n").into_bytes())
}

fn validate_marker_parent_directory(
    workspace: &crate::store::Workspace,
) -> Result<fs::Metadata, String> {
    let metadata = fs::symlink_metadata(&workspace.dir)
        .map_err(|error| format!("无法检查项目数据目录：{error}"))?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() || !file_type.is_dir() {
        return Err("项目数据目录不是普通目录".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != unsafe { geteuid() } {
            return Err("项目数据目录属主与当前用户不一致".into());
        }
        let mode = metadata.mode() & 0o777;
        if mode & 0o002 != 0 {
            return Err(format!("项目数据目录允许其他用户写入（{mode:o}）"));
        }
    }
    Ok(metadata)
}

fn validate_marker_metadata(
    metadata: &fs::Metadata,
    parent_metadata: &fs::Metadata,
) -> Result<MarkerMode, String> {
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err("是符号链接".into());
    }
    if !file_type.is_file() {
        return Err("不是普通文件".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err("是硬链接".into());
        }
        if metadata.uid() != unsafe { geteuid() } {
            return Err("属主与当前用户不一致".into());
        }
        let raw_mode = metadata.mode();
        let mode = raw_mode & 0o777;
        if raw_mode & 0o7000 != 0 {
            return Err(format!("含特殊权限位（{mode:o}）"));
        }
        if mode & 0o111 != 0 {
            return Err(format!("含执行位（{mode:o}）"));
        }
        if mode & 0o002 != 0 {
            return Err(format!("权限不安全（{mode:o}，world-writable）"));
        }
        if mode & 0o020 != 0 {
            // Only the exact legacy round-9 marker may carry a group-writable
            // bit, and only when the project data directory is owner-safe,
            // not world-writable, and shares the same group.
            if metadata.gid() != parent_metadata.gid() {
                return Err(format!("组可写但与项目数据目录属组不一致（{mode:o}）"));
            }
            return Ok(MarkerMode::GroupWritable);
        }
        return Ok(MarkerMode::Safe);
    }
    #[cfg(not(unix))]
    {
        let _ = parent_metadata;
        Ok(MarkerMode::Safe)
    }
}

#[cfg(unix)]
fn marker_file_identity(metadata: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

fn read_marker_file(
    workspace: &crate::store::Workspace,
    file_name: &str,
    allow_legacy: bool,
) -> WorkspaceSyncFileState {
    use std::io::Read as _;
    let parent_metadata = match validate_marker_parent_directory(workspace) {
        Ok(metadata) => metadata,
        Err(reason) => return WorkspaceSyncFileState::Damaged(reason),
    };
    let path = workspace.dir.join(file_name);
    let path_metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return WorkspaceSyncFileState::Missing;
        }
        Err(error) => {
            return WorkspaceSyncFileState::Damaged(format!("无法检查 {file_name}：{error}"));
        }
    };
    let mode = match validate_marker_metadata(&path_metadata, &parent_metadata) {
        Ok(mode) => mode,
        Err(reason) => return WorkspaceSyncFileState::Damaged(reason),
    };
    if !allow_legacy && matches!(mode, MarkerMode::GroupWritable) {
        return WorkspaceSyncFileState::Damaged(format!("权限不安全（组可写，{file_name}）"));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(MARKER_O_NOFOLLOW);
    }
    let mut file = match options.open(&path) {
        Ok(file) => file,
        Err(error) => {
            return WorkspaceSyncFileState::Damaged(format!("无法读取 {file_name}：{error}"));
        }
    };
    let file_metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            return WorkspaceSyncFileState::Damaged(format!("无法检查已打开 {file_name}：{error}"));
        }
    };
    let file_mode = match validate_marker_metadata(&file_metadata, &parent_metadata) {
        Ok(mode) => mode,
        Err(reason) => return WorkspaceSyncFileState::Damaged(reason),
    };
    if file_mode != mode {
        return WorkspaceSyncFileState::Damaged("检查期间文件权限被替换".into());
    }
    if !allow_legacy && matches!(file_mode, MarkerMode::GroupWritable) {
        return WorkspaceSyncFileState::Damaged(format!("权限不安全（组可写，{file_name}）"));
    }
    #[cfg(unix)]
    if marker_file_identity(&path_metadata) != marker_file_identity(&file_metadata) {
        return WorkspaceSyncFileState::Damaged("检查期间文件被替换".into());
    }
    let mut bytes = Vec::new();
    if let Err(error) = file.by_ref().take(257).read_to_end(&mut bytes) {
        return WorkspaceSyncFileState::Damaged(format!("读取 {file_name} 失败：{error}"));
    }
    if bytes.len() > 256 {
        return WorkspaceSyncFileState::Damaged("内容过长".into());
    }
    let expected = match workspace_marker_content(workspace) {
        Ok(content) => content,
        Err(reason) => return WorkspaceSyncFileState::Damaged(reason),
    };
    if bytes == expected {
        if matches!(mode, MarkerMode::GroupWritable) {
            return WorkspaceSyncFileState::Damaged("权限不安全（组可写，当前格式）".into());
        }
        WorkspaceSyncFileState::Valid
    } else if allow_legacy && bytes == WORKSPACE_SYNC_LEGACY_MARKER {
        // Legacy round-9 marker: exact "1\n", regular, owner-only/nlink=1,
        // parent safe; controlled group-writable 0660/0664 is accepted for
        // migration only and is atomically rewritten to v1+receipt (0600).
        WorkspaceSyncFileState::LegacyCompatible
    } else {
        WorkspaceSyncFileState::Damaged(format!("内容无效或未知（{} 字节）", bytes.len()))
    }
}

fn marker_target_allows_write(
    workspace: &crate::store::Workspace,
    file_name: &str,
    allow_legacy: bool,
) -> Result<(), String> {
    match read_marker_file(workspace, file_name, allow_legacy) {
        WorkspaceSyncFileState::Missing
        | WorkspaceSyncFileState::Valid
        | WorkspaceSyncFileState::LegacyCompatible => Ok(()),
        WorkspaceSyncFileState::Damaged(reason) => {
            Err(format!("{file_name} 异常，拒绝写入：{reason}"))
        }
    }
}

fn atomic_write_marker_file(
    workspace: &crate::store::Workspace,
    file_name: &str,
    content: &[u8],
    allow_legacy: bool,
) -> Result<(), String> {
    use std::io::Write as _;
    let directory = &workspace.dir;
    let directory_metadata = validate_marker_parent_directory(workspace)?;
    marker_target_allows_write(workspace, file_name, allow_legacy)?;
    let temp_path = directory.join(format!("{file_name}.{}.tmp", Uuid::new_v4().simple()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(MARKER_O_NOFOLLOW);
    }
    let mut file = options
        .open(&temp_path)
        .map_err(|error| format!("无法创建 {file_name} 临时文件：{error}"))?;
    let result = (|| -> Result<(), String> {
        file.write_all(content)
            .map_err(|error| format!("写入 {file_name} 临时文件失败：{error}"))?;
        file.flush()
            .map_err(|error| format!("刷新 {file_name} 临时文件失败：{error}"))?;
        file.sync_all()
            .map_err(|error| format!("同步 {file_name} 临时文件失败：{error}"))?;
        let metadata = file
            .metadata()
            .map_err(|error| format!("检查 {file_name} 临时文件失败：{error}"))?;
        validate_marker_metadata(&metadata, &directory_metadata)
            .map_err(|reason| format!("{file_name} 临时文件异常：{reason}"))?;
        // Re-check the target immediately before the atomic rename. The
        // rename itself replaces only the directory entry and never follows a
        // symlink or mutates a hard-linked victim inode.
        marker_target_allows_write(workspace, file_name, allow_legacy)?;
        fs::rename(&temp_path, directory.join(file_name))
            .map_err(|error| format!("发布 {file_name} 失败：{error}"))?;
        #[cfg(unix)]
        {
            let directory_file = fs::File::open(directory)
                .map_err(|error| format!("打开项目数据目录失败：{error}"))?;
            directory_file
                .sync_all()
                .map_err(|error| format!("同步项目数据目录失败：{error}"))?;
        }
        Ok(())
    })();
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

pub(crate) fn mark_workspace_sync_committed(
    workspace: &crate::store::Workspace,
) -> Result<(), String> {
    let content = workspace_marker_content(workspace)?;
    // Validate both targets before writing anything so a damaged marker cannot
    // be partially repaired or overwritten. Write the receipt first: a crash
    // during a legacy upgrade then leaves either the old marker + valid
    // receipt or the new marker + receipt, never losing committed evidence.
    marker_target_allows_write(workspace, WORKSPACE_SYNC_COMMITTED_FILE, true)?;
    marker_target_allows_write(workspace, WORKSPACE_SYNC_RECEIPT_FILE, false)?;
    atomic_write_marker_file(workspace, WORKSPACE_SYNC_RECEIPT_FILE, &content, false)?;
    atomic_write_marker_file(workspace, WORKSPACE_SYNC_COMMITTED_FILE, &content, true)?;
    Ok(())
}

pub(crate) fn preflight_legacy_workspace_sync_marker(
    workspace: &crate::store::Workspace,
) -> Result<(), String> {
    let evidence = inspect_workspace_sync_evidence(workspace);
    if !evidence.legacy_marker() {
        return Ok(());
    }
    let parent_metadata = validate_marker_parent_directory(workspace)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = parent_metadata.mode() & 0o777;
        if mode & 0o300 != 0o300 {
            return Err(format!("项目数据目录不可写（{mode:o}）"));
        }
    }
    #[cfg(not(unix))]
    let _ = &parent_metadata;
    marker_target_allows_write(workspace, WORKSPACE_SYNC_COMMITTED_FILE, true)?;
    marker_target_allows_write(workspace, WORKSPACE_SYNC_RECEIPT_FILE, false)?;
    Ok(())
}

pub(crate) fn migrate_legacy_workspace_sync_marker(
    workspace: &crate::store::Workspace,
) -> Result<(), String> {
    let evidence = inspect_workspace_sync_evidence(workspace);
    if !evidence.legacy_marker() {
        return if evidence.committed() {
            Ok(())
        } else {
            Err("未发现可迁移的旧版同步完成标记".into())
        };
    }
    mark_workspace_sync_committed(workspace)
}

fn is_marker_temp_name(name: &str) -> bool {
    let rest = if let Some(rest) = name.strip_prefix("..workspace-sync-committed.") {
        rest
    } else if let Some(rest) = name.strip_prefix("..workspace-sync-receipt.") {
        rest
    } else if let Some(rest) = name.strip_prefix(".workspace-sync-committed.") {
        rest
    } else if let Some(rest) = name.strip_prefix(".workspace-sync-receipt.") {
        rest
    } else {
        return false;
    };
    let Some(suffix) = rest.strip_suffix(".tmp") else {
        return false;
    };
    // The real temp generator uses `Uuid::new_v4().simple()`: exactly 32
    // lowercase ASCII hex characters. Anything else is a user/unknown file.
    suffix.len() == 32
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(crate) fn cleanup_stale_marker_temp_files(workspace: &crate::store::Workspace) {
    let parent_metadata = match validate_marker_parent_directory(workspace) {
        Ok(metadata) => metadata,
        Err(reason) => {
            eprintln!(
                "Cutline: 跳过旧工作区同步标记临时文件清理 {}：{reason}",
                workspace.dir.display()
            );
            return;
        }
    };
    let Ok(entries) = fs::read_dir(&workspace.dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_marker_temp_name(name) {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !matches!(
            validate_marker_metadata(&metadata, &parent_metadata),
            Ok(MarkerMode::Safe)
        ) {
            continue;
        }
        if let Err(error) = fs::remove_file(&path) {
            eprintln!("Cutline: 无法清理旧工作区同步标记临时文件 {}：{error}", path.display());
        }
    }
}

fn remove_verified_marker_file(
    workspace: &crate::store::Workspace,
    file_name: &str,
    allow_legacy: bool,
) {
    match read_marker_file(workspace, file_name, allow_legacy) {
        WorkspaceSyncFileState::Valid | WorkspaceSyncFileState::LegacyCompatible => {
            let path = workspace.dir.join(file_name);
            if let Err(error) = fs::remove_file(&path) {
                eprintln!("Cutline: 无法清理工作区同步标记 {}：{error}", path.display());
            } else {
                #[cfg(unix)]
                if let Ok(directory) = fs::File::open(&workspace.dir) {
                    let _ = directory.sync_all();
                }
            }
        }
        WorkspaceSyncFileState::Missing => {}
        WorkspaceSyncFileState::Damaged(reason) => {
            eprintln!(
                "Cutline: 跳过清理异常工作区同步标记 {}：{reason}",
                workspace.dir.join(file_name).display()
            );
        }
    }
}

pub(crate) fn clear_workspace_sync_committed(workspace: &crate::store::Workspace) {
    remove_verified_marker_file(workspace, WORKSPACE_SYNC_COMMITTED_FILE, true);
    remove_verified_marker_file(workspace, WORKSPACE_SYNC_RECEIPT_FILE, false);
}

pub(crate) fn inspect_workspace_sync_evidence(
    workspace: &crate::store::Workspace,
) -> WorkspaceSyncEvidence {
    WorkspaceSyncEvidence {
        marker: read_marker_file(workspace, WORKSPACE_SYNC_COMMITTED_FILE, true),
        receipt: read_marker_file(workspace, WORKSPACE_SYNC_RECEIPT_FILE, false),
    }
}

#[allow(dead_code)]
pub(crate) fn workspace_sync_is_committed(workspace: &crate::store::Workspace) -> bool {
    inspect_workspace_sync_evidence(workspace).committed()
}

#[derive(Clone)]
pub(crate) struct WorkspaceRollback {
    workspace_dir: Option<PathBuf>,
    name: String,
    rate: Option<Rate>,
    workspace_files: Vec<String>,
    workspace_issues: Vec<String>,
    asset_ids: BTreeSet<Uuid>,
    sound_ids: BTreeSet<Uuid>,
    artwork_ids: BTreeSet<Uuid>,
}

impl WorkspaceRollback {
    pub(crate) fn capture(project: &Project) -> Self {
        Self {
            workspace_dir: project.workspace_dir.clone(),
            name: project.name.clone(),
            rate: project.rate,
            workspace_files: project.workspace_files.clone(),
            workspace_issues: project.workspace_issues.clone(),
            asset_ids: project.assets.iter().map(|asset| asset.id).collect(),
            sound_ids: project.sounds.iter().map(|sound| sound.id).collect(),
            artwork_ids: project.artwork.iter().map(|artwork| artwork.id).collect(),
        }
    }

    /// Restore only the fields owned by workspace sync, operating on the
    /// latest persisted project so concurrent preview/turn/revision updates are
    /// preserved. Newly imported sync assets/sounds/artwork are removed and
    /// their project-internal files cleaned after the manifest is committed.
    pub(crate) async fn restore(&self, workspace: &crate::store::Workspace) -> anyhow::Result<()> {
        let mut removed_assets: Vec<(Uuid, String)> = Vec::new();
        let mut removed_sounds: Vec<Uuid> = Vec::new();
        let mut removed_artwork: Vec<Uuid> = Vec::new();
        workspace
            .update(|project| {
                project.workspace_dir = self.workspace_dir.clone();
                project.name = self.name.clone();
                project.rate = self.rate;
                project.workspace_files = self.workspace_files.clone();
                project.workspace_issues = self.workspace_issues.clone();
                project.assets.retain(|asset| {
                    if self.asset_ids.contains(&asset.id) {
                        true
                    } else if asset.workspace_rel.is_some() {
                        // Only workspace-sync imports are owned by this
                        // rollback. Assets added concurrently by a bypass-writer
                        // caller (no workspace_rel) and their media must remain.
                        removed_assets.push((asset.id, asset.extension.clone()));
                        false
                    } else {
                        true
                    }
                });
                project.sounds.retain(|sound| {
                    if self.sound_ids.contains(&sound.id) {
                        true
                    } else if sound.workspace_rel.is_some() {
                        removed_sounds.push(sound.id);
                        false
                    } else {
                        true
                    }
                });
                project.artwork.retain(|artwork| {
                    if self.artwork_ids.contains(&artwork.id) {
                        true
                    } else if artwork.workspace_rel.is_some() {
                        removed_artwork.push(artwork.id);
                        false
                    } else {
                        true
                    }
                });
                Ok(())
            })
            .await?;
        for (id, extension) in removed_assets {
            let _ = fs::remove_file(workspace.dir.join("media").join(format!("{id}.{extension}")));
            let _ = fs::remove_file(workspace.poster_path(id));
        }
        for id in removed_sounds {
            let _ = fs::remove_file(workspace.sound_path(id));
        }
        for id in removed_artwork {
            let _ = fs::remove_file(workspace.dir.join("artwork").join(format!("{id}.jpg")));
        }
        if self.workspace_dir.is_none() {
            clear_workspace_sync_committed(workspace);
        }
        Ok(())
    }
}

struct OpenCancelGuard {
    workspace: Arc<crate::store::Workspace>,
    rollback: WorkspaceRollback,
    armed: bool,
    writer_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for OpenCancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let workspace = self.workspace.clone();
        let rollback = self.rollback.clone();
        let fallback_workspace = workspace.clone();
        let fallback_rollback = rollback.clone();
        let writer_guard = self.writer_guard.take();
        let cleanup = async move {
            // Hold the workspace writer guard through restore so cleanup can
            // never overwrite/delete concurrent writer updates or media.
            let _writer_guard = writer_guard;
            if _writer_guard.is_some() {
                let _ = rollback.restore(&workspace).await;
            } else {
                eprintln!("Cutline: open cancel cleanup skipped project restore without writer guard");
            }
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(cleanup);
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("cutline-open-cancel-cleanup".into())
            .spawn(move || {
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    runtime.block_on(cleanup);
                }
            });
        if spawned.is_err() {
            // No runtime and no cleanup thread: only restore while holding a
            // freshly acquired writer guard; otherwise leave state untouched.
            match fallback_workspace.acquire() {
                Ok(guard) => {
                    if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        let _ = runtime.block_on(fallback_rollback.restore(&fallback_workspace));
                    }
                    drop(guard);
                }
                Err(_) => eprintln!(
                    "Cutline: open cancel cleanup thread unavailable and writer busy; rollback skipped safely"
                ),
            }
        }
    }
}

async fn open_project_bound(
    store: &Store,
    workspace_dir: &Path,
    mut lease: PinnedWorkspaceLease,
) -> Result<OpenOutcome, ApplicationError> {
    let (workspace, created) = if let Some(existing) = store.find_by_workspace_dir(workspace_dir).await {
        (existing, false)
    } else {
        let title = workspace_title(workspace_dir);
        let project = match store.create(title).await {
            Ok(project) => project,
            Err(_) => {
                lease.rollback();
                return Err(ApplicationError::new(
                    ERR_STORE_OPEN,
                    "无法在 Cutline 数据目录中创建项目",
                ));
            }
        };
        let Some(workspace) = store.get(project.id).await else {
            lease.rollback();
            return Err(ApplicationError::new(
                ERR_STORE_OPEN,
                "创建项目后无法读取项目",
            ));
        };
        (workspace, true)
    };
    let guard = match workspace.acquire() {
        Ok(guard) => guard,
        Err(_) => {
            // No writer guard means this open performed zero project mutation;
            // return busy without arming any cancellation rollback.
            lease.rollback();
            return Err(ApplicationError::new(
                ERR_WORKSPACE_BUSY,
                "当前项目正在执行其他写入",
            ));
        }
    };
    let before_snapshot = workspace.snapshot().await;
    let before_bound = before_snapshot.workspace_dir.as_deref() == Some(workspace_dir);
    let rollback = WorkspaceRollback::capture(&before_snapshot);
    let mut cancel_guard = OpenCancelGuard {
        workspace: workspace.clone(),
        rollback: rollback.clone(),
        armed: true,
        writer_guard: Some(guard),
    };
    // Existing bindings pass `None` so an unchanged empty workspace does not rewrite project.json.
    let bind = if created { Some(workspace_dir.to_path_buf()) } else { None };
    let engines = Engines::from_env();
    let sync_result = workspace_sync::sync_workspace_locked(&engines, &workspace, store.data_dir(), bind).await;
    match sync_result {
        Ok(_) => {
            if let Err(marker_error) = mark_workspace_sync_committed(&workspace) {
                lease.rollback();
                let restored = rollback.restore(&workspace).await.is_ok();
                cancel_guard.armed = false;
                drop(cancel_guard);
                return Err(ApplicationError::new(
                    ERR_WORKSPACE_SYNC,
                    format!(
                        "工作区同步完成标记异常（{}）：{marker_error}",
                        if restored { "项目绑定已回滚" } else { "项目绑定回滚未完成" }
                    ),
                ));
            }
            match lease.commit() {
                Ok(()) => {
                    cancel_guard.armed = false;
                    drop(cancel_guard);
                    drop(lease);
                    let snapshot = workspace.snapshot().await;
                    let project =
                        ProjectSummary::from_project(&snapshot, workspace_dir, Some(created));
                    Ok(OpenOutcome {
                        project,
                        data_dir: store.data_dir().to_path_buf(),
                    })
                }
                Err(_) => {
                    lease.rollback();
                    let restored = rollback.restore(&workspace).await.is_ok();
                    cancel_guard.armed = false;
                    drop(cancel_guard);
                    Err(ApplicationError::new(
                        ERR_WORKSPACE_LEASE,
                        if restored {
                            "无法取得工作区独占租约"
                        } else {
                            "工作区租约提交失败且项目绑定回滚未完成"
                        },
                    ))
                }
            }
        }
        Err(_) => {
            let currently_bound = workspace
                .read(|project| project.workspace_dir.as_deref() == Some(workspace_dir))
                .await;
            if currently_bound || before_bound {
                let restored = rollback.restore(&workspace).await.is_ok();
                if restored {
                    lease.rollback();
                } else if lease.commit().is_ok() {
                    drop(lease);
                } else {
                    lease.rollback();
                }
            } else {
                lease.rollback();
            }
            cancel_guard.armed = false;
            drop(cancel_guard);
            Err(ApplicationError::new(
                ERR_WORKSPACE_SYNC,
                "同步工作区目录失败",
            ))
        }
    }
}

/// Open or create/bind a project using an already-open Store (existing-handle layer).
///
/// Acquires the workspace-level exclusive lease for the duration of the bind/sync
/// so another data directory's service owner cannot bind the same workspace.
pub async fn open_project_with_store(
    store: &Store,
    folder_raw: &str,
) -> Result<OpenOutcome, ApplicationError> {
    let workspace_dir = authorize_workspace_dir(folder_raw, store.data_dir())?;
    let lease = acquire_workspace_lease(&workspace_dir)?;
    open_project_bound(store, &workspace_dir, lease).await
}

/// Open or create a project bound to the explicit workspace folder.
///
/// Semantics match `bind_startup_workspace` / the API create with `workspace_dir`:
/// an existing binding is reused and synced without re-binding; a new project is
/// created, bound to the canonical folder, and scanned. An empty folder yields
/// an empty project (no assets, no revisions) and no FFmpeg/network calls.
/// Existing data directories are opened/lock-checked before any workspace
/// lease is acquired, preserving the old `store_locked` error and leaving the
/// workspace untouched on lock/authorization failures. A new data directory is
/// preflighted against an already-held workspace lease without writing either
/// tree, then opened, then leased+synced; the temporary lease is released on
/// return after clearing its owner record.
pub async fn open_project(folder_raw: &str, data_dir: &Path) -> Result<OpenOutcome, ApplicationError> {
    let workspace_dir = authorize_workspace_dir(folder_raw, data_dir)?;
    if data_dir.exists() && !data_dir.is_dir() {
        return Err(store_open_error());
    }
    if !data_dir.exists() {
        ensure_workspace_not_owned_for_read(&workspace_dir)?;
    }
    let store = open_store(data_dir)?;
    let lease = acquire_workspace_lease(&workspace_dir)?;
    open_project_bound(&store, &workspace_dir, lease).await
}

async fn inspect_project_bound(
    store: &Store,
    workspace_dir: &Path,
    options: &InspectOptions,
) -> Result<InspectOutcome, ApplicationError> {
    let workspace = store
        .find_by_workspace_dir(workspace_dir)
        .await
        .ok_or_else(project_not_found)?;
    let snapshot = workspace.snapshot().await;
    if let Some(expected) = options.expected_project
        && expected != snapshot.id
    {
        return Err(ApplicationError::new(ERR_PROJECT_MISMATCH, "项目与定位到的工作区不匹配"));
    }
    let request = InspectProjectRequest {
        compact: options.compact,
        detail: options.detail.clone(),
    };
    let result = inspect::inspect_project(ProjectContext::new(&workspace, &snapshot), &request);
    let project = ProjectSummary::from_project(&snapshot, workspace_dir, None);
    Ok(InspectOutcome {
        project,
        data_dir: store.data_dir().to_path_buf(),
        summary: result.summary,
        content: result.content,
    })
}

fn validate_inspect_options(options: &InspectOptions) -> Result<(), ApplicationError> {
    if let Some(detail) = &options.detail
        && detail != "json"
    {
        return Err(invalid_arguments("inspect 仅支持 detail=json"));
    }
    Ok(())
}

/// Run read-only inspect against an already-open Store (existing-handle layer).
pub async fn inspect_project_with_store(
    store: &Store,
    folder_raw: &str,
    options: &InspectOptions,
) -> Result<InspectOutcome, ApplicationError> {
    validate_inspect_options(options)?;
    let workspace_dir = authorize_workspace_dir(folder_raw, store.data_dir())?;
    inspect_project_bound(store, &workspace_dir, options).await
}

/// Run the read-only `inspect_project` application operation from a CLI-style request.
///
/// Does not write the project, revisions, or turns and never creates a revision.
/// `expected_project` is checked against the located project before constructing
/// the inspect result; mismatch returns `project_mismatch` without exposing ids.
/// When `.lock` is held by a live owner service with a trusted local endpoint,
/// the read-only request is routed to that service's existing Store/Workspace.
pub async fn inspect_project_at(
    folder_raw: &str,
    data_dir: &Path,
    options: &InspectOptions,
) -> Result<InspectOutcome, ApplicationError> {
    validate_inspect_options(options)?;
    let workspace_dir = authorize_workspace_dir(folder_raw, data_dir)?;
    ensure_existing_data_dir(data_dir)?;
    match open_read_access(data_dir).await? {
        ReadAccess::Standalone(store) => {
            ensure_workspace_not_owned_for_read(&workspace_dir)?;
            inspect_project_bound(&store, &workspace_dir, options).await
        }
        ReadAccess::Owner(mut client) => {
            let canonical = workspace_dir.to_str().ok_or_else(|| {
                ApplicationError::new(ERR_INTERNAL, "工作区路径无法编码为本机请求")
            })?;
            let outcome = client
                .inspect_project(canonical, options)
                .map_err(|error| map_owner_error(&error))?;
            if outcome.project.workspace_dir != workspace_dir {
                return Err(ApplicationError::new(ERR_PROJECT_MISMATCH, "本机服务返回的工作区不匹配"));
            }
            Ok(outcome)
        }
    }
}

/// List summaries of projects that are bound to a workspace directory.
///
/// Returns an empty list without creating the data directory when nothing has
/// been opened yet. Provided for reuse by the future stdio MCP / task layer.
pub async fn list_projects(data_dir: &Path) -> Result<Vec<ProjectSummary>, ApplicationError> {
    if !data_dir.exists() {
        return Ok(Vec::new());
    }
    if !data_dir.is_dir() {
        return Err(ApplicationError::new(ERR_STORE_OPEN, "无法打开 Cutline 数据目录"));
    }
    if !data_dir.join("projects").is_dir() {
        return Ok(Vec::new());
    }
    let store = open_store(data_dir)?;
    let entries = store.list().await;
    let mut projects = Vec::new();
    for entry in entries {
        let value = serde_json::to_value(&entry)
            .map_err(|_| ApplicationError::new(ERR_INTERNAL, "无法读取项目列表"))?;
        let Some(id) = value
            .get("id")
            .and_then(|id| id.as_str())
            .and_then(|id| id.parse::<Uuid>().ok())
        else {
            continue;
        };
        let Some(workspace) = store.get(id).await else {
            continue;
        };
        let project = workspace.snapshot().await;
        if let Some(workspace_dir) = project.workspace_dir.clone() {
            projects.push(ProjectSummary::from_project(&project, &workspace_dir, None));
        }
    }
    Ok(projects)
}
