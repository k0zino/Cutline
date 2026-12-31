//! Cross-process workspace lease.
//!
//! Exclusivity is enforced by the operating system's advisory file lock
//! (`flock` on Unix, `LockFileEx` on Windows through `std::fs::File::try_lock`),
//! not by a PID file or an in-process mutex. When the holding process exits —
//! normally or after `SIGKILL` — the kernel releases the lock, so a crashed
//! holder can never leave a permanent deadlock.
//!
//! Layout and safety rules:
//! - The lease lock target is always `<workspace>/.cutline/workspace.lease`.
//! - Diagnostic owner metadata is written to the sidecar
//!   `<workspace>/.cutline/workspace.lease.owner` (atomically replaced while
//!   holding the lock, mode `0600`, never a symlink/hard link). This matters on
//!   Windows: `LockFileEx` byte-range locks can make a contender's read of a
//!   locked lease file fail, so `Busy.holder` is read from the unlocked
//!   sidecar. On Unix the owner JSON is also mirrored in `workspace.lease` for
//!   compatibility with earlier tooling/tests.
//! - `<workspace>/.cutline` must be a real directory (never a symlink) and is
//!   tightened to mode `0700` on Unix.
//! - The lease file must be a regular file (never a symlink or hard link) and is
//!   tightened to mode `0600` on Unix. Existing read-only modes (`0400`/`0444`)
//!   are tightened through a read-only `O_NOFOLLOW` descriptor + `fchmod`
//!   before opening read/write; a `0000` fallback re-validates device/inode
//!   before a path chmod (documented same-user race limitation).
//! - The lease file is never unlinked. Removing it while another process waits
//!   on the old inode would allow a new opener to create a second inode and
//!   break mutual exclusion. Releasing the guard clears the owner record
//!   (sidecar and, on Unix, the lease file) and drops the OS lock.
//! - A crashed holder may leave stale owner metadata on disk; it is never
//!   treated as authoritative. The OS lock decides ownership, a successful
//!   acquisition atomically overwrites the stale record, and `Busy` only
//!   happens while `try_lock` reports contention on the lease file itself.
//!   The sidecar is advisory, unauthenticated diagnostic metadata: between a
//!   crashed holder's lock release and the next holder's sidecar replacement
//!   a `Busy` reader may observe the previous holder's record; lock contention
//!   remains authoritative. A crash during sidecar replacement/clearing may
//!   leave a hidden `.owner-<uuid>.tmp` file in `.cutline`; temp files are
//!   never read as owner records and no aggressive cleanup of them is done.
//!   Non-Unix release atomically renames an empty temp file over the sidecar
//!   instead of truncating by path, so a hard-linked/symlinked sidecar swap
//!   cannot truncate a victim; Unix keeps the validated `O_NOFOLLOW` handle
//!   truncation (0-byte sidecar) behavior.
//! - A second acquisition from the same process also returns `Busy`: each
//!   acquisition opens a new file description whose advisory lock conflicts
//!   with the first. There is no implicit re-entrancy.

use std::{
    fmt, fs,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Private directory inside a workspace that holds the lease record.
pub const LEASE_DIR: &str = ".cutline";
/// Fixed lease lock file name inside [`LEASE_DIR`].
pub const LEASE_FILE: &str = "workspace.lease";
/// Diagnostic owner sidecar file name inside [`LEASE_DIR`].
pub const OWNER_FILE: &str = "workspace.lease.owner";
/// Schema version stored inside the lease record.
pub const LEASE_SCHEMA_VERSION: u32 = 1;

const MAX_LEASE_RECORD_BYTES: usize = 4096;
const ACQUIRE_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[cfg(all(unix, target_os = "macos"))]
const O_NOFOLLOW: i32 = 0x0100;
#[cfg(all(unix, target_os = "linux"))]
const O_NOFOLLOW: i32 = 0o400000;

/// Diagnostic record written by the current holder. It is advisory metadata
/// for [`LeaseError::Busy`]; lock ownership is always decided by the OS lock.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LeaseOwner {
    pub schema_version: u32,
    pub lease_id: String,
    pub pid: u32,
    pub acquired_at_ms: u64,
}

impl LeaseOwner {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn lease_id(&self) -> &str {
        &self.lease_id
    }
}

/// Structured workspace lease failure.
#[derive(Debug)]
pub enum LeaseError {
    /// Another live owner holds the OS lock. `holder` is best-effort metadata
    /// read from the owner sidecar (or Unix lease-file mirror) and may be
    /// absent if the record was empty, unreadable or mid-replacement at the
    /// instant it was inspected. Lock contention itself is authoritative.
    Busy {
        holder: Option<LeaseOwner>,
        path: PathBuf,
    },
    /// Invalid/unsafe lease path, permission failure or other I/O failure.
    Io {
        operation: &'static str,
        path: PathBuf,
        source: io::Error,
    },
}

impl LeaseError {
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Busy { .. })
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Busy { .. } => "busy",
            Self::Io { .. } => "io_error",
        }
    }

    /// Holder metadata attached to a contention error, if it could be read.
    pub fn holder(&self) -> Option<&LeaseOwner> {
        match self {
            Self::Busy { holder, .. } => holder.as_ref(),
            Self::Io { .. } => None,
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Busy { path, .. } | Self::Io { path, .. } => path,
        }
    }
}

impl fmt::Display for LeaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy { holder, path } => match holder {
                Some(owner) => write!(
                    formatter,
                    "工作区租约 {} 已被进程 {} 持有",
                    path.display(),
                    owner.pid
                ),
                None => write!(formatter, "工作区租约 {} 正被其他持有者占用", path.display()),
            },
            Self::Io {
                operation,
                path,
                source,
            } => write!(formatter, "{operation}失败 {}：{source}", path.display()),
        }
    }
}

impl std::error::Error for LeaseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Busy { .. } => None,
            Self::Io { source, .. } => Some(source),
        }
    }
}

/// An acquired workspace lease guard. Dropping it clears the owner metadata
/// and releases the OS lock.
#[derive(Debug)]
pub struct WorkspaceLease {
    file: File,
    path: PathBuf,
    owner_path: PathBuf,
    owner: LeaseOwner,
}

impl WorkspaceLease {
    /// Fixed lease lock file location inside a workspace directory.
    pub fn lease_path(workspace_dir: &Path) -> PathBuf {
        workspace_dir.join(LEASE_DIR).join(LEASE_FILE)
    }

    /// Diagnostic owner sidecar location inside a workspace directory.
    pub fn owner_record_path(workspace_dir: &Path) -> PathBuf {
        workspace_dir.join(LEASE_DIR).join(OWNER_FILE)
    }

    /// Try once to acquire the lease without blocking.
    pub fn try_acquire(workspace_dir: &Path) -> Result<Self, LeaseError> {
        let lease_dir = prepare_lease_dir(workspace_dir)?;
        let path = lease_dir.join(LEASE_FILE);
        let owner_path = lease_dir.join(OWNER_FILE);
        let mut file = open_lease_file(&path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                // Prefer the sidecar: it is never byte-range locked, so this
                // works on Windows LockFileEx as well as Unix flock.
                let holder = read_owner(&owner_path).or_else(|| {
                    #[cfg(unix)]
                    {
                        read_owner(&path)
                    }
                    #[cfg(not(unix))]
                    {
                        None
                    }
                });
                return Err(LeaseError::Busy { holder, path });
            }
            Err(fs::TryLockError::Error(source)) => {
                return Err(LeaseError::Io {
                    operation: "尝试锁定工作区租约",
                    path,
                    source,
                });
            }
        }
        let owner = new_owner();
        if let Err(error) = write_owner_record(&owner_path, &owner) {
            #[cfg(unix)]
            let _ = file.set_len(0);
            // Release the advisory lock explicitly before dropping the handle:
            // a concurrently spawned child may still hold an inherited copy of
            // this open file description until exec closes its CLOEXEC fd, and
            // close-only release would leave the lock held across that window.
            let _ = file.unlock();
            return Err(error);
        }
        #[cfg(unix)]
        if let Err(source) = write_owner_in_place(&mut file, &owner) {
            let _ = clear_owner_record(&owner_path);
            let _ = file.set_len(0);
            let _ = file.unlock();
            return Err(LeaseError::Io {
                operation: "写入工作区租约持有者",
                path,
                source,
            });
        }
        Ok(Self {
            file,
            path,
            owner_path,
            owner,
        })
    }

    /// Block until the lease becomes available, polling the OS lock. Returns
    /// immediately on non-contention I/O errors.
    pub fn acquire(workspace_dir: &Path) -> Result<Self, LeaseError> {
        loop {
            match Self::try_acquire(workspace_dir) {
                Ok(lease) => return Ok(lease),
                Err(LeaseError::Busy { .. }) => thread::sleep(ACQUIRE_POLL_INTERVAL),
                Err(error) => return Err(error),
            }
        }
    }

    /// Try to acquire the lease until `timeout` elapses. A zero timeout is a
    /// single non-blocking attempt.
    pub fn acquire_timeout(workspace_dir: &Path, timeout: Duration) -> Result<Self, LeaseError> {
        let started = Instant::now();
        loop {
            match Self::try_acquire(workspace_dir) {
                Ok(lease) => return Ok(lease),
                Err(error @ LeaseError::Busy { .. }) => {
                    let elapsed = started.elapsed();
                    if elapsed >= timeout {
                        return Err(error);
                    }
                    let remaining = timeout - elapsed;
                    thread::sleep(remaining.min(ACQUIRE_POLL_INTERVAL));
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub fn owner(&self) -> &LeaseOwner {
        &self.owner
    }

    pub fn pid(&self) -> u32 {
        self.owner.pid
    }

    pub fn lease_id(&self) -> &str {
        &self.owner.lease_id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Sidecar path holding the current diagnostic owner record.
    pub fn owner_record(&self) -> &Path {
        &self.owner_path
    }
}

impl Drop for WorkspaceLease {
    fn drop(&mut self) {
        // Clear the owner metadata while still holding the lock, then release
        // the lock through `unlock`/close. Never unlink the lease file or the
        // owner sidecar: removing either path while another process waits on
        // the old inode could break exclusion or let a stale reader miss the
        // new record.
        let _ = clear_owner_record(&self.owner_path);
        #[cfg(unix)]
        {
            let _ = self.file.set_len(0);
            let _ = self.file.seek(SeekFrom::Start(0));
            let _ = self.file.sync_all();
        }
        #[cfg(not(unix))]
        {
            // On Windows the lease file is only a lock target and is kept
            // empty; avoid truncating a byte-range-locked handle unnecessarily.
            let _ = self.file.sync_all();
        }
        let _ = self.file.unlock();
    }
}

fn new_owner() -> LeaseOwner {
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

fn prepare_lease_dir(workspace_dir: &Path) -> Result<PathBuf, LeaseError> {
    let metadata = fs::metadata(workspace_dir).map_err(|source| LeaseError::Io {
        operation: "检查工作区目录",
        path: workspace_dir.to_path_buf(),
        source,
    })?;
    if !metadata.is_dir() {
        return Err(unsafe_lease(
            workspace_dir,
            "工作区路径不是目录",
            io::ErrorKind::InvalidInput,
        ));
    }

    let lease_dir = workspace_dir.join(LEASE_DIR);
    match fs::symlink_metadata(&lease_dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                return Err(unsafe_lease(
                    &lease_dir,
                    "租约目录必须是普通目录，不能是符号链接或其他类型",
                    io::ErrorKind::InvalidInput,
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&lease_dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let metadata = fs::symlink_metadata(&lease_dir).map_err(|source| {
                        LeaseError::Io {
                            operation: "检查租约目录",
                            path: lease_dir.clone(),
                            source,
                        }
                    })?;
                    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                        return Err(unsafe_lease(
                            &lease_dir,
                            "租约目录必须是普通目录，不能是符号链接或其他类型",
                            io::ErrorKind::InvalidInput,
                        ));
                    }
                }
                Err(source) => {
                    return Err(LeaseError::Io {
                        operation: "创建租约目录",
                        path: lease_dir,
                        source,
                    });
                }
            }
        }
        Err(source) => {
            return Err(LeaseError::Io {
                operation: "检查租约目录",
                path: lease_dir,
                source,
            });
        }
    }

    let metadata = fs::symlink_metadata(&lease_dir).map_err(|source| LeaseError::Io {
        operation: "检查租约目录",
        path: lease_dir.clone(),
        source,
    })?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return Err(unsafe_lease(
            &lease_dir,
            "租约目录必须是普通目录，不能是符号链接或其他类型",
            io::ErrorKind::InvalidInput,
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode() & 0o777;
        if mode != 0o700 {
            fs::set_permissions(&lease_dir, fs::Permissions::from_mode(0o700)).map_err(
                |source| LeaseError::Io {
                    operation: "收紧租约目录权限",
                    path: lease_dir.clone(),
                    source,
                },
            )?;
        }
    }
    Ok(lease_dir)
}

fn open_lease_file(path: &Path) -> Result<File, LeaseError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return Err(unsafe_lease(
                    path,
                    "租约文件必须是普通文件，不能是符号链接或其他类型",
                    io::ErrorKind::InvalidInput,
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.nlink() > 1 {
                    return Err(unsafe_lease(
                        path,
                        "租约文件不能是硬链接",
                        io::ErrorKind::InvalidInput,
                    ));
                }
            }
            #[cfg(unix)]
            tighten_unix_lease_file(path, &metadata)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(LeaseError::Io {
                operation: "检查租约文件",
                path: path.to_path_buf(),
                source,
            });
        }
    }

    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        options.custom_flags(O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|source| LeaseError::Io {
        operation: "打开租约文件",
        path: path.to_path_buf(),
        source,
    })?;
    let metadata = file.metadata().map_err(|source| LeaseError::Io {
        operation: "检查已打开的租约文件",
        path: path.to_path_buf(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(unsafe_lease(
            path,
            "租约文件必须是普通文件",
            io::ErrorKind::InvalidInput,
        ));
    }
    #[cfg(windows)]
    if crate::platform::windows_handle_info(&file)
        .map_err(|source| LeaseError::Io {
            operation: "检查租约文件硬链接数",
            path: path.to_path_buf(),
            source,
        })?
        .nNumberOfLinks != 1
    {
        return Err(unsafe_lease(path, "租约文件不能是硬链接", io::ErrorKind::InvalidInput));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.nlink() > 1 {
            return Err(unsafe_lease(
                path,
                "租约文件不能是硬链接",
                io::ErrorKind::InvalidInput,
            ));
        }
        let mode = metadata.permissions().mode() & 0o777;
        if mode != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|source| LeaseError::Io {
                    operation: "收紧租约文件权限",
                    path: path.to_path_buf(),
                    source,
                })?;
        }
    }
    Ok(file)
}

/// Tighten an existing Unix lease file to `0600` before the read/write open.
/// A read-only open with `O_NOFOLLOW` plus `fchmod` on the descriptor handles
/// `0400`/`0444` files without a path race. If the owner lacks even read
/// permission (`0000`), the path is re-validated by device/inode immediately
/// before a path chmod; a same-user process swapping the entry between that
/// check and chmod is an accepted residual race (the attacker already controls
/// the workspace directory).
#[cfg(unix)]
fn tighten_unix_lease_file(path: &Path, metadata: &fs::Metadata) -> Result<(), LeaseError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let mode = metadata.permissions().mode() & 0o777;
    if mode == 0o600 {
        return Ok(());
    }
    let mut read_options = OpenOptions::new();
    read_options.read(true);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    read_options.custom_flags(O_NOFOLLOW);
    match read_options.open(path) {
        Ok(file) => {
            let fd_metadata = file.metadata().map_err(|source| LeaseError::Io {
                operation: "检查租约文件",
                path: path.to_path_buf(),
                source,
            })?;
            if !fd_metadata.is_file()
                || fd_metadata.nlink() > 1
                || fd_metadata.dev() != metadata.dev()
                || fd_metadata.ino() != metadata.ino()
            {
                // Reject (and close the read-only handle on return) if the
                // path was swapped between the initial lstat and O_NOFOLLOW
                // open, so fchmod never touches a different object.
                return Err(unsafe_lease(
                    path,
                    "租约文件在收紧权限前被替换或不是单链接普通文件",
                    io::ErrorKind::InvalidInput,
                ));
            }
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|source| LeaseError::Io {
                    operation: "收紧租约文件权限",
                    path: path.to_path_buf(),
                    source,
                })?;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            let current = fs::symlink_metadata(path).map_err(|source| LeaseError::Io {
                operation: "检查租约文件",
                path: path.to_path_buf(),
                source,
            })?;
            if current.file_type().is_symlink()
                || !current.file_type().is_file()
                || current.nlink() > 1
                || current.dev() != metadata.dev()
                || current.ino() != metadata.ino()
            {
                return Err(unsafe_lease(
                    path,
                    "租约文件在收紧权限前发生变化",
                    io::ErrorKind::InvalidInput,
                ));
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|source| {
                LeaseError::Io {
                    operation: "收紧租约文件权限",
                    path: path.to_path_buf(),
                    source,
                }
            })?;
            Ok(())
        }
        Err(source) => Err(LeaseError::Io {
            operation: "检查租约文件权限",
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn validate_owner_record_path(path: &Path) -> Result<(), LeaseError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return Err(unsafe_lease(
                    path,
                    "租约持有者记录必须是普通文件，不能是符号链接或其他类型",
                    io::ErrorKind::InvalidInput,
                ));
            }
            #[cfg(unix)]
            let links = std::os::unix::fs::MetadataExt::nlink(&metadata);
            #[cfg(windows)]
            let links = crate::platform::windows_file_info(path)
                .map_err(|source| LeaseError::Io {
                    operation: "检查租约持有者记录硬链接数",
                    path: path.to_path_buf(),
                    source,
                })?
                .nNumberOfLinks;
            #[cfg(any(unix, windows))]
            if links != 1 {
                return Err(unsafe_lease(
                    path,
                    "租约持有者记录不能是硬链接",
                    io::ErrorKind::InvalidInput,
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(LeaseError::Io {
                operation: "检查租约持有者记录",
                path: path.to_path_buf(),
                source,
            });
        }
    }
    Ok(())
}

/// Atomically replace the owner sidecar with the current holder record.
/// The sidecar is unlocked diagnostic metadata (readable on Windows while
/// `workspace.lease` is byte-range locked); the temporary file is created
/// `0600` and renamed over the sidecar so contenders never see a half-written
/// JSON record.
fn write_owner_record(path: &Path, owner: &LeaseOwner) -> Result<(), LeaseError> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    validate_owner_record_path(path)?;
    let parent = path.parent().ok_or_else(|| LeaseError::Io {
        operation: "定位租约持有者记录目录",
        path: path.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidInput, "路径缺少父目录"),
    })?;
    let mut bytes = serde_json::to_vec(owner).map_err(|error| LeaseError::Io {
        operation: "序列化租约持有者记录",
        path: path.to_path_buf(),
        source: io::Error::other(error),
    })?;
    bytes.push(b'\n');
    let temp_path = parent.join(format!(".owner-{}.tmp", Uuid::new_v4().simple()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp_path).map_err(|source| LeaseError::Io {
        operation: "创建租约持有者记录临时文件",
        path: path.to_path_buf(),
        source,
    })?;
    let write_result = (|| -> io::Result<()> {
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(&bytes)?;
        file.flush()?;
        file.sync_all()
    })();
    drop(file);
    if let Err(source) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(LeaseError::Io {
            operation: "写入租约持有者记录",
            path: path.to_path_buf(),
            source,
        });
    }
    if let Err(source) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(LeaseError::Io {
            operation: "发布租约持有者记录",
            path: path.to_path_buf(),
            source,
        });
    }
    #[cfg(unix)]
    if let Ok(directory) = File::open(parent) {
        let _ = directory.sync_all();
    }
    Ok(())
}

#[cfg(unix)]
fn clear_owner_record(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return Ok(());
            }
            use std::os::unix::fs::MetadataExt;
            if metadata.nlink() > 1 {
                return Ok(());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(O_NOFOLLOW);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    file.set_len(0)?;
    file.sync_all()
}

#[cfg(not(unix))]
fn clear_owner_record(path: &Path) -> io::Result<()> {
    // Never truncate a potentially swapped path. Replace the sidecar entry
    // with an empty atomically published temp file instead: renaming over a
    // hard link or symlink replaces only that link entry and never truncates
    // the victim, and the sidecar itself is not unlinked.
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let temp_path = parent.join(format!(".owner-{}.tmp", Uuid::new_v4().simple()));
    let file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let _ = file.sync_all();
    drop(file);
    match fs::rename(&temp_path, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temp_path);
            Err(error)
        }
    }
}

#[cfg(unix)]
fn write_owner_in_place(file: &mut File, owner: &LeaseOwner) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(owner).map_err(io::Error::other)?;
    bytes.push(b'\n');
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&bytes)?;
    file.flush()?;
    file.sync_all()
}

fn read_owner(path: &Path) -> Option<LeaseOwner> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink()
        || !metadata.file_type().is_file()
        || metadata.len() > MAX_LEASE_RECORD_BYTES as u64
    {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() > 1 {
            return None;
        }
    }
    let file = File::open(path).ok()?;
    #[cfg(windows)]
    if crate::platform::windows_handle_info(&file).ok()?.nNumberOfLinks != 1 {
        return None;
    }
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_LEASE_RECORD_BYTES as u64 {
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

fn unsafe_lease(path: &Path, message: &str, kind: io::ErrorKind) -> LeaseError {
    LeaseError::Io {
        operation: "校验工作区租约路径",
        path: path.to_path_buf(),
        source: io::Error::new(kind, message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_path_stays_inside_workspace() {
        let dir = Path::new("/tmp/example-workspace");
        let path = WorkspaceLease::lease_path(dir);
        assert_eq!(path, dir.join(".cutline").join("workspace.lease"));
        assert!(path.starts_with(dir));
        let owner_path = WorkspaceLease::owner_record_path(dir);
        assert_eq!(
            owner_path,
            dir.join(".cutline").join("workspace.lease.owner")
        );
        assert!(owner_path.starts_with(dir));
    }

    #[test]
    fn owner_metadata_roundtrips_strictly() {
        let owner = new_owner();
        let bytes = serde_json::to_vec(&owner).expect("serialize owner");
        let parsed: LeaseOwner = serde_json::from_slice(&bytes).expect("parse owner");
        assert_eq!(parsed, owner);
        assert_eq!(parsed.pid(), std::process::id());
        assert!(Uuid::parse_str(parsed.lease_id()).is_ok());
        let unknown = br#"{"schema_version":1,"lease_id":"00000000-0000-0000-0000-000000000000","pid":1,"acquired_at_ms":0,"extra":true}"#;
        assert!(serde_json::from_slice::<LeaseOwner>(unknown).is_err());
    }

    #[test]
    fn same_process_second_acquire_is_busy_and_drop_keeps_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lease = WorkspaceLease::try_acquire(temp.path()).expect("first acquire");
        let path = WorkspaceLease::lease_path(temp.path());
        let owner_path = WorkspaceLease::owner_record_path(temp.path());
        assert_eq!(lease.owner_record(), owner_path.as_path());
        let before = fs::read(&owner_path).expect("read holder record");
        #[cfg(unix)]
        let lease_before = fs::read(&path).expect("read lease lock file");
        #[cfg(windows)]
        assert_eq!(lease.file.metadata().unwrap().len(), 0);
        let error = WorkspaceLease::try_acquire(temp.path()).expect_err("second acquire must be busy");
        assert!(error.is_busy());
        let holder = error.holder().expect("holder metadata");
        assert_eq!(holder.pid(), std::process::id());
        assert_eq!(holder.lease_id(), lease.lease_id());
        assert_eq!(fs::read(&owner_path).expect("re-read holder record"), before);
        #[cfg(unix)]
        assert_eq!(fs::read(&path).expect("re-read lease file"), lease_before);
        #[cfg(windows)]
        assert_eq!(lease.file.metadata().unwrap().len(), 0);
        let blocked = WorkspaceLease::acquire_timeout(temp.path(), Duration::from_millis(30))
            .expect_err("timeout must stay busy");
        assert!(matches!(blocked, LeaseError::Busy { .. }));
        drop(lease);
        assert!(path.is_file(), "release must not unlink the lease file");
        assert!(owner_path.is_file(), "release keeps the owner sidecar path");
        assert_eq!(
            fs::read(&owner_path).expect("cleared owner sidecar").len(),
            0
        );
        assert_eq!(fs::read(&path).expect("cleared lease file").len(), 0);
        let reacquired = WorkspaceLease::try_acquire(temp.path()).expect("reacquire after drop");
        assert_eq!(reacquired.owner().pid, std::process::id());
        assert!(path.is_file());
    }
}
