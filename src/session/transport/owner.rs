//! Local single-owner channel for a running Cutline service (B07 / K4).
//!
//! The desktop/local service opens the unique [`crate::store::Store`] and
//! [`crate::store::Workspace`] handles first, then exposes a private local
//! channel derived from the canonical data directory:
//!
//! - Unix (macOS/Linux): `<data_dir>/owner/cutline.sock` when the socket path
//!   fits the platform `sockaddr_un` limit (103 bytes on macOS, 107 on Linux),
//!   otherwise `/tmp/cutline-owner-<euid>/<sha256(canonical data dir)>/
//!   cutline.sock`. Every directory component we own is a real directory (not a
//!   symlink) owned by the current effective uid with mode `0700`; the socket is
//!   owned by the same uid with mode `0600`. Clients validate these attributes
//!   before connecting and never remove/steal an unsafe or occupied endpoint.
//! - Windows: adapter to the local, restricted named pipe in
//!   `transport.rs` using `<data_dir>/owner` as the channel directory (its
//!   canonical path is hashed into `\\.\pipe\cutline-<sha256>`, created with the
//!   owner-only SDDL `D:P(A;;GA;;;OW)` and `FILE_FLAG_FIRST_PIPE_INSTANCE`).
//!
//! ## Wire protocol (version 1, frozen by B07)
//!
//! Transport framing/envelope is the JSON-lines RPC in `transport.rs`. Every
//! owner request's `params` object carries:
//!
//! - `protocol_version`: exact integer `1` (`OWNER_PROTOCOL_VERSION`). Any other
//!   integer returns structured `protocol_version_mismatch`; missing/non-number
//!   returns `invalid_arguments`.
//! - `data_dir`: canonical data-directory path binding. The server canonicalizes
//!   it and compares with its own canonical `Store::data_dir()`; mismatch or an
//!   uncanonicalizable path returns structured `data_dir_mismatch` without
//!   touching the filesystem.
//!
//! Methods (request `params` fields besides the two envelope fields):
//!
//! - `owner.ping` (no extra fields): returns
//!   `{"protocol_version":1,"service_pid":<pid>,"instance_id":"<uuid>",
//!   "data_dir":"<canonical>","read_only":true}`. This is the real owner identity
//!   check; the transport's builtin `ping` is only a framing health check.
//! - `project.locate` `{folder}`: read-only locate using the service's existing
//!   Store (`application::locate::locate_project_with_store`); result is the
//!   serialized `ProjectLocation` `{project, data_dir}`.
//! - `inspect` `{folder, compact?, detail?, project_id?}`: read-only inspect via
//!   the existing Store/Workspace (`inspect_project_with_store`); result is
//!   `{project, data_dir, summary, content}` where content is
//!   `{"kind":"json","value":...}` or `{"kind":"compact","value":"..."}`.
//!
//! Unknown methods return `unknown_method`; unknown params fields return
//! `invalid_arguments`. Application errors keep their existing structured codes
//! and messages (`unauthorized_directory`, `project_not_found`,
//! `project_mismatch`, `invalid_arguments`, ...). No handler calls
//! `Store::open`, the owner client, or any write/workspace-sync path.
//!
//! ## Bridging and lifecycle
//!
//! `LocalTransport` invokes its handler synchronously on a non-Tokio connection
//! thread. [`OwnerServer`] passes requests through a bounded
//! `std::sync::mpsc::sync_channel` to a fixed pool of dedicated non-runtime
//! worker threads, each driving read-only async business on its own
//! current-thread Tokio runtime. No Tokio worker thread of the main HTTP server
//! blocks on owner requests, and the number of queued/in-flight owner jobs is
//! bounded (`owner_busy` when the queue is full). Per-request waiting is bounded
//! by `request_timeout` (`owner_timeout`, with a cancellation flag the worker
//! observes before/after business) and by owner shutdown (`owner_shutdown`);
//! the client has its own connect/read/write timeout. Shutdown signals the
//! transport and workers, removes only the socket this instance bound (via
//! `LocalTransport` inode-checked cleanup), joins the accept/worker threads,
//! and best-effort removes the channel directory only when empty, so files of
//! other instances/sentinels are never deleted.
//!
//! Limits: default transport request line 64 KiB, response line 1 MiB
//! (`TransportConfig`), default owner queue capacity 32, 2 worker threads,
//! request timeout 4 s; clients default to a 5 s connect/read/write timeout.
//! Oversized responses become the transport's structured `response_too_large`
//! fallback error and keep the connection usable.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs,
    io::{Read, Seek, SeekFrom, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError, SyncSender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    LocalTransport, RpcError, RpcRequest, SOCKET_FILE, TransportClient, TransportConfig,
    TransportError, TransportShutdown,
};
use crate::application::{
    ApplicationError,
    edit::EditCommitCredential,
    inspect::InspectProjectContent,
    locate::{self, InspectOptions, InspectOutcome, ProjectLocation, ProjectSummary},
};
use crate::api;
use crate::mcp::tools::{
    ApplicationHandler, ToolCall, ToolError, static_tool_error_code,
};
use crate::media::Engines;
use crate::session::lease::{
    LEASE_DIR, LEASE_FILE, LEASE_SCHEMA_VERSION, LeaseError, LeaseOwner, OWNER_FILE,
};

mod entry;
use entry::{EntryInfo, LeaseEntry};

pub const OWNER_PROTOCOL_VERSION: u32 = 1;
pub const OWNER_DIR_NAME: &str = "owner";
pub const OWNER_METHOD_PING: &str = "owner.ping";
pub const OWNER_METHOD_LOCATE: &str = "project.locate";
pub const OWNER_METHOD_INSPECT: &str = "inspect";
pub const OWNER_METHOD_TOOL_CALL: &str = "tool.call";
pub const OWNER_METHOD_TOOL_PREPARE: &str = "tool.prepare";
pub const OWNER_METHOD_REQUEST_CANCEL: &str = "request.cancel";
pub const OWNER_METHOD_REQUEST_BEGIN: &str = "request.begin";
pub const OWNER_METHOD_EDIT_LOOKUP: &str = "edit.lookup";

pub const ERR_PROTOCOL_VERSION_MISMATCH: &str = "protocol_version_mismatch";
pub const ERR_DATA_DIR_MISMATCH: &str = "data_dir_mismatch";
pub const ERR_OWNER_IDENTITY_MISMATCH: &str = "owner_identity_mismatch";
pub const ERR_OWNER_BUSY: &str = "owner_busy";
pub const ERR_OWNER_SHUTDOWN: &str = "owner_shutdown";
pub const ERR_OWNER_UNAVAILABLE: &str = "owner_unavailable";
pub const ERR_OWNER_TIMEOUT: &str = "owner_timeout";

#[cfg(test)]
const TEST_WORKER_PANIC_METHOD: &str = "owner.__test_panic";

pub const DEFAULT_OWNER_REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
pub const DEFAULT_OWNER_CLIENT_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_OWNER_OPERATION_TIMEOUT: Duration = Duration::from_secs(300);
pub const DEFAULT_OWNER_MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_OWNER_WORKER_THREADS: usize = 2;
const DEFAULT_OWNER_QUEUE_CAPACITY: usize = 32;
const DEFAULT_OWNER_REQUEST_BEGIN_TTL: Duration = Duration::from_millis(500);
pub const OWNER_MAX_ACTIVE_REQUESTS: usize = 256;
const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[cfg(unix)]
unsafe extern "C" {
    fn geteuid() -> u32;
}

#[cfg(unix)]
fn current_euid() -> u32 {
    unsafe { geteuid() }
}

#[derive(Clone, Debug)]
pub struct OwnerConfig {
    pub transport: TransportConfig,
    pub worker_threads: usize,
    pub queue_capacity: usize,
    pub request_timeout: Duration,
    pub operation_timeout: Duration,
    /// Unattached `request.begin` registrations expire after this bound even if
    /// the client disconnects without sending `tool.call`/`request.cancel`.
    pub request_begin_ttl: Duration,
}

impl Default for OwnerConfig {
    fn default() -> Self {
        Self {
            transport: TransportConfig {
                max_request_bytes: DEFAULT_OWNER_MAX_REQUEST_BYTES,
                max_response_bytes: super::DEFAULT_MAX_RESPONSE_BYTES,
            },
            worker_threads: DEFAULT_OWNER_WORKER_THREADS,
            queue_capacity: DEFAULT_OWNER_QUEUE_CAPACITY,
            request_timeout: DEFAULT_OWNER_REQUEST_TIMEOUT,
            operation_timeout: DEFAULT_OWNER_OPERATION_TIMEOUT,
            request_begin_ttl: DEFAULT_OWNER_REQUEST_BEGIN_TTL,
        }
    }
}

/// Process-wide registry of workspace-level exclusive leases held by one
/// running owner service. Acquires the same OS advisory lock/file contract as
/// [`WorkspaceLease`] (`<workspace>/.cutline/workspace.lease`) through a
/// handle-pinned guard so two different data directories cannot both become
/// the service owner of the same workspace.
///
/// Leases are keyed by canonical workspace path plus the real filesystem
/// identity of the workspace directory, `.cutline` directory, lease file and
/// owner sidecar (`dev`/`ino` on Unix). Before any lookup, retain, release or
/// request, the current path is re-checked against that identity. If the root
/// or `.cutline` was renamed/replaced/deleted, the stale entry is removed and
/// its handle-pinned lease guard releases only the original lease/owner inodes
/// (never resolving the replaced path), so a stale owner cannot operate on a
/// new directory, truncate a victim symlink target, clear another owner's
/// record, or leak map entries/OS locks. On Windows
/// identity checks fall back to canonical path revalidation plus the on-disk
/// lease contract.
pub struct WorkspaceOwners {
    leases: Mutex<BTreeMap<PathBuf, HeldWorkspace>>,
    operation_locks: Mutex<BTreeMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>,
    next_generation: AtomicU64,
    next_token: AtomicU64,
    shutdown: CancellationToken,
    active_transactions: AtomicUsize,
    transactions_idle: tokio::sync::Notify,
    operation_waiters: AtomicUsize,
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
}

#[cfg(not(unix))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity;

fn metadata_identity(metadata: &fs::Metadata) -> FileIdentity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileIdentity {
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        FileIdentity
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WorkspaceIdentity {
    dir: FileIdentity,
    cutline: FileIdentity,
    lease: FileIdentity,
    owner: FileIdentity,
}

fn lease_io(operation: &'static str, path: &Path, source: std::io::Error) -> LeaseError {
    LeaseError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

fn unsafe_lease_error(operation: &'static str, path: &Path, message: &str) -> LeaseError {
    lease_io(
        operation,
        path,
        std::io::Error::new(std::io::ErrorKind::InvalidInput, message.to_string()),
    )
}

fn validate_regular_metadata(
    metadata: &EntryInfo,
    operation: &'static str,
    path: &Path,
) -> Result<(), LeaseError> {
    if !metadata.is_file {
        return Err(unsafe_lease_error(
            operation,
            path,
            "租约文件必须是普通文件，不能是符号链接或其他类型",
        ));
    }
    if metadata.multiple_links {
        return Err(unsafe_lease_error(operation, path, "租约文件不能是硬链接"));
    }
    Ok(())
}

#[cfg(unix)]
fn tighten_pinned_file(
    entry: LeaseEntry<'_>,
    metadata: &EntryInfo,
) -> Result<(), LeaseError> {
    use std::os::unix::fs::PermissionsExt;
    let label_path = entry.label;
    let mode = metadata.permissions.mode() & 0o777;
    if mode == 0o600 {
        return Ok(());
    }
    match entry.open_read() {
        Ok(file) => {
            let fd_metadata = file
                .metadata()
                .map_err(|error| lease_io("检查租约文件", label_path, error))?;
            validate_regular_metadata(&EntryInfo::from(&fd_metadata), "检查已打开的租约文件", label_path)?;
            if metadata_identity(&fd_metadata) != metadata.identity {
                return Err(unsafe_lease_error(
                    "校验工作区租约路径",
                    label_path,
                    "租约文件在收紧权限前被替换",
                ));
            }
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|error| lease_io("收紧租约文件权限", label_path, error))?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            let current = entry.metadata()
                .map_err(|source| lease_io("检查租约文件", label_path, source))?;
            validate_regular_metadata(&current, "检查租约文件", label_path)?;
            if current.identity != metadata.identity {
                return Err(unsafe_lease_error(
                    "校验工作区租约路径",
                    label_path,
                    "租约文件在收紧权限前发生变化",
                ));
            }
            entry.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|source| lease_io("收紧租约文件权限", label_path, source))?;
            Ok(())
        }
        Err(error) => Err(lease_io("检查租约文件权限", label_path, error)),
    }
}

struct PinnedFileOpen {
    file: fs::File,
    created: bool,
    original_bytes: Option<Vec<u8>>,
    original_permissions: Option<fs::Permissions>,
    identity: FileIdentity,
}

fn open_pinned_file(
    entry: LeaseEntry<'_>,
    snapshot_contents: bool,
) -> Result<PinnedFileOpen, LeaseError> {
    let label_path = entry.label;
    let existing = match entry.metadata() {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(lease_io("检查租约文件", label_path, error)),
    };
    if let Some(metadata) = existing {
        validate_regular_metadata(&metadata, "检查租约文件", label_path)?;
        let original_identity = metadata.identity;
        #[cfg(unix)]
        tighten_pinned_file(entry, &metadata)?;
        let original_permissions = metadata.permissions;
        let result = (|| -> Result<(fs::File, Vec<u8>, FileIdentity), LeaseError> {
            let mut file = entry.open_rw()
                .map_err(|error| lease_io("打开租约文件", label_path, error))?;
            let file_metadata = file
                .metadata()
                .map_err(|error| lease_io("检查已打开的租约文件", label_path, error))?;
            validate_regular_metadata(&EntryInfo::from(&file_metadata), "检查已打开的租约文件", label_path)?;
            #[cfg(unix)]
            if metadata_identity(&file_metadata) != original_identity {
                return Err(unsafe_lease_error(
                    "校验工作区租约路径",
                    label_path,
                    "租约文件在打开前被替换",
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if file_metadata.permissions().mode() & 0o777 != 0o600 {
                    file.set_permissions(fs::Permissions::from_mode(0o600))
                        .map_err(|error| lease_io("收紧租约文件权限", label_path, error))?;
                }
            }
            let mut bytes = Vec::new();
            if snapshot_contents {
                file.read_to_end(&mut bytes)
                    .map_err(|error| lease_io("读取租约文件", label_path, error))?;
                file.seek(SeekFrom::Start(0))
                    .map_err(|error| lease_io("定位租约文件", label_path, error))?;
            }
            let identity = metadata_identity(
                &file
                    .metadata()
                    .map_err(|error| lease_io("检查已打开的租约文件", label_path, error))?,
            );
            Ok((file, bytes, identity))
        })();
        match result {
            Ok((file, bytes, identity)) => Ok(PinnedFileOpen {
                file,
                created: false,
                original_bytes: snapshot_contents.then_some(bytes),
                original_permissions: Some(original_permissions),
                identity,
            }),
            Err(error) => {
                // Restore permissions tightened before an early failure, but
                // only if the path entry still names the originally inspected
                // inode (never follow a replacement/symlink).
                if let Ok(current) = entry.metadata()
                    && current.is_file
                    && current.identity == original_identity
                {
                    let _ = entry.set_permissions(original_permissions);
                }
                Err(error)
            }
        }
    } else {
        let file = entry.create_file()
            .map_err(|error| lease_io("创建租约文件", label_path, error))?;
        let file_metadata = match file.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                drop(file);
                let _ = entry.remove_file();
                return Err(lease_io("检查已打开的租约文件", label_path, error));
            }
        };
        let identity = metadata_identity(&file_metadata);
        let result = (|| -> Result<(), LeaseError> {
            validate_regular_metadata(&EntryInfo::from(&file_metadata), "检查已打开的租约文件", label_path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))
                    .map_err(|error| lease_io("收紧租约文件权限", label_path, error))?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => Ok(PinnedFileOpen {
                file,
                created: true,
                original_bytes: None,
                original_permissions: None,
                identity,
            }),
            Err(error) => {
                let _ = unlink_pinned_if_same(entry, identity);
                Err(error)
            }
        }
    }
}

fn write_pinned_file(file: &mut fs::File, bytes: &[u8], label_path: &Path) -> Result<(), LeaseError> {
    file.set_len(0)
        .map_err(|error| lease_io("清空租约文件", label_path, error))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|error| lease_io("定位租约文件", label_path, error))?;
    file.write_all(bytes)
        .map_err(|error| lease_io("写入租约文件", label_path, error))?;
    file.flush()
        .map_err(|error| lease_io("写入租约文件", label_path, error))?;
    file.sync_all()
        .map_err(|error| lease_io("写入租约文件", label_path, error))?;
    Ok(())
}

fn restore_pinned_file(file: &mut fs::File, bytes: &[u8], permissions: &fs::Permissions) -> std::io::Result<()> {
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(bytes)?;
    file.flush()?;
    file.sync_all()?;
    file.set_permissions(permissions.clone())?;
    Ok(())
}

fn read_pinned_owner(entry: LeaseEntry<'_>) -> Option<LeaseOwner> {
    const MAX_LEASE_RECORD_BYTES: usize = 4096;
    let metadata = entry.metadata().ok()?;
    if !metadata.is_file || metadata.multiple_links || metadata.len > MAX_LEASE_RECORD_BYTES as u64 {
        return None;
    }
    let file = entry.open_read().ok()?;
    let opened = EntryInfo::from(&file.metadata().ok()?);
    if !opened.is_file || opened.multiple_links || opened.identity != metadata.identity
        || opened.len > MAX_LEASE_RECORD_BYTES as u64
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take((MAX_LEASE_RECORD_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_LEASE_RECORD_BYTES {
        return None;
    }
    let owner: LeaseOwner = serde_json::from_slice(&bytes).ok()?;
    if owner.schema_version != LEASE_SCHEMA_VERSION
        || owner.pid == 0
        || owner.lease_id.trim().is_empty()
        || Uuid::parse_str(&owner.lease_id).is_err()
    {
        return None;
    }
    Some(owner)
}

fn new_lease_owner() -> LeaseOwner {
    let acquired_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    LeaseOwner {
        schema_version: LEASE_SCHEMA_VERSION,
        lease_id: Uuid::new_v4().to_string(),
        pid: std::process::id(),
        acquired_at_ms,
    }
}

fn unlink_pinned_if_same(entry: LeaseEntry<'_>, expected: FileIdentity) -> std::io::Result<bool> {
    let metadata = match entry.metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !metadata.is_file || metadata.identity != expected {
        return Ok(false);
    }
    entry.remove_file()?;
    Ok(true)
}

struct LeaseTransaction {
    dir_created: bool,
    dir_original_permissions: Option<fs::Permissions>,
    lease_created: bool,
    lease_original_bytes: Option<Vec<u8>>,
    lease_original_permissions: Option<fs::Permissions>,
    owner_created: bool,
    owner_original_bytes: Option<Vec<u8>>,
    owner_original_permissions: Option<fs::Permissions>,
}

fn cleanup_created_cutline_path(entry: LeaseEntry<'_>, cutline_identity: FileIdentity) {
    if let Ok(metadata) = entry.metadata()
        && metadata.is_dir
        && metadata.identity == cutline_identity
    {
        let _ = entry.remove_dir();
    }
}

fn restore_early_cutline_failure(
    cutline_dir: &Option<fs::File>,
    entry: LeaseEntry<'_>,
    cutline_identity: FileIdentity,
    cutline_created: bool,
    original_permissions: Option<&fs::Permissions>,
) {
    if cutline_created {
        cleanup_created_cutline_path(entry, cutline_identity);
    } else if let Some(permissions) = original_permissions {
        if let Some(directory) = cutline_dir {
            let _ = directory.set_permissions(permissions.clone());
        } else if let Ok(metadata) = entry.metadata()
            && metadata.is_dir
            && metadata.identity == cutline_identity
        {
            let _ = entry.set_permissions(permissions.clone());
        }
    }
}

struct StartupOwnerBackup {
    owner_fs_path: PathBuf,
    backup_path: PathBuf,
    original_identity: FileIdentity,
    original_permissions: Option<fs::Permissions>,
}

/// On Unix, the workspace and `.cutline` handles pin the parent directories
/// for creation, publication and rollback. Normal release only truncates and
/// unlocks the exact files opened at acquisition.
pub(crate) struct PinnedWorkspaceLease {
    lease_file: fs::File,
    owner_file: Option<fs::File>,
    root_handle: Option<fs::File>,
    cutline_dir: Option<fs::File>,
    cutline_path: PathBuf,
    workspace_path: PathBuf,
    root_identity: FileIdentity,
    cutline_identity: FileIdentity,
    lease_identity: FileIdentity,
    owner_identity: FileIdentity,
    transaction: LeaseTransaction,
    record: Vec<u8>,
    committed: bool,
    active: bool,
    startup_owner_backup: Option<StartupOwnerBackup>,
}

impl PinnedWorkspaceLease {
    fn acquire_with_root(
        workspace_path: &Path,
        root_handle: Option<fs::File>,
        root_identity: FileIdentity,
    ) -> Result<Self, LeaseError> {
        let cutline_label = workspace_path.join(LEASE_DIR);
        let cutline_entry = LeaseEntry::new(&root_handle, &cutline_label);
        let mut cutline_created = false;
        let mut cutline_original_permissions = None;
        let mut cutline_dir_identity: Option<FileIdentity> = None;
        for attempt in 0..3 {
            match cutline_entry.metadata() {
                Ok(metadata) => {
                    if !metadata.is_dir {
                        return Err(unsafe_lease_error(
                            "校验工作区租约路径",
                            &cutline_label,
                            "租约目录必须是普通目录，不能是符号链接或其他类型",
                        ));
                    }
                    if let Some(previous) = cutline_dir_identity
                        && metadata.identity != previous
                    {
                        return Err(unsafe_lease_error(
                            "校验工作区租约路径",
                            &cutline_label,
                            "租约目录在校验过程中被替换",
                        ));
                    }
                    if cutline_original_permissions.is_none() {
                        cutline_original_permissions = Some(metadata.permissions);
                    }
                    cutline_dir_identity = Some(metadata.identity);
                    cutline_created = false;
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if attempt > 0 {
                        return Err(lease_io("创建租约目录", &cutline_label, error));
                    }
                    match cutline_entry.create_dir() {
                        Ok(()) => {
                            cutline_created = true;
                            cutline_original_permissions = None;
                            let created_metadata = cutline_entry.metadata()
                                .map_err(|error| lease_io("检查租约目录", &cutline_label, error))?;
                            cutline_dir_identity = Some(created_metadata.identity);
                            break;
                        }
                        Err(create_error)
                            if create_error.kind() == std::io::ErrorKind::AlreadyExists =>
                        {
                            continue;
                        }
                        Err(create_error) => {
                            return Err(lease_io("创建租约目录", &cutline_label, create_error));
                        }
                    }
                }
                Err(error) => return Err(lease_io("检查租约目录", &cutline_label, error)),
            }
        }
        let cutline_dir_identity = cutline_dir_identity.expect("cutline directory prepared");
        // Open the directory handle BEFORE tightening permissions so every
        // later error can restore the original mode through the exact inode.
        let cutline_dir = {
            #[cfg(unix)]
            {
                let file = cutline_entry.open_dir()
                    .map_err(|error| {
                        if cutline_created {
                            cleanup_created_cutline_path(cutline_entry, cutline_dir_identity);
                        }
                        lease_io("打开租约目录", &cutline_label, error)
                    })?;
                let metadata = file
                    .metadata()
                    .map_err(|error| lease_io("检查租约目录", &cutline_label, error))?;
                if !metadata.is_dir() || metadata_identity(&metadata) != cutline_dir_identity {
                    return Err(unsafe_lease_error(
                        "校验工作区租约路径",
                        &cutline_label,
                        "租约目录句柄与目录项不一致",
                    ));
                }
                Some(file)
            }
            #[cfg(not(unix))]
            {
                None
            }
        };
        if !cutline_created {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let directory = cutline_dir.as_ref().expect("unix cutline handle");
                if directory
                    .metadata()
                    .map(|metadata| metadata.permissions().mode() & 0o777 != 0o700)
                    .unwrap_or(true)
                {
                    if let Err(error) = directory.set_permissions(fs::Permissions::from_mode(0o700)) {
                        if let Some(permissions) = &cutline_original_permissions {
                            let _ = directory.set_permissions(permissions.clone());
                        }
                        return Err(lease_io("收紧租约目录权限", &cutline_label, error));
                    }
                }
                let checked = cutline_entry.metadata()
                    .map_err(|error| lease_io("检查租约目录", &cutline_label, error))?;
                if !checked.is_dir || checked.identity != cutline_dir_identity {
                    restore_early_cutline_failure(
                        &cutline_dir,
                        cutline_entry,
                        cutline_dir_identity,
                        cutline_created,
                        cutline_original_permissions.as_ref(),
                    );
                    return Err(unsafe_lease_error(
                        "校验工作区租约路径",
                        &cutline_label,
                        "租约目录在收紧权限时被替换",
                    ));
                }
            }
            #[cfg(not(unix))]
            {
                let _ = &cutline_dir;
                if let Some(permissions) = &cutline_original_permissions
                    && let Err(error) = cutline_entry.set_permissions(permissions.clone())
                {
                    restore_early_cutline_failure(
                        &cutline_dir,
                        cutline_entry,
                        cutline_dir_identity,
                        cutline_created,
                        cutline_original_permissions.as_ref(),
                    );
                    return Err(lease_io("收紧租约目录权限", &cutline_label, error));
                }
            }
        }
        let label_lease = cutline_label.join(LEASE_FILE);
        let label_owner = cutline_label.join(OWNER_FILE);
        let fs_lease = LeaseEntry::new(&cutline_dir, &label_lease);
        let fs_owner = LeaseEntry::new(&cutline_dir, &label_owner);
        // Only Unix mirrors the owner in the lock file. Reading it before
        // try_lock on Windows can turn contention into ERROR_LOCK_VIOLATION.
        let mut lease_open = match open_pinned_file(fs_lease, cfg!(unix)) {
            Ok(opened) => opened,
            Err(error) => {
                restore_early_cutline_failure(
                    &cutline_dir,
                    cutline_entry,
                    cutline_dir_identity,
                    cutline_created,
                    cutline_original_permissions.as_ref(),
                );
                return Err(error);
            }
        };
        if let Err(lock_error) = lease_open.file.try_lock() {
            match lock_error {
                fs::TryLockError::WouldBlock => {
                    let holder = read_pinned_owner(fs_owner)
                        .or_else(|| read_pinned_owner(fs_lease));
                    if !lease_open.created
                        && let Some(permissions) = &lease_open.original_permissions
                    {
                        let _ = lease_open.file.set_permissions(permissions.clone());
                    }
                    if lease_open.created {
                        let _ = unlink_pinned_if_same(fs_lease, lease_open.identity);
                    }
                    restore_early_cutline_failure(
                        &cutline_dir,
                        cutline_entry,
                        cutline_dir_identity,
                        cutline_created,
                        cutline_original_permissions.as_ref(),
                    );
                    return Err(LeaseError::Busy {
                        holder,
                        path: workspace_path.to_path_buf(),
                    });
                }
                fs::TryLockError::Error(source) => {
                    if !lease_open.created
                        && let Some(permissions) = &lease_open.original_permissions
                    {
                        let _ = lease_open.file.set_permissions(permissions.clone());
                    }
                    if lease_open.created {
                        let _ = unlink_pinned_if_same(fs_lease, lease_open.identity);
                    }
                    restore_early_cutline_failure(
                        &cutline_dir,
                        cutline_entry,
                        cutline_dir_identity,
                        cutline_created,
                        cutline_original_permissions.as_ref(),
                    );
                    return Err(lease_io("尝试锁定工作区租约", &label_lease, source));
                }
            }
        }
        let owner_open = match open_pinned_file(fs_owner, true) {
            Ok(opened) => opened,
            Err(error) => {
                if !lease_open.created
                    && let Some(permissions) = &lease_open.original_permissions
                {
                    let _ = lease_open.file.set_permissions(permissions.clone());
                }
                if lease_open.created {
                    let _ = unlink_pinned_if_same(fs_lease, lease_open.identity);
                }
                let _ = lease_open.file.unlock();
                restore_early_cutline_failure(
                    &cutline_dir,
                    cutline_entry,
                    cutline_dir_identity,
                    cutline_created,
                    cutline_original_permissions.as_ref(),
                );
                return Err(error);
            }
        };
        let owner = new_lease_owner();
        let mut record = match serde_json::to_vec(&owner) {
            Ok(record) => record,
            Err(error) => {
                if lease_open.created {
                    let _ = unlink_pinned_if_same(fs_lease, lease_open.identity);
                } else if let Some(permissions) = &lease_open.original_permissions {
                    let _ = lease_open.file.set_permissions(permissions.clone());
                }
                if owner_open.created {
                    let _ = unlink_pinned_if_same(fs_owner, owner_open.identity);
                } else if let Some(permissions) = &owner_open.original_permissions {
                    let _ = owner_open.file.set_permissions(permissions.clone());
                }
                let _ = lease_open.file.unlock();
                restore_early_cutline_failure(
                    &cutline_dir,
                    cutline_entry,
                    cutline_dir_identity,
                    cutline_created,
                    cutline_original_permissions.as_ref(),
                );
                return Err(lease_io(
                    "序列化租约持有者记录",
                    &label_owner,
                    std::io::Error::other(error),
                ));
            }
        };
        record.push(b'\n');
        let transaction = LeaseTransaction {
            dir_created: cutline_created,
            dir_original_permissions: cutline_original_permissions,
            lease_created: lease_open.created,
            lease_original_bytes: lease_open.original_bytes.take(),
            lease_original_permissions: lease_open.original_permissions.take(),
            owner_created: owner_open.created,
            owner_original_bytes: owner_open.original_bytes,
            owner_original_permissions: owner_open.original_permissions,
        };
        Ok(Self {
            lease_file: lease_open.file,
            owner_file: Some(owner_open.file),
            root_handle,
            cutline_dir,
            cutline_path: cutline_label,
            workspace_path: workspace_path.to_path_buf(),
            root_identity,
            cutline_identity: cutline_dir_identity,
            lease_identity: lease_open.identity,
            owner_identity: owner_open.identity,
            transaction,
            record,
            committed: false,
            active: true,
            startup_owner_backup: None,
        })
    }

    pub(crate) fn acquire_for_path(workspace_dir: &Path) -> Result<Self, LeaseError> {
        #[cfg(unix)]
        {
            let metadata = fs::metadata(workspace_dir)
                .map_err(|error| lease_io("检查工作区目录", workspace_dir, error))?;
            if !metadata.is_dir() {
                return Err(unsafe_lease_error(
                    "校验工作区租约路径",
                    workspace_dir,
                    "工作区路径不是目录",
                ));
            }
            let handle = fs::OpenOptions::new()
                .read(true)
                .open(workspace_dir)
                .map_err(|error| lease_io("打开工作区目录", workspace_dir, error))?;
            let handle_metadata = handle
                .metadata()
                .map_err(|error| lease_io("检查工作区目录", workspace_dir, error))?;
            if !handle_metadata.is_dir() {
                return Err(unsafe_lease_error(
                    "校验工作区租约路径",
                    workspace_dir,
                    "工作区路径不是目录",
                ));
            }
            let identity = metadata_identity(&handle_metadata);
            let by_path = fs::metadata(workspace_dir)
                .map_err(|error| lease_io("检查工作区目录", workspace_dir, error))?;
            if !by_path.is_dir() || metadata_identity(&by_path) != identity {
                return Err(lease_io(
                    "打开工作区目录",
                    workspace_dir,
                    std::io::Error::other("工作区路径在打开时发生变化"),
                ));
            }
            Self::acquire_with_root(workspace_dir, Some(handle), identity)
        }
        #[cfg(not(unix))]
        {
            let metadata = fs::metadata(workspace_dir)
                .map_err(|error| lease_io("检查工作区目录", workspace_dir, error))?;
            if !metadata.is_dir() {
                return Err(unsafe_lease_error(
                    "校验工作区租约路径",
                    workspace_dir,
                    "工作区路径不是目录",
                ));
            }
            let identity = metadata_identity(&metadata);
            Self::acquire_with_root(workspace_dir, None, identity)
        }
    }

    pub(crate) fn is_committed(&self) -> bool {
        self.committed
    }

    fn stale_identity_error(&self) -> LeaseError {
        lease_io(
            "校验工作区身份",
            &self.workspace_path,
            std::io::Error::other("workspace_stale"),
        )
    }

    fn matches_current_workspace(&self) -> bool {
        let Ok(root_metadata) = fs::metadata(&self.workspace_path) else {
            return false;
        };
        if !root_metadata.is_dir() || metadata_identity(&root_metadata) != self.root_identity {
            return false;
        }
        let cutline_path = self.workspace_path.join(LEASE_DIR);
        let cutline_metadata = match fs::symlink_metadata(&cutline_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return true,
            Err(_) => return false,
        };
        if cutline_metadata.file_type().is_symlink()
            || !cutline_metadata.file_type().is_dir()
            || metadata_identity(&cutline_metadata) != self.cutline_identity
        {
            return false;
        }
        let lease_path = cutline_path.join(LEASE_FILE);
        let lease_metadata = match fs::symlink_metadata(&lease_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return true,
            Err(_) => return false,
        };
        if lease_metadata.file_type().is_symlink()
            || !lease_metadata.file_type().is_file()
            || metadata_identity(&lease_metadata) != self.lease_identity
        {
            return false;
        }
        let owner_path = cutline_path.join(OWNER_FILE);
        let owner_metadata = match fs::symlink_metadata(&owner_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return true,
            Err(_) => return false,
        };
        !owner_metadata.file_type().is_symlink()
            && owner_metadata.file_type().is_file()
            && metadata_identity(&owner_metadata) == self.owner_identity
    }

    fn rollback_in_place(&mut self) {
        if !self.active {
            return;
        }
        if !self.transaction.lease_created
            && let (Some(bytes), Some(permissions)) = (
                &self.transaction.lease_original_bytes,
                &self.transaction.lease_original_permissions,
            )
        {
            let _ = restore_pinned_file(&mut self.lease_file, bytes, permissions);
        }
        if let Some(backup) = self.startup_owner_backup.take() {
            // A startup commit preserved the original owner inode at a backup
            // path. Remove only our newly published owner entry, then restore
            // the original inode/bytes/permissions without overwriting a
            // path that was replaced by someone else.
            let owner_entry = LeaseEntry::new(&self.cutline_dir, &backup.owner_fs_path);
            let backup_entry = LeaseEntry::new(&self.cutline_dir, &backup.backup_path);
            #[cfg(windows)]
            drop(self.owner_file.take());
            let _ = unlink_pinned_if_same(owner_entry, self.owner_identity);
            let destination_absent = matches!(
                owner_entry.metadata(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            );
            if destination_absent
                && let Ok(metadata) = backup_entry.metadata()
                && metadata.is_file
                && metadata.identity == backup.original_identity
            {
                if let Err(error) = backup_entry.rename_to(owner_entry) {
                    eprintln!(
                        "Cutline: 无法恢复原租约持有者记录 {}：{error}",
                        backup.owner_fs_path.display()
                    );
                } else if let Some(permissions) = &backup.original_permissions
                    && let Ok(metadata) = owner_entry.metadata()
                    && metadata.is_file
                    && metadata.identity == backup.original_identity
                {
                    let _ = owner_entry.set_permissions(permissions.clone());
                }
            } else if !destination_absent {
                eprintln!(
                    "Cutline: 启动回滚时租约持有者目标已被外部替换，保留旧备份 {}",
                    backup.backup_path.display()
                );
            } else {
                eprintln!(
                    "Cutline: 启动回滚时旧租约持有者备份身份异常，保留 {}",
                    backup.backup_path.display()
                );
            }
        } else {
            if !self.transaction.owner_created
                && let Some(owner_file) = &mut self.owner_file
                && let (Some(bytes), Some(permissions)) = (
                    &self.transaction.owner_original_bytes,
                    &self.transaction.owner_original_permissions,
                )
            {
                let _ = restore_pinned_file(owner_file, bytes, permissions);
            }
            if self.transaction.owner_created {
                let _ = unlink_pinned_if_same(
                    LeaseEntry::new(&self.cutline_dir, &self.cutline_path.join(OWNER_FILE)),
                    self.owner_identity,
                );
            }
        }
        if self.transaction.lease_created {
            let _ = unlink_pinned_if_same(
                LeaseEntry::new(&self.cutline_dir, &self.cutline_path.join(LEASE_FILE)),
                self.lease_identity,
            );
        }
        restore_early_cutline_failure(
            &self.cutline_dir,
            LeaseEntry::new(&self.root_handle, &self.cutline_path),
            self.cutline_identity,
            self.transaction.dir_created,
            self.transaction.dir_original_permissions.as_ref(),
        );
        let _ = self.lease_file.unlock();
        self.active = false;
    }

    pub(crate) fn rollback(mut self) {
        self.rollback_in_place();
    }

    /// Publish the owner record atomically only after the caller's operation
    /// succeeded. Pre-existing lease/owner bytes stay untouched until then so
    /// failed acquisition rollback can preserve them exactly. The owner
    /// sidecar is written to a private temp file and renamed into place; the
    /// lease file (lock target) is written in place on Unix like the existing
    /// lease contract. On any error the transaction rolls itself back.
    pub(crate) fn commit(&mut self) -> Result<(), LeaseError> {
        self.commit_inner(false)
    }

    /// Startup commit preserves a pre-existing owner inode at a private backup
    /// path until the whole service startup is committed, so a later startup
    /// failure can restore the exact pre-start inode/bytes/mode.
    pub(crate) fn commit_startup(&mut self) -> Result<(), LeaseError> {
        self.commit_inner(true)
    }

    fn commit_inner(&mut self, preserve_owner_inode: bool) -> Result<(), LeaseError> {
        if !self.active {
            return Ok(());
        }
        if !self.matches_current_workspace() {
            return Err(self.stale_identity_error());
        }
        if self.committed {
            return Ok(());
        }
        let label_lease = self.cutline_path.join(LEASE_FILE);
        let label_owner = self.cutline_path.join(OWNER_FILE);
        #[cfg(unix)]
        if let Err(error) = write_pinned_file(&mut self.lease_file, &self.record, &label_lease) {
            self.rollback_in_place();
            return Err(error);
        }
        if !self.matches_current_workspace() {
            self.rollback_in_place();
            return Err(self.stale_identity_error());
        }
        let owner_entry = LeaseEntry::new(&self.cutline_dir, &label_owner);
        let temp_name = format!(".owner-{}.tmp", Uuid::new_v4().simple());
        let temp_path = self.cutline_path.join(&temp_name);
        let temp_entry = LeaseEntry::new(&self.cutline_dir, &temp_path);
        let mut temp_file = match temp_entry.create_file() {
            Ok(file) => file,
            Err(source) => {
                self.rollback_in_place();
                return Err(lease_io("创建租约持有者记录临时文件", &label_owner, source));
            }
        };
        let temp_identity = metadata_identity(
            &match temp_file.metadata() {
                Ok(metadata) => metadata,
                Err(source) => {
                    let _ = temp_entry.remove_file();
                    self.rollback_in_place();
                    return Err(lease_io("检查租约持有者记录临时文件", &label_owner, source));
                }
            },
        );
        if let Err(error) = write_pinned_file(&mut temp_file, &self.record, &label_owner) {
            let _ = unlink_pinned_if_same(temp_entry, temp_identity);
            self.rollback_in_place();
            return Err(error);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if temp_file.metadata().ok().is_none_or(|metadata| metadata.permissions().mode() & 0o777 != 0o600) {
                if let Err(source) = temp_file.set_permissions(fs::Permissions::from_mode(0o600)) {
                    let _ = unlink_pinned_if_same(temp_entry, temp_identity);
                    self.rollback_in_place();
                    return Err(lease_io("收紧租约持有者记录权限", &label_owner, source));
                }
            }
        }
        let _ = temp_file.sync_all();
        if !self.matches_current_workspace() {
            let _ = unlink_pinned_if_same(temp_entry, temp_identity);
            self.rollback_in_place();
            return Err(self.stale_identity_error());
        }
        // Windows can reject replacement while the destination is open.
        // Only release the old diagnostic record. The separate lease file
        // stays locked throughout, and failed publication leaves the original
        // bytes untouched. Keep the new handle for cleanup after the rename.
        #[cfg(windows)]
        drop(self.owner_file.take());
        if preserve_owner_inode && !self.transaction.owner_created {
            let backup_path = self
                .cutline_path
                .join(format!(".owner-startup-{}.bak", Uuid::new_v4().simple()));
            let backup_entry = LeaseEntry::new(&self.cutline_dir, &backup_path);
            if let Err(source) = owner_entry.rename_to(backup_entry) {
                let _ = unlink_pinned_if_same(temp_entry, temp_identity);
                self.rollback_in_place();
                return Err(lease_io("备份原租约持有者记录", &label_owner, source));
            }
            if let Err(source) = temp_entry.rename_to(owner_entry) {
                let _ = backup_entry.rename_to(owner_entry);
                let _ = unlink_pinned_if_same(temp_entry, temp_identity);
                self.rollback_in_place();
                return Err(lease_io("发布租约持有者记录", &label_owner, source));
            }
            self.startup_owner_backup = Some(StartupOwnerBackup {
                owner_fs_path: label_owner,
                backup_path,
                original_identity: self.owner_identity,
                original_permissions: self.transaction.owner_original_permissions.clone(),
            });
        } else if let Err(source) = temp_entry.rename_to(owner_entry) {
            let _ = unlink_pinned_if_same(temp_entry, temp_identity);
            self.rollback_in_place();
            return Err(lease_io("发布租约持有者记录", &label_owner, source));
        }
        self.owner_file = Some(temp_file);
        self.owner_identity = temp_identity;
        self.committed = true;
        Ok(())
    }

    pub(crate) fn rollback_startup(&mut self) {
        self.rollback_in_place();
    }

    pub(crate) fn finalize_startup_backup(&mut self) {
        let Some(backup) = self.startup_owner_backup.take() else {
            return;
        };
        let backup_entry = LeaseEntry::new(&self.cutline_dir, &backup.backup_path);
        match backup_entry.metadata() {
            Ok(metadata)
                if metadata.is_file && metadata.identity == backup.original_identity =>
            {
                if let Err(error) = backup_entry.remove_file() {
                    eprintln!(
                        "Cutline: 无法清理启动租约旧记录备份 {}：{error}",
                        backup.backup_path.display()
                    );
                }
            }
            Ok(_) => eprintln!(
                "Cutline: 启动租约旧记录备份身份异常，保留 {}",
                backup.backup_path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!(
                "Cutline: 无法检查启动租约旧记录备份 {}：{error}",
                backup.backup_path.display()
            ),
        }
    }
}

impl Drop for PinnedWorkspaceLease {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if !self.committed {
            // A lease that was never committed (startup failure, cancelled or
            // failed request path) must roll back rather than clear any
            // pre-existing metadata bytes.
            self.rollback_in_place();
            return;
        }
        // Only operate on the exact open inodes captured at acquisition; no
        // path resolution through `.cutline` or workspace directories.
        if let Some(owner_file) = &self.owner_file {
            let _ = owner_file.set_len(0);
            let _ = owner_file.sync_all();
        }
        #[cfg(unix)]
        {
            let _ = self.lease_file.set_len(0);
            let _ = self.lease_file.seek(SeekFrom::Start(0));
            let _ = self.lease_file.sync_all();
        }
        #[cfg(not(unix))]
        {
            let _ = self.lease_file.sync_all();
        }
        let _ = self.lease_file.unlock();
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WorkspaceLeaseToken {
    key: PathBuf,
    generation: u64,
    id: u64,
    workspace: PathBuf,
    ref_added: bool,
}

pub(crate) struct WorkspaceLeaseGuard {
    owners: Arc<WorkspaceOwners>,
    token: WorkspaceLeaseToken,
    completed: bool,
    cleanup: Option<(Arc<crate::store::Workspace>, locate::WorkspaceRollback)>,
    writer_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

pub(crate) struct TransactionPermit {
    owners: Arc<WorkspaceOwners>,
}

impl Drop for TransactionPermit {
    fn drop(&mut self) {
        let previous = self
            .owners
            .active_transactions
            .fetch_sub(1, Ordering::SeqCst);
        if previous == 1 {
            // Race-free idle wakeup: the atomic is the source of truth and
            // Notify only wakes waiters to re-check it.
            self.owners.transactions_idle.notify_waiters();
        }
    }
}

impl WorkspaceOwners {
    pub(crate) fn transaction_permit(self: &Arc<Self>) -> TransactionPermit {
        self.active_transactions.fetch_add(1, Ordering::SeqCst);
        TransactionPermit {
            owners: Arc::clone(self),
        }
    }
}

impl WorkspaceLeaseGuard {
    pub(crate) fn new(owners: Arc<WorkspaceOwners>, token: WorkspaceLeaseToken) -> Self {
        Self {
            owners,
            token,
            completed: false,
            cleanup: None,
            writer_guard: None,
        }
    }

    pub(crate) fn promote_to_ref(&mut self) -> Result<(), OwnerError> {
        if self.completed {
            return Err(OwnerError::WorkspaceStale {
                workspace: self.token.workspace.clone(),
            });
        }
        self.owners.promote_token_to_ref(&mut self.token)
    }

    pub(crate) fn attach_cleanup(
        &mut self,
        workspace: Arc<crate::store::Workspace>,
        rollback: locate::WorkspaceRollback,
    ) {
        self.cleanup = Some((workspace, rollback));
    }

    pub(crate) fn attach_writer_guard(&mut self, guard: tokio::sync::OwnedMutexGuard<()>) {
        self.writer_guard = Some(guard);
    }

    pub(crate) fn replace_cleanup(
        &mut self,
        workspace: Arc<crate::store::Workspace>,
        rollback: locate::WorkspaceRollback,
    ) {
        self.cleanup = Some((workspace, rollback));
    }

    pub(crate) async fn restore_cleanup(&self) -> bool {
        if let Some((workspace, rollback)) = &self.cleanup {
            rollback.restore(workspace).await.is_ok()
        } else {
            true
        }
    }

    pub(crate) fn commit(&mut self) -> Result<(), OwnerError> {
        if self.completed {
            return Err(OwnerError::WorkspaceStale {
                workspace: self.token.workspace.clone(),
            });
        }
        match self.owners.commit_token(&self.token) {
            Ok(()) => {
                self.completed = true;
                self.cleanup = None;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn release_failed(&mut self) -> bool {
        if self.completed {
            return false;
        }
        let released = self.owners.release_failed_token(&self.token);
        self.completed = true;
        self.cleanup = None;
        released
    }

    pub(crate) async fn rollback_and_release(&mut self) -> bool {
        let _ = self.restore_cleanup().await;
        self.release_failed()
    }
}

impl Drop for WorkspaceLeaseGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let owners = self.owners.clone();
        let token = self.token.clone();
        let cleanup = self.cleanup.take();
        let writer_guard = self.writer_guard.take();
        let cleanup_permit = self.owners.transaction_permit();
        let cleanup_for_fallback = cleanup.clone();
        let cleanup_task = async move {
            let _permit = cleanup_permit;
            // Keep the workspace writer guard until restore + token release
            // finish so cleanup can never overwrite concurrent writer state.
            let _writer_guard = writer_guard;
            if let Some((workspace, rollback)) = cleanup {
                if _writer_guard.is_some() {
                    let _ = rollback.restore(&workspace).await;
                } else {
                    eprintln!("Cutline: workspace cancel cleanup skipped project restore without writer guard");
                }
            }
            owners.release_failed_token(&token);
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(cleanup_task);
            return;
        }
        let owners_for_fallback = self.owners.clone();
        let token_for_fallback = self.token.clone();
        let spawned = thread::Builder::new()
            .name("cutline-lease-cancel-cleanup".into())
            .spawn(move || {
                let thread_owners = owners_for_fallback.clone();
                let thread_token = token_for_fallback.clone();
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    runtime.block_on(cleanup_task);
                } else {
                    let _ = thread_owners.release_failed_token(&thread_token);
                }
            });
        if spawned.is_err() {
            // Never restore without a writer guard. Try a synchronous fallback
            // only if the workspace writer is free; always release the token.
            if let Some((workspace, rollback)) = cleanup_for_fallback
                && let Ok(guard) = workspace.acquire()
            {
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    let _ = runtime.block_on(rollback.restore(&workspace));
                }
                drop(guard);
            } else {
                eprintln!(
                    "Cutline: workspace cancel cleanup thread unavailable; project rollback skipped safely"
                );
            }
            let _ = self.owners.release_failed_token(&self.token);
        }
    }
}

struct HeldWorkspace {
    lease: PinnedWorkspaceLease,
    canonical: PathBuf,
    identity: WorkspaceIdentity,
    refs: usize,
    generation: u64,
    /// In-flight operation token id -> whether that operation added a binding ref.
    active_tokens: BTreeMap<u64, bool>,
    pending_releases: usize,
}

enum LeaseAcquireMode {
    IfAbsent,
    Retain,
    Reconcile(usize),
}

impl WorkspaceOwners {
    pub fn new() -> Self {
        Self {
            leases: Mutex::new(BTreeMap::new()),
            operation_locks: Mutex::new(BTreeMap::new()),
            next_generation: AtomicU64::new(1),
            next_token: AtomicU64::new(1),
            shutdown: CancellationToken::new(),
            active_transactions: AtomicUsize::new(0),
            transactions_idle: tokio::sync::Notify::new(),
            operation_waiters: AtomicUsize::new(0),
        }
    }

    pub(crate) fn shutdown_handle(&self) -> CancellationToken {
        self.shutdown.clone()
    }


    /// Wait for all detached workspace transactions (including cancel-cleanup
    /// tasks) to finish, bounded by `timeout`.
    pub(crate) async fn wait_for_transactions(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.active_transactions.load(Ordering::SeqCst) == 0 {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return self.active_transactions.load(Ordering::SeqCst) == 0;
            }
            // Register the waiter before re-checking the atomic so a permit
            // dropping between the check and await cannot be missed.
            let notified = self.transactions_idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active_transactions.load(Ordering::SeqCst) == 0 {
                return true;
            }
            if tokio::time::timeout(remaining, notified).await.is_err() {
                return self.active_transactions.load(Ordering::SeqCst) == 0;
            }
        }
    }

    fn next_generation_id(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::SeqCst)
    }

    fn next_token_id(&self) -> u64 {
        self.next_token.fetch_add(1, Ordering::SeqCst)
    }

    /// Serialize create/bind/sync transactions for one canonical workspace
    /// without blocking unrelated workspaces.
    pub fn operation_waiter_count(&self) -> usize {
        self.operation_waiters.load(Ordering::SeqCst)
    }

    pub(crate) async fn lock_workspace_operation(
        &self,
        workspace_dir: &Path,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        struct WaiterGuard<'a>(&'a AtomicUsize);
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let key = fs::canonicalize(workspace_dir)
            .unwrap_or_else(|_| Self::absolute_lexical(workspace_dir));
        let lock = {
            let mut map = self
                .operation_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.retain(|_, weak| weak.strong_count() > 0);
            if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
                existing
            } else {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                map.insert(key, Arc::downgrade(&lock));
                lock
            }
        };
        self.operation_waiters.fetch_add(1, Ordering::SeqCst);
        let waiter = WaiterGuard(&self.operation_waiters);
        let guard = lock.lock_owned().await;
        drop(waiter);
        guard
    }

    fn finalize_released_token(
        leases: &mut BTreeMap<PathBuf, HeldWorkspace>,
        key: &Path,
    ) -> Option<HeldWorkspace> {
        let held = leases.get_mut(key)?;
        if !held.active_tokens.is_empty() {
            return None;
        }
        let pending = std::mem::take(&mut held.pending_releases);
        held.refs = held.refs.saturating_sub(pending);
        if held.refs == 0 {
            leases.remove(key)
        } else {
            None
        }
    }

    fn canonical_workspace(workspace_dir: &Path) -> Result<PathBuf, OwnerError> {
        let canonical = fs::canonicalize(workspace_dir).map_err(|error| OwnerError::WorkspaceLease {
            workspace: workspace_dir.to_path_buf(),
            reason: error.to_string(),
        })?;
        if !canonical.is_dir() {
            return Err(OwnerError::WorkspaceLease {
                workspace: canonical,
                reason: "工作区路径不是目录".into(),
            });
        }
        Ok(canonical)
    }

    fn absolute_lexical(path: &Path) -> PathBuf {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        };
        let mut normalized = PathBuf::new();
        for component in absolute.components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    normalized.pop();
                }
                other => normalized.push(other.as_os_str()),
            }
        }
        normalized
    }

    fn lookup_key<'a>(
        leases: &'a BTreeMap<PathBuf, HeldWorkspace>,
        workspace_dir: &Path,
    ) -> Option<&'a PathBuf> {
        match fs::canonicalize(workspace_dir) {
            Ok(canonical) => {
                if let Some((key, _)) = leases.get_key_value(&canonical) {
                    return Some(key);
                }
            }
            // The leaf can disappear while its parent is still reachable via
            // an alias (e.g. /var -> /private/var on macOS). Recover the same
            // key used at acquisition; the held handle still governs cleanup.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = workspace_dir.parent()
                    && let Some(name) = workspace_dir.file_name()
                    && let Ok(parent) = fs::canonicalize(parent)
                    && let Some((key, _)) = leases.get_key_value(&parent.join(name))
                {
                    return Some(key);
                }
            }
            Err(_) => {}
        }
        let lexical = Self::absolute_lexical(workspace_dir);
        leases.get_key_value(&lexical).map(|(key, _)| key)
    }

    fn open_workspace_dir(
        canonical: &Path,
    ) -> Result<(Option<fs::File>, FileIdentity), OwnerError> {
        #[cfg(unix)]
        {
            let metadata = fs::metadata(canonical).map_err(|error| OwnerError::WorkspaceLease {
                workspace: canonical.to_path_buf(),
                reason: error.to_string(),
            })?;
            if !metadata.is_dir() {
                return Err(OwnerError::WorkspaceLease {
                    workspace: canonical.to_path_buf(),
                    reason: "工作区路径不是目录".into(),
                });
            }
            let handle = fs::File::open(canonical).map_err(|error| OwnerError::WorkspaceLease {
                workspace: canonical.to_path_buf(),
                reason: error.to_string(),
            })?;
            let handle_metadata = handle.metadata().map_err(|error| OwnerError::WorkspaceLease {
                workspace: canonical.to_path_buf(),
                reason: error.to_string(),
            })?;
            if !handle_metadata.is_dir() {
                return Err(OwnerError::WorkspaceLease {
                    workspace: canonical.to_path_buf(),
                    reason: "工作区句柄不是目录".into(),
                });
            }
            let identity = metadata_identity(&handle_metadata);
            // Confirm the canonical path still names the same directory as
            // the opened handle before taking a lease on that handle.
            let by_path = fs::metadata(canonical).map_err(|error| OwnerError::WorkspaceLease {
                workspace: canonical.to_path_buf(),
                reason: error.to_string(),
            })?;
            if !by_path.is_dir() || metadata_identity(&by_path) != identity {
                return Err(OwnerError::WorkspaceStale {
                    workspace: canonical.to_path_buf(),
                });
            }
            Ok((Some(handle), identity))
        }
        #[cfg(not(unix))]
        {
            let metadata = fs::metadata(canonical).map_err(|error| OwnerError::WorkspaceLease {
                workspace: canonical.to_path_buf(),
                reason: error.to_string(),
            })?;
            if !metadata.is_dir() {
                return Err(OwnerError::WorkspaceLease {
                    workspace: canonical.to_path_buf(),
                    reason: "工作区路径不是目录".into(),
                });
            }
            Ok((None, metadata_identity(&metadata)))
        }
    }

    /// Returns `Ok(true)` when the current path still names the held
    /// workspace directory, `.cutline`, lease and owner inodes, `Ok(false)`
    /// when the held entry is stale (path/`.cutline`/file replaced, deleted,
    /// or turned into a symlink), and `Err` when the filesystem cannot be
    /// inspected (e.g. permission error) so callers keep the entry instead of
    /// silently releasing a live lease.
    fn identity_matches_current(
        canonical: &Path,
        identity: &WorkspaceIdentity,
    ) -> Result<bool, OwnerError> {
        let dir_metadata = match fs::metadata(canonical) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(OwnerError::WorkspaceLease {
                    workspace: canonical.to_path_buf(),
                    reason: error.to_string(),
                });
            }
        };
        if !dir_metadata.is_dir() || metadata_identity(&dir_metadata) != identity.dir {
            return Ok(false);
        }
        let lease_dir = canonical.join(LEASE_DIR);
        let dir_entry = match fs::symlink_metadata(&lease_dir) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                // The workspace directory inode is still the held one; an
                // unreadable `.cutline` hides metadata but does not transfer
                // ownership. Preserve old API behavior (e.g. Sync on chmod 000
                // workspace) instead of inventing a lease conflict.
                return Ok(true);
            }
            Err(error) => {
                return Err(OwnerError::WorkspaceLease {
                    workspace: canonical.to_path_buf(),
                    reason: error.to_string(),
                });
            }
        };
        if dir_entry.file_type().is_symlink() || !dir_entry.file_type().is_dir() {
            return Ok(false);
        }
        if metadata_identity(&dir_entry) != identity.cutline {
            return Ok(false);
        }
        let lease_path = lease_dir.join(LEASE_FILE);
        let lease_metadata = match fs::symlink_metadata(&lease_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return Ok(true),
            Err(error) => {
                return Err(OwnerError::WorkspaceLease {
                    workspace: canonical.to_path_buf(),
                    reason: error.to_string(),
                });
            }
        };
        if lease_metadata.file_type().is_symlink() || !lease_metadata.file_type().is_file() {
            return Ok(false);
        }
        if metadata_identity(&lease_metadata) != identity.lease {
            return Ok(false);
        }
        let owner_path = lease_dir.join(OWNER_FILE);
        let owner_metadata = match fs::symlink_metadata(&owner_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return Ok(true),
            Err(error) => {
                return Err(OwnerError::WorkspaceLease {
                    workspace: canonical.to_path_buf(),
                    reason: error.to_string(),
                });
            }
        };
        if owner_metadata.file_type().is_symlink() || !owner_metadata.file_type().is_file() {
            return Ok(false);
        }
        Ok(metadata_identity(&owner_metadata) == identity.owner)
    }

    fn stale_error(canonical: &Path) -> OwnerError {
        match locate::ensure_workspace_available(canonical) {
            Err(error) if error.code == locate::ERR_WORKSPACE_BUSY => OwnerError::WorkspaceBusy {
                workspace: canonical.to_path_buf(),
                holder_pid: None,
            },
            Err(error) if error.code == locate::ERR_WORKSPACE_LEASE => OwnerError::WorkspaceLease {
                workspace: canonical.to_path_buf(),
                reason: error.message,
            },
            _ => OwnerError::WorkspaceStale {
                workspace: canonical.to_path_buf(),
            },
        }
    }

    fn acquire_new(canonical: &Path) -> Result<HeldWorkspace, OwnerError> {
        let (dir_handle, dir_identity) = Self::open_workspace_dir(canonical)?;
        let lease = match PinnedWorkspaceLease::acquire_with_root(
            canonical,
            dir_handle,
            dir_identity,
        ) {
            Ok(lease) => lease,
            Err(LeaseError::Busy { holder, .. }) => {
                return Err(OwnerError::WorkspaceBusy {
                    workspace: canonical.to_path_buf(),
                    holder_pid: holder.as_ref().map(|owner| owner.pid()),
                });
            }
            Err(LeaseError::Io {
                operation,
                path,
                source,
            }) => {
                return Err(OwnerError::WorkspaceLease {
                    workspace: canonical.to_path_buf(),
                    reason: format!("{operation} {}：{source}", path.display()),
                });
            }
        };
        let identity = WorkspaceIdentity {
            dir: dir_identity,
            cutline: lease.cutline_identity,
            lease: lease.lease_identity,
            owner: lease.owner_identity,
        };
        let path_still_same = fs::metadata(canonical)
            .ok()
            .is_some_and(|metadata| metadata.is_dir() && metadata_identity(&metadata) == dir_identity);
        if !path_still_same {
            lease.rollback();
            return Err(OwnerError::WorkspaceStale {
                workspace: canonical.to_path_buf(),
            });
        }
        Ok(HeldWorkspace {
            lease,
            canonical: canonical.to_path_buf(),
            identity,
            refs: 1,
            generation: 0,
            active_tokens: BTreeMap::new(),
            pending_releases: 0,
        })
    }

    fn release_held(held: HeldWorkspace, cleanup_created_files: bool) {
        let HeldWorkspace { lease, .. } = held;
        if cleanup_created_files {
            lease.rollback();
        } else {
            drop(lease);
        }
    }

    /// Idempotently ensure the exclusive workspace lease is held by this
    /// service (service-level ownership; does not add a binding reference).
    /// Compatibility wrapper: the caller must subsequently call [`Self::commit`]
    /// or [`Self::release_failed_acquisition`] for this workspace.
    pub fn acquire(&self, workspace_dir: &Path) -> Result<(), OwnerError> {
        self.acquire_if_absent(workspace_dir).map(|_| ())
    }

    /// Compatibility wrapper around [`Self::acquire_if_absent_pinned`].
    pub fn acquire_if_absent(&self, workspace_dir: &Path) -> Result<bool, OwnerError> {
        self.acquire_if_absent_pinned(workspace_dir).map(|(newly, _)| newly)
    }

    /// Acquire/pin the workspace lease for an in-flight operation. Returns
    /// `(newly_acquired, token)`. The token pins the entry against stale owner
    /// read pruning until committed or released; commit must present the same
    /// token/generation.
    pub(crate) fn acquire_if_absent_pinned(
        &self,
        workspace_dir: &Path,
    ) -> Result<(bool, WorkspaceLeaseToken), OwnerError> {
        self.acquire_pinned(workspace_dir, LeaseAcquireMode::IfAbsent)
    }

    /// Compatibility wrapper around [`Self::retain_pinned`].
    pub fn retain(&self, workspace_dir: &Path) -> Result<(), OwnerError> {
        self.retain_pinned(workspace_dir).map(|_| ())
    }

    /// Add one binding reference and pin it for an in-flight operation.
    pub(crate) fn retain_pinned(
        &self,
        workspace_dir: &Path,
    ) -> Result<WorkspaceLeaseToken, OwnerError> {
        self.acquire_pinned(workspace_dir, LeaseAcquireMode::Retain)
            .map(|(_, token)| token)
    }

    fn acquire_pinned(
        &self,
        workspace_dir: &Path,
        mode: LeaseAcquireMode,
    ) -> Result<(bool, WorkspaceLeaseToken), OwnerError> {
        let canonical = Self::canonical_workspace(workspace_dir)?;
        let mut leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(held) = leases.get(&canonical) {
            let identity_result =
                Self::identity_matches_current(&held.canonical, &held.identity);
            let has_active = !held.active_tokens.is_empty();
            let workspace = held.canonical.clone();
            match identity_result {
                Ok(true) => {
                    let token_id = self.next_token_id();
                    let held = leases.get_mut(&canonical).expect("entry checked above");
                    let ref_added = match mode {
                        LeaseAcquireMode::IfAbsent => false,
                        LeaseAcquireMode::Retain => {
                            held.refs = held.refs.saturating_add(1);
                            true
                        }
                        LeaseAcquireMode::Reconcile(count) => {
                            held.refs = held.refs.max(count.max(1));
                            false
                        }
                    };
                    held.active_tokens.insert(token_id, ref_added);
                    return Ok((
                        false,
                        WorkspaceLeaseToken {
                            key: canonical,
                            generation: held.generation,
                            id: token_id,
                            workspace,
                            ref_added,
                        },
                    ));
                }
                Ok(false) => {
                    if has_active {
                        // Never prune/drop a guard still pinned by an in-flight
                        // operation; reject this new operation/read.
                        return Err(Self::stale_error(&workspace));
                    }
                    let stale = leases.remove(&canonical).expect("entry checked above");
                    drop(leases);
                    Self::release_held(stale, false);
                    return Err(Self::stale_error(&workspace));
                }
                Err(error) => return Err(error),
            }
        }
        let mut held = Self::acquire_new(&canonical)?;
        let token_id = self.next_token_id();
        let generation = self.next_generation_id();
        let (refs, ref_added) = match mode {
            LeaseAcquireMode::IfAbsent => (1, true),
            LeaseAcquireMode::Retain => (1, true),
            LeaseAcquireMode::Reconcile(count) => (count.max(1), true),
        };
        held.refs = refs;
        held.generation = generation;
        held.active_tokens.insert(token_id, ref_added);
        leases.insert(canonical.clone(), held);
        Ok((
            true,
            WorkspaceLeaseToken {
                key: canonical.clone(),
                generation,
                id: token_id,
                workspace: canonical,
                ref_added,
            },
        ))
    }

    /// Promote an acquire-if-absent pin into a binding reference (used when a
    /// new project binds to an already-held workspace).
    pub(crate) fn promote_token_to_ref(
        &self,
        token: &mut WorkspaceLeaseToken,
    ) -> Result<(), OwnerError> {
        let mut leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(held) = leases.get_mut(&token.key) else {
            return Err(Self::stale_error(&token.workspace));
        };
        if held.generation != token.generation
            || !held.active_tokens.contains_key(&token.id)
        {
            return Err(Self::stale_error(&token.workspace));
        }
        match Self::identity_matches_current(&held.canonical, &held.identity) {
            Ok(true) => {}
            Ok(false) => return Err(Self::stale_error(&token.workspace)),
            Err(error) => return Err(error),
        }
        if !token.ref_added {
            held.refs = held.refs.saturating_add(1);
            token.ref_added = true;
            if let Some(entry) = held.active_tokens.get_mut(&token.id) {
                *entry = true;
            }
        }
        Ok(())
    }

    fn map_commit_error(workspace: PathBuf, error: LeaseError) -> OwnerError {
        match error {
            LeaseError::Busy { .. } => OwnerError::WorkspaceBusy {
                workspace,
                holder_pid: None,
            },
            LeaseError::Io {
                operation,
                path,
                source,
            } => {
                if operation == "校验工作区身份" {
                    Self::stale_error(&workspace)
                } else {
                    OwnerError::WorkspaceLease {
                        workspace,
                        reason: format!("{operation} {}：{source}", path.display()),
                    }
                }
            }
        }
    }

    /// Commit/publish the owner record for the exact in-flight operation
    /// token. Missing/pruned/rolled-back/replaced entries or tokens always
    /// return a structured error (never `Ok(())`); the caller must roll back.
    pub(crate) fn commit_token(&self, token: &WorkspaceLeaseToken) -> Result<(), OwnerError> {
        self.commit_token_inner(token, false)
    }

    pub(crate) fn commit_token_startup(
        &self,
        token: &WorkspaceLeaseToken,
    ) -> Result<(), OwnerError> {
        self.commit_token_inner(token, true)
    }

    fn commit_token_inner(
        &self,
        token: &WorkspaceLeaseToken,
        startup: bool,
    ) -> Result<(), OwnerError> {
        let mut leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(held) = leases.get(&token.key) else {
            return Err(Self::stale_error(&token.workspace));
        };
        if held.generation != token.generation
            || !held.active_tokens.contains_key(&token.id)
        {
            return Err(Self::stale_error(&token.workspace));
        }
        let workspace = held.canonical.clone();
        match Self::identity_matches_current(&held.canonical, &held.identity) {
            Ok(true) => {}
            Ok(false) => return Err(Self::stale_error(&workspace)),
            Err(error) => return Err(error),
        }
        let Some(held) = leases.get_mut(&token.key) else {
            return Err(Self::stale_error(&workspace));
        };
        let result = if startup {
            held.lease.commit_startup()
        } else {
            held.lease.commit()
        };
        match result {
            Ok(()) => {
                held.identity.owner = held.lease.owner_identity;
                held.active_tokens.remove(&token.id);
                let released = Self::finalize_released_token(&mut leases, &token.key);
                drop(leases);
                drop(released);
                Ok(())
            }
            Err(error) => Err(Self::map_commit_error(workspace, error)),
        }
    }

    /// Roll back every workspace acquisition made by this startup attempt in
    /// reverse order, restoring pre-existing sidecars byte/mode/inode-exact
    /// and removing `.cutline` directories/files created by this startup.
    pub(crate) fn rollback_startup_tokens(&self, tokens: &[WorkspaceLeaseToken]) {
        for token in tokens.iter().rev() {
            let held = {
                let mut leases = self
                    .leases
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if leases
                    .get(&token.key)
                    .is_some_and(|held| held.generation == token.generation)
                {
                    leases.remove(&token.key)
                } else {
                    None
                }
            };
            if let Some(HeldWorkspace { mut lease, .. }) = held {
                lease.rollback_startup();
                drop(lease);
            }
        }
    }

    pub(crate) fn finalize_startup_tokens(&self, tokens: &[WorkspaceLeaseToken]) {
        let mut leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for token in tokens {
            if let Some(held) = leases.get_mut(&token.key)
                && held.generation == token.generation
            {
                held.lease.finalize_startup_backup();
            }
        }
    }

    /// Release one in-flight operation token on failure. Only this token's
    /// binding reference (if any) is decremented; other refs/tokens/guards are
    /// preserved. The guard is rolled back/dropped only when refs and active
    /// tokens both reach zero.
    pub(crate) fn release_failed_token(&self, token: &WorkspaceLeaseToken) -> bool {
        let mut leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        {
            let Some(held) = leases.get_mut(&token.key) else {
                return false;
            };
            if held.generation != token.generation {
                return false;
            }
            let Some(ref_added) = held.active_tokens.remove(&token.id) else {
                return false;
            };
            if ref_added {
                held.refs = held.refs.saturating_sub(1);
            }
        }
        let released = Self::finalize_released_token(&mut leases, &token.key);
        drop(leases);
        if let Some(released) = released {
            drop(released);
            true
        } else {
            false
        }
    }

    /// Compatibility path-based commit. Missing entries return structured
    /// errors; if an in-flight token exists it commits that token, otherwise
    /// validates identity and commits the held guard directly.
    pub fn commit(&self, workspace_dir: &Path) -> Result<(), OwnerError> {
        let leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(key) = Self::lookup_key(&leases, workspace_dir).cloned() else {
            return Err(Self::stale_error(workspace_dir));
        };
        let Some(held) = leases.get(&key) else {
            return Err(Self::stale_error(workspace_dir));
        };
        let workspace = held.canonical.clone();
        let Some((&token_id, &ref_added)) = held.active_tokens.iter().next() else {
            return Err(Self::stale_error(&workspace));
        };
        let token = WorkspaceLeaseToken {
            key: key.clone(),
            generation: held.generation,
            id: token_id,
            workspace,
            ref_added,
        };
        drop(leases);
        self.commit_token(&token)
    }

    /// Whether the service currently holds a committed lease whose current
    /// path still matches the pinned directory/lease/owner identity.
    pub fn is_committed(&self, workspace_dir: &Path) -> bool {
        let leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(key) = Self::lookup_key(&leases, workspace_dir).cloned() else {
            return false;
        };
        let Some(held) = leases.get(&key) else {
            return false;
        };
        held.lease.is_committed()
            && matches!(
                Self::identity_matches_current(&held.canonical, &held.identity),
                Ok(true)
            )
    }

    /// Compatibility wrapper around [`Self::reconcile_refs_pinned`].
    pub fn reconcile_refs(&self, workspace_dir: &Path, count: usize) -> Result<(), OwnerError> {
        self.reconcile_refs_pinned(workspace_dir, count).map(|_| ())
    }

    /// Adjust binding refs for startup reconciliation and pin an operation
    /// token for the subsequent commit.
    pub(crate) fn reconcile_refs_pinned(
        &self,
        workspace_dir: &Path,
        count: usize,
    ) -> Result<WorkspaceLeaseToken, OwnerError> {
        self.acquire_pinned(workspace_dir, LeaseAcquireMode::Reconcile(count))
            .map(|(_, token)| token)
    }

    /// Drop one binding reference; releases the OS lease when the count reaches
    /// zero and returns whether the lease was actually released. Works when the
    /// workspace directory was renamed or deleted because lookup falls back to
    /// the canonical key stored at acquisition and release uses the saved
    /// directory handle instead of re-canonicalizing the path.
    pub fn release(&self, workspace_dir: &Path) -> bool {
        let mut leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(key) = Self::lookup_key(&leases, workspace_dir).cloned() else {
            return false;
        };
        let (is_current, has_active) = leases
            .get(&key)
            .map(|held| {
                (
                    matches!(
                        Self::identity_matches_current(&held.canonical, &held.identity),
                        Ok(true)
                    ),
                    !held.active_tokens.is_empty(),
                )
            })
            .unwrap_or((false, false));
        if !is_current {
            if has_active {
                return false;
            }
            let stale = leases.remove(&key).expect("key checked above");
            drop(leases);
            Self::release_held(stale, false);
            return true;
        }
        let held = leases.get_mut(&key).expect("key checked above");
        if !held.active_tokens.is_empty() {
            held.pending_releases = held.pending_releases.saturating_add(1);
            return false;
        }
        held.refs = held.refs.saturating_sub(1);
        if held.refs != 0 {
            return false;
        }
        let released = leases.remove(&key).expect("key checked above");
        drop(leases);
        Self::release_held(released, false);
        true
    }

    /// Compatibility path-based failure release; prefers an active token when
    /// present so precise ref/token semantics apply.
    pub fn release_failed_acquisition(&self, workspace_dir: &Path) -> bool {
        let mut leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(key) = Self::lookup_key(&leases, workspace_dir).cloned() else {
            return false;
        };
        let token = leases.get(&key).and_then(|held| {
            held.active_tokens.iter().next().map(|(&id, &ref_added)| WorkspaceLeaseToken {
                key: key.clone(),
                generation: held.generation,
                id,
                workspace: held.canonical.clone(),
                ref_added,
            })
        });
        if let Some(token) = token {
            drop(leases);
            return self.release_failed_token(&token);
        }
        let (is_current, has_active) = leases
            .get(&key)
            .map(|held| {
                (
                    matches!(
                        Self::identity_matches_current(&held.canonical, &held.identity),
                        Ok(true)
                    ),
                    !held.active_tokens.is_empty(),
                )
            })
            .unwrap_or((false, false));
        if !is_current {
            if has_active {
                return false;
            }
            let stale = leases.remove(&key).expect("key checked above");
            drop(leases);
            Self::release_held(stale, false);
            return true;
        }
        let held = leases.get_mut(&key).expect("key checked above");
        held.refs = held.refs.saturating_sub(1);
        if held.refs != 0 || !held.active_tokens.is_empty() {
            return false;
        }
        let released = leases.remove(&key).expect("key checked above");
        drop(leases);
        Self::release_held(released, true);
        true
    }

    /// Force-release the lease for a workspace regardless of remaining refs
    /// (used only for test/rollback helpers). Looks up both canonical and
    /// lexical keys so a deleted/renamed path still cleans its map entry.
    pub fn release_workspace(&self, workspace_dir: &Path) -> bool {
        let mut leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(key) = Self::lookup_key(&leases, workspace_dir).cloned() else {
            return false;
        };
        let released = leases.remove(&key).expect("key checked above");
        drop(leases);
        Self::release_held(released, false);
        true
    }

    /// Validate that the current path still names the held workspace/lease
    /// inode. Returns false (and drops the stale entry/handle) when the path
    /// was replaced or deleted; permission/inspection errors leave the entry
    /// untouched and are reported as false without leaking.
    pub fn is_held(&self, workspace_dir: &Path) -> bool {
        let mut leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(key) = Self::lookup_key(&leases, workspace_dir).cloned() else {
            return false;
        };
        let Some(held) = leases.get(&key) else {
            return false;
        };
        match Self::identity_matches_current(&held.canonical, &held.identity) {
            Ok(true) => true,
            Ok(false) => {
                if !held.active_tokens.is_empty() {
                    return false;
                }
                let stale = leases.remove(&key).expect("key checked above");
                drop(leases);
                Self::release_held(stale, false);
                false
            }
            Err(_) => false,
        }
    }

    /// Confirm a held lease identity for owner read requests. If no entry is
    /// registered, unbound workspaces keep the legacy `project_not_found`
    /// behavior; a bound project without a valid held identity is refused
    /// (busy if another service owns the path, stale otherwise) so a pruned
    /// stale entry can never cause a later read to adopt a replacement
    /// directory. A registered stale entry is removed safely first.
    pub fn check_held_identity(
        &self,
        workspace_dir: &Path,
        has_bound_project: bool,
    ) -> Result<(), OwnerError> {
        let mut leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(key) = Self::lookup_key(&leases, workspace_dir).cloned() else {
            drop(leases);
            if !has_bound_project {
                return Ok(());
            }
            return match locate::ensure_workspace_available(workspace_dir) {
                Err(error) if error.code == locate::ERR_WORKSPACE_BUSY => Err(OwnerError::WorkspaceBusy {
                    workspace: workspace_dir.to_path_buf(),
                    holder_pid: None,
                }),
                Err(error) if error.code == locate::ERR_WORKSPACE_LEASE => Err(OwnerError::WorkspaceLease {
                    workspace: workspace_dir.to_path_buf(),
                    reason: error.message,
                }),
                _ => Err(OwnerError::WorkspaceStale {
                    workspace: workspace_dir.to_path_buf(),
                }),
            };
        };
        let Some(held) = leases.get(&key) else {
            drop(leases);
            return if has_bound_project {
                Err(OwnerError::WorkspaceStale {
                    workspace: workspace_dir.to_path_buf(),
                })
            } else {
                Ok(())
            };
        };
        match Self::identity_matches_current(&held.canonical, &held.identity) {
            Ok(true) => Ok(()),
            Ok(false) => {
                let workspace = held.canonical.clone();
                if held.active_tokens.is_empty() {
                    let stale = leases.remove(&key).expect("key checked above");
                    drop(leases);
                    Self::release_held(stale, false);
                } else {
                    // Active operation pins this entry: reject this read only,
                    // let the operation commit or roll back itself.
                    drop(leases);
                }
                Err(Self::stale_error(&workspace))
            }
            Err(error) => Err(error),
        }
    }

    /// Remove a stale entry if the path currently fails identity validation;
    /// does nothing when the identity matches or cannot be inspected.
    pub fn remove_if_stale(&self, workspace_dir: &Path) -> bool {
        let mut leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(key) = Self::lookup_key(&leases, workspace_dir).cloned() else {
            return false;
        };
        let Some(held) = leases.get(&key) else {
            return false;
        };
        if !matches!(
            Self::identity_matches_current(&held.canonical, &held.identity),
            Ok(false)
        ) || !held.active_tokens.is_empty()
        {
            return false;
        }
        let stale = leases.remove(&key).expect("key checked above");
        drop(leases);
        Self::release_held(stale, false);
        true
    }

    pub fn ref_count(&self, workspace_dir: &Path) -> usize {
        let mut leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(key) = Self::lookup_key(&leases, workspace_dir).cloned() else {
            return 0;
        };
        let Some(held) = leases.get(&key) else {
            return 0;
        };
        match Self::identity_matches_current(&held.canonical, &held.identity) {
            Ok(true) => held.refs,
            Ok(false) => {
                if !held.active_tokens.is_empty() {
                    return held.refs;
                }
                let stale = leases.remove(&key).expect("key checked above");
                drop(leases);
                Self::release_held(stale, false);
                0
            }
            Err(_) => held.refs,
        }
    }

    pub fn held_count(&self) -> usize {
        self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).len()
    }

    /// Release every workspace lease held by this service (normal shutdown or
    /// rollback after a failed startup). Never touches replacement directories
    /// at the same path because each guard still refers to its original handle.
    pub fn release_all(&self) {
        let mut leases = self.leases.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let held: Vec<HeldWorkspace> = std::mem::take(&mut *leases).into_values().collect();
        drop(leases);
        for entry in held {
            Self::release_held(entry, false);
        }
    }
}

impl Default for WorkspaceOwners {
    fn default() -> Self {
        Self::new()
    }
}

/// Registry of the live service's shared workspace ownership map, keyed by
/// canonical data directory (one Store/service per data dir). Kept outside
/// `api::App` so existing public `App { ... }` literal constructors remain
/// source-compatible; `api.rs` resolves the service map or a fallback map that
/// is released when its `App` is dropped.
static SERVICE_WORKSPACE_OWNERS: OnceLock<Mutex<BTreeMap<PathBuf, Weak<WorkspaceOwners>>>> =
    OnceLock::new();
static FALLBACK_WORKSPACE_OWNERS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<WorkspaceOwners>>>> =
    OnceLock::new();

fn owners_key(data_dir: &Path) -> PathBuf {
    fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf())
}

pub(crate) fn service_workspace_owners(data_dir: &Path) -> Option<Arc<WorkspaceOwners>> {
    let key = owners_key(data_dir);
    SERVICE_WORKSPACE_OWNERS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .and_then(Weak::upgrade)
}

pub(crate) fn workspace_owners_for_api(data_dir: &Path) -> Arc<WorkspaceOwners> {
    let key = owners_key(data_dir);
    if let Some(owners) = service_workspace_owners(&key) {
        return owners;
    }
    let mut map = FALLBACK_WORKSPACE_OWNERS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    map.entry(key)
        .or_insert_with(|| Arc::new(WorkspaceOwners::new()))
        .clone()
}

/// Called from `Drop for api::App`: release any leases acquired by HTTP API
/// handlers in a direct (non-service) in-process App/router test harness.
pub(crate) fn release_fallback_workspace_owners(data_dir: &Path) {
    let key = owners_key(data_dir);
    let owners = FALLBACK_WORKSPACE_OWNERS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&key);
    if let Some(owners) = owners {
        owners.release_all();
    }
}

fn take_shared_owners_for_start(data_dir: &Path) -> Arc<WorkspaceOwners> {
    let key = owners_key(data_dir);
    if let Some(owners) = FALLBACK_WORKSPACE_OWNERS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&key)
    {
        return owners;
    }
    Arc::new(WorkspaceOwners::new())
}

fn register_service_owners(data_dir: &Path, owners: &Arc<WorkspaceOwners>) {
    let key = owners_key(data_dir);
    SERVICE_WORKSPACE_OWNERS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key, Arc::downgrade(owners));
}

fn unregister_service_owners(data_dir: &Path, owners: &Arc<WorkspaceOwners>) {
    let key = owners_key(data_dir);
    let mut map = SERVICE_WORKSPACE_OWNERS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if map
        .get(&key)
        .and_then(Weak::upgrade)
        .is_some_and(|current| Arc::ptr_eq(&current, owners))
    {
        map.remove(&key);
    }
}

#[derive(Default)]
struct JobMetrics {
    active_jobs: AtomicUsize,
    queued_jobs: AtomicUsize,
    busy_rejections: AtomicU64,
    completed_jobs: AtomicU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnerMetricsSnapshot {
    pub active_jobs: usize,
    pub queued_jobs: usize,
    pub busy_rejections: u64,
    pub completed_jobs: u64,
}

#[derive(Debug)]
pub enum OwnerError {
    Transport(TransportError),
    EndpointUnsafe { path: PathBuf, reason: String },
    DataDirUnavailable { path: PathBuf, reason: String },
    WorkspaceBusy { workspace: PathBuf, holder_pid: Option<u32> },
    WorkspaceStale { workspace: PathBuf },
    WorkspaceLease { workspace: PathBuf, reason: String },
    Remote(RpcError),
    Protocol { code: &'static str, message: String },
    InvalidConfig(String),
    Unsupported { platform: &'static str },
    Thread(String),
}

impl OwnerError {
    pub fn code(&self) -> &str {
        match self {
            Self::Transport(error) => error.code(),
            Self::EndpointUnsafe { .. } => "endpoint_unsafe",
            Self::DataDirUnavailable { .. } => "data_dir_unavailable",
            Self::WorkspaceBusy { .. } => "workspace_busy",
            Self::WorkspaceStale { .. } => "workspace_stale",
            Self::WorkspaceLease { .. } => "workspace_lease_error",
            Self::Remote(error) => error.code.as_str(),
            Self::Protocol { code, .. } => code,
            Self::InvalidConfig(_) => "invalid_config",
            Self::Unsupported { .. } => "unsupported_platform",
            Self::Thread(_) => "owner_start_failed",
        }
    }
}

impl std::fmt::Display for OwnerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => write!(formatter, "{error}"),
            Self::EndpointUnsafe { path, reason } => {
                write!(formatter, "endpoint_unsafe：本机服务端点不安全 {}：{reason}", path.display())
            }
            Self::DataDirUnavailable { path, reason } => {
                write!(formatter, "data_dir_unavailable：无法访问数据目录 {}：{reason}", path.display())
            }
            Self::WorkspaceBusy { workspace, holder_pid } => match holder_pid {
                Some(pid) => write!(
                    formatter,
                    "workspace_busy：工作区 {} 已被进程 {pid} 的 Cutline 所有者占用",
                    workspace.display()
                ),
                None => write!(
                    formatter,
                    "workspace_busy：工作区 {} 已被另一个 Cutline 所有者占用",
                    workspace.display()
                ),
            },
            Self::WorkspaceStale { workspace } => write!(
                formatter,
                "workspace_stale：工作区 {} 已被替换或旧租约已失效",
                workspace.display()
            ),
            Self::WorkspaceLease { workspace, reason } => write!(
                formatter,
                "workspace_lease_error：无法取得工作区 {} 独占租约：{reason}",
                workspace.display()
            ),
            Self::Remote(error) => write!(formatter, "本机服务错误 {}：{}", error.code, error.message),
            Self::Protocol { code, message } => write!(formatter, "本机服务协议错误 {code}：{message}"),
            Self::InvalidConfig(message) => write!(formatter, "本机服务配置无效：{message}"),
            Self::Unsupported { platform } => {
                write!(formatter, "当前平台 {platform} 不支持本机服务通道")
            }
            Self::Thread(message) => write!(formatter, "本机服务线程错误：{message}"),
        }
    }
}

impl std::error::Error for OwnerError {}

impl From<TransportError> for OwnerError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerPing {
    pub protocol_version: u32,
    pub service_pid: u32,
    pub instance_id: String,
    pub data_dir: PathBuf,
    pub read_only: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PingParams {
    protocol_version: u32,
    data_dir: PathBuf,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LocateParams {
    protocol_version: u32,
    data_dir: PathBuf,
    folder: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectParams {
    protocol_version: u32,
    data_dir: PathBuf,
    folder: String,
    #[serde(default)]
    compact: bool,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    project_id: Option<Uuid>,
}

#[derive(Serialize, Deserialize)]
struct InspectReply {
    project: ProjectSummary,
    data_dir: PathBuf,
    summary: String,
    content: WireInspectContent,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireInspectContent {
    Json { value: Value },
    Compact { value: String },
}

impl From<InspectOutcome> for InspectReply {
    fn from(outcome: InspectOutcome) -> Self {
        let content = match outcome.content {
            InspectProjectContent::Json(value) => WireInspectContent::Json { value },
            InspectProjectContent::CompactText(value) => WireInspectContent::Compact { value },
        };
        Self {
            project: outcome.project,
            data_dir: outcome.data_dir,
            summary: outcome.summary,
            content,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolCallParams {
    protocol_version: u32,
    data_dir: PathBuf,
    request_id: String,
    call: ToolCall,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    queue_wait_ms: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolPrepareParams {
    protocol_version: u32,
    data_dir: PathBuf,
    request_id: String,
    call: ToolCall,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    queue_wait_ms: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestCancelParams {
    protocol_version: u32,
    data_dir: PathBuf,
    request_id: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestBeginParams {
    protocol_version: u32,
    data_dir: PathBuf,
    request_id: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BeginReply {
    armed: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditLookupParams {
    protocol_version: u32,
    data_dir: PathBuf,
    folder: String,
    #[serde(default)]
    project_id: Option<Uuid>,
    request_id: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditLookupReply {
    credential: Option<EditCommitCredential>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelReply {
    cancelled: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireToolError {
    code: String,
    message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retryable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    details: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    extra: Option<serde_json::Map<String, Value>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    authoritative: bool,
}

impl WireToolError {
    fn from_tool_error(error: &ToolError) -> Self {
        Self {
            code: error.code.to_string(),
            message: error.message.clone(),
            retryable: error.retryable,
            details: error.details.clone(),
            extra: error.extra.clone(),
            authoritative: error.authoritative,
        }
    }

    fn into_tool_error(self) -> ToolError {
        let mut error = ToolError::new(static_tool_error_code(&self.code), self.message);
        error.retryable = self.retryable;
        error.details = self.details;
        error.extra = self.extra;
        error.authoritative = self.authoritative;
        error
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum OwnerToolReply {
    Ok { value: Value },
    Error { error: WireToolError },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum OwnerPrepareReply {
    Ok { call: ToolCall },
    Error { error: WireToolError },
}

pub enum OwnerToolResult {
    Value(Value),
    Error(ToolError),
}

pub enum OwnerPrepareResult {
    Prepared(ToolCall),
    Error(ToolError),
}

fn valid_owner_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value == value.trim()
        && !value.chars().any(char::is_control)
}

fn canonical_data_dir(data_dir: &Path) -> Result<PathBuf, OwnerError> {
    let canonical = fs::canonicalize(data_dir).map_err(|error| OwnerError::DataDirUnavailable {
        path: data_dir.to_path_buf(),
        reason: error.to_string(),
    })?;
    let metadata = fs::metadata(&canonical).map_err(|error| OwnerError::DataDirUnavailable {
        path: canonical.clone(),
        reason: error.to_string(),
    })?;
    if !metadata.is_dir() {
        return Err(OwnerError::DataDirUnavailable {
            path: canonical,
            reason: "数据目录不是目录".into(),
        });
    }
    Ok(canonical)
}

#[cfg(unix)]
fn unix_socket_path_limit() -> usize {
    if cfg!(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    )) {
        103
    } else {
        107
    }
}

#[cfg(unix)]
fn resolve_channel_dir(canonical: &Path) -> Result<(PathBuf, Option<PathBuf>), OwnerError> {
    let local = canonical.join(OWNER_DIR_NAME);
    let local_socket = local.join(SOCKET_FILE);
    if local_socket.as_os_str().as_encoded_bytes().len() <= unix_socket_path_limit() {
        return Ok((local, None));
    }
    let base = PathBuf::from(format!("/tmp/cutline-owner-{}", current_euid()));
    let digest =
        crate::session::publish::sha256_hex(canonical.as_os_str().as_encoded_bytes());
    Ok((base.join(digest), Some(base)))
}

#[cfg(windows)]
fn resolve_channel_dir(canonical: &Path) -> Result<(PathBuf, Option<PathBuf>), OwnerError> {
    // The transport hashes the canonical channel directory into
    // `\\.\pipe\cutline-<sha256>` and creates it with an owner-only DACL.
    Ok((canonical.join(OWNER_DIR_NAME), None))
}

#[cfg(not(any(unix, windows)))]
fn resolve_channel_dir(_canonical: &Path) -> Result<(PathBuf, Option<PathBuf>), OwnerError> {
    Err(OwnerError::Unsupported {
        platform: std::env::consts::OS,
    })
}

/// Deterministic local channel directory for the canonical data directory.
pub fn owner_channel_dir(data_dir: &Path) -> Result<PathBuf, OwnerError> {
    let canonical = canonical_data_dir(data_dir)?;
    Ok(resolve_channel_dir(&canonical)?.0)
}

#[cfg(unix)]
fn validate_private_dir_if_exists(path: &Path, euid: u32) -> Result<bool, OwnerError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                return Err(OwnerError::EndpointUnsafe {
                    path: path.to_path_buf(),
                    reason: "端点目录必须是普通目录，不能是符号链接或其他类型".into(),
                });
            }
            if metadata.uid() != euid {
                return Err(OwnerError::EndpointUnsafe {
                    path: path.to_path_buf(),
                    reason: format!(
                        "端点目录属主 uid={} 不是当前用户 uid={euid}",
                        metadata.uid()
                    ),
                });
            }
            let mode = metadata.permissions().mode() & 0o777;
            if mode != 0o700 {
                return Err(OwnerError::EndpointUnsafe {
                    path: path.to_path_buf(),
                    reason: format!("端点目录权限 {mode:04o} 不是仅当前用户可访问的 0700"),
                });
            }
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(OwnerError::Transport(TransportError::Io {
            operation: "检查本机服务端点目录",
            path: Some(path.to_path_buf()),
            source,
        })),
    }
}

#[cfg(unix)]
fn ensure_private_dir(path: &Path) -> Result<bool, OwnerError> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let euid = current_euid();
    if validate_private_dir_if_exists(path, euid)? {
        return Ok(false);
    }
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if validate_private_dir_if_exists(path, euid)? {
                return Ok(false);
            }
            return Err(OwnerError::Transport(TransportError::Io {
                operation: "创建本机服务端点目录",
                path: Some(path.to_path_buf()),
                source: std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "端点目录在检查期间消失",
                ),
            }));
        }
        Err(source) => {
            return Err(OwnerError::Transport(TransportError::Io {
                operation: "创建本机服务端点目录",
                path: Some(path.to_path_buf()),
                source,
            }));
        }
    }
    if let Err(source) = fs::set_permissions(path, fs::Permissions::from_mode(0o700)) {
        let _ = fs::remove_dir(path);
        return Err(OwnerError::Transport(TransportError::Io {
            operation: "设置本机服务端点目录权限",
            path: Some(path.to_path_buf()),
            source,
        }));
    }
    Ok(true)
}

#[cfg(unix)]
fn validate_client_endpoint(channel_dir: &Path, fallback_base: Option<&Path>) -> Result<(), OwnerError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

    let euid = current_euid();
    if let Some(base) = fallback_base
        && !validate_private_dir_if_exists(base, euid)?
    {
        return Err(OwnerError::Transport(TransportError::ServerUnavailable {
            endpoint: channel_dir.join(SOCKET_FILE),
            reason: "本机服务端点目录不存在".into(),
        }));
    }
    if !validate_private_dir_if_exists(channel_dir, euid)? {
        return Err(OwnerError::Transport(TransportError::ServerUnavailable {
            endpoint: channel_dir.join(SOCKET_FILE),
            reason: "本机服务端点目录不存在".into(),
        }));
    }
    let socket = channel_dir.join(SOCKET_FILE);
    match fs::symlink_metadata(&socket) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_socket() {
                return Err(OwnerError::EndpointUnsafe {
                    path: socket,
                    reason: "端点路径被非 socket 文件或符号链接占用".into(),
                });
            }
            if metadata.uid() != euid {
                return Err(OwnerError::EndpointUnsafe {
                    path: socket,
                    reason: format!(
                        "端点属主 uid={} 不是当前用户 uid={euid}",
                        metadata.uid()
                    ),
                });
            }
            let mode = metadata.permissions().mode() & 0o777;
            if mode != 0o600 {
                return Err(OwnerError::EndpointUnsafe {
                    path: socket,
                    reason: format!("端点权限 {mode:04o} 不是 0600"),
                });
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(OwnerError::Transport(TransportError::ServerUnavailable {
                endpoint: socket,
                reason: "本机服务端点不存在".into(),
            }))
        }
        Err(source) => Err(OwnerError::Transport(TransportError::Io {
            operation: "检查本机服务端点",
            path: Some(socket),
            source,
        })),
    }
}

#[cfg(windows)]
fn ensure_channel_dir_windows(path: &Path) -> Result<(), OwnerError> {
    // The canonical path determines the local pipe name. Access relies on
    // the enclosing data-directory ACL and the pipe's owner-only DACL.
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                return Err(OwnerError::EndpointUnsafe {
                    path: path.to_path_buf(),
                    reason: "端点目录必须是普通目录，不能是符号链接或其他类型".into(),
                });
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path).map_err(|source| OwnerError::Transport(TransportError::Io {
                operation: "创建本机服务端点目录",
                path: Some(path.to_path_buf()),
                source,
            }))
        }
        Err(source) => Err(OwnerError::Transport(TransportError::Io {
            operation: "检查本机服务端点目录",
            path: Some(path.to_path_buf()),
            source,
        })),
    }
}

#[cfg(windows)]
fn validate_client_endpoint(channel_dir: &Path, _fallback_base: Option<&Path>) -> Result<(), OwnerError> {
    match fs::symlink_metadata(channel_dir) {
        Ok(metadata) if !metadata.file_type().is_symlink() && metadata.file_type().is_dir() => Ok(()),
        Ok(_) => Err(OwnerError::EndpointUnsafe {
            path: channel_dir.to_path_buf(),
            reason: "端点目录必须是普通目录".into(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(OwnerError::Transport(TransportError::ServerUnavailable {
                endpoint: channel_dir.to_path_buf(),
                reason: "本机服务端点目录不存在".into(),
            }))
        }
        Err(source) => Err(OwnerError::Transport(TransportError::Io {
            operation: "检查本机服务端点目录",
            path: Some(channel_dir.to_path_buf()),
            source,
        })),
    }
}

#[cfg(not(any(unix, windows)))]
fn validate_client_endpoint(_channel_dir: &Path, _fallback_base: Option<&Path>) -> Result<(), OwnerError> {
    Err(OwnerError::Unsupported {
        platform: std::env::consts::OS,
    })
}

fn to_params<T: Serialize>(params: &T) -> Result<Value, OwnerError> {
    serde_json::to_value(params).map_err(|_| OwnerError::Protocol {
        code: "protocol_error",
        message: "无法编码本机服务请求".into(),
    })
}

#[derive(Debug)]
pub struct OwnerClient {
    inner: TransportClient,
    data_dir: PathBuf,
}

impl OwnerClient {
    pub fn connect(data_dir: &Path) -> Result<Self, OwnerError> {
        Self::connect_with_timeout(data_dir, DEFAULT_OWNER_CLIENT_TIMEOUT)
    }

    pub fn connect_with_timeout(
        data_dir: &Path,
        timeout: Duration,
    ) -> Result<Self, OwnerError> {
        if timeout.is_zero() {
            return Err(OwnerError::InvalidConfig("连接超时必须大于 0".into()));
        }
        let canonical = canonical_data_dir(data_dir)?;
        let (channel_dir, fallback_base) = resolve_channel_dir(&canonical)?;
        validate_client_endpoint(&channel_dir, fallback_base.as_deref())?;
        let inner = TransportClient::connect_with_timeout(&channel_dir, timeout)
            .map_err(OwnerError::Transport)?;
        Ok(Self {
            inner,
            data_dir: canonical,
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn endpoint(&self) -> &Path {
        self.inner.endpoint()
    }

    pub fn set_timeout(&mut self, timeout: Duration) -> Result<(), OwnerError> {
        if timeout.is_zero() {
            return Err(OwnerError::InvalidConfig("请求超时必须大于 0".into()));
        }
        self.inner
            .set_timeout(timeout)
            .map_err(OwnerError::Transport)
    }

    fn request_owner(&mut self, method: &str, params: Value) -> Result<Value, OwnerError> {
        let response = self
            .inner
            .request(method, params)
            .map_err(OwnerError::Transport)?;
        match response.reply {
            super::RpcReply::Ok(value) => Ok(value),
            super::RpcReply::Error(error) => Err(OwnerError::Remote(error)),
        }
    }

    fn validate_reported_data_dir(&self, reported: &Path) -> Result<(), OwnerError> {
        let canonical = fs::canonicalize(reported).ok();
        if canonical.as_deref() != Some(self.data_dir.as_path()) {
            return Err(OwnerError::Protocol {
                code: ERR_OWNER_IDENTITY_MISMATCH,
                message: "本机服务数据目录身份不匹配".into(),
            });
        }
        Ok(())
    }

    pub fn ping(&mut self) -> Result<OwnerPing, OwnerError> {
        let params = PingParams {
            protocol_version: OWNER_PROTOCOL_VERSION,
            data_dir: self.data_dir.clone(),
        };
        let value = self.request_owner(OWNER_METHOD_PING, to_params(&params)?)?;
        let ping: OwnerPing = serde_json::from_value(value).map_err(|_| OwnerError::Protocol {
            code: "protocol_error",
            message: "本机服务 ping 响应无效".into(),
        })?;
        if ping.protocol_version != OWNER_PROTOCOL_VERSION {
            return Err(OwnerError::Protocol {
                code: ERR_PROTOCOL_VERSION_MISMATCH,
                message: "本机服务协议版本不匹配".into(),
            });
        }
        if ping.service_pid == 0 || ping.instance_id.trim().is_empty() {
            return Err(OwnerError::Protocol {
                code: ERR_OWNER_IDENTITY_MISMATCH,
                message: "本机服务身份无效".into(),
            });
        }
        self.validate_reported_data_dir(&ping.data_dir)?;
        Ok(ping)
    }

    pub fn locate_project(&mut self, folder: &str) -> Result<ProjectLocation, OwnerError> {
        let params = LocateParams {
            protocol_version: OWNER_PROTOCOL_VERSION,
            data_dir: self.data_dir.clone(),
            folder: folder.to_string(),
        };
        let value = self.request_owner(OWNER_METHOD_LOCATE, to_params(&params)?)?;
        let location: ProjectLocation =
            serde_json::from_value(value).map_err(|_| OwnerError::Protocol {
                code: "protocol_error",
                message: "本机服务 locate 响应无效".into(),
            })?;
        self.validate_reported_data_dir(&location.data_dir)?;
        Ok(location)
    }

    pub fn inspect_project(
        &mut self,
        folder: &str,
        options: &InspectOptions,
    ) -> Result<InspectOutcome, OwnerError> {
        let params = InspectParams {
            protocol_version: OWNER_PROTOCOL_VERSION,
            data_dir: self.data_dir.clone(),
            folder: folder.to_string(),
            compact: options.compact,
            detail: options.detail.clone(),
            project_id: options.expected_project,
        };
        let value = self.request_owner(OWNER_METHOD_INSPECT, to_params(&params)?)?;
        let reply: InspectReply = serde_json::from_value(value).map_err(|_| OwnerError::Protocol {
            code: "protocol_error",
            message: "本机服务 inspect 响应无效".into(),
        })?;
        self.validate_reported_data_dir(&reply.data_dir)?;
        let content = match reply.content {
            WireInspectContent::Json { value } => InspectProjectContent::Json(value),
            WireInspectContent::Compact { value } => InspectProjectContent::CompactText(value),
        };
        Ok(InspectOutcome {
            project: reply.project,
            data_dir: reply.data_dir,
            summary: reply.summary,
            content,
        })
    }

    pub fn begin_request(&mut self, request_id: &str) -> Result<(), OwnerError> {
        let params = RequestBeginParams {
            protocol_version: OWNER_PROTOCOL_VERSION,
            data_dir: self.data_dir.clone(),
            request_id: request_id.to_string(),
        };
        let value = self.request_owner(OWNER_METHOD_REQUEST_BEGIN, to_params(&params)?)?;
        let reply: BeginReply = serde_json::from_value(value).map_err(|_| OwnerError::Protocol {
            code: "protocol_error",
            message: "本机服务 request.begin 响应无效".into(),
        })?;
        if !reply.armed {
            return Err(OwnerError::Remote(RpcError::new(
                "cancelled",
                "本机请求已被取消",
            )));
        }
        Ok(())
    }

    pub fn tool_call(
        &mut self,
        request_id: &str,
        call: &ToolCall,
    ) -> Result<OwnerToolResult, OwnerError> {
        self.tool_call_with_queue_wait(request_id, call, None)
    }

    pub fn tool_call_with_queue_wait(
        &mut self,
        request_id: &str,
        call: &ToolCall,
        queue_wait_ms: Option<u64>,
    ) -> Result<OwnerToolResult, OwnerError> {
        let params = ToolCallParams {
            protocol_version: OWNER_PROTOCOL_VERSION,
            data_dir: self.data_dir.clone(),
            request_id: request_id.to_string(),
            call: call.clone(),
            queue_wait_ms,
        };
        let value = self.request_owner(OWNER_METHOD_TOOL_CALL, to_params(&params)?)?;
        let reply: OwnerToolReply = serde_json::from_value(value).map_err(|_| OwnerError::Protocol {
            code: "protocol_error",
            message: "本机服务 tool.call 响应无效".into(),
        })?;
        Ok(match reply {
            OwnerToolReply::Ok { value } => OwnerToolResult::Value(value),
            OwnerToolReply::Error { error } => OwnerToolResult::Error(error.into_tool_error()),
        })
    }

    pub fn tool_prepare(
        &mut self,
        request_id: &str,
        call: &ToolCall,
    ) -> Result<OwnerPrepareResult, OwnerError> {
        self.tool_prepare_with_queue_wait(request_id, call, None)
    }

    pub fn tool_prepare_with_queue_wait(
        &mut self,
        request_id: &str,
        call: &ToolCall,
        queue_wait_ms: Option<u64>,
    ) -> Result<OwnerPrepareResult, OwnerError> {
        let params = ToolPrepareParams {
            protocol_version: OWNER_PROTOCOL_VERSION,
            data_dir: self.data_dir.clone(),
            request_id: request_id.to_string(),
            call: call.clone(),
            queue_wait_ms,
        };
        let value = self.request_owner(OWNER_METHOD_TOOL_PREPARE, to_params(&params)?)?;
        let reply: OwnerPrepareReply = serde_json::from_value(value).map_err(|_| OwnerError::Protocol {
            code: "protocol_error",
            message: "本机服务 tool.prepare 响应无效".into(),
        })?;
        Ok(match reply {
            OwnerPrepareReply::Ok { call } => OwnerPrepareResult::Prepared(call),
            OwnerPrepareReply::Error { error } => OwnerPrepareResult::Error(error.into_tool_error()),
        })
    }

    pub fn lookup_edit_commit(
        &mut self,
        folder: &str,
        project_id: Option<Uuid>,
        request_id: &str,
    ) -> Result<Option<EditCommitCredential>, OwnerError> {
        let params = EditLookupParams {
            protocol_version: OWNER_PROTOCOL_VERSION,
            data_dir: self.data_dir.clone(),
            folder: folder.to_string(),
            project_id,
            request_id: request_id.to_string(),
        };
        let value = self.request_owner(OWNER_METHOD_EDIT_LOOKUP, to_params(&params)?)?;
        let reply: EditLookupReply = serde_json::from_value(value).map_err(|_| OwnerError::Protocol {
            code: "protocol_error",
            message: "本机服务 edit.lookup 响应无效".into(),
        })?;
        Ok(reply.credential)
    }

    pub fn cancel_request(&mut self, request_id: &str) -> Result<bool, OwnerError> {
        let params = RequestCancelParams {
            protocol_version: OWNER_PROTOCOL_VERSION,
            data_dir: self.data_dir.clone(),
            request_id: request_id.to_string(),
        };
        let value = self.request_owner(OWNER_METHOD_REQUEST_CANCEL, to_params(&params)?)?;
        let reply: CancelReply = serde_json::from_value(value).map_err(|_| OwnerError::Protocol {
            code: "protocol_error",
            message: "本机服务 request.cancel 响应无效".into(),
        })?;
        Ok(reply.cancelled)
    }

    pub fn shutdown_write(&self) -> Result<(), OwnerError> {
        self.inner
            .shutdown_write()
            .map_err(OwnerError::Transport)
    }
}

fn parse_params<T: DeserializeOwned>(params: &Value) -> Result<T, RpcError> {
    serde_json::from_value(params.clone())
        .map_err(|_| RpcError::new("invalid_arguments", "本机请求参数无效"))
}

fn application_to_rpc(error: ApplicationError) -> RpcError {
    RpcError::new(error.code, error.message)
}

fn check_envelope(request: &RpcRequest, expected_data_dir: &Path) -> Result<(), RpcError> {
    let Some(object) = request.params.as_object() else {
        return Err(RpcError::new(
            "invalid_arguments",
            "本机请求参数必须是 JSON 对象",
        ));
    };
    match object.get("protocol_version") {
        Some(Value::Number(number))
            if number.as_u64() == Some(u64::from(OWNER_PROTOCOL_VERSION)) => {}
        Some(Value::Number(_)) => {
            return Err(RpcError::new(
                ERR_PROTOCOL_VERSION_MISMATCH,
                format!("本机服务仅支持协议版本 {OWNER_PROTOCOL_VERSION}"),
            ));
        }
        _ => {
            return Err(RpcError::new(
                "invalid_arguments",
                "缺少或无效的协议版本",
            ));
        }
    }
    let Some(data_dir) = object.get("data_dir").and_then(Value::as_str) else {
        return Err(RpcError::new("invalid_arguments", "缺少数据目录绑定"));
    };
    let matches = fs::canonicalize(Path::new(data_dir))
        .ok()
        .is_some_and(|canonical| canonical == expected_data_dir);
    if !matches {
        return Err(RpcError::new(
            ERR_DATA_DIR_MISMATCH,
            "请求数据目录与本机服务不匹配",
        ));
    }
    Ok(())
}

struct OwnerContext {
    app: Arc<api::App>,
    data_dir: PathBuf,
    instance_id: String,
    shutdown: TransportShutdown,
    workspace_owners: Arc<WorkspaceOwners>,
    response_budget: usize,
}

fn owner_overflow_error() -> ToolError {
    ToolError::new(
        crate::mcp::tools::ERR_RESULT_TOO_LARGE,
        "本机服务通道响应超过上限，请使用 compact=true 或缩小请求内容后重试",
    )
    .with_retryable(true)
    .with_details(serde_json::json!({
        "reason": "owner_channel_limit",
        "suggestion": "compact=true",
    }))
}

#[derive(Serialize)]
struct OwnerToolOkRef<'a> {
    status: &'static str,
    value: &'a Value,
}

fn owner_tool_ok_size(value: &Value) -> usize {
    serde_json::to_vec(&OwnerToolOkRef { status: "ok", value })
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

fn owner_build_image_retrieval(envelope: &serde_json::Map<String, Value>) -> Value {
    crate::mcp::server::build_image_retrieval(envelope)
}

fn owner_strip_images_for_channel(value: &Value, reason: &str) -> Option<Value> {
    let content = value.get("__cutline_mcp_content")?.as_array()?;
    let image_count = content
        .iter()
        .filter(|block| block["type"].as_str() == Some("image"))
        .count();
    if image_count == 0 {
        return None;
    }
    let text = content
        .iter()
        .find(|block| block["type"].as_str() == Some("text"))
        .and_then(|block| block["text"].as_str())?;
    let mut envelope: Value = serde_json::from_str(text).ok()?;
    let object = envelope.as_object_mut()?;
    let retrieval = owner_build_image_retrieval(object);
    object.remove("retrieval_request");
    object.insert("images_omitted".into(), Value::Bool(true));
    object.insert(
        "images_omitted_reason".into(),
        Value::String(reason.to_string()),
    );
    object.insert("images_omitted_count".into(), serde_json::json!(image_count));
    object.insert("retrieval".into(), retrieval);
    Some(envelope)
}

fn shape_owner_tool_value(value: Value, budget: usize) -> Option<Value> {
    let public = crate::mcp::server::sanitize_public_tool_value(value.clone());
    if owner_tool_ok_size(&public) <= budget {
        return Some(public);
    }
    if let Some(stripped) = owner_strip_images_for_channel(&value, "output_too_large") {
        let stripped = crate::mcp::server::sanitize_public_tool_value(stripped);
        if owner_tool_ok_size(&stripped) <= budget {
            return Some(stripped);
        }
    }
    None
}

fn owner_tool_reply_from_result(result: Result<Value, ToolError>, budget: usize) -> OwnerToolReply {
    match result {
        Ok(value) => match shape_owner_tool_value(value, budget) {
            Some(value) => OwnerToolReply::Ok { value },
            None => OwnerToolReply::Error {
                error: WireToolError::from_tool_error(&owner_overflow_error()),
            },
        },
        Err(error) => {
            let reply = OwnerToolReply::Error {
                error: WireToolError::from_tool_error(&error),
            };
            let size = serde_json::to_vec(&reply)
                .map(|bytes| bytes.len())
                .unwrap_or(usize::MAX);
            if size <= budget {
                reply
            } else {
                OwnerToolReply::Error {
                    error: WireToolError::from_tool_error(&owner_overflow_error()),
                }
            }
        }
    }
}

fn owner_prepare_reply_from_result(
    result: Result<ToolCall, ToolError>,
    budget: usize,
) -> OwnerPrepareReply {
    match result {
        Ok(call) => {
            let reply = OwnerPrepareReply::Ok { call };
            let size = serde_json::to_vec(&reply)
                .map(|bytes| bytes.len())
                .unwrap_or(usize::MAX);
            if size <= budget {
                reply
            } else {
                OwnerPrepareReply::Error {
                    error: WireToolError::from_tool_error(&owner_overflow_error()),
                }
            }
        }
        Err(error) => OwnerPrepareReply::Error {
            error: WireToolError::from_tool_error(&error),
        },
    }
}

impl OwnerContext {
    async fn run_tool_with_cancel<F, Fut>(&self, cancelled: Arc<AtomicBool>, make: F) -> Fut::Output
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: std::future::Future,
    {
        let token = CancellationToken::new();
        let mut future = Box::pin(make(token.clone()));
        let mut cancel_sent = false;
        loop {
            if !cancel_sent && (cancelled.load(Ordering::SeqCst) || self.shutdown.is_shutdown()) {
                token.cancel();
                cancel_sent = true;
            }
            if cancel_sent {
                return future.await;
            }
            tokio::select! {
                result = &mut future => return result,
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
    }

    async fn dispatch(
        &self,
        request: &RpcRequest,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<Value, RpcError> {
        let is_operation = matches!(
            request.method.as_str(),
            OWNER_METHOD_TOOL_CALL | OWNER_METHOD_TOOL_PREPARE
        );
        if self.shutdown.is_shutdown() {
            return Err(RpcError::new(ERR_OWNER_SHUTDOWN, "本机服务正在关闭"));
        }
        if !is_operation && cancelled.load(Ordering::SeqCst) {
            return Err(RpcError::new(ERR_OWNER_TIMEOUT, "本机请求已取消"));
        }
        check_envelope(request, &self.data_dir)?;
        #[cfg(test)]
        if request.method == TEST_WORKER_PANIC_METHOD {
            panic!("test worker panic");
        }
        let result = match request.method.as_str() {
            OWNER_METHOD_PING => {
                let _: PingParams = parse_params(&request.params)?;
                let ping = OwnerPing {
                    protocol_version: OWNER_PROTOCOL_VERSION,
                    service_pid: std::process::id(),
                    instance_id: self.instance_id.clone(),
                    data_dir: self.data_dir.clone(),
                    read_only: true,
                };
                serde_json::to_value(ping)
                    .map_err(|_| RpcError::new("internal", "无法编码本机服务响应"))
            }
            OWNER_METHOD_LOCATE => {
                let params: LocateParams = parse_params(&request.params)?;
                let workspace = match locate::authorize_workspace_dir(&params.folder, &self.data_dir) {
                    Ok(workspace) => workspace,
                    Err(error) => {
                        self.workspace_owners.remove_if_stale(Path::new(&params.folder));
                        return Err(application_to_rpc(error));
                    }
                };
                let bound = self
                    .app
                    .store
                    .find_by_workspace_dir(&workspace)
                    .await
                    .is_some();
                self.workspace_owners
                    .check_held_identity(&workspace, bound)
                    .map_err(|error| RpcError::new(error.code(), error.to_string()))?;
                let location = locate::locate_project_with_store(&self.app.store, &params.folder)
                    .await
                    .map_err(application_to_rpc)?;
                serde_json::to_value(location)
                    .map_err(|_| RpcError::new("internal", "无法编码本机服务响应"))
            }
            OWNER_METHOD_INSPECT => {
                let params: InspectParams = parse_params(&request.params)?;
                let workspace = match locate::authorize_workspace_dir(&params.folder, &self.data_dir) {
                    Ok(workspace) => workspace,
                    Err(error) => {
                        self.workspace_owners.remove_if_stale(Path::new(&params.folder));
                        return Err(application_to_rpc(error));
                    }
                };
                let bound = self
                    .app
                    .store
                    .find_by_workspace_dir(&workspace)
                    .await
                    .is_some();
                self.workspace_owners
                    .check_held_identity(&workspace, bound)
                    .map_err(|error| RpcError::new(error.code(), error.to_string()))?;
                let options = InspectOptions {
                    compact: params.compact,
                    detail: params.detail,
                    expected_project: params.project_id,
                };
                let outcome =
                    locate::inspect_project_with_store(&self.app.store, &params.folder, &options)
                        .await
                        .map_err(application_to_rpc)?;
                serde_json::to_value(InspectReply::from(outcome))
                    .map_err(|_| RpcError::new("internal", "无法编码本机服务响应"))
            }
            OWNER_METHOD_EDIT_LOOKUP => {
                let params: EditLookupParams = parse_params(&request.params)?;
                if !valid_owner_request_id(&params.request_id) {
                    return Err(RpcError::new("invalid_arguments", "本机请求标识无效"));
                }
                let workspace_dir =
                    locate::authorize_workspace_dir(&params.folder, &self.data_dir)
                        .map_err(application_to_rpc)?;
                let Some(workspace) = self
                    .app
                    .store
                    .find_by_workspace_dir(&workspace_dir)
                    .await
                else {
                    return Err(RpcError::new(
                        locate::ERR_PROJECT_NOT_FOUND,
                        "当前数据目录中没有绑定到此工作区的项目",
                    ));
                };
                self.workspace_owners
                    .check_held_identity(&workspace_dir, true)
                    .map_err(|error| RpcError::new(error.code(), error.to_string()))?;
                let snapshot = workspace.snapshot().await;
                if let Some(expected) = params.project_id
                    && expected != snapshot.id
                {
                    return Err(RpcError::new(
                        locate::ERR_PROJECT_MISMATCH,
                        "项目与定位到的工作区不匹配",
                    ));
                }
                let credential = crate::application::edit::lookup_edit_commit(
                    &workspace,
                    &params.request_id,
                )
                .await
                .map_err(|error| RpcError::new(error.code, error.message))?;
                serde_json::to_value(EditLookupReply { credential })
                    .map_err(|_| RpcError::new("internal", "无法编码本机服务响应"))
            }
            OWNER_METHOD_TOOL_CALL => {
                let params: ToolCallParams = parse_params(&request.params)?;
                if !valid_owner_request_id(&params.request_id) {
                    return Err(RpcError::new("invalid_arguments", "本机请求标识无效"));
                }
                if cancelled.load(Ordering::SeqCst) {
                    return Err(RpcError::new("cancelled", "本机请求已取消"));
                }
                let handler = ApplicationHandler::for_owner(
                    self.app.clone(),
                    self.workspace_owners.clone(),
                )
                .await;
                let outcome = self
                    .run_tool_with_cancel(cancelled.clone(), |token| {
                        crate::mcp::tools::ToolHandler::call(&handler, params.call, token)
                    })
                    .await;
                let reply = owner_tool_reply_from_result(outcome, self.response_budget);
                serde_json::to_value(reply)
                    .map_err(|_| RpcError::new("internal", "无法编码本机服务响应"))
            }
            OWNER_METHOD_TOOL_PREPARE => {
                let params: ToolPrepareParams = parse_params(&request.params)?;
                if !valid_owner_request_id(&params.request_id) {
                    return Err(RpcError::new("invalid_arguments", "本机请求标识无效"));
                }
                if cancelled.load(Ordering::SeqCst) {
                    return Err(RpcError::new("cancelled", "本机请求已取消"));
                }
                let handler = ApplicationHandler::for_owner(
                    self.app.clone(),
                    self.workspace_owners.clone(),
                )
                .await;
                let outcome = self
                    .run_tool_with_cancel(cancelled.clone(), |token| {
                        crate::mcp::tools::ToolHandler::prepare_job(&handler, params.call, token)
                    })
                    .await;
                let reply = owner_prepare_reply_from_result(outcome, self.response_budget);
                serde_json::to_value(reply)
                    .map_err(|_| RpcError::new("internal", "无法编码本机服务响应"))
            }
            _ => Err(RpcError::new("unknown_method", "未知本机请求方法")),
        };
        if !is_operation && cancelled.load(Ordering::SeqCst) {
            return Err(RpcError::new(ERR_OWNER_TIMEOUT, "本机请求已取消"));
        }
        if !is_operation && self.shutdown.is_shutdown() {
            return Err(RpcError::new(ERR_OWNER_SHUTDOWN, "本机服务正在关闭"));
        }
        result
    }
}

struct OwnerJob {
    id: u64,
    request: RpcRequest,
    reply: SyncSender<Result<Value, RpcError>>,
    cancelled: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
}

struct OwnerQueueState {
    jobs: VecDeque<Arc<OwnerJob>>,
    closed: bool,
}

struct OwnerQueue {
    state: Mutex<OwnerQueueState>,
    available: Condvar,
    capacity: usize,
    next_id: AtomicU64,
}

impl OwnerQueue {
    fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(OwnerQueueState {
                jobs: VecDeque::new(),
                closed: false,
            }),
            available: Condvar::new(),
            capacity: capacity.max(1),
            next_id: AtomicU64::new(1),
        })
    }

    fn next_job_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst)
    }

    fn close(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = true;
        drop(state);
        self.available.notify_all();
    }

    fn enqueue(
        &self,
        job: Arc<OwnerJob>,
        metrics: Option<&Arc<JobMetrics>>,
    ) -> Result<(), RpcError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closed {
            return Err(RpcError::new(ERR_OWNER_UNAVAILABLE, "本机服务已停止"));
        }
        if state.jobs.len() >= self.capacity {
            return Err(RpcError::new(ERR_OWNER_BUSY, "本机服务请求队列已满"));
        }
        if let Some(metrics) = metrics {
            metrics.queued_jobs.fetch_add(1, Ordering::SeqCst);
        }
        state.jobs.push_back(job);
        drop(state);
        self.available.notify_one();
        Ok(())
    }

    fn remove(&self, job_id: u64) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(position) = state.jobs.iter().position(|job| job.id == job_id) {
            state.jobs.remove(position);
            true
        } else {
            false
        }
    }

    fn pop(&self, shutdown: &TransportShutdown) -> Option<Arc<OwnerJob>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if state.closed || shutdown.is_shutdown() {
                return None;
            }
            if let Some(job) = state.jobs.pop_front() {
                job.started.store(true, Ordering::SeqCst);
                return Some(job);
            }
            let (next, _timeout) = self
                .available
                .wait_timeout(state, WORKER_POLL_INTERVAL)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
        }
    }
}

const CANCEL_TOMBSTONE_TTL: Duration = Duration::from_secs(60);
const MAX_CANCEL_TOMBSTONES: usize = 256;

struct ActiveCancelEntry {
    cancelled: Arc<AtomicBool>,
    attached: bool,
    begun_at: Instant,
}

struct CancelState {
    active: HashMap<String, ActiveCancelEntry>,
    tombstones: HashMap<String, Instant>,
}

struct CancelRegistry {
    state: Mutex<CancelState>,
    begin_ttl: Duration,
}

impl CancelRegistry {
    fn new(begin_ttl: Duration) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(CancelState {
                active: HashMap::new(),
                tombstones: HashMap::new(),
            }),
            begin_ttl: begin_ttl.max(Duration::from_millis(50)),
        })
    }

    fn prune_tombstones(map: &mut HashMap<String, Instant>) {
        let now = Instant::now();
        map.retain(|_, recorded| now.duration_since(*recorded) <= CANCEL_TOMBSTONE_TTL);
        while map.len() >= MAX_CANCEL_TOMBSTONES {
            let Some(oldest) = map
                .iter()
                .min_by_key(|(_, recorded)| **recorded)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            map.remove(&oldest);
        }
    }

    fn prune_active(&self, state: &mut CancelState) {
        let now = Instant::now();
        state.active.retain(|_, entry| {
            entry.attached || now.duration_since(entry.begun_at) <= self.begin_ttl
        });
    }

    fn begin(&self, request_id: &str) -> Result<(), RpcError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_tombstones(&mut state.tombstones);
        self.prune_active(&mut state);
        if state.tombstones.remove(request_id).is_some() {
            return Err(RpcError::new("cancelled", "本机请求已取消"));
        }
        if state.active.contains_key(request_id) {
            return Err(RpcError::new(
                "request_conflict",
                "相同本机请求标识仍在处理中",
            ));
        }
        if state.active.len() >= OWNER_MAX_ACTIVE_REQUESTS {
            return Err(RpcError::new(
                ERR_OWNER_BUSY,
                "本机请求登记已满，请稍后重试",
            ));
        }
        state.active.insert(
            request_id.to_string(),
            ActiveCancelEntry {
                cancelled: Arc::new(AtomicBool::new(false)),
                attached: false,
                begun_at: Instant::now(),
            },
        );
        Ok(())
    }

    fn attach(&self, request_id: &str) -> Result<Arc<AtomicBool>, RpcError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_tombstones(&mut state.tombstones);
        self.prune_active(&mut state);
        if state.tombstones.remove(request_id).is_some() {
            return Err(RpcError::new("cancelled", "本机请求已取消"));
        }
        if let Some(entry) = state.active.get_mut(request_id) {
            if entry.attached {
                return Err(RpcError::new(
                    "request_conflict",
                    "相同本机请求标识仍在处理中",
                ));
            }
            if entry.cancelled.load(Ordering::SeqCst) {
                state.active.remove(request_id);
                return Err(RpcError::new("cancelled", "本机请求已取消"));
            }
            entry.attached = true;
            entry.begun_at = Instant::now();
            return Ok(entry.cancelled.clone());
        }
        if state.active.len() >= OWNER_MAX_ACTIVE_REQUESTS {
            return Err(RpcError::new(
                ERR_OWNER_BUSY,
                "本机请求登记已满，请稍后重试",
            ));
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        state.active.insert(
            request_id.to_string(),
            ActiveCancelEntry {
                cancelled: cancelled.clone(),
                attached: true,
                begun_at: Instant::now(),
            },
        );
        Ok(cancelled)
    }

    fn cancel(&self, request_id: &str) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.prune_active(&mut state);
        if let Some(entry) = state.active.remove(request_id) {
            entry.cancelled.store(true, Ordering::SeqCst);
            if entry.attached {
                state.active.insert(request_id.to_string(), entry);
            } else {
                Self::prune_tombstones(&mut state.tombstones);
                state.tombstones.insert(request_id.to_string(), Instant::now());
            }
            true
        } else {
            Self::prune_tombstones(&mut state.tombstones);
            state.tombstones.insert(request_id.to_string(), Instant::now());
            false
        }
    }

    fn release(&self, request_id: &str, cancelled: &Arc<AtomicBool>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state
            .active
            .get(request_id)
            .is_some_and(|entry| Arc::ptr_eq(&entry.cancelled, cancelled))
        {
            state.active.remove(request_id);
        }
    }
}

struct RequestGateway {
    shutdown: TransportShutdown,
    request_timeout: Duration,
    operation_timeout: Duration,
    data_dir: PathBuf,
    instance_id: String,
    cancels: Arc<CancelRegistry>,
    business_queue: Arc<OwnerQueue>,
    control_queue: Arc<OwnerQueue>,
    metrics: Arc<JobMetrics>,
}

impl RequestGateway {
    fn decrement_queued(metrics: &Option<&Arc<JobMetrics>>) {
        if let Some(metrics) = metrics {
            metrics.queued_jobs.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn handle(&self, request: &RpcRequest) -> Result<Value, RpcError> {
        if self.shutdown.is_shutdown() {
            return Err(RpcError::new(ERR_OWNER_SHUTDOWN, "本机服务正在关闭"));
        }
        match request.method.as_str() {
            OWNER_METHOD_PING => {
                check_envelope(request, &self.data_dir)?;
                let _: PingParams = parse_params(&request.params)?;
                let ping = OwnerPing {
                    protocol_version: OWNER_PROTOCOL_VERSION,
                    service_pid: std::process::id(),
                    instance_id: self.instance_id.clone(),
                    data_dir: self.data_dir.clone(),
                    read_only: true,
                };
                let value = serde_json::to_value(ping)
                    .map_err(|_| RpcError::new("internal", "无法编码本机服务响应"))?;
                self.metrics.completed_jobs.fetch_add(1, Ordering::SeqCst);
                return Ok(value);
            }
            OWNER_METHOD_REQUEST_CANCEL => {
                check_envelope(request, &self.data_dir)?;
                let params: RequestCancelParams = parse_params(&request.params)?;
                if !valid_owner_request_id(&params.request_id) {
                    return Err(RpcError::new("invalid_arguments", "本机请求标识无效"));
                }
                let cancelled = self.cancels.cancel(&params.request_id);
                return serde_json::to_value(CancelReply { cancelled })
                    .map_err(|_| RpcError::new("internal", "无法编码本机服务响应"));
            }
            OWNER_METHOD_REQUEST_BEGIN => {
                check_envelope(request, &self.data_dir)?;
                let params: RequestBeginParams = parse_params(&request.params)?;
                if !valid_owner_request_id(&params.request_id) {
                    return Err(RpcError::new("invalid_arguments", "本机请求标识无效"));
                }
                self.cancels.begin(&params.request_id)?;
                return serde_json::to_value(BeginReply { armed: true })
                    .map_err(|_| RpcError::new("internal", "无法编码本机服务响应"));
            }
            _ => {}
        }
        let is_operation = matches!(
            request.method.as_str(),
            OWNER_METHOD_TOOL_CALL | OWNER_METHOD_TOOL_PREPARE
        );
        let is_control = matches!(
            request.method.as_str(),
            OWNER_METHOD_LOCATE | OWNER_METHOD_EDIT_LOOKUP
        );
        let queue = if is_control {
            self.control_queue.clone()
        } else {
            self.business_queue.clone()
        };
        let request_key = if is_operation {
            request
                .params
                .get("request_id")
                .and_then(Value::as_str)
                .filter(|value| valid_owner_request_id(value))
                .map(str::to_owned)
        } else {
            None
        };
        let cancelled = match &request_key {
            Some(key) => match self.cancels.attach(key) {
                Ok(flag) => flag,
                Err(error) => return Err(error),
            },
            None => Arc::new(AtomicBool::new(false)),
        };
        let started = Arc::new(AtomicBool::new(false));
        let job_id = queue.next_job_id();
        let (reply, receiver) = mpsc::sync_channel(1);
        let job = Arc::new(OwnerJob {
            id: job_id,
            request: request.clone(),
            reply,
            cancelled: cancelled.clone(),
            started: started.clone(),
        });
        let queue_metrics = if is_control { None } else { Some(&self.metrics) };
        if let Err(error) = queue.enqueue(job, queue_metrics) {
            if error.code == ERR_OWNER_BUSY {
                self.metrics.busy_rejections.fetch_add(1, Ordering::SeqCst);
            }
            if let Some(key) = &request_key {
                self.cancels.release(key, &cancelled);
            }
            return Err(error);
        }
        let timeout = if is_operation {
            self.operation_timeout
        } else {
            self.request_timeout
        };
        let queue_wait = if is_operation {
            request
                .params
                .get("queue_wait_ms")
                .and_then(Value::as_u64)
                .map(Duration::from_millis)
        } else {
            None
        };
        let started_at = Instant::now();
        loop {
            let elapsed = started_at.elapsed();
            if !started.load(Ordering::SeqCst) && cancelled.load(Ordering::SeqCst) {
                if queue.remove(job_id) {
                    Self::decrement_queued(&queue_metrics);
                    if let Some(key) = &request_key {
                        self.cancels.release(key, &cancelled);
                    }
                    return Err(RpcError::new("cancelled", "本机请求已取消"));
                }
            }
            if !started.load(Ordering::SeqCst)
                && queue_wait.is_some_and(|limit| elapsed >= limit)
            {
                if queue.remove(job_id) {
                    Self::decrement_queued(&queue_metrics);
                    cancelled.store(true, Ordering::SeqCst);
                    if let Some(key) = &request_key {
                        self.cancels.release(key, &cancelled);
                    }
                    return Err(RpcError::new(
                        ERR_OWNER_BUSY,
                        "本机服务正忙，请稍后重试",
                    ));
                }
            }
            if elapsed >= timeout {
                cancelled.store(true, Ordering::SeqCst);
                if queue.remove(job_id) {
                    Self::decrement_queued(&queue_metrics);
                }
                if let Some(key) = &request_key {
                    self.cancels.release(key, &cancelled);
                }
                return Err(RpcError::new(ERR_OWNER_TIMEOUT, "本机请求处理超时"));
            }
            if self.shutdown.is_shutdown() {
                cancelled.store(true, Ordering::SeqCst);
                if queue.remove(job_id) {
                    Self::decrement_queued(&queue_metrics);
                }
                if let Some(key) = &request_key {
                    self.cancels.release(key, &cancelled);
                }
                return Err(RpcError::new(ERR_OWNER_SHUTDOWN, "本机服务正在关闭"));
            }
            let remaining = timeout.saturating_sub(elapsed);
            let wait = remaining
                .min(queue_wait.map_or(Duration::from_millis(10), |limit| {
                    limit
                        .saturating_sub(elapsed)
                        .min(Duration::from_millis(10))
                }))
                .max(Duration::from_millis(1));
            match receiver.recv_timeout(wait) {
                Ok(result) => {
                    if let Some(key) = &request_key {
                        self.cancels.release(key, &cancelled);
                    }
                    return result;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    cancelled.store(true, Ordering::SeqCst);
                    if queue.remove(job_id) {
                        Self::decrement_queued(&queue_metrics);
                    }
                    if let Some(key) = &request_key {
                        self.cancels.release(key, &cancelled);
                    }
                    return Err(RpcError::new(ERR_OWNER_UNAVAILABLE, "本机服务已停止"));
                }
            }
        }
    }
}

async fn wait_for_cancel(cancelled: &AtomicBool, shutdown: &TransportShutdown) {
    loop {
        if cancelled.load(Ordering::SeqCst) || shutdown.is_shutdown() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn worker_loop(
    runtime: tokio::runtime::Runtime,
    queue: Arc<OwnerQueue>,
    context: Arc<OwnerContext>,
    shutdown: TransportShutdown,
    metrics: Option<Arc<JobMetrics>>,
) {
    let mut runtime = Some(runtime);
    loop {
        if shutdown.is_shutdown() {
            break;
        }
        let Some(job) = queue.pop(&shutdown) else {
            if shutdown.is_shutdown() {
                break;
            }
            continue;
        };
        if let Some(metrics) = &metrics {
            metrics.queued_jobs.fetch_sub(1, Ordering::SeqCst);
            metrics.active_jobs.fetch_add(1, Ordering::SeqCst);
        }
        let is_operation = matches!(
            job.request.method.as_str(),
            OWNER_METHOD_TOOL_CALL | OWNER_METHOD_TOOL_PREPARE
        );
        let result = if job.cancelled.load(Ordering::SeqCst) || shutdown.is_shutdown() {
            if is_operation && job.cancelled.load(Ordering::SeqCst) && !shutdown.is_shutdown() {
                Err(RpcError::new("cancelled", "本机请求已取消"))
            } else {
                Err(RpcError::new(
                    ERR_OWNER_UNAVAILABLE,
                    "本机服务不可用或请求已取消",
                ))
            }
        } else {
            // Drop an in-flight read-only future promptly when its gateway
            // request times out/cancels or the owner service shuts down, so a
            // blocked workspace lock cannot pin a worker or delay join.
            // Project operations propagate cancellation into the same
            // ApplicationHandler layer (B05 authority) instead of dropping the
            // future, so an already-committed edit keeps its credential.
            // A panic inside a worker job is caught and isolated; the worker
            // thread stays alive and replaces its runtime so pool capacity is
            // preserved and the caller gets a structured internal error.
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                runtime.as_ref().expect("worker runtime available").block_on(async {
                    if is_operation {
                        context.dispatch(&job.request, &job.cancelled).await
                    } else {
                        tokio::select! {
                            biased;
                            result = context.dispatch(&job.request, &job.cancelled) => result,
                            _ = wait_for_cancel(&job.cancelled, &shutdown) => {
                                if job.cancelled.load(Ordering::SeqCst) {
                                    Err(RpcError::new(ERR_OWNER_TIMEOUT, "本机请求已取消"))
                                } else {
                                    Err(RpcError::new(ERR_OWNER_SHUTDOWN, "本机服务正在关闭"))
                                }
                            }
                        }
                    }
                })
            }));
            match outcome {
                Ok(result) => result,
                Err(_) => {
                    runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .ok();
                    Err(RpcError::new(
                        "internal",
                        "本机服务工作线程内部错误",
                    ))
                }
            }
        };
        // The caller can observe the reply immediately, even on the panic path.
        // Finish accounting before waking it so this job is no longer active.
        if let Some(metrics) = &metrics {
            metrics.active_jobs.fetch_sub(1, Ordering::SeqCst);
            metrics.completed_jobs.fetch_add(1, Ordering::SeqCst);
        }
        let _ = job.reply.try_send(result);
        if shutdown.is_shutdown() || runtime.is_none() {
            break;
        }
    }
}

fn workspace_has_sync_candidate(root: &Path) -> bool {
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > 4096 {
                return false;
            }
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if depth < 32
                    && !name.starts_with('.')
                    && !matches!(
                        name,
                        "node_modules"
                            | "target"
                            | "dist"
                            | "build"
                            | "__pycache__"
                            | "venv"
                            | "Library"
                            | "AppData"
                            | "System Volume Information"
                            | "$RECYCLE.BIN"
                    )
                {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            if !file_type.is_file() || name.starts_with('.') || name.starts_with("._") {
                continue;
            }
            let lower_name = name.to_ascii_lowercase();
            if matches!(
                lower_name.as_str(),
                "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock" | "cargo.lock" | "tsconfig.json"
            ) {
                continue;
            }
            let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
                continue;
            };
            if matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp4" | "mov" | "mkv" | "webm"
                    | "mp3" | "m4a" | "aac" | "wav" | "ogg" | "flac"
                    | "png" | "jpg" | "jpeg"
                    | "md" | "txt" | "srt" | "vtt" | "ass" | "csv" | "json" | "yaml" | "yml"
            ) {
                return true;
            }
        }
    }
    false
}

struct StartupProjectAction {
    id: Uuid,
    workspace: PathBuf,
    handle: Arc<crate::store::Workspace>,
}

#[derive(Default)]
struct BoundWorkspaceStartupPlan {
    workspaces: Vec<(PathBuf, usize)>,
    legacy_migrations: Vec<StartupProjectAction>,
    temp_cleanups: Vec<StartupProjectAction>,
    orphan_rollbacks: Vec<StartupProjectAction>,
}

fn collect_bound_workspace_refs(
    app: &Arc<api::App>,
) -> Result<BoundWorkspaceStartupPlan, OwnerError> {
    // OwnerServer::start is synchronous and may be called from inside the
    // service's Tokio runtime (start_server). Enumerate bound workspaces on a
    // short-lived helper thread with its own runtime so we never call
    // Runtime::block_on from within an async runtime. This phase is strictly
    // read-only: marker upgrades, temp cleanup and orphan manifest rollback are
    // planned here and only applied after every startup preflight/lease step
    // has succeeded.
    let app = app.clone();
    let (sender, receiver) = mpsc::sync_channel(1);
    let helper = thread::Builder::new()
        .name("cutline-owner-workspaces".into())
        .spawn(move || {
            let result = (|| -> Result<BoundWorkspaceStartupPlan, OwnerError> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| {
                        OwnerError::Thread(format!("无法创建工作区枚举运行时：{error}"))
                    })?;
                let entries = runtime.block_on(app.store.list());
                let mut plan = BoundWorkspaceStartupPlan::default();
                let mut workspaces: BTreeMap<PathBuf, usize> = BTreeMap::new();
                for entry in entries {
                    let value = serde_json::to_value(&entry).map_err(|_| {
                        OwnerError::Thread("无法读取已绑定工作区列表".into())
                    })?;
                    let Some(path) = value
                        .get("workspace_dir")
                        .and_then(Value::as_str)
                        .map(PathBuf::from)
                    else {
                        continue;
                    };
                    let Some(id) = value
                        .get("id")
                        .and_then(Value::as_str)
                        .and_then(|id| id.parse::<Uuid>().ok())
                    else {
                        continue;
                    };
                    if let Ok(canonical) = fs::canonicalize(&path)
                        && canonical.is_dir()
                    {
                        if let Some(workspace) = runtime.block_on(app.store.get(id)) {
                            let snapshot = runtime.block_on(workspace.snapshot());
                            let evidence =
                                locate::inspect_workspace_sync_evidence(&workspace);
                            if evidence.legacy_marker() {
                                locate::preflight_legacy_workspace_sync_marker(&workspace)
                                    .map_err(|error| {
                                        OwnerError::Thread(format!(
                                            "工作区绑定 {id}（{}）旧版同步完成标记安全升级失败，拒绝以无租约状态启动：{error}",
                                            canonical.display()
                                        ))
                                    })?;
                                plan.legacy_migrations.push(StartupProjectAction {
                                    id,
                                    workspace: canonical.clone(),
                                    handle: workspace.clone(),
                                });
                                plan.temp_cleanups.push(StartupProjectAction {
                                    id,
                                    workspace: canonical.clone(),
                                    handle: workspace.clone(),
                                });
                                *workspaces.entry(canonical).or_default() += 1;
                                continue;
                            }
                            if evidence.committed() {
                                if let Some(anomaly) = evidence.anomaly() {
                                    eprintln!(
                                        "Cutline: 工作区绑定 {id}（{}）存在同步标记异常但已有有效提交证据，保留绑定并继续恢复：{anomaly}",
                                        canonical.display()
                                    );
                                }
                                if evidence.cleanup_eligible() {
                                    plan.temp_cleanups.push(StartupProjectAction {
                                        id,
                                        workspace: canonical.clone(),
                                        handle: workspace.clone(),
                                    });
                                }
                                *workspaces.entry(canonical).or_default() += 1;
                                continue;
                            }
                            if let Some(damage) = evidence.unconfirmed_damage() {
                                // Never continue serving a bound project with
                                // no owner lease: preserve all files untouched
                                // and refuse startup until the marker anomaly
                                // is repaired.
                                return Err(OwnerError::Thread(format!(
                                    "工作区绑定 {id}（{}）同步完成标记损坏且无有效提交证据，拒绝启动并保留项目/资产/.cutline 待人工修复：{damage}",
                                    canonical.display()
                                )));
                            }
                            let orphaned_partial = !canonical.join(LEASE_DIR).exists()
                                && snapshot.workspace_files.is_empty()
                                && snapshot.workspace_issues.is_empty()
                                && snapshot.assets.is_empty()
                                && snapshot.sounds.is_empty()
                                && snapshot.artwork.is_empty()
                                && workspace_has_sync_candidate(&canonical);
                            if orphaned_partial {
                                // Legacy marker-less orphan partial binding:
                                // defer manifest rollback until startup commit.
                                plan.orphan_rollbacks.push(StartupProjectAction {
                                    id,
                                    workspace: canonical.clone(),
                                    handle: workspace.clone(),
                                });
                                continue;
                            }
                        }
                        *workspaces.entry(canonical).or_default() += 1;
                    }
                }
                plan.workspaces = workspaces.into_iter().collect();
                Ok(plan)
            })();
            let _ = sender.send(result);
        })
        .map_err(|error| OwnerError::Thread(format!("无法启动工作区枚举线程：{error}")))?;
    let result = receiver.recv().map_err(|_| {
        OwnerError::Thread("工作区枚举线程未返回结果".into())
    })?;
    let _ = helper.join();
    result
}

fn apply_orphan_rollbacks(actions: Vec<StartupProjectAction>) -> Result<(), OwnerError> {
    if actions.is_empty() {
        return Ok(());
    }
    let (sender, receiver) = mpsc::sync_channel(1);
    let helper = thread::Builder::new()
        .name("cutline-owner-orphans".into())
        .spawn(move || {
            let result = (|| -> Result<(), OwnerError> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| {
                        OwnerError::Thread(format!("无法创建孤儿回滚运行时：{error}"))
                    })?;
                for action in actions {
                    runtime
                        .block_on(action.handle.update(|project| {
                            project.workspace_dir = None;
                            project.workspace_files.clear();
                            project.workspace_issues.clear();
                            Ok(())
                        }))
                        .map_err(|error| {
                            OwnerError::Thread(format!(
                                "回滚未完成工作区绑定失败：{error}"
                            ))
                        })?;
                    eprintln!(
                        "Cutline: 已回滚未完成的工作区绑定 {}（{}）",
                        action.id,
                        action.workspace.display()
                    );
                }
                Ok(())
            })();
            let _ = sender.send(result);
        })
        .map_err(|error| OwnerError::Thread(format!("无法启动孤儿回滚线程：{error}")))?;
    let result = receiver.recv().map_err(|_| {
        OwnerError::Thread("孤儿回滚线程未返回结果".into())
    })?;
    let _ = helper.join();
    result
}

/// Open/create/bind a project through the owner service using its existing
/// Store and shared WorkspaceOwners registry. Mirrors the standalone
/// `open_project` semantics (reuse bound project without rescanning; first
/// bind acquires the workspace lease, syncs the workspace and commits the
/// marker/lease) without calling `Store::open` or acquiring a second lease.
pub(crate) async fn owner_open_or_reuse_project(
    app: &Arc<api::App>,
    owners: &Arc<WorkspaceOwners>,
    engines: &Engines,
    folder: &str,
    cancel: &CancellationToken,
) -> Result<locate::OpenOutcome, ApplicationError> {
    let workspace_dir = locate::authorize_workspace_dir(folder, app.store.data_dir())?;
    let _operation_lock = owners.lock_workspace_operation(&workspace_dir).await;
    if owners.shutdown_handle().is_cancelled() {
        return Err(ApplicationError::new("cancelled", "请求已取消"));
    }
    if cancel.is_cancelled() {
        return Err(ApplicationError::new("cancelled", "请求已取消"));
    }
    if let Some(workspace) = app.store.find_by_workspace_dir(&workspace_dir).await {
        if !owners.is_committed(&workspace_dir) {
            let (_, token) = owners
                .acquire_if_absent_pinned(&workspace_dir)
                .map_err(|error| locate::map_owner_error(&error))?;
            let mut lease_guard = WorkspaceLeaseGuard::new(owners.clone(), token);
            if let Err(error) = lease_guard.commit() {
                lease_guard.rollback_and_release().await;
                return Err(locate::map_owner_error(&error));
            }
        }
        owners
            .check_held_identity(&workspace_dir, true)
            .map_err(|error| locate::map_owner_error(&error))?;
        let snapshot = workspace.snapshot().await;
        return Ok(locate::OpenOutcome {
            project: ProjectSummary::from_project(&snapshot, &workspace_dir, Some(false)),
            data_dir: app.store.data_dir().to_path_buf(),
        });
    }
    let (newly_acquired, token) = owners
        .acquire_if_absent_pinned(&workspace_dir)
        .map_err(|error| locate::map_owner_error(&error))?;
    let mut lease_guard = WorkspaceLeaseGuard::new(owners.clone(), token);
    if !newly_acquired
        && let Err(error) = lease_guard.promote_to_ref()
    {
        lease_guard.release_failed();
        return Err(locate::map_owner_error(&error));
    }
    let title = workspace_dir
        .file_name()
        .and_then(|name| name.to_str())
        .map(|s| s.chars().filter(|c| !c.is_control()).take(64).collect::<String>())
        .unwrap_or_default();
    let created = match app.store.create(title).await {
        Ok(project) => project,
        Err(_) => {
            lease_guard.release_failed();
            return Err(ApplicationError::new(
                locate::ERR_STORE_OPEN,
                "无法在 Cutline 数据目录中创建项目",
            ));
        }
    };
    let Some(workspace) = app.store.get(created.id).await else {
        lease_guard.release_failed();
        return Err(ApplicationError::new(
            locate::ERR_STORE_OPEN,
            "创建项目后无法读取项目",
        ));
    };
    let before_snapshot = workspace.snapshot().await;
    let rollback = locate::WorkspaceRollback::capture(&before_snapshot);
    let writer_guard = match workspace.acquire() {
        Ok(guard) => guard,
        Err(_) => {
            lease_guard.release_failed();
            return Err(ApplicationError::new(
                locate::ERR_WORKSPACE_BUSY,
                "当前项目正在执行其他写入",
            ));
        }
    };
    lease_guard.attach_writer_guard(writer_guard);
    lease_guard.attach_cleanup(workspace.clone(), rollback);
    let sync_result = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            lease_guard.rollback_and_release().await;
            return Err(ApplicationError::new("cancelled", "请求已取消"));
        }
        result = crate::workspace_sync::sync_workspace_locked(
            engines,
            &workspace,
            app.store.data_dir(),
            Some(workspace_dir.clone()),
        ) => result,
    };
    match sync_result {
        Ok(_) => {
            if let Err(marker_error) = locate::mark_workspace_sync_committed(&workspace) {
                lease_guard.rollback_and_release().await;
                return Err(ApplicationError::new(
                    locate::ERR_WORKSPACE_SYNC,
                    format!("工作区同步完成标记异常：{marker_error}"),
                ));
            }
            if let Err(error) = lease_guard.commit() {
                lease_guard.rollback_and_release().await;
                return Err(locate::map_owner_error(&error));
            }
            let snapshot = workspace.snapshot().await;
            Ok(locate::OpenOutcome {
                project: ProjectSummary::from_project(
                    &snapshot,
                    &workspace_dir,
                    Some(true),
                ),
                data_dir: app.store.data_dir().to_path_buf(),
            })
        }
        Err(_) => {
            lease_guard.rollback_and_release().await;
            Err(ApplicationError::new(
                locate::ERR_WORKSPACE_SYNC,
                "同步工作区目录失败",
            ))
        }
    }
}

pub struct OwnerServer {
    shutdown: TransportShutdown,
    endpoint: PathBuf,
    channel_dir: PathBuf,
    created_channel_dir: bool,
    created_fallback_base: Option<PathBuf>,
    serve_thread: Option<thread::JoinHandle<Result<(), TransportError>>>,
    workers: Vec<thread::JoinHandle<()>>,
    business_queue: Arc<OwnerQueue>,
    control_queue: Arc<OwnerQueue>,
    workspace_owners: Arc<WorkspaceOwners>,
    registered_data_dir: Option<PathBuf>,
    metrics: Arc<JobMetrics>,
    joined: bool,
}

impl std::fmt::Debug for OwnerServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OwnerServer")
            .field("endpoint", &self.endpoint)
            .field("channel_dir", &self.channel_dir)
            .field("joined", &self.joined)
            .finish()
    }
}

impl OwnerServer {
    pub fn start(app: Arc<api::App>) -> Result<Self, OwnerError> {
        Self::start_with_config(app, OwnerConfig::default())
    }

    pub fn start_with_config(app: Arc<api::App>, config: OwnerConfig) -> Result<Self, OwnerError> {
        if config.worker_threads == 0 {
            return Err(OwnerError::InvalidConfig("worker_threads 至少为 1".into()));
        }
        if config.queue_capacity == 0 {
            return Err(OwnerError::InvalidConfig("queue_capacity 至少为 1".into()));
        }
        if config.request_timeout.is_zero() {
            return Err(OwnerError::InvalidConfig("request_timeout 必须大于 0".into()));
        }
        if config.operation_timeout.is_zero() {
            return Err(OwnerError::InvalidConfig("operation_timeout 必须大于 0".into()));
        }
        let canonical = canonical_data_dir(app.store.data_dir())?;
        let workspace_owners = take_shared_owners_for_start(&canonical);
        let mut startup_plan = match collect_bound_workspace_refs(&app) {
            Ok(plan) => plan,
            Err(error) => {
                return Err(error);
            }
        };
        let mut bound_tokens = Vec::with_capacity(startup_plan.workspaces.len());
        for (workspace, count) in &startup_plan.workspaces {
            match workspace_owners.reconcile_refs_pinned(workspace, *count) {
                Ok(token) => bound_tokens.push(token),
                Err(error) => {
                    workspace_owners.rollback_startup_tokens(&bound_tokens);
                    return Err(error);
                }
            }
        }
        let (channel_dir, fallback_base) = match resolve_channel_dir(&canonical) {
            Ok(value) => value,
            Err(error) => {
                workspace_owners.rollback_startup_tokens(&bound_tokens);
                return Err(error);
            }
        };
        let mut created_fallback_base = None;
        #[cfg(unix)]
        let created_channel_dir = match (|| -> Result<bool, OwnerError> {
            if let Some(base) = &fallback_base {
                let created = ensure_private_dir(base)?;
                if created {
                    created_fallback_base = Some(base.clone());
                }
            }
            ensure_private_dir(&channel_dir)
        })() {
            Ok(created) => created,
            Err(error) => {
                workspace_owners.rollback_startup_tokens(&bound_tokens);
                if let Some(base) = &created_fallback_base {
                    let _ = fs::remove_dir(base);
                }
                return Err(error);
            }
        };
        #[cfg(windows)]
        let created_channel_dir = match (|| -> Result<bool, OwnerError> {
            let _ = &fallback_base;
            let existed = channel_dir.exists();
            ensure_channel_dir_windows(&channel_dir)?;
            Ok(!existed)
        })() {
            Ok(created) => created,
            Err(error) => {
                workspace_owners.rollback_startup_tokens(&bound_tokens);
                return Err(error);
            }
        };
        #[cfg(not(any(unix, windows)))]
        let created_channel_dir = {
            let _ = &fallback_base;
            false
        };
        let transport = match LocalTransport::bind_with_config(&channel_dir, config.transport.clone())
        {
            Ok(transport) => transport,
            Err(error) => {
                workspace_owners.rollback_startup_tokens(&bound_tokens);
                if created_channel_dir {
                    let _ = fs::remove_dir(&channel_dir);
                }
                if let Some(base) = &created_fallback_base {
                    let _ = fs::remove_dir(base);
                }
                return Err(OwnerError::Transport(error));
            }
        };
        let endpoint = transport.endpoint().to_path_buf();
        let shutdown = transport.shutdown_handle();
        let registered_data_dir = canonical.clone();
        let gateway_data_dir = canonical.clone();
        let response_budget = config.transport.max_response_bytes.saturating_sub(256);
        let instance_id = Uuid::new_v4().to_string();
        let context = Arc::new(OwnerContext {
            app,
            data_dir: canonical,
            instance_id: instance_id.clone(),
            shutdown: shutdown.clone(),
            workspace_owners: workspace_owners.clone(),
            response_budget,
        });
        let business_queue = OwnerQueue::new(config.queue_capacity);
        let control_queue = OwnerQueue::new(16);
        let metrics = Arc::new(JobMetrics::default());
        let (worker_started_tx, worker_started_rx) = mpsc::channel::<Result<(), String>>();
        let total_workers = config.worker_threads + 1;
        let mut workers = Vec::with_capacity(total_workers);
        for index in 0..total_workers {
            let is_control = index == config.worker_threads;
            let queue = if is_control {
                control_queue.clone()
            } else {
                business_queue.clone()
            };
            let context = context.clone();
            let worker_shutdown = shutdown.clone();
            let worker_metrics = if is_control {
                None
            } else {
                Some(metrics.clone())
            };
            let started_tx = worker_started_tx.clone();
            let name = if is_control {
                "cutline-owner-control-worker".to_string()
            } else {
                format!("cutline-owner-worker-{index}")
            };
            let builder = thread::Builder::new().name(name);
            match builder.spawn(move || {
                // Runtime creation/drop stays on the worker OS thread, never
                // inside the caller's Tokio async context.
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => {
                        let _ = started_tx.send(Ok(()));
                        runtime
                    }
                    Err(error) => {
                        let _ = started_tx
                            .send(Err(format!("无法创建本机服务工作运行时：{error}")));
                        return;
                    }
                };
                worker_loop(runtime, queue, context, worker_shutdown, worker_metrics);
            }) {
                Ok(handle) => workers.push(handle),
                Err(error) => {
                    shutdown.shutdown();
                    business_queue.close();
                    control_queue.close();
                    drop(worker_started_tx);
                    for worker in workers {
                        let _ = worker.join();
                    }
                    workspace_owners.rollback_startup_tokens(&bound_tokens);
                    drop(transport);
                    if created_channel_dir {
                        let _ = fs::remove_dir(&channel_dir);
                    }
                    if let Some(base) = &created_fallback_base {
                        let _ = fs::remove_dir(base);
                    }
                    return Err(OwnerError::Thread(format!(
                        "无法启动本机服务工作线程：{error}"
                    )));
                }
            }
        }
        drop(worker_started_tx);
        let mut worker_error = None;
        for _ in 0..total_workers {
            match worker_started_rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    worker_error = Some(error);
                    break;
                }
                Err(_) => {
                    worker_error = Some("本机服务工作线程启动超时或异常退出".into());
                    break;
                }
            }
        }
        if let Some(error) = worker_error {
            shutdown.shutdown();
            business_queue.close();
            control_queue.close();
            for worker in workers.drain(..) {
                let _ = worker.join();
            }
            workspace_owners.rollback_startup_tokens(&bound_tokens);
            drop(transport);
            if created_channel_dir {
                let _ = fs::remove_dir(&channel_dir);
            }
            if let Some(base) = &created_fallback_base {
                let _ = fs::remove_dir(base);
            }
            return Err(OwnerError::Thread(error));
        }
        let gateway = Arc::new(RequestGateway {
            shutdown: shutdown.clone(),
            request_timeout: config.request_timeout,
            operation_timeout: config.operation_timeout,
            data_dir: gateway_data_dir,
            instance_id,
            cancels: CancelRegistry::new(config.request_begin_ttl),
            business_queue: business_queue.clone(),
            control_queue: control_queue.clone(),
            metrics: metrics.clone(),
        });
        let gate_shutdown = shutdown.clone();
        let serve_builder = thread::Builder::new().name("cutline-owner-serve".into());
        let serve_thread = match serve_builder.spawn(move || {
            let handler = move |request: &RpcRequest| gateway.handle(request);
            transport.serve_until(handler, gate_shutdown)
        }) {
            Ok(handle) => handle,
            Err(error) => {
                shutdown.shutdown();
                business_queue.close();
                control_queue.close();
                for worker in workers.drain(..) {
                    let _ = worker.join();
                }
                workspace_owners.rollback_startup_tokens(&bound_tokens);
                if created_channel_dir {
                    let _ = fs::remove_dir(&channel_dir);
                }
                if let Some(base) = &created_fallback_base {
                    let _ = fs::remove_dir(base);
                }
                return Err(OwnerError::Thread(format!(
                    "无法启动本机服务接受线程：{error}"
                )));
            }
        };
        for token in &bound_tokens {
            if let Err(error) = workspace_owners.commit_token_startup(token) {
                shutdown.shutdown();
                business_queue.close();
                control_queue.close();
                let _ = serve_thread.join();
                for worker in workers.drain(..) {
                    let _ = worker.join();
                }
                workspace_owners.rollback_startup_tokens(&bound_tokens);
                if created_channel_dir {
                    let _ = fs::remove_dir(&channel_dir);
                }
                if let Some(base) = &created_fallback_base {
                    let _ = fs::remove_dir(base);
                }
                return Err(error);
            }
        }
        // Apply planned startup mutations only after every bound workspace was
        // validated and all leases/transport/workers have reached ready state.
        // Any failure here tears down the started runtime and releases leases.
        if let Err(error) =
            apply_orphan_rollbacks(std::mem::take(&mut startup_plan.orphan_rollbacks))
        {
            shutdown.shutdown();
            business_queue.close();
            control_queue.close();
            let _ = serve_thread.join();
            for worker in workers.drain(..) {
                let _ = worker.join();
            }
            workspace_owners.rollback_startup_tokens(&bound_tokens);
            if created_channel_dir {
                let _ = fs::remove_dir(&channel_dir);
            }
            if let Some(base) = &created_fallback_base {
                let _ = fs::remove_dir(base);
            }
            return Err(error);
        }
        for action in startup_plan.legacy_migrations.drain(..) {
            let migration = locate::migrate_legacy_workspace_sync_marker(&action.handle)
                .and_then(|()| {
                    let evidence = locate::inspect_workspace_sync_evidence(&action.handle);
                    if evidence.committed() {
                        Ok(())
                    } else {
                        Err("升级后仍无法确认提交状态".to_owned())
                    }
                });
            if let Err(error) = migration {
                shutdown.shutdown();
                business_queue.close();
                control_queue.close();
                let _ = serve_thread.join();
                for worker in workers.drain(..) {
                    let _ = worker.join();
                }
                workspace_owners.rollback_startup_tokens(&bound_tokens);
                if created_channel_dir {
                    let _ = fs::remove_dir(&channel_dir);
                }
                if let Some(base) = &created_fallback_base {
                    let _ = fs::remove_dir(base);
                }
                return Err(OwnerError::Thread(format!(
                    "工作区绑定 {}（{}）旧版同步完成标记安全升级失败，拒绝启动：{error}",
                    action.id,
                    action.workspace.display()
                )));
            }
            eprintln!(
                "Cutline: 已将旧版工作区同步标记升级为安全格式 {}（{}）",
                action.id,
                action.workspace.display()
            );
        }
        for action in startup_plan.temp_cleanups.drain(..) {
            locate::cleanup_stale_marker_temp_files(&action.handle);
        }
        workspace_owners.finalize_startup_tokens(&bound_tokens);
        register_service_owners(&registered_data_dir, &workspace_owners);
        Ok(Self {
            shutdown,
            endpoint,
            channel_dir,
            created_channel_dir,
            created_fallback_base,
            serve_thread: Some(serve_thread),
            workers,
            business_queue,
            control_queue,
            workspace_owners,
            registered_data_dir: Some(registered_data_dir),
            metrics,
            joined: false,
        })
    }

    pub fn endpoint(&self) -> &Path {
        &self.endpoint
    }

    pub fn channel_dir(&self) -> &Path {
        &self.channel_dir
    }

    pub fn workspace_owners(&self) -> Arc<WorkspaceOwners> {
        self.workspace_owners.clone()
    }

    pub fn metrics(&self) -> OwnerMetricsSnapshot {
        OwnerMetricsSnapshot {
            active_jobs: self.metrics.active_jobs.load(Ordering::SeqCst),
            queued_jobs: self.metrics.queued_jobs.load(Ordering::SeqCst),
            busy_rejections: self.metrics.busy_rejections.load(Ordering::SeqCst),
            completed_jobs: self.metrics.completed_jobs.load(Ordering::SeqCst),
        }
    }

    pub fn shutdown_handle(&self) -> TransportShutdown {
        self.shutdown.clone()
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.is_shutdown()
    }

    pub fn shutdown(&self) {
        self.shutdown.shutdown();
    }

    fn join_threads(&mut self) -> Result<(), OwnerError> {
        if self.joined {
            return Ok(());
        }
        self.joined = true;
        self.business_queue.close();
        self.control_queue.close();
        let mut first_error = None;
        if let Some(handle) = self.serve_thread.take() {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => first_error = Some(OwnerError::Transport(error)),
                Err(_) => {
                    first_error = Some(OwnerError::Thread("本机服务接受线程异常退出".into()));
                }
            }
        }
        for worker in self.workers.drain(..) {
            if worker.join().is_err() && first_error.is_none() {
                first_error = Some(OwnerError::Thread("本机服务工作线程异常退出".into()));
            }
        }
        if let Some(data_dir) = self.registered_data_dir.take() {
            unregister_service_owners(&data_dir, &self.workspace_owners);
        }
        self.workspace_owners.release_all();
        // Remove only directories this instance created (and only when empty;
        // any sentinel/other-instance file keeps them untouched).
        if self.created_channel_dir {
            let _ = fs::remove_dir(&self.channel_dir);
        }
        if let Some(base) = &self.created_fallback_base {
            let _ = fs::remove_dir(base);
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub fn shutdown_and_join(mut self) -> Result<(), OwnerError> {
        self.shutdown.shutdown();
        self.join_threads()
    }
}

impl Drop for OwnerServer {
    fn drop(&mut self) {
        self.shutdown.shutdown();
        let _ = self.join_threads();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        media::{EngineStatus, Engines},
        store::Store,
    };

    #[test]
    fn pinned_lease_publishes_a_readable_owner_and_reopens() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap();
        let directory = workspace.join(LEASE_DIR);
        let owner_path = directory.join(OWNER_FILE);
        for _ in 0..2 {
            let mut lease = PinnedWorkspaceLease::acquire_for_path(&workspace).unwrap();
            lease.commit().expect("publish owner record");
            let owner: LeaseOwner = serde_json::from_slice(&fs::read(&owner_path).unwrap()).unwrap();
            assert_eq!(owner.pid(), std::process::id());
            let Err(LeaseError::Busy { holder, .. }) =
                PinnedWorkspaceLease::acquire_for_path(&workspace)
            else {
                panic!("the committed lease must stay exclusive");
            };
            assert_eq!(holder.as_ref(), Some(&owner));
            drop(lease);
            assert!(fs::read(&owner_path).unwrap().is_empty());
            assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);
        }
    }

    #[cfg(unix)]
    #[test]
    fn moved_workspace_releases_its_lease_through_a_parent_alias() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("parent");
        let alias = temp.path().join("alias");
        let original = alias.join("workspace");
        let moved = parent.join("moved");
        fs::create_dir(&parent).unwrap();
        std::os::unix::fs::symlink(&parent, &alias).unwrap();
        fs::create_dir(&original).unwrap();
        let owners = WorkspaceOwners::new();
        owners.acquire(&original).unwrap();
        owners.commit(&original).unwrap();
        fs::rename(&original, &moved).unwrap();
        assert!(owners.release(&original));
        assert_eq!(owners.held_count(), 0);
        assert!(fs::read(moved.join(LEASE_DIR).join(OWNER_FILE)).unwrap().is_empty());
        owners.acquire(&moved).expect("moved workspace is unlocked");
        owners.release_failed_acquisition(&moved);
    }

    #[cfg(unix)]
    #[test]
    fn lease_rollback_cleans_only_the_original_workspace_after_a_move() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("project");
        let moved = temp.path().join("moved");
        fs::create_dir(&workspace).unwrap();
        let lease = PinnedWorkspaceLease::acquire_for_path(&workspace).unwrap();
        fs::rename(&workspace, &moved).unwrap();
        let replacement = workspace.join(LEASE_DIR);
        fs::create_dir_all(&replacement).unwrap();
        fs::write(replacement.join(LEASE_FILE), b"replacement").unwrap();

        lease.rollback();
        assert!(!moved.join(LEASE_DIR).exists());
        assert_eq!(fs::read(replacement.join(LEASE_FILE)).unwrap(), b"replacement");
    }

    #[cfg(unix)]
    #[test]
    fn startup_rollback_restores_the_original_owner_in_a_renamed_directory() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("project");
        let directory = workspace.join(LEASE_DIR);
        let moved = workspace.join("old");
        let replacement = temp.path().join("replacement");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join(LEASE_FILE), b"old lease").unwrap();
        let owner = directory.join(OWNER_FILE);
        fs::write(&owner, b"old owner").unwrap();
        fs::set_permissions(&owner, fs::Permissions::from_mode(0o400)).unwrap();
        let original = metadata_identity(&fs::metadata(&owner).unwrap());
        let mut lease = PinnedWorkspaceLease::acquire_for_path(&workspace).unwrap();
        lease.commit_startup().unwrap();
        assert_ne!(metadata_identity(&fs::metadata(&owner).unwrap()), original);

        fs::rename(&directory, &moved).unwrap();
        fs::create_dir(&replacement).unwrap();
        fs::write(replacement.join(OWNER_FILE), b"other owner").unwrap();
        symlink(&replacement, &directory).unwrap();
        lease.rollback_startup();

        let restored = fs::metadata(moved.join(OWNER_FILE)).unwrap();
        assert_eq!(metadata_identity(&restored), original);
        assert_eq!(restored.permissions().mode() & 0o777, 0o400);
        assert_eq!(fs::read(moved.join(OWNER_FILE)).unwrap(), b"old owner");
        assert_eq!(fs::read(moved.join(LEASE_FILE)).unwrap(), b"old lease");
        assert_eq!(fs::read_dir(moved).unwrap().count(), 2);
        assert_eq!(fs::read(&owner).unwrap(), b"other owner");
    }

    #[test]
    fn worker_panic_is_isolated_and_pool_keeps_serving() {
        let temp = tempfile::tempdir().expect("tempdir");
        let data = temp.path().join("data");
        let store = Store::open(&data).expect("open store");
        let folder = temp.path().join("project");
        fs::create_dir(&folder).expect("create workspace");
        let folder = folder.to_str().unwrap();
        let opened = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(locate::open_project_with_store(&store, folder))
            .expect("bind empty workspace");
        let provider = Provider::from_env().expect("provider");
        let app = Arc::new(api::App {
            store,
            engines: Engines::from_env(),
            health: EngineStatus { filmcraft: false, ffmpeg: false, ffprobe: false },
            provider: tokio::sync::RwLock::new(provider),
            pi: None,
        });
        let config = OwnerConfig {
            worker_threads: 1,
            queue_capacity: 4,
            request_timeout: Duration::from_secs(2),
            ..OwnerConfig::default()
        };
        let server = OwnerServer::start_with_config(app.clone(), config).expect("start owner");
        let mut client = OwnerClient::connect(&data).expect("connect owner");
        let panicked = client
            .request_owner(
                TEST_WORKER_PANIC_METHOD,
                serde_json::json!({
                    "protocol_version": OWNER_PROTOCOL_VERSION,
                    "data_dir": client.data_dir(),
                }),
            )
            .expect_err("panic becomes structured response");
        assert!(matches!(panicked, OwnerError::Remote(error) if error.code == "internal"));
        assert_eq!(server.metrics().active_jobs, 0);
        assert_eq!(server.metrics().completed_jobs, 1);

        // Ping runs in the gateway. Only a queued request exercises the
        // replacement runtime on the sole business worker.
        client.ping().expect("gateway still serves after panic");
        let inspected = client
            .inspect_project(folder, &InspectOptions::default())
            .expect("worker still serves after panic");
        assert_eq!(inspected.project.id, opened.project.id);
        assert_eq!(server.metrics().active_jobs, 0);
        assert_eq!(server.metrics().completed_jobs, 3);
        let endpoint = server.endpoint().to_path_buf();
        server.shutdown_and_join().expect("shutdown owner after panic");
        assert!(!endpoint.exists());
        drop(client);
        drop(app);
    }

    #[test]
    fn wire_tool_error_roundtrip_preserves_authoritative_and_safe_fields() {
        let error = ToolError::new(
            crate::mcp::tools::ERR_STORAGE,
            "导出文件与发布记录已写入，但尝试记录更新失败；请查询目标或重试",
        )
        .with_retryable(true)
        .with_details(serde_json::json!({
            "state": "published_marker_unconfirmed",
            "published": true,
        }))
        .with_authoritative();
        let wire = WireToolError::from_tool_error(&error);
        let encoded = serde_json::to_value(&wire).expect("encode wire error");
        assert_eq!(encoded["authoritative"], serde_json::json!(true));
        let decoded: WireToolError =
            serde_json::from_value(encoded).expect("decode wire error");
        let roundtrip = decoded.into_tool_error();
        assert!(roundtrip.authoritative);
        assert_eq!(roundtrip.code, crate::mcp::tools::ERR_STORAGE);
        assert_eq!(roundtrip.retryable, Some(true));
        assert_eq!(
            roundtrip.details.expect("details")["state"],
            serde_json::json!("published_marker_unconfirmed")
        );
        let legacy: WireToolError = serde_json::from_value(serde_json::json!({
            "code": "owner_busy",
            "message": "busy"
        }))
        .expect("legacy wire error without authoritative");
        assert!(!legacy.into_tool_error().authoritative);
    }
}
