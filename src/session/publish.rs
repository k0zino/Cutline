//! Same-volume staged artifact publishing with SHA-256 verification.
//!
//! A publish writes to a uniquely named staging file (`<parent>/.staging-...tmp`)
//! in the target's parent directory, flushes and `sync_all`s it, reads it back
//! to verify length and SHA-256, optionally checks a caller-supplied digest,
//! applies the requested permissions, and only then replaces the target with
//! an atomic rename (`MoveFileExW(..., MOVEFILE_REPLACE_EXISTING)` on Windows).
//! The previous target file is never unlinked first: on POSIX it stays readable
//! until the rename swaps in the complete new file. Busy/occupied targets
//! return structured retryable errors and leave the old bytes untouched.
//!
//! ## Staging ownership and recovery
//!
//! Owned staging files always look like
//! `.staging-<label>-<16hex request tag>-<32hex uuid>.tmp` where `label` is
//! 1..=24 ASCII alphanumerics/underscores. Anything else is never treated as
//! ours. Each publisher holds an exclusive OS file lock on its staging file
//! from creation until rename/cleanup; on Unix staging creation and recovery
//! also coordinate through a shared/exclusive OS lock on the parent directory,
//! so recovery cannot observe a half-created publisher. On Windows
//! the same coordination uses a hidden
//! `.cutline-publish.lock` file in the target directory (shared for staging,
//! exclusive for recovery and final replacement); it is left in place and
//! ignored by recovery.
//! Every staging allocation is wrapped in a drop guard, so errors and reader
//! panics unwind through cleanup that removes the staging file (best effort;
//! a read-only directory can still prevent removal).
//!
//! [`ArtifactPublisher::recover`] scans a directory non-recursively. For each
//! strictly named regular file with a single link (on Unix: also owned by the
//! current user), it tries to acquire the staging lock without blocking:
//! - lock acquired: the owner is gone (or finished); the file is removed;
//! - lock busy: the file is reported under `active` and left alone;
//! - symlinks, directories, foreign owners, unrecognized `.staging-*` names or
//!   files with extra hard links are reported under `skipped` and untouched.
//!
//! Publishing also performs a best-effort recovery pass first so leftovers
//! from a killed process are cleaned on the next call as well. That automatic
//! pass excludes the publish's own target path, so a final artifact that
//! happens to follow the staging naming convention is never deleted by an
//! automatic pass; an explicit `recover(dir)` treats such a file as owned
//! staging per the naming convention.
//!
//! `overwrite = false` is checked before staging and again before rename. On
//! Unix the final rename is not an atomic no-replace operation (no portable
//! `RENAME_NOREPLACE`); a concurrent creator between the second check and the
//! rename can be replaced. This documented TOCTOU only affects the
//! non-overwrite policy; the replacement itself remains atomic.
//!
//! On Windows, staged-lock recovery checks the link count with
//! `GetFileInformationByHandle` and relies on directory ACLs for ownership.
//! To allow removal on Windows, recovery drops the
//! staging file handle (and its lock) before `remove_file(path)`, leaving a
//! small window where an external non-protocol actor could replace `path`
//! before removal. The exclusive `.cutline-publish.lock` keeps cooperating
//! publishers out during that window; no unstable Windows file-ID API is used.

use std::{
    fmt, fs,
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
};

use uuid::Uuid;

pub const STAGING_PREFIX: &str = ".staging-";
pub const STAGING_SUFFIX: &str = ".tmp";
pub const DEFAULT_STAGE_LABEL: &str = "artifact";
pub const DEFAULT_PUBLISHED_MODE: u32 = 0o644;
pub const STAGING_FILE_MODE: u32 = 0o600;
/// Hidden directory lock file used only on Windows to emulate the Unix
/// directory-handle advisory lock for staging creation/recovery. It is left in
/// place and ignored by [`ArtifactPublisher::recover`].
pub const DIRECTORY_LOCK_FILE: &str = ".cutline-publish.lock";

const MAX_STAGE_LABEL_LEN: usize = 24;
const MAX_REQUEST_ID_LEN: usize = 256;
const STREAM_CHUNK: usize = 64 * 1024;

#[cfg(all(unix, target_os = "macos"))]
const O_NOFOLLOW: i32 = 0x0100;
#[cfg(all(unix, target_os = "linux"))]
const O_NOFOLLOW: i32 = 0o400000;

#[cfg(unix)]
unsafe extern "C" {
    fn geteuid() -> u32;
}

#[cfg(unix)]
fn current_euid() -> u32 {
    unsafe { geteuid() }
}

/// Options for [`ArtifactPublisher`].
#[derive(Clone, Debug)]
pub struct PublishOptions {
    /// Expected lowercase/uppercase 64-character hex SHA-256 of the source.
    pub expected_sha256: Option<String>,
    /// When `false`, an existing regular target returns `AlreadyExists` instead
    /// of being replaced atomically. Defaults to `true`. The final rename is
    /// not an atomic no-replace operation; see the module-level TOCTOU note.
    pub overwrite: bool,
    /// Optional caller request identifier (validated; folded into the staging
    /// file tag and returned on the artifact). Not written to the payload.
    pub request_id: Option<String>,
    /// Optional staging filename label (`[A-Za-z0-9_]{1,24}`), default
    /// `artifact`.
    pub stage_label: Option<String>,
    /// Unix permission bits for the published file, default `0o644`.
    pub file_mode: Option<u32>,
}

impl Default for PublishOptions {
    fn default() -> Self {
        Self {
            expected_sha256: None,
            overwrite: true,
            request_id: None,
            stage_label: None,
            file_mode: None,
        }
    }
}

impl PublishOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_expected_sha256(mut self, expected: impl Into<String>) -> Self {
        self.expected_sha256 = Some(expected.into());
        self
    }

    pub fn with_overwrite(mut self, overwrite: bool) -> Self {
        self.overwrite = overwrite;
        self
    }

    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.request_id = Some(request_id.into());
        self
    }

    pub fn with_stage_label(mut self, stage_label: impl Into<String>) -> Self {
        self.stage_label = Some(stage_label.into());
        self
    }

    pub fn with_file_mode(mut self, mode: u32) -> Self {
        self.file_mode = Some(mode);
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedArtifact {
    pub target: PathBuf,
    /// Original staging path; after success the file has been renamed away.
    pub staging_path: PathBuf,
    pub bytes_written: u64,
    pub sha256: String,
    pub replaced_existing: bool,
    pub request_id: Option<String>,
    /// Effective Unix mode applied to the published file (`None` off Unix).
    pub file_mode: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedStaging {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryReport {
    pub directory: PathBuf,
    pub removed: Vec<PathBuf>,
    pub active: Vec<PathBuf>,
    pub skipped: Vec<SkippedStaging>,
}

impl RecoveryReport {
    pub fn is_clean(&self) -> bool {
        self.removed.is_empty() && self.active.is_empty() && self.skipped.is_empty()
    }
}

#[derive(Debug)]
pub enum PublishError {
    InvalidTarget(String),
    InvalidOptions(String),
    InvalidChecksumFormat { expected: String },
    ChecksumMismatch { expected: String, actual: String },
    ParentMissing { parent: PathBuf },
    ParentNotDirectory { parent: PathBuf },
    /// Target currently cannot be replaced (directory occupying path, staged
    /// write/rename denied by permissions, Windows sharing/lock violation).
    TargetBusy { target: PathBuf, reason: String },
    AlreadyExists { target: PathBuf },
    TargetUnsafe { target: PathBuf, reason: String },
    SourceMissing { source: PathBuf },
    SourceNotFile { source: PathBuf },
    SourceIo {
        source: Option<PathBuf>,
        operation: &'static str,
        error: io::Error,
    },
    VerificationFailed {
        expected_sha256: String,
        actual_sha256: String,
        expected_bytes: u64,
        actual_bytes: u64,
    },
    Io {
        operation: &'static str,
        path: PathBuf,
        source: io::Error,
    },
}

impl PublishError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidTarget(_) => "invalid_target",
            Self::InvalidOptions(_) => "invalid_options",
            Self::InvalidChecksumFormat { .. } => "invalid_checksum",
            Self::ChecksumMismatch { .. } => "checksum_mismatch",
            Self::ParentMissing { .. } => "parent_missing",
            Self::ParentNotDirectory { .. } => "parent_not_directory",
            Self::TargetBusy { .. } => "target_busy",
            Self::AlreadyExists { .. } => "already_exists",
            Self::TargetUnsafe { .. } => "target_unsafe",
            Self::SourceMissing { .. } => "source_missing",
            Self::SourceNotFile { .. } => "source_not_file",
            Self::SourceIo { .. } => "source_io",
            Self::VerificationFailed { .. } => "verification_failed",
            Self::Io { .. } => "io_error",
        }
    }

    /// Whether retrying the same publish may succeed once the transient
    /// condition (busy target, temporary I/O contention) clears.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::TargetBusy { .. } | Self::VerificationFailed { .. } => true,
            Self::Io { source, .. } => matches!(
                source.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ),
            _ => false,
        }
    }
}

impl fmt::Display for PublishError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTarget(message) => write!(formatter, "发布目标无效：{message}"),
            Self::InvalidOptions(message) => write!(formatter, "发布选项无效：{message}"),
            Self::InvalidChecksumFormat { expected } => {
                write!(formatter, "期望的 SHA-256 格式无效（需要 64 位十六进制）：{expected}")
            }
            Self::ChecksumMismatch { expected, actual } => {
                write!(formatter, "SHA-256 不匹配：期望 {expected}，实际 {actual}")
            }
            Self::ParentMissing { parent } => {
                write!(formatter, "目标父目录不存在 {}", parent.display())
            }
            Self::ParentNotDirectory { parent } => {
                write!(formatter, "目标父路径不是目录 {}", parent.display())
            }
            Self::TargetBusy { target, reason } => {
                write!(formatter, "发布目标当前被占用 {}：{reason}", target.display())
            }
            Self::AlreadyExists { target } => {
                write!(formatter, "目标已存在且未允许覆盖 {}", target.display())
            }
            Self::TargetUnsafe { target, reason } => {
                write!(formatter, "发布目标不安全 {}：{reason}", target.display())
            }
            Self::SourceMissing { source } => write!(formatter, "发布源文件不存在 {}", source.display()),
            Self::SourceNotFile { source } => {
                write!(formatter, "发布源路径不是普通文件 {}", source.display())
            }
            Self::SourceIo {
                source,
                operation,
                error,
            } => match source {
                Some(path) => write!(formatter, "{operation}失败 {}：{error}", path.display()),
                None => write!(formatter, "{operation}失败：{error}"),
            },
            Self::VerificationFailed {
                expected_sha256,
                actual_sha256,
                expected_bytes,
                actual_bytes,
            } => write!(
                formatter,
                "暂存回读校验失败：期望 {expected_bytes} 字节/{expected_sha256}，实际 {actual_bytes} 字节/{actual_sha256}"
            ),
            Self::Io {
                operation,
                path,
                source,
            } => write!(formatter, "{operation}失败 {}：{source}", path.display()),
        }
    }
}

impl std::error::Error for PublishError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::SourceIo { error, .. } | Self::Io { source: error, .. } => Some(error),
            _ => None,
        }
    }
}

/// Stateless namespace for artifact publishing and staging recovery.
pub struct ArtifactPublisher;

#[derive(Debug)]
struct ValidatedOptions {
    expected_sha256: Option<String>,
    overwrite: bool,
    request_id: Option<String>,
    stage_label: String,
    file_mode: u32,
}

impl ArtifactPublisher {
    /// Publish `bytes` to `target`, returning the computed SHA-256.
    pub fn publish_bytes(
        target: &Path,
        bytes: &[u8],
        expected_sha256: Option<&str>,
    ) -> Result<PublishedArtifact, PublishError> {
        let mut options = PublishOptions::default();
        options.expected_sha256 = expected_sha256.map(str::to_string);
        Self::publish_bytes_with(target, bytes, options)
    }

    pub fn publish_bytes_with(
        target: &Path,
        bytes: &[u8],
        options: PublishOptions,
    ) -> Result<PublishedArtifact, PublishError> {
        let options = validate_options(options)?;
        Self::publish_validated(target, io::Cursor::new(bytes), options, None)
    }

    /// Publish a copy of `source` to `target`. Works when source and target are
    /// the same file (the source is fully staged and verified first).
    pub fn publish_file(
        source: &Path,
        target: &Path,
        expected_sha256: Option<&str>,
    ) -> Result<PublishedArtifact, PublishError> {
        let mut options = PublishOptions::default();
        options.expected_sha256 = expected_sha256.map(str::to_string);
        Self::publish_file_with(source, target, options)
    }

    pub fn publish_file_with(
        source: &Path,
        target: &Path,
        options: PublishOptions,
    ) -> Result<PublishedArtifact, PublishError> {
        let options = validate_options(options)?;
        let metadata = fs::metadata(source).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                PublishError::SourceMissing {
                    source: source.to_path_buf(),
                }
            } else {
                PublishError::SourceIo {
                    source: Some(source.to_path_buf()),
                    operation: "检查发布源文件",
                    error,
                }
            }
        })?;
        if !metadata.is_file() {
            return Err(PublishError::SourceNotFile {
                source: source.to_path_buf(),
            });
        }
        let file = File::open(source).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                PublishError::SourceMissing {
                    source: source.to_path_buf(),
                }
            } else {
                PublishError::SourceIo {
                    source: Some(source.to_path_buf()),
                    operation: "打开发布源文件",
                    error,
                }
            }
        })?;
        Self::publish_validated(target, file, options, Some(source))
    }

    /// Publish bytes read from an arbitrary reader.
    pub fn publish_reader<R: Read>(
        target: &Path,
        reader: R,
        options: PublishOptions,
    ) -> Result<PublishedArtifact, PublishError> {
        let options = validate_options(options)?;
        Self::publish_validated(target, reader, options, None)
    }

    /// Whether `name` follows the owned staging file naming convention.
    pub fn is_owned_staging_name(name: &str) -> bool {
        is_owned_staging_name(name)
    }

    /// Scan `directory` (non-recursive) for leftover staging files. Only files
    /// whose lock can be acquired are removed; live staging files are reported
    /// as `active`, everything ambiguous is reported as `skipped` and kept.
    /// Strictly named files are treated as owned staging by convention, even
    /// if a caller named a final artifact that way; automatic recovery inside
    /// publish excludes that publish's target path.
    pub fn recover(directory: &Path) -> Result<RecoveryReport, PublishError> {
        recover_impl(directory, None)
    }

    fn publish_validated<R: Read>(
        target: &Path,
        reader: R,
        options: ValidatedOptions,
        source_hint: Option<&Path>,
    ) -> Result<PublishedArtifact, PublishError> {
        let parent = validate_target_path(target)?;
        // Best-effort recovery of leftovers from killed publishers; active
        // publishers' staging files are locked and therefore left untouched.
        // Never exclude-delete the publish target itself: a final artifact may
        // legally be named like a staging file.
        let exclude_target = target.file_name().map(|name| parent.join(name));
        let _ = recover_impl(&parent, exclude_target.as_deref());
        match inspect_target(target)? {
            TargetState::Directory => {
                return Err(PublishError::TargetBusy {
                    target: target.to_path_buf(),
                    reason: "目标路径被目录占用".into(),
                });
            }
            TargetState::ReadOnly => {
                return Err(PublishError::TargetBusy {
                    target: target.to_path_buf(),
                    reason: "目标文件为只读，拒绝覆盖".into(),
                });
            }
            TargetState::Unsafe(reason) => {
                return Err(PublishError::TargetUnsafe {
                    target: target.to_path_buf(),
                    reason,
                });
            }
            TargetState::Regular if !options.overwrite => {
                return Err(PublishError::AlreadyExists {
                    target: target.to_path_buf(),
                });
            }
            _ => {}
        }

        let (stage_path, stage_file) = create_stage(&parent, &options, target)?;
        // The guard removes the staging file on every error return AND when a
        // panicking reader unwinds through `run_publish`. On success the file
        // has been renamed onto target and the guard is disarmed.
        let mut guard = StagingGuard::new(stage_path.clone());
        let artifact = run_publish(
            &parent,
            &stage_path,
            stage_file,
            reader,
            target,
            &options,
            source_hint,
        )?;
        guard.disarm();
        Ok(artifact)
    }
}

/// Removes an unpublished staging file on drop (error return or unwind).
struct StagingGuard {
    path: PathBuf,
    armed: bool,
}

impl StagingGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Whether `candidate` (an entry inside `directory`) is the same path as
/// `exclude` (the current publish target). Identity is compared first so
/// case-insensitive filesystems (for example default macOS APFS) cannot alias
/// a target spelled with different casing to a staging-looking directory
/// entry: on Unix the open metadata device/inode must match; on every platform
/// fall back to canonicalized full-path equality. Only when neither path can
/// be resolved does the exact parent/name comparison apply.
fn path_is_excluded_target(exclude: &Path, candidate: &Path, directory: &Path) -> bool {
    if exclude == candidate {
        return true;
    }
    // Windows may preserve the caller's spelling in canonical paths. Both
    // names come from the same directory, and staging names are ASCII. Keep
    // ambiguous entries unless the differently cased target is absent.
    #[cfg(windows)]
    if let (Some(left), Some(right)) = (exclude.file_name(), candidate.file_name())
        && left.eq_ignore_ascii_case(right)
        && !matches!(exclude.try_exists(), Ok(false))
    {
        return true;
    }
    #[cfg(unix)]
    {
        let exclude_metadata = fs::metadata(exclude);
        let candidate_metadata = fs::metadata(candidate);
        if let (Ok(exclude_metadata), Ok(candidate_metadata)) =
            (&exclude_metadata, &candidate_metadata)
        {
            use std::os::unix::fs::MetadataExt;
            // Both paths resolve to existing entries. Same device/inode means
            // the same directory entry even through case-insensitive aliases;
            // distinct identities mean genuinely different existing files.
            return exclude_metadata.dev() == candidate_metadata.dev()
                && exclude_metadata.ino() == candidate_metadata.ino();
        }
    }
    if let (Ok(exclude_canonical), Ok(candidate_canonical)) =
        (fs::canonicalize(exclude), fs::canonicalize(candidate))
    {
        return exclude_canonical == candidate_canonical;
    }
    if exclude.file_name() != candidate.file_name() {
        return false;
    }
    let Some(exclude_parent) = exclude.parent() else {
        return false;
    };
    if exclude_parent == directory {
        return true;
    }
    match (fs::canonicalize(exclude_parent), fs::canonicalize(directory)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn recover_impl(
    directory: &Path,
    exclude_target: Option<&Path>,
) -> Result<RecoveryReport, PublishError> {
    let metadata = fs::metadata(directory).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            PublishError::ParentMissing {
                parent: directory.to_path_buf(),
            }
        } else {
            PublishError::Io {
                operation: "检查发布恢复目录",
                path: directory.to_path_buf(),
                source: error,
            }
        }
    })?;
    if !metadata.is_dir() {
        return Err(PublishError::ParentNotDirectory {
            parent: directory.to_path_buf(),
        });
    }
    let _dir_lock = lock_directory(directory, true);
    let mut report = RecoveryReport {
        directory: directory.to_path_buf(),
        removed: Vec::new(),
        active: Vec::new(),
        skipped: Vec::new(),
    };
    let entries = fs::read_dir(directory).map_err(|source| PublishError::Io {
        operation: "扫描发布暂存目录",
        path: directory.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| PublishError::Io {
            operation: "读取发布暂存目录条目",
            path: directory.to_path_buf(),
            source,
        })?;
        let raw_name = entry.file_name();
        let name = raw_name.to_string_lossy();
        if !name.starts_with(STAGING_PREFIX) {
            continue;
        }
        let path = entry.path();
        if exclude_target.is_some_and(|exclude| path_is_excluded_target(exclude, &path, directory)) {
            continue;
        }
        if !is_owned_staging_name(&name) {
            report.skipped.push(SkippedStaging {
                path,
                reason: "name_not_owned".into(),
            });
            continue;
        }
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(PublishError::Io {
                        operation: "检查残留暂存文件",
                        path,
                        source,
                    });
                }
            };
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                report.skipped.push(SkippedStaging {
                    path,
                    reason: "not_regular_file".into(),
                });
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.uid() != current_euid() {
                    report.skipped.push(SkippedStaging {
                        path,
                        reason: "foreign_owner".into(),
                    });
                    continue;
                }
                if metadata.nlink() != 1 {
                    report.skipped.push(SkippedStaging {
                        path,
                        reason: "multiple_links".into(),
                    });
                    continue;
                }
            }
            let mut open_options = OpenOptions::new();
            open_options.read(true).write(true);
            #[cfg(all(unix, any(target_os = "macos", target_os = "linux")))]
            {
                use std::os::unix::fs::OpenOptionsExt;
                open_options.custom_flags(O_NOFOLLOW);
            }
            let file = match open_options.open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    report.skipped.push(SkippedStaging {
                        path,
                        reason: "open_denied".into(),
                    });
                    continue;
                }
                Err(source) => {
                    return Err(PublishError::Io {
                        operation: "打开残留暂存文件",
                        path,
                        source,
                    });
                }
            };
            #[cfg(windows)]
            {
                // Inspect the same handle we are about to lock. An unknown
                // link count is insufficient evidence to remove the entry.
                let reason = match crate::platform::windows_handle_info(&file) {
                    Ok(info) if info.nNumberOfLinks == 1 => None,
                    Ok(_) => Some("multiple_links"),
                    Err(_) => Some("unknown_links"),
                };
                if let Some(reason) = reason {
                    report.skipped.push(SkippedStaging { path, reason: reason.into() });
                    continue;
                }
            }
            match file.try_lock() {
                Ok(()) => {
                    #[cfg(unix)]
                    let outcome = remove_while_locked(&file, &path);
                    #[cfg(not(unix))]
                    let outcome = {
                        // Windows cannot unlink an open file: drop the staging
                        // handle/lock first, then remove by path. Documented
                        // TOCTOU window (exclusive directory lock file still
                        // excludes cooperating publishers during recovery).
                        drop(file);
                        fs::remove_file(&path)
                    };
                    match outcome {
                        Ok(()) => report.removed.push(path),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => report.skipped.push(SkippedStaging {
                            path,
                            reason: format!("remove_failed: {error}"),
                        }),
                    }
                }
                Err(fs::TryLockError::WouldBlock) => report.active.push(path),
                Err(fs::TryLockError::Error(error)) => report.skipped.push(SkippedStaging {
                    path,
                    reason: format!("lock_failed: {error}"),
                }),
            }
        }
        report.removed.sort();
        report.active.sort();
        report.skipped.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(report)
    }


fn validate_options(options: PublishOptions) -> Result<ValidatedOptions, PublishError> {
    let expected_sha256 = match options.expected_sha256 {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.len() != 64 || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(PublishError::InvalidChecksumFormat { expected: raw });
            }
            Some(trimmed.to_ascii_lowercase())
        }
    };
    let request_id = match options.request_id {
        None => None,
        Some(id) => {
            if id.trim().is_empty()
                || id.len() > MAX_REQUEST_ID_LEN
                || id != id.trim()
                || id.chars().any(char::is_control)
            {
                return Err(PublishError::InvalidOptions(format!(
                    "request_id 必须非空、无控制字符、无首尾空白且不超过 {MAX_REQUEST_ID_LEN} 字节"
                )));
            }
            Some(id)
        }
    };
    let stage_label = options
        .stage_label
        .unwrap_or_else(|| DEFAULT_STAGE_LABEL.to_string());
    if !valid_stage_label(&stage_label) {
        return Err(PublishError::InvalidOptions(format!(
            "stage_label 必须是 1..={MAX_STAGE_LABEL_LEN} 位 ASCII 字母、数字或下划线"
        )));
    }
    let file_mode = options.file_mode.unwrap_or(DEFAULT_PUBLISHED_MODE);
    if file_mode & !0o777 != 0 {
        return Err(PublishError::InvalidOptions(
            "file_mode 只能包含 0o777 范围内的权限位".into(),
        ));
    }
    Ok(ValidatedOptions {
        expected_sha256,
        overwrite: options.overwrite,
        request_id,
        stage_label,
        file_mode,
    })
}

fn valid_stage_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_STAGE_LABEL_LEN
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn is_owned_staging_name(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix(STAGING_PREFIX)
        .and_then(|rest| rest.strip_suffix(STAGING_SUFFIX))
    else {
        return false;
    };
    let mut parts = rest.split('-');
    let (Some(label), Some(tag), Some(uuid), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    valid_stage_label(label)
        && tag.len() == 16
        && tag
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && uuid.len() == 32
        && uuid
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

enum TargetState {
    Absent,
    Regular,
    ReadOnly,
    Directory,
    Unsafe(String),
}

fn validate_target_path(target: &Path) -> Result<PathBuf, PublishError> {
    if target.as_os_str().is_empty() {
        return Err(PublishError::InvalidTarget("目标路径为空".into()));
    }
    if !matches!(target.components().next_back(), Some(Component::Normal(_)))
        || target.file_name().is_none()
    {
        return Err(PublishError::InvalidTarget(
            "目标路径最后一部分必须是普通文件名".into(),
        ));
    }
    #[cfg(windows)]
    if target.file_name().is_some_and(|name| name.eq_ignore_ascii_case(DIRECTORY_LOCK_FILE)) {
        return Err(PublishError::InvalidTarget("不能替换发布目录的锁文件".into()));
    }
    let parent = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    match fs::metadata(&parent) {
        Ok(metadata) if metadata.is_dir() => Ok(parent),
        Ok(_) => Err(PublishError::ParentNotDirectory { parent }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(PublishError::ParentMissing { parent })
        }
        Err(source) => Err(PublishError::Io {
            operation: "检查目标父目录",
            path: parent,
            source,
        }),
    }
}

fn inspect_target(target: &Path) -> Result<TargetState, PublishError> {
    match fs::symlink_metadata(target) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(TargetState::Absent),
        Err(source) => Err(PublishError::Io {
            operation: "检查发布目标",
            path: target.to_path_buf(),
            source,
        }),
        Ok(metadata) => {
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                Ok(TargetState::Unsafe(
                    "目标是符号链接，拒绝跟随或替换".into(),
                ))
            } else if file_type.is_dir() {
                Ok(TargetState::Directory)
            } else if file_type.is_file() {
                if metadata.permissions().readonly() {
                    Ok(TargetState::ReadOnly)
                } else {
                    Ok(TargetState::Regular)
                }
            } else {
                Ok(TargetState::Unsafe("目标路径不是普通文件".into()))
            }
        }
    }
}

#[cfg(unix)]
fn lock_directory(directory: &Path, exclusive: bool) -> Option<File> {
    let handle = File::open(directory).ok()?;
    let result = if exclusive {
        handle.lock()
    } else {
        handle.lock_shared()
    };
    match result {
        Ok(()) => Some(handle),
        // Filesystems without directory advisory locks still keep each staging
        // file individually locked; availability wins over failing the publish.
        Err(_) => None,
    }
}

#[cfg(windows)]
fn lock_directory(directory: &Path, exclusive: bool) -> Option<File> {
    // Windows has no stable std directory-handle flock. Use a hidden lock file
    // in the target directory: shared for staging creation, exclusive for
    // recovery. The file is intentionally left in place (unlinking a lock file
    // breaks exclusion for concurrent openers) and is ignored by `recover`
    // because its name does not match the staging prefix.
    let path = directory.join(DIRECTORY_LOCK_FILE);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return None;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    let file = options.open(&path).ok()?;
    let result = if exclusive {
        file.lock()
    } else {
        file.lock_shared()
    };
    match result {
        Ok(()) => Some(file),
        Err(_) => None,
    }
}

#[cfg(not(any(unix, windows)))]
fn lock_directory(_directory: &Path, _exclusive: bool) -> Option<File> {
    None
}

fn map_stage_create_error(target: &Path, parent: &Path, source: io::Error) -> PublishError {
    let readonly_fs = {
        #[cfg(unix)]
        {
            source.raw_os_error() == Some(30) // EROFS
        }
        #[cfg(not(unix))]
        {
            false
        }
    };
    if source.kind() == io::ErrorKind::PermissionDenied || readonly_fs {
        PublishError::TargetBusy {
            target: target.to_path_buf(),
            reason: format!("目标目录当前不可写：{source}"),
        }
    } else if source.kind() == io::ErrorKind::NotFound {
        PublishError::ParentMissing {
            parent: parent.to_path_buf(),
        }
    } else {
        PublishError::Io {
            operation: "创建发布暂存文件",
            path: parent.to_path_buf(),
            source,
        }
    }
}

fn create_stage(
    parent: &Path,
    options: &ValidatedOptions,
    target: &Path,
) -> Result<(PathBuf, File), PublishError> {
    let dir_lock = lock_directory(parent, false);
    let request_tag = format!(
        "{:016x}",
        fnv1a_64(options.request_id.as_deref().unwrap_or("").as_bytes())
    );
    for _ in 0..8 {
        let name = format!(
            "{STAGING_PREFIX}{}-{request_tag}-{}{STAGING_SUFFIX}",
            options.stage_label,
            Uuid::new_v4().simple()
        );
        let path = parent.join(&name);
        let mut open_options = OpenOptions::new();
        open_options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open_options.mode(STAGING_FILE_MODE);
        }
        match open_options.open(&path) {
            Ok(file) => {
                match file.try_lock() {
                    Ok(()) => {}
                    Err(fs::TryLockError::WouldBlock) => {
                        drop(file);
                        let _ = fs::remove_file(&path);
                        return Err(PublishError::Io {
                            operation: "锁定发布暂存文件",
                            path,
                            source: io::Error::new(
                                io::ErrorKind::WouldBlock,
                                "新创建的暂存文件已被其他进程锁定",
                            ),
                        });
                    }
                    Err(fs::TryLockError::Error(source)) => {
                        drop(file);
                        let _ = fs::remove_file(&path);
                        return Err(PublishError::Io {
                            operation: "锁定发布暂存文件",
                            path,
                            source,
                        });
                    }
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::{MetadataExt, PermissionsExt};
                    let metadata = match file.metadata() {
                        Ok(metadata) => metadata,
                        Err(source) => {
                            drop(file);
                            let _ = fs::remove_file(&path);
                            return Err(PublishError::Io {
                                operation: "检查发布暂存文件",
                                path,
                                source,
                            });
                        }
                    };
                    if metadata.uid() != current_euid() {
                        drop(file);
                        let _ = fs::remove_file(&path);
                        return Err(PublishError::Io {
                            operation: "检查发布暂存文件属主",
                            path,
                            source: io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "暂存文件属主不是当前用户",
                            ),
                        });
                    }
                    let _ = file.set_permissions(fs::Permissions::from_mode(STAGING_FILE_MODE));
                }
                drop(dir_lock);
                return Ok((path, file));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                drop(dir_lock);
                return Err(map_stage_create_error(target, parent, source));
            }
        }
    }
    drop(dir_lock);
    Err(PublishError::Io {
        operation: "创建唯一发布暂存文件",
        path: parent.to_path_buf(),
        source: io::Error::new(io::ErrorKind::AlreadyExists, "多次生成暂存文件名均冲突"),
    })
}

fn run_publish<R: Read>(
    parent: &Path,
    stage_path: &Path,
    mut file: File,
    mut reader: R,
    target: &Path,
    options: &ValidatedOptions,
    source_hint: Option<&Path>,
) -> Result<PublishedArtifact, PublishError> {
    let (bytes_written, sha256) = write_stage(
        &mut file,
        &mut reader,
        stage_path,
        options.expected_sha256.as_deref(),
        source_hint,
    )?;
    // A file can be published onto itself. Windows needs the source handle
    // closed before replacing that same directory entry.
    drop(reader);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(options.file_mode))
            .map_err(|source| PublishError::Io {
                operation: "设置发布文件权限",
                path: stage_path.to_path_buf(),
                source,
            })?;
    }

    // Keep automatic recovery out of the gap between closing the staging
    // handle and moving the file, including any Windows sharing retries.
    #[cfg(windows)]
    let _directory_lock = lock_directory(parent, true);
    let state = inspect_target(target)?;
    match state {
        TargetState::Directory => {
            return Err(PublishError::TargetBusy {
                target: target.to_path_buf(),
                reason: "目标路径被目录占用".into(),
            });
        }
        TargetState::ReadOnly => {
            return Err(PublishError::TargetBusy {
                target: target.to_path_buf(),
                reason: "目标文件为只读，拒绝覆盖".into(),
            });
        }
        TargetState::Unsafe(reason) => {
            return Err(PublishError::TargetUnsafe {
                target: target.to_path_buf(),
                reason,
            });
        }
        TargetState::Regular if !options.overwrite => {
            return Err(PublishError::AlreadyExists {
                target: target.to_path_buf(),
            });
        }
        TargetState::Absent | TargetState::Regular => {}
    }
    let replaced_existing = matches!(state, TargetState::Regular);

    // On Unix keep the staging lock/file handle alive across the rename; on
    // Windows the file must be closed before MoveFileExW replaces the target.
    #[cfg(unix)]
    let rename_result = {
        let result = replace_file(stage_path, target);
        drop(file);
        result
    };
    #[cfg(windows)]
    let rename_result = {
        drop(file);
        replace_file(stage_path, target, options.overwrite)
    };
    #[cfg(not(any(unix, windows)))]
    let rename_result = replace_file(stage_path, target);
    rename_result?;
    sync_parent_directory(parent);

    Ok(PublishedArtifact {
        target: target.to_path_buf(),
        staging_path: stage_path.to_path_buf(),
        bytes_written,
        sha256,
        replaced_existing,
        request_id: options.request_id.clone(),
        #[cfg(unix)]
        file_mode: Some(options.file_mode),
        #[cfg(not(unix))]
        file_mode: None,
    })
}

fn write_stage<R: Read>(
    file: &mut File,
    reader: &mut R,
    stage_path: &Path,
    expected_sha256: Option<&str>,
    source_hint: Option<&Path>,
) -> Result<(u64, String), PublishError> {
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buffer = [0u8; STREAM_CHUNK];
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(PublishError::SourceIo {
                    source: source_hint.map(Path::to_path_buf),
                    operation: "读取发布源数据",
                    error,
                });
            }
        };
        file.write_all(&buffer[..read])
            .map_err(|source| PublishError::Io {
                operation: "写入发布暂存文件",
                path: stage_path.to_path_buf(),
                source,
            })?;
        hasher.update(&buffer[..read]);
        total = total
            .checked_add(read as u64)
            .ok_or_else(|| PublishError::Io {
                operation: "统计发布字节数",
                path: stage_path.to_path_buf(),
                source: io::Error::new(io::ErrorKind::InvalidData, "源数据长度溢出"),
            })?;
    }
    file.flush().map_err(|source| PublishError::Io {
        operation: "刷新发布暂存文件",
        path: stage_path.to_path_buf(),
        source,
    })?;
    file.sync_all().map_err(|source| PublishError::Io {
        operation: "同步发布暂存文件",
        path: stage_path.to_path_buf(),
        source,
    })?;
    let sha256 = hex(&hasher.finalize());

    // Read back the durable staging file and verify length/checksum before
    // touching the target path.
    file.seek(SeekFrom::Start(0))
        .map_err(|source| PublishError::Io {
            operation: "回读发布暂存文件",
            path: stage_path.to_path_buf(),
            source,
        })?;
    let mut readback = Sha256::new();
    let mut readback_len: u64 = 0;
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(source) => {
                return Err(PublishError::Io {
                    operation: "回读发布暂存文件",
                    path: stage_path.to_path_buf(),
                    source,
                });
            }
        };
        readback.update(&buffer[..read]);
        readback_len = readback_len
            .checked_add(read as u64)
            .ok_or_else(|| PublishError::Io {
                operation: "统计回读字节数",
                path: stage_path.to_path_buf(),
                source: io::Error::new(io::ErrorKind::InvalidData, "回读长度溢出"),
            })?;
    }
    let actual_sha256 = hex(&readback.finalize());
    if readback_len != total || actual_sha256 != sha256 {
        return Err(PublishError::VerificationFailed {
            expected_sha256: sha256,
            actual_sha256,
            expected_bytes: total,
            actual_bytes: readback_len,
        });
    }
    if let Some(expected) = expected_sha256
        && expected != sha256
    {
        return Err(PublishError::ChecksumMismatch {
            expected: expected.to_string(),
            actual: sha256,
        });
    }
    Ok((total, sha256))
}

#[cfg(unix)]
fn replace_file(stage: &Path, target: &Path) -> Result<(), PublishError> {
    match fs::rename(stage, target) {
        Ok(()) => Ok(()),
        Err(source) if is_busy_rename_error(&source) => Err(PublishError::TargetBusy {
            target: target.to_path_buf(),
            reason: format!("目标当前无法替换：{source}"),
        }),
        Err(source) => Err(PublishError::Io {
            operation: "原子发布目标文件",
            path: target.to_path_buf(),
            source,
        }),
    }
}

#[cfg(unix)]
fn is_busy_rename_error(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    // EPERM, EACCES, EBUSY, ENOTDIR, EISDIR, ETXTBSY, EROFS
    matches!(
        error.raw_os_error(),
        Some(1 | 13 | 16 | 20 | 21 | 26 | 30)
    )
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn MoveFileExW(existing: *const u16, new_name: *const u16, flags: u32) -> i32;
    fn GetLastError() -> u32;
}

#[cfg(windows)]
fn replace_file(stage: &Path, target: &Path, overwrite: bool) -> Result<(), PublishError> {
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    fn wide(path: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    let from = wide(stage);
    let to = wide(target);
    let flags = MOVEFILE_WRITE_THROUGH | if overwrite { MOVEFILE_REPLACE_EXISTING } else { 0 };
    // A short-lived reader (e.g. a preview or indexer) can prevent an atomic
    // replacement. Only retry sharing/access failures, never remove the target.
    let mut attempts = 0;
    let code = loop {
        let ok = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) };
        if ok != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError() };
        if !matches!(code, 5 | 32 | 33) || attempts >= 30 {
            break code;
        }
        attempts += 1;
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    match code {
        // Access denied / sharing violation / lock violation
        5 | 32 | 33 => Err(PublishError::TargetBusy {
            target: target.to_path_buf(),
            reason: format!("Windows 目标文件被占用或拒绝访问（错误 {code}）"),
        }),
        80 | 183 => Err(PublishError::AlreadyExists {
            target: target.to_path_buf(),
        }),
        _ => Err(PublishError::Io {
            operation: "原子发布目标文件（MoveFileExW）",
            path: target.to_path_buf(),
            source: io::Error::from_raw_os_error(code as i32),
        }),
    }
}

#[cfg(not(any(unix, windows)))]
fn replace_file(_stage: &Path, _target: &Path) -> Result<(), PublishError> {
    Err(PublishError::Io {
        operation: "原子发布目标文件",
        path: _target.to_path_buf(),
        source: io::Error::new(io::ErrorKind::Unsupported, "当前平台不支持原子替换"),
    })
}

#[cfg(unix)]
fn sync_parent_directory(parent: &Path) {
    if let Ok(handle) = File::open(parent) {
        let _ = handle.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_directory(_parent: &Path) {}

#[cfg(unix)]
fn remove_while_locked(file: &File, path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let opened = file.metadata()?;
    let current = fs::symlink_metadata(path)?;
    if !current.file_type().is_file()
        || current.dev() != opened.dev()
        || current.ino() != opened.ino()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "暂存文件在恢复期间被替换",
        ));
    }
    fs::remove_file(path)
}

// ---------------------------------------------------------------------------
// SHA-256 (small self-contained implementation; no extra dependency)
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buffer: [0; 64],
            buffer_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;
        if self.buffer_len > 56 {
            for byte in &mut self.buffer[self.buffer_len..] {
                *byte = 0;
            }
            let block = self.buffer;
            self.compress(&block);
            self.buffer = [0; 64];
            self.buffer_len = 0;
        } else {
            for byte in &mut self.buffer[self.buffer_len..] {
                *byte = 0;
            }
        }
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);
        let mut output = [0u8; 32];
        for (index, word) in self.state.iter().enumerate() {
            output[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        output
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut words = [0u32; 64];
        for (index, word) in words.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes([
                block[index * 4],
                block[index * 4 + 1],
                block[index * 4 + 2],
                block[index * 4 + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = words[index - 15].rotate_right(7)
                ^ words[index - 15].rotate_right(18)
                ^ (words[index - 15] >> 3);
            let s1 = words[index - 2].rotate_right(17)
                ^ words[index - 2].rotate_right(19)
                ^ (words[index - 2] >> 10);
            words[index] = words[index - 16]
                .wrapping_add(s0)
                .wrapping_add(words[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[index])
                .wrapping_add(words[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex(&hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            sha256_hex(&million_a),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
        // Incremental updates crossing the 64-byte block boundary match one-shot.
        let message = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        let mut hasher = Sha256::new();
        hasher.update(&message[..17]);
        hasher.update(&message[17..45]);
        hasher.update(&message[45..]);
        assert_eq!(
            hex(&hasher.finalize()),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn owned_staging_name_is_strict() {
        let valid = ".staging-artifact-0123456789abcdef-0123456789abcdef0123456789abcdef.tmp";
        assert!(is_owned_staging_name(valid));
        assert!(ArtifactPublisher::is_owned_staging_name(
            ".staging-label_1-ffffffffffffffff-abcdefabcdefabcdefabcdefabcdefab.tmp"
        ));
        for bad in [
            ".staging-",
            ".staging-.tmp",
            ".staging-artifact.tmp",
            ".staging-artifact-0123456789abcdef.tmp",
            ".staging-artifact-0123456789abcdef-0123456789abcdef0123456789abcdef.txt",
            ".staging-bad-label-0123456789abcdef-0123456789abcdef0123456789abcdef.tmp",
            ".staging-artifact-0123456789ABCDEF-0123456789abcdef0123456789abcdef.tmp",
            ".staging-artifact-0123456789abcdef-0123456789abcdef0123456789abcdeg.tmp",
            ".staging-artifact-0123456789abcdef-0123456789abcdef0123456789abcdef-extra.tmp",
            ".other-artifact-0123456789abcdef-0123456789abcdef0123456789abcdef.tmp",
        ] {
            assert!(!is_owned_staging_name(bad), "must reject {bad}");
        }
    }

    #[test]
    fn options_validate_checksum_request_and_mode() {
        let base = PublishOptions::default();
        let validated = validate_options(base).expect("default options");
        assert_eq!(validated.stage_label, "artifact");
        assert_eq!(validated.file_mode, 0o644);
        assert!(validated.expected_sha256.is_none());

        let upper = "ABCDEF0123456789".repeat(4);
        let validated = validate_options(
            PublishOptions::new()
                .with_expected_sha256(format!("  {upper}\n"))
                .with_request_id("req-1")
                .with_stage_label("export_1")
                .with_file_mode(0o600)
                .with_overwrite(false),
        )
        .expect("valid options");
        let expected = "abcdef0123456789".repeat(4);
        assert_eq!(validated.expected_sha256.as_deref(), Some(expected.as_str()));
        assert_eq!(validated.stage_label, "export_1");
        assert_eq!(validated.file_mode, 0o600);
        assert!(!validated.overwrite);

        assert_eq!(
            validate_options(PublishOptions::new().with_expected_sha256("xyz"))
                .expect_err("bad checksum")
                .code(),
            "invalid_checksum"
        );
        assert_eq!(
            validate_options(PublishOptions::new().with_file_mode(0o4755))
                .expect_err("bad mode")
                .code(),
            "invalid_options"
        );
        assert_eq!(
            validate_options(PublishOptions::new().with_stage_label("bad-label"))
                .expect_err("bad label")
                .code(),
            "invalid_options"
        );
        assert_eq!(
            validate_options(PublishOptions::new().with_request_id(" padded "))
                .expect_err("bad request id")
                .code(),
            "invalid_options"
        );
    }
}
