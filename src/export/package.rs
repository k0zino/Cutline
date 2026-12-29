//! T20-B: staged delivery-package publication, fault injection and retry.
//!
//! This module builds on the read-only T20-A manifest/collection layer
//! (`DeliveryCollectionPlan`) and adds a single self-contained publish step:
//! - create a uniquely named sibling staging directory in the target parent
//!   directory (same volume, mode 0700 on Unix);
//! - copy every collected media/artwork/sound source with streaming SHA-256
//!   and strict regular-file/no-symlink checks, never modifying the source;
//! - optionally write caller-provided (or `render::export_fcpxml` /
//!   `render::export_srt` generated) `exports/handoff.fcpxml` and
//!   `exports/handoff.srt`;
//! - write a deterministic portable `manifest.json`;
//! - read back every payload file, verify size/SHA-256, parse the manifest
//!   again and run `reconnect_delivery_manifest` against the staging root;
//! - write portable reports under `compatibility/` (no local absolute paths);
//! - publish by atomic directory rename only after all checks pass.
//!
//! Existing targets are never overwritten by default. `replace_existing` is an
//! explicit opt-in that moves the old target directory to a hidden sibling
//! backup, renames the verified staging directory into place, removes the
//! backup on success, and restores the backup on failure. A `BackupGuard`
//! stays armed from the backup rename until either rollback or successful
//! publish, so an error or panic unwind in `AfterBackupMove` restores the old
//! package at the target path; if the target is occupied or restore fails the
//! backup is preserved untouched for manual recovery. A hard process kill
//! (SIGKILL) exactly between the two renames cannot run Drop guards and can
//! leave the old package in the hidden `.backup-delivery-*` directory; this
//! crash window is documented rather than auto-guessed.
//!
//! Old-backup deletion is preflighted across the whole tree before unlinking
//! anything, so an undeletable backup stays byte-complete and is reported in
//! the published package's `publish-report.json`/`.txt` (`backup_leftover`,
//! `warnings`, failed Cleanup step and manual cleanup step). Those report
//! files are atomically rewritten in the already-published package after the
//! cleanup attempt using a sibling temp file + fsync + rename on Unix (so a
//! read-only 0444 report file is replaceable while its directory is writable;
//! non-Unix falls back to `ArtifactPublisher`, statically). If the directory
//! itself is read-only and the rewrite cannot happen, the returned report sets
//! `package_report_updated=false`, `package_report_stale=true` and
//! `package_report_warning` plus notes/warnings explaining that package files
//! still show the initial successful state. Staging cleanup failures report
//! `staging_leftover` on the error path. If cleanup fails during a panic
//! unwind, Drop is best-effort only and cannot return a report; a leftover
//! staging directory stays hidden under the documented `.staging-delivery-*`
//! naming for manual cleanup. There is intentionally no `AfterRename`
//! fault-injection event because a failure after the atomic publish could no
//! longer be rolled back cleanly.
//!
//! Failure injection uses the explicit [`DeliveryPublishHook`] callback, so
//! tests can simulate source missing, output conflict, disk full, busy target,
//! interrupted copy, verification failure and permission errors without
//! filling a real disk or locking the host. No real Final Cut Pro, Premiere
//! Pro, Jianying or CapCut import/reopen is performed or claimed; the
//! per-target status report only records honest file-level support:
//! - Final Cut Pro: FCPXML/SRT file generation + lightweight XML/SRT checks
//!   (`supported_file_only`, native app reopen `unverified`);
//! - Premiere Pro: SRT only + manual instructions, no `.prproj`/XMEML
//!   (`manual_only`, native app reopen `unverified`);
//! - CapCut / 剪映专业版: unsupported / not adapted.
//!
//! Local absolute paths never appear in `manifest.json` or the compatibility
//! reports. The optional FCPXML export text is produced by the existing
//! renderer and may itself contain local `file://` media references; that is
//! documented as a file-content exception in the report notes. Source opens
//! use `O_NOFOLLOW` on Unix plus pre-open/open identity checks, so replacing a
//! source path with a symlink after open cannot redirect the read to the
//! symlink target. Over-long filesystem names (for example 300-byte target
//! components) surface as structured `io_error` rather than panicking; generic
//! I/O `NotFound` is classified `io_error`, while source-specific missing
//! paths classify as `source_missing` at their call sites. Windows mode
//! handling and rename/replace semantics are implemented with static standard
//! library calls only and are not exercised on this machine.

use std::{
    collections::BTreeSet,
    fmt::{self, Write as _},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    delivery::{
        DELIVERY_MANIFEST_SCHEMA_VERSION, DeliveryCollectionPlan, DeliveryEntry, DeliveryManifest,
        DeliveryReconnectStatus, DeliveryUnresolvedReason, DeliveryUnresolvedSource,
        reconnect_delivery_manifest, validate_portable_relative_path,
    },
    snapshot::SnapshotMaterialKind,
};
use crate::{
    project::{Project, Revision},
    render,
    store::Workspace,
};

pub const DELIVERY_PACKAGE_SCHEMA_VERSION: u32 = 1;
pub const DELIVERY_PUBLISH_REPORT_SCHEMA_VERSION: u32 = 1;
pub const DELIVERY_COMPATIBILITY_REPORT_SCHEMA_VERSION: u32 = 1;

pub const DELIVERY_MANIFEST_FILENAME: &str = "manifest.json";
pub const DELIVERY_COMPATIBILITY_DIR: &str = "compatibility";
pub const DELIVERY_EXPORTS_DIR: &str = "exports";
pub const DELIVERY_FCPXML_RELATIVE_PATH: &str = "exports/handoff.fcpxml";
pub const DELIVERY_SRT_RELATIVE_PATH: &str = "exports/handoff.srt";
pub const DELIVERY_RECONNECT_REPORT_JSON: &str = "compatibility/reconnect-report.json";
pub const DELIVERY_RECONNECT_REPORT_TEXT: &str = "compatibility/reconnect-report.txt";
pub const DELIVERY_PUBLISH_REPORT_JSON: &str = "compatibility/publish-report.json";
pub const DELIVERY_PUBLISH_REPORT_TEXT: &str = "compatibility/publish-report.txt";

pub const DELIVERY_STAGING_PREFIX: &str = ".staging-delivery-";
pub const DELIVERY_STAGING_SUFFIX: &str = ".tmp";
pub const DELIVERY_BACKUP_PREFIX: &str = ".backup-delivery-";
pub const DELIVERY_BACKUP_SUFFIX: &str = ".tmp";

pub const DEFAULT_DELIVERY_FILE_MODE: u32 = 0o644;
pub const DEFAULT_DELIVERY_DIR_MODE: u32 = 0o755;
pub const DELIVERY_STAGING_DIR_MODE: u32 = 0o700;
const STREAM_CHUNK: usize = 64 * 1024;
const MAX_REQUEST_ID_LEN: usize = 256;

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

// ---------------------------------------------------------------------------
// Export texts and options
// ---------------------------------------------------------------------------

/// Optional text exports written into the package under `exports/`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeliveryPackageExports {
    pub fcpxml: Option<String>,
    pub srt: Option<String>,
}

impl DeliveryPackageExports {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_fcpxml(mut self, text: impl Into<String>) -> Self {
        self.fcpxml = Some(text.into());
        self
    }

    pub fn with_srt(mut self, text: impl Into<String>) -> Self {
        self.srt = Some(text.into());
        self
    }

    /// Read-only generation from the existing T15/T17 renderer for a fixed
    /// revision. Does not modify the revision or workspace.
    pub fn from_revision(workspace: &Workspace, project: &Project, revision: &Revision) -> Self {
        Self {
            fcpxml: Some(render::export_fcpxml(workspace, project, revision)),
            srt: Some(render::export_srt(revision)),
        }
    }
}

/// Convenience wrapper around [`DeliveryPackageExports::from_revision`].
pub fn render_delivery_package_exports(
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
) -> DeliveryPackageExports {
    DeliveryPackageExports::from_revision(workspace, project, revision)
}

/// Additional deterministic text artifacts (for example D01 version info and
/// fixed-version object compatibility reports) written into the staging
/// directory alongside the standard manifest/exports/reports. Paths are
/// restricted to `compatibility/` and cannot replace built-in report files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryExtraFile {
    pub relative_path: String,
    pub bytes: Vec<u8>,
}

impl DeliveryExtraFile {
    pub fn new(relative_path: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        Self { relative_path: relative_path.into(), bytes: bytes.into() }
    }
}

/// Options for a staged delivery-package publish.
pub struct DeliveryPackageOptions {
    pub exports: DeliveryPackageExports,
    /// Default `false`: an existing target directory is an `output_conflict`
    /// and is never touched. When `true`, an existing real directory is moved
    /// to a sibling backup and restored if publishing fails.
    pub replace_existing: bool,
    pub request_id: Option<String>,
    /// Unix file mode for published files (default 0644). `None` uses default.
    pub file_mode: Option<u32>,
    /// Unix directory mode for the published package (default 0755). `None` uses default.
    pub dir_mode: Option<u32>,
    /// Explicit fault-injection hook; `None` means no injection.
    pub fault_hook: Option<Arc<dyn DeliveryPublishHook>>,
    /// Extra deterministic artifacts under `compatibility/` (empty preserves
    /// the historical package layout/report file list).
    pub extra_files: Vec<DeliveryExtraFile>,
}

impl Default for DeliveryPackageOptions {
    fn default() -> Self {
        Self {
            exports: DeliveryPackageExports::default(),
            replace_existing: false,
            request_id: None,
            file_mode: Some(DEFAULT_DELIVERY_FILE_MODE),
            dir_mode: Some(DEFAULT_DELIVERY_DIR_MODE),
            fault_hook: None,
            extra_files: Vec::new(),
        }
    }
}

impl DeliveryPackageOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_exports(mut self, exports: DeliveryPackageExports) -> Self {
        self.exports = exports;
        self
    }

    pub fn with_replace_existing(mut self, replace_existing: bool) -> Self {
        self.replace_existing = replace_existing;
        self
    }

    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.request_id = Some(request_id.into());
        self
    }

    pub fn with_file_mode(mut self, file_mode: u32) -> Self {
        self.file_mode = Some(file_mode);
        self
    }

    pub fn with_dir_mode(mut self, dir_mode: u32) -> Self {
        self.dir_mode = Some(dir_mode);
        self
    }

    pub fn with_hook(mut self, hook: Arc<dyn DeliveryPublishHook>) -> Self {
        self.fault_hook = Some(hook);
        self
    }

    pub fn with_extra_files(mut self, extra_files: Vec<DeliveryExtraFile>) -> Self {
        self.extra_files = extra_files;
        self
    }

    pub fn with_extra_file(mut self, file: DeliveryExtraFile) -> Self {
        self.extra_files.push(file);
        self
    }
}

// ---------------------------------------------------------------------------
// Failure kinds, fault injection hook
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryPublishFailureKind {
    InvalidOptions,
    InvalidManifest,
    SourceMissing,
    SourceNotRegular,
    SourceChanged,
    SourceIo,
    InvalidExport,
    InvalidTarget,
    ParentMissing,
    ParentNotDirectory,
    TargetBusy,
    TargetUnsafe,
    OutputConflict,
    DiskFull,
    CopyInterrupted,
    VerificationFailed,
    PermissionDenied,
    IoError,
    RevisionNotFound,
}

impl DeliveryPublishFailureKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidOptions => "invalid_options",
            Self::InvalidManifest => "invalid_manifest",
            Self::SourceMissing => "source_missing",
            Self::SourceNotRegular => "source_not_regular",
            Self::SourceChanged => "source_changed",
            Self::SourceIo => "source_io",
            Self::InvalidExport => "invalid_export",
            Self::InvalidTarget => "invalid_target",
            Self::ParentMissing => "parent_missing",
            Self::ParentNotDirectory => "parent_not_directory",
            Self::TargetBusy => "target_busy",
            Self::TargetUnsafe => "target_unsafe",
            Self::OutputConflict => "output_conflict",
            Self::DiskFull => "disk_full",
            Self::CopyInterrupted => "copy_interrupted",
            Self::VerificationFailed => "verification_failed",
            Self::PermissionDenied => "permission_denied",
            Self::IoError => "io_error",
            Self::RevisionNotFound => "revision_not_found",
        }
    }

    /// Whether retrying the same publication can succeed once the transient
    /// or externally repaired condition is resolved. Output conflicts and
    /// unsafe paths require an explicit target/policy decision, so they are
    /// intentionally not marked retryable.
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::SourceMissing
                | Self::SourceNotRegular
                | Self::SourceChanged
                | Self::SourceIo
                | Self::TargetBusy
                | Self::DiskFull
                | Self::CopyInterrupted
                | Self::VerificationFailed
                | Self::PermissionDenied
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackagePublishEventKind {
    BeforeStaging,
    AfterStagingCreated,
    BeforeCopyFile,
    DuringCopyFile,
    AfterCopyFile,
    BeforeExportWrite,
    AfterExportWrite,
    BeforeManifestWrite,
    AfterManifestWrite,
    BeforeVerify,
    AfterVerifyFile,
    BeforeReportWrite,
    AfterReportWrite,
    BeforeRename,
    AfterBackupMove,
}

/// Checkpoint passed to [`DeliveryPublishHook`]. `staging_dir` is a local
/// diagnostic handle for tests and is never serialized into reports.
pub struct PackagePublishEvent<'a> {
    pub kind: PackagePublishEventKind,
    pub relative_path: Option<&'a str>,
    pub entry_id: Option<&'a str>,
    pub bytes_written: Option<u64>,
    pub total_bytes: Option<u64>,
    pub staging_dir: Option<&'a Path>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InjectedPackageFailure {
    pub kind: DeliveryPublishFailureKind,
    pub message: String,
}

impl InjectedPackageFailure {
    pub fn new(kind: DeliveryPublishFailureKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }
}

/// Explicit fault-injection hook for T20-B tests and diagnostics.
pub trait DeliveryPublishHook: Send + Sync {
    fn checkpoint(&self, event: &PackagePublishEvent<'_>) -> Result<(), InjectedPackageFailure> {
        let _ = event;
        Ok(())
    }
}

impl<F> DeliveryPublishHook for F
where
    F: Fn(&PackagePublishEvent<'_>) -> Result<(), InjectedPackageFailure> + Send + Sync,
{
    fn checkpoint(&self, event: &PackagePublishEvent<'_>) -> Result<(), InjectedPackageFailure> {
        self(event)
    }
}

pub struct NoopDeliveryPublishHook;

impl DeliveryPublishHook for NoopDeliveryPublishHook {}

// ---------------------------------------------------------------------------
// Portable report types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryPublishStatus {
    Published,
    NotPublished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryPublishStepId {
    ValidateOptions,
    ValidateManifest,
    ValidateExports,
    ValidateTarget,
    CreateStaging,
    CopyMedia,
    WriteExports,
    WriteManifest,
    VerifyPayload,
    WriteReports,
    Publish,
    Cleanup,
}

fn all_publish_steps() -> [DeliveryPublishStepId; 12] {
    [
        DeliveryPublishStepId::ValidateOptions,
        DeliveryPublishStepId::ValidateManifest,
        DeliveryPublishStepId::ValidateExports,
        DeliveryPublishStepId::ValidateTarget,
        DeliveryPublishStepId::CreateStaging,
        DeliveryPublishStepId::CopyMedia,
        DeliveryPublishStepId::WriteExports,
        DeliveryPublishStepId::WriteManifest,
        DeliveryPublishStepId::VerifyPayload,
        DeliveryPublishStepId::WriteReports,
        DeliveryPublishStepId::Publish,
        DeliveryPublishStepId::Cleanup,
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryPublishStepStatus {
    Pending,
    Completed,
    Failed,
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPublishStep {
    pub step: DeliveryPublishStepId,
    pub status: DeliveryPublishStepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryPublishedFileRole {
    Manifest,
    Media,
    ExportFcpxml,
    ExportSrt,
    CompatibilityReport,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPublishedFile {
    pub relative_path: String,
    pub role: DeliveryPublishedFileRole,
    pub size_bytes: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub material_kind: Option<SnapshotMaterialKind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryExportFormat {
    Fcpxml,
    Srt,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryExportFileCheck {
    pub relative_path: String,
    pub format: DeliveryExportFormat,
    pub valid: bool,
    pub size_bytes: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cue_count: Option<usize>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DeliveryTargetId {
    #[serde(rename = "final_cut_pro")]
    FinalCutPro,
    #[serde(rename = "premiere_pro")]
    PremierePro,
    #[serde(rename = "capcut")]
    CapCut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryTargetSupport {
    SupportedFileOnly,
    ManualOnly,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryTargetMode {
    AutomaticFileOnly,
    Manual,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryReopenStatus {
    Unverified,
    Unsupported,
}

/// Structured per-target status: automatic file work, manual steps and
/// explicitly unsupported features are listed separately. It never claims a
/// native application reopened a project when that was not tested.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryTargetStatus {
    pub target: DeliveryTargetId,
    pub support: DeliveryTargetSupport,
    pub mode: DeliveryTargetMode,
    pub reopen: DeliveryReopenStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generated_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_checks: Vec<DeliveryExportFileCheck>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub automatic: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manual: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPackageReconnectEntry {
    pub entry_id: String,
    pub kind: SnapshotMaterialKind,
    pub logical_name: String,
    pub relative_path: String,
    pub expected_size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_size_bytes: Option<u64>,
    pub expected_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_sha256: Option<String>,
    pub status: DeliveryReconnectStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
}

/// Portable reconnect summary (no absolute root/resolved paths).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPackageReconnectSummary {
    pub schema_version: u32,
    pub all_reconnected: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manifest_errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub automatic_reconnect: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manual_reconnect: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved: Vec<String>,
    pub entries: Vec<DeliveryPackageReconnectEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_sources: Vec<DeliveryUnresolvedSource>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPublishFailure {
    pub kind: DeliveryPublishFailureKind,
    pub code: String,
    pub retryable: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relative_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staging_leftover: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_leftover: Option<String>,
    pub automatic_recovery: Vec<String>,
    pub manual_recovery: Vec<String>,
}

fn default_package_report_updated() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPublishReport {
    pub schema_version: u32,
    pub package_schema_version: u32,
    pub status: DeliveryPublishStatus,
    pub published: bool,
    pub project_id: Uuid,
    pub project_name: String,
    pub revision_id: Uuid,
    pub revision_number: usize,
    pub manifest_schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    pub files: Vec<DeliveryPublishedFile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub report_files: Vec<String>,
    pub steps: Vec<DeliveryPublishStep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub export_checks: Vec<DeliveryExportFileCheck>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<DeliveryTargetStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconnect: Option<DeliveryPackageReconnectSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<DeliveryPublishFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_leftover: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// True when a Published report matches the package-internal
    /// `compatibility/publish-report.*` files; false on NotPublished failures
    /// or when a post-publish package report rewrite failed.
    #[serde(default = "default_package_report_updated")]
    pub package_report_updated: bool,
    /// True when a post-publish report rewrite failed and the package-internal
    /// report files still show the initial successful state.
    #[serde(default)]
    pub package_report_stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package_report_warning: Option<String>,
    pub automatic_recovery: Vec<String>,
    pub manual_recovery: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl DeliveryPublishReport {
    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "交付包发布报告 (schema {} / package schema {})",
            self.schema_version, self.package_schema_version
        );
        let _ = writeln!(
            out,
            "项目: {} · {} · 版本: {} (#{})",
            self.project_id,
            text_safe(&self.project_name),
            self.revision_id,
            self.revision_number
        );
        let _ = writeln!(
            out,
            "状态: {}",
            match self.status {
                DeliveryPublishStatus::Published => "已发布",
                DeliveryPublishStatus::NotPublished => "未发布（未发布为成功）",
            }
        );
        let _ = writeln!(out, "published: {}", self.published);
        let _ = writeln!(out, "包内报告已更新: {}", self.package_report_updated);
        if self.package_report_stale {
            let _ = writeln!(out, "包内报告陈旧（仍为初始成功状态）: true");
        }
        if let Some(warning) = &self.package_report_warning {
            let _ = writeln!(out, "包内报告警告: {}", text_safe(warning));
        }
        let _ = writeln!(
            out,
            "清单 SHA-256: {}",
            self.manifest_sha256.as_deref().unwrap_or("-")
        );
        let _ = writeln!(out, "步骤:");
        for step in &self.steps {
            let _ = writeln!(
                out,
                "  [{}] {} {}",
                step_status_label(step.status),
                step_id_label(step.step),
                text_safe(step.detail.as_deref().unwrap_or(""))
            );
        }
        let _ = writeln!(out, "文件 ({}):", self.files.len());
        for file in &self.files {
            let _ = writeln!(
                out,
                "  [{}] {} {} bytes {}",
                role_label(file.role),
                text_safe(&file.relative_path),
                file.size_bytes,
                file.sha256
            );
        }
        if !self.report_files.is_empty() {
            let _ = writeln!(out, "报告文件 ({}):", self.report_files.len());
            for path in &self.report_files {
                let _ = writeln!(out, "  - {}", text_safe(path));
            }
        }
        if !self.export_checks.is_empty() {
            let _ = writeln!(out, "导出文本校验 ({}):", self.export_checks.len());
            for check in &self.export_checks {
                let _ = writeln!(
                    out,
                    "  [{}] {} valid={} {} bytes {} :: {}",
                    format_label(check.format),
                    text_safe(&check.relative_path),
                    check.valid,
                    check.size_bytes,
                    check.sha256,
                    text_safe(&check.summary)
                );
                for detail in &check.details {
                    let _ = writeln!(out, "    - {}", text_safe(detail));
                }
            }
        }
        if !self.targets.is_empty() {
            let _ = writeln!(out, "分目标交付状态:");
            for target in &self.targets {
                write_target_text(&mut out, target);
            }
        }
        if let Some(reconnect) = &self.reconnect {
            let _ = writeln!(
                out,
                "自动重连校验: {} ({} 条)",
                if reconnect.all_reconnected {
                    "全部重连成功"
                } else {
                    "存在未重连条目"
                },
                reconnect.entries.len()
            );
        }
        if let Some(left) = &self.backup_leftover {
            let _ = writeln!(out, "旧交付备份残留: {}", text_safe(left));
        }
        if !self.warnings.is_empty() {
            let _ = writeln!(out, "警告 ({}):", self.warnings.len());
            for warning in &self.warnings {
                let _ = writeln!(out, "  - {}", text_safe(warning));
            }
        }
        if let Some(failure) = &self.failure {
            let _ = writeln!(
                out,
                "失败: [{}] retryable={} {}",
                failure.code,
                failure.retryable,
                text_safe(&failure.message)
            );
            if let Some(path) = &failure.relative_path {
                let _ = writeln!(out, "  相对路径: {}", text_safe(path));
            }
            if let Some(entry) = &failure.entry_id {
                let _ = writeln!(out, "  条目: {}", text_safe(entry));
            }
            if let Some(left) = &failure.staging_leftover {
                let _ = writeln!(out, "  暂存残留: {}", text_safe(left));
            }
            if let Some(left) = &failure.backup_leftover {
                let _ = writeln!(out, "  失败遗留旧交付备份: {}", text_safe(left));
            }
        }
        let _ = writeln!(out, "自动恢复步骤:");
        for step in &self.automatic_recovery {
            let _ = writeln!(out, "  - {}", text_safe(step));
        }
        let _ = writeln!(out, "手动恢复步骤:");
        for step in &self.manual_recovery {
            let _ = writeln!(out, "  - {}", text_safe(step));
        }
        if !self.notes.is_empty() {
            let _ = writeln!(out, "备注:");
            for note in &self.notes {
                let _ = writeln!(out, "  - {}", text_safe(note));
            }
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPackageCompatibilityReport {
    pub schema_version: u32,
    pub package_schema_version: u32,
    pub project_id: Uuid,
    pub project_name: String,
    pub revision_id: Uuid,
    pub revision_number: usize,
    pub manifest_sha256: String,
    pub reconnect: DeliveryPackageReconnectSummary,
    pub targets: Vec<DeliveryTargetStatus>,
    pub notes: Vec<String>,
}

impl DeliveryPackageCompatibilityReport {
    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "交付包兼容性与重连报告 (schema {} / package schema {})",
            self.schema_version, self.package_schema_version
        );
        let _ = writeln!(
            out,
            "项目: {} · {} · 版本: {} (#{})",
            self.project_id,
            text_safe(&self.project_name),
            self.revision_id,
            self.revision_number
        );
        let _ = writeln!(out, "清单 SHA-256: {}", self.manifest_sha256);
        let _ = writeln!(
            out,
            "自动重连: {} · {} 条",
            if self.reconnect.all_reconnected {
                "全部重连成功"
            } else {
                "存在未重连引用（未发布成功）"
            },
            self.reconnect.entries.len()
        );
        for entry in &self.reconnect.entries {
            let _ = writeln!(
                out,
                "  [{}] {} ({}) expected={} bytes/{} actual={} bytes/{}",
                reconnect_status_label(entry.status),
                text_safe(&entry.logical_name),
                text_safe(&entry.relative_path),
                entry.expected_size_bytes,
                entry.expected_sha256,
                entry
                    .actual_size_bytes
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                entry.actual_sha256.as_deref().unwrap_or("-")
            );
            if let Some(issue) = &entry.issue {
                let _ = writeln!(out, "    issue: {}", text_safe(issue));
            }
        }
        if !self.reconnect.manifest_errors.is_empty() {
            let _ = writeln!(out, "清单错误:");
            for error in &self.reconnect.manifest_errors {
                let _ = writeln!(out, "  - {}", text_safe(error));
            }
        }
        if !self.reconnect.unresolved_sources.is_empty() {
            let _ = writeln!(out, "收集阶段未解决素材:");
            for source in &self.reconnect.unresolved_sources {
                let _ = writeln!(
                    out,
                    "  - [{}] {}: {}",
                    text_safe(&source.id),
                    text_safe(&source.logical_name),
                    text_safe(&source.message)
                );
            }
        }
        let _ = writeln!(out, "分目标交付状态:");
        for target in &self.targets {
            write_target_text(&mut out, target);
        }
        if !self.notes.is_empty() {
            let _ = writeln!(out, "备注:");
            for note in &self.notes {
                let _ = writeln!(out, "  - {}", text_safe(note));
            }
        }
        out
    }
}

/// Successful publication result. `root` is a local handle and is not
/// serialized into any report.
#[derive(Clone, Debug)]
pub struct PublishedDeliveryPackage {
    pub root: PathBuf,
    pub manifest: DeliveryManifest,
    pub manifest_sha256: String,
    pub report: DeliveryPublishReport,
    pub replaced_existing: bool,
    pub warnings: Vec<String>,
}

impl PublishedDeliveryPackage {
    pub fn publish_report_json(&self) -> String {
        self.report.to_json_pretty()
    }

    pub fn publish_report_text(&self) -> String {
        self.report.to_text()
    }
}

/// Structured publish failure carrying the portable report (never contains
/// local absolute paths unless a caller-supplied hook message includes one).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryPublishError {
    pub report: DeliveryPublishReport,
}

impl DeliveryPublishError {
    pub fn failure(&self) -> &DeliveryPublishFailure {
        self.report
            .failure
            .as_ref()
            .expect("failed publish report always carries failure details")
    }

    pub fn kind(&self) -> DeliveryPublishFailureKind {
        self.failure().kind
    }

    pub fn code(&self) -> &str {
        &self.failure().code
    }

    pub fn retryable(&self) -> bool {
        self.failure().retryable
    }

    pub fn to_json_pretty(&self) -> String {
        self.report.to_json_pretty()
    }

    pub fn to_text(&self) -> String {
        self.report.to_text()
    }
}

impl fmt::Display for DeliveryPublishError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let failure = self.failure();
        write!(
            formatter,
            "交付包发布失败 [{}，retryable={}]：{}",
            failure.code, failure.retryable, failure.message
        )
    }
}

impl std::error::Error for DeliveryPublishError {}

// ---------------------------------------------------------------------------
// Public publish entry points
// ---------------------------------------------------------------------------

/// Publish with default options (no exports, never overwrite an existing target).
pub fn publish_delivery_package(
    plan: &DeliveryCollectionPlan,
    target: &Path,
) -> Result<PublishedDeliveryPackage, DeliveryPublishError> {
    publish_delivery_package_with(plan, target, DeliveryPackageOptions::default())
}

/// Publish a delivery package directory with explicit options and optional
/// fault-injection hook. The target is published only when every staged file
/// has been written, synced, read back, checksum-verified and reconnect-
/// verified.
pub fn publish_delivery_package_with(
    plan: &DeliveryCollectionPlan,
    target: &Path,
    options: DeliveryPackageOptions,
) -> Result<PublishedDeliveryPackage, DeliveryPublishError> {
    PublishState::new(plan, target, options).run()
}

/// Build a structured preflight failure before any staging directory exists.
/// Used by the fixed-version bundle constructor when the requested revision is
/// missing or collection fails before publication starts.
pub(crate) fn preflight_delivery_error(
    kind: DeliveryPublishFailureKind,
    message: impl Into<String>,
    project_id: Uuid,
    project_name: &str,
    revision_id: Uuid,
    revision_number: usize,
    manifest_schema_version: u32,
) -> DeliveryPublishError {
    let message = message.into();
    let (automatic_recovery, manual_recovery) = failure_recovery_steps(kind, None);
    let report = DeliveryPublishReport {
        schema_version: DELIVERY_PUBLISH_REPORT_SCHEMA_VERSION,
        package_schema_version: DELIVERY_PACKAGE_SCHEMA_VERSION,
        status: DeliveryPublishStatus::NotPublished,
        published: false,
        project_id,
        project_name: project_name.to_string(),
        revision_id,
        revision_number,
        manifest_schema_version,
        manifest_sha256: None,
        files: Vec::new(),
        report_files: Vec::new(),
        steps: Vec::new(),
        export_checks: Vec::new(),
        targets: Vec::new(),
        reconnect: None,
        failure: Some(DeliveryPublishFailure {
            kind,
            code: kind.code().to_string(),
            retryable: kind.is_retryable(),
            message,
            entry_id: None,
            relative_path: None,
            staging_leftover: None,
            backup_leftover: None,
            automatic_recovery: automatic_recovery.clone(),
            manual_recovery: manual_recovery.clone(),
        }),
        backup_leftover: None,
        warnings: Vec::new(),
        package_report_updated: false,
        package_report_stale: false,
        package_report_warning: None,
        automatic_recovery,
        manual_recovery,
        notes: report_notes(),
    };
    DeliveryPublishError { report }
}

// ---------------------------------------------------------------------------
// Export text validation (lightweight, dependency-free)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FcpxmlTextValidation {
    pub version: Option<String>,
    pub element_count: usize,
    pub has_resources: bool,
    pub has_library: bool,
    pub has_sequence: bool,
    pub has_spine: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SrtTextValidation {
    pub cue_count: usize,
}

// XML 1.0 (5th edition) NameStartChar / NameChar including Unicode names.
// This accepts colon anywhere as an XML 1.0 Name; XML Namespaces restrictions
// (for example rejecting a leading ':' in <:a/>) are intentionally not
// enforced by this lightweight validator.
fn is_xml_name_start_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3A
            | 0x41..=0x5A
            | 0x5F
            | 0x61..=0x7A
            | 0xC0..=0xD6
            | 0xD8..=0xF6
            | 0xF8..=0x2FF
            | 0x370..=0x37D
            | 0x37F..=0x1FFF
            | 0x200C..=0x200D
            | 0x2070..=0x218F
            | 0x2C00..=0x2FEF
            | 0x3001..=0xD7FF
            | 0xF900..=0xFDCF
            | 0xFDF0..=0xFFFD
            | 0x10000..=0xEFFFF
    )
}

fn is_xml_name_char(ch: char) -> bool {
    is_xml_name_start_char(ch)
        || matches!(
            ch as u32,
            0x2D | 0x2E | 0x30..=0x39 | 0xB7 | 0x300..=0x36F | 0x203F..=0x2040
        )
}

fn scan_xml_name(raw: &str, start: usize) -> Option<usize> {
    let mut chars = raw.get(start..)?.char_indices();
    let (_, first) = chars.next()?;
    if !is_xml_name_start_char(first) {
        return None;
    }
    let mut end = start + first.len_utf8();
    for (offset, ch) in chars {
        if !is_xml_name_char(ch) {
            break;
        }
        end = start + offset + ch.len_utf8();
    }
    Some(end)
}

fn is_xml_name(raw: &str) -> bool {
    !raw.is_empty() && scan_xml_name(raw, 0) == Some(raw.len())
}

fn find_bytes(haystack: &[u8], start: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || start >= haystack.len() || needle.len() > haystack.len() - start {
        return None;
    }
    haystack[start..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| start + offset)
}

fn is_valid_xml_char(codepoint: u32) -> bool {
    matches!(
        codepoint,
        0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF
    )
}

/// Validate the XML declaration content after `<?xml` (without `?>`), e.g.
/// ` version="1.0" encoding="UTF-8"`. Requires a supported version pseudo-
/// attribute first and accepts only encoding/standalone in order with valid
/// values and quoted values; rejects `<?xml?>` and malformed declarations.
fn validate_xml_declaration(rest: &str, errors: &mut Vec<String>) {
    if rest.is_empty() {
        errors.push("XML 声明缺少 version 伪属性".to_string());
        return;
    }
    if !rest
        .as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_whitespace())
    {
        errors.push("XML 声明 xml 后必须为空白".to_string());
        return;
    }
    let bytes = rest.as_bytes();
    let mut cursor = 0usize;
    let mut saw_version = false;
    let mut saw_encoding = false;
    let mut saw_standalone = false;
    loop {
        let before_ws = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        let had_ws = cursor > before_ws;
        if cursor >= bytes.len() {
            break;
        }
        if !had_ws {
            errors.push("XML 声明伪属性之间缺少空白".to_string());
            return;
        }
        let name_start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_alphabetic() {
            cursor += 1;
        }
        if cursor == name_start {
            errors.push("XML 声明包含非法内容".to_string());
            return;
        }
        let name = &rest[name_start..cursor];
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b'=' {
            errors.push(format!("XML 声明伪属性 {name} 缺少 ="));
            return;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || !matches!(bytes[cursor], b'"' | b'\'') {
            errors.push(format!("XML 声明伪属性 {name} 缺少引号"));
            return;
        }
        let quote = bytes[cursor];
        cursor += 1;
        let value_start = cursor;
        while cursor < bytes.len() && bytes[cursor] != quote {
            if matches!(bytes[cursor], b'<' | b'&') {
                errors.push(format!("XML 声明伪属性 {name} 值非法"));
                return;
            }
            cursor += 1;
        }
        if cursor >= bytes.len() {
            errors.push(format!("XML 声明伪属性 {name} 引号未闭合"));
            return;
        }
        let value = &rest[value_start..cursor];
        cursor += 1;
        match name {
            "version" => {
                if saw_version || saw_encoding || saw_standalone {
                    errors.push("XML 声明 version 必须唯一且位于最前".to_string());
                    return;
                }
                if value != "1.0" && value != "1.1" {
                    errors.push(format!("XML 声明 version 值非法：{value:?}"));
                    return;
                }
                saw_version = true;
            }
            "encoding" => {
                if !saw_version || saw_encoding || saw_standalone {
                    errors.push("XML 声明 encoding 必须位于 version 之后且唯一".to_string());
                    return;
                }
                let mut chars = value.chars();
                let valid = chars
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphabetic())
                    && chars.all(|ch| {
                        ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')
                    });
                if !valid {
                    errors.push(format!("XML 声明 encoding 值非法：{value:?}"));
                    return;
                }
                saw_encoding = true;
            }
            "standalone" => {
                if !saw_version || saw_standalone {
                    errors.push(
                        "XML 声明 standalone 必须位于 version/encoding 之后且唯一".to_string(),
                    );
                    return;
                }
                if value != "yes" && value != "no" {
                    errors.push(format!("XML 声明 standalone 值非法：{value:?}"));
                    return;
                }
                saw_standalone = true;
            }
            _ => {
                errors.push(format!("XML 声明包含未知伪属性 {name}"));
                return;
            }
        }
    }
    if !saw_version {
        errors.push("XML 声明缺少 version 伪属性".to_string());
    }
}

/// Validate XML character/entity references in text or attribute values:
/// only the five predefined named entities and valid decimal/hex numeric
/// character references are accepted; bare `&` and undefined entities fail.
fn validate_xml_references(
    raw: &str,
    base_offset: usize,
    context: &str,
    errors: &mut Vec<String>,
) {
    let bytes = raw.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'&' {
            index += 1;
            continue;
        }
        let amp_index = index;
        let mut cursor = index + 1;
        while cursor < bytes.len()
            && bytes[cursor] != b';'
            && !bytes[cursor].is_ascii_whitespace()
            && bytes[cursor] != b'<'
            && bytes[cursor] != b'&'
        {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b';' {
            errors.push(format!(
                "{context}包含裸 & 或未闭合的实体引用（字节偏移 {}）",
                base_offset + amp_index
            ));
            index += 1;
            continue;
        }
        let entity = &raw[index + 1..cursor];
        let valid = match entity {
            "amp" | "lt" | "gt" | "quot" | "apos" => true,
            _ if entity.starts_with("#x") => {
                let digits = &entity[2..];
                !digits.is_empty()
                    && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && u32::from_str_radix(digits, 16)
                        .ok()
                        .is_some_and(is_valid_xml_char)
            }
            _ if entity.starts_with('#') => {
                let digits = &entity[1..];
                !digits.is_empty()
                    && digits.bytes().all(|byte| byte.is_ascii_digit())
                    && digits.parse::<u32>().ok().is_some_and(is_valid_xml_char)
            }
            _ => false,
        };
        if !valid {
            errors.push(format!(
                "{context}包含非法或未定义实体/字符引用 &{entity};（字节偏移 {}）",
                base_offset + amp_index
            ));
        }
        index = cursor + 1;
    }
}

/// XML well-formedness check for FCPXML handoff text: tag stack and closing
/// names, quoted/duplicate-free attributes with required inter-attribute
/// whitespace, Unicode XML 1.0 names (Namespaces rules are not enforced),
/// character/entity references (predefined entities + valid numeric character
/// references), comments (no `--` or trailing `-`), CDATA, processing
/// instructions, a structured XML declaration, forbidden `]]>` in text, and
/// at most one simple `<!DOCTYPE fcpxml>` before the root (no external
/// identifiers or internal DTD subset). It also requires root `<fcpxml>` with
/// a non-empty `version`. This is deliberately *not* Apple DTD or xmllint
/// validation and never claims a real Final Cut Pro import succeeded.
pub fn validate_fcpxml_export_text(text: &str) -> Result<FcpxmlTextValidation, Vec<String>> {
    let raw = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut errors = Vec::new();
    for (offset, ch) in raw.char_indices() {
        if !is_valid_xml_char(ch as u32) {
            errors.push(format!(
                "XML 包含非法字符 U+{:04X}（偏移 {offset}）",
                ch as u32
            ));
            break;
        }
    }
    let bytes = raw.as_bytes();
    let mut index = 0usize;
    let mut stack: Vec<String> = Vec::new();
    let mut roots = 0usize;
    let mut root_name: Option<String> = None;
    let mut root_version: Option<String> = None;
    let mut element_count = 0usize;
    let mut seen_doctype = false;
    let mut seen: BTreeSet<String> = BTreeSet::new();

    while index < bytes.len() && errors.is_empty() {
        if bytes[index] != b'<' {
            let start = index;
            while index < bytes.len() && bytes[index] != b'<' {
                index += 1;
            }
            let segment = &raw[start..index];
            if stack.is_empty() {
                if !segment.trim().is_empty() {
                    errors.push("根元素外存在非空白文本".to_string());
                    break;
                }
            } else {
                if let Some(pos) = segment.find("]]>") {
                    errors.push(format!("XML 文本不允许包含 ]]>（字节偏移 {}）", start + pos));
                    break;
                }
                validate_xml_references(segment, start, "XML 文本", &mut errors);
                if !errors.is_empty() {
                    break;
                }
            }
            continue;
        }
        // Processing instruction
        if raw[index..].starts_with("<?") {
            match find_bytes(bytes, index + 2, b"?>") {
                Some(end) => {
                    let content = &raw[index + 2..end];
                    let target_end = content
                        .char_indices()
                        .find(|(_, ch)| ch.is_ascii_whitespace())
                        .map(|(offset, _)| offset)
                        .unwrap_or(content.len());
                    let target = &content[..target_end];
                    if !is_xml_name(target) {
                        errors.push("处理指令缺少合法目标名".to_string());
                        break;
                    }
                    if target.eq_ignore_ascii_case("xml") {
                        if index != 0 || target != "xml" {
                            errors.push(
                                "XML 声明只能位于文档开头且必须为小写 <?xml".to_string(),
                            );
                            break;
                        }
                        validate_xml_declaration(&content[target_end..], &mut errors);
                        if !errors.is_empty() {
                            break;
                        }
                    }
                    index = end + 2;
                }
                None => {
                    errors.push("处理指令 <? 未闭合".to_string());
                    break;
                }
            }
            continue;
        }
        // Comment
        if raw[index..].starts_with("<!--") {
            match find_bytes(bytes, index + 4, b"-->") {
                Some(end) => {
                    let content = &raw[index + 4..end];
                    if content.contains("--") {
                        errors.push("XML 注释中不允许出现 --".to_string());
                        break;
                    }
                    if content.ends_with('-') {
                        errors.push("XML 注释内容不能以 - 结尾".to_string());
                        break;
                    }
                    index = end + 3;
                }
                None => {
                    errors.push("XML 注释未闭合".to_string());
                    break;
                }
            }
            continue;
        }
        // CDATA
        if raw[index..].starts_with("<![CDATA[") {
            if stack.is_empty() {
                errors.push("CDATA 不能出现在根元素之外".to_string());
                break;
            }
            match find_bytes(bytes, index + 9, b"]]>") {
                Some(end) => index = end + 3,
                None => {
                    errors.push("CDATA 未闭合".to_string());
                    break;
                }
            }
            continue;
        }
        // Declarations: DOCTYPE/ENTITY and other <!...>
        if raw[index..].starts_with("<!") {
            let start = index;
            let mut cursor = index + 2;
            let mut quote: Option<u8> = None;
            let mut bracket_depth = 0usize;
            let mut closed = false;
            while cursor < bytes.len() {
                let byte = bytes[cursor];
                if let Some(active) = quote {
                    if byte == active {
                        quote = None;
                    }
                } else {
                    match byte {
                        b'"' | b'\'' => quote = Some(byte),
                        b'[' => bracket_depth += 1,
                        b']' => bracket_depth = bracket_depth.saturating_sub(1),
                        b'>' if bracket_depth == 0 => {
                            cursor += 1;
                            closed = true;
                            break;
                        }
                        _ => {}
                    }
                }
                cursor += 1;
            }
            if !closed {
                errors.push("XML 声明未闭合".to_string());
                break;
            }
            let declaration = &raw[start..cursor];
            if !stack.is_empty() || roots > 0 {
                errors.push("DOCTYPE/声明只能出现在根元素之前".to_string());
                break;
            }
            if !declaration.starts_with("<!DOCTYPE") {
                errors.push(
                    "拒绝不支持的 DTD/XML 声明（只允许简单 <!DOCTYPE fcpxml>，不接受内部子集）"
                        .to_string(),
                );
                break;
            }
            if seen_doctype {
                errors.push("XML 只允许一个 DOCTYPE 声明".to_string());
                break;
            }
            let body = &declaration["<!DOCTYPE".len()..declaration.len() - 1];
            if !body.as_bytes().first().is_some_and(|byte| byte.is_ascii_whitespace())
                || body.trim() != "fcpxml"
                || body.contains('[')
                || body.contains('"')
                || body.contains('\'')
            {
                errors.push(
                    "只允许简单 <!DOCTYPE fcpxml>，拒绝外部标识或内部 DTD 子集/ENTITY"
                        .to_string(),
                );
                break;
            }
            seen_doctype = true;
            index = cursor;
            continue;
        }
        // Closing tag
        if raw[index..].starts_with("</") {
            let mut cursor = index + 2;
            let Some(name_end) = scan_xml_name(raw, cursor) else {
                errors.push("结束标签缺少合法名称".to_string());
                break;
            };
            let name = raw[cursor..name_end].to_string();
            cursor = name_end;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor >= bytes.len() || bytes[cursor] != b'>' {
                errors.push(format!("结束标签 </{name}> 未正确闭合"));
                break;
            }
            cursor += 1;
            match stack.pop() {
                Some(open) if open == name => {}
                Some(open) => {
                    errors.push(format!("结束标签不匹配：期望 </{open}>，实际 </{name}>"));
                    break;
                }
                None => {
                    errors.push(format!("多余的结束标签 </{name}>"));
                    break;
                }
            }
            index = cursor;
            continue;
        }
        // Start tag
        let tag_name_start = index + 1;
        let Some(name_end) = scan_xml_name(raw, tag_name_start) else {
            errors.push(format!("无效标签起始（字节偏移 {}）", index));
            break;
        };
        let name = raw[tag_name_start..name_end].to_string();
        let mut cursor = name_end;
        let is_root_start = stack.is_empty();
        let mut attrs: BTreeSet<String> = BTreeSet::new();
        let mut version_attr: Option<String> = None;
        let mut self_closing = false;
        loop {
            let before_ws = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            let had_ws = cursor > before_ws;
            if cursor >= bytes.len() {
                errors.push(format!("开始标签 <{name}> 未闭合"));
                break;
            }
            if bytes[cursor] == b'>' {
                cursor += 1;
                break;
            }
            if bytes[cursor] == b'/' {
                if cursor + 1 < bytes.len() && bytes[cursor + 1] == b'>' {
                    self_closing = true;
                    cursor += 2;
                    break;
                }
                errors.push(format!("开始标签 <{name}> 存在非法 /"));
                break;
            }
            if !had_ws {
                errors.push(format!(
                    "开始标签 <{name}> 的属性之间或标签名后缺少空白"
                ));
                break;
            }
            let attr_start = cursor;
            let Some(attr_end) = scan_xml_name(raw, attr_start) else {
                errors.push(format!("开始标签 <{name}> 存在非法属性名"));
                break;
            };
            let attr_name = raw[attr_start..attr_end].to_string();
            cursor = attr_end;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor >= bytes.len() || bytes[cursor] != b'=' {
                errors.push(format!("属性 {attr_name} 缺少 ="));
                break;
            }
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor >= bytes.len() || !matches!(bytes[cursor], b'"' | b'\'') {
                errors.push(format!("属性 {attr_name} 缺少引号"));
                break;
            }
            let quote = bytes[cursor];
            cursor += 1;
            let value_start = cursor;
            while cursor < bytes.len() && bytes[cursor] != quote {
                cursor += 1;
            }
            if cursor >= bytes.len() {
                errors.push(format!("属性 {attr_name} 引号未闭合"));
                break;
            }
            let value = &raw[value_start..cursor];
            if value.contains('<') {
                errors.push(format!("属性 {attr_name} 的值包含未转义 <"));
                break;
            }
            validate_xml_references(
                value,
                value_start,
                &format!("属性 {attr_name} 的值"),
                &mut errors,
            );
            if !errors.is_empty() {
                break;
            }
            cursor += 1;
            if !attrs.insert(attr_name.clone()) {
                errors.push(format!("标签 <{name}> 存在重复属性 {attr_name}"));
                break;
            }
            if attr_name == "version" {
                version_attr = Some(value.to_string());
            }
        }
        if !errors.is_empty() {
            break;
        }
        element_count += 1;
        seen.insert(name.clone());
        if is_root_start {
            roots += 1;
            if roots > 1 {
                errors.push("XML 只能有一个根元素".to_string());
                break;
            }
            root_name = Some(name.clone());
            root_version = version_attr.or_else(|| Some(String::new()));
        }
        if !self_closing {
            stack.push(name);
        }
        index = cursor;
    }

    if errors.is_empty() && !stack.is_empty() {
        if let Some(open) = stack.last() {
            errors.push(format!("标签未闭合：<{open}>"));
        }
    }
    if errors.is_empty() && roots != 1 {
        errors.push("XML 必须恰好包含一个根元素".to_string());
    }
    if errors.is_empty() {
        match root_name.as_deref() {
            Some("fcpxml") => {}
            Some(name) => errors.push(format!("根元素必须是 <fcpxml>，实际为 <{name}>")),
            None => errors.push("缺少根元素 <fcpxml>".to_string()),
        }
        if errors.is_empty()
            && root_version.as_deref().map(str::trim).unwrap_or("").is_empty()
        {
            errors.push("<fcpxml> 缺少非空 version 属性".to_string());
        }
    }

    if errors.is_empty() {
        Ok(FcpxmlTextValidation {
            version: root_version,
            element_count,
            has_resources: seen.contains("resources"),
            has_library: seen.contains("library"),
            has_sequence: seen.contains("sequence"),
            has_spine: seen.contains("spine"),
        })
    } else {
        errors.sort();
        errors.dedup();
        Err(errors)
    }
}

fn parse_srt_timestamp(raw: &str) -> Result<u64, String> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 3 {
        return Err(format!("SRT 时间码格式无效：{raw:?}（需 HH:MM:SS,mmm）"));
    }
    let hours = parts[0];
    let minutes = parts[1];
    let seconds_part = parts[2];
    if hours.len() < 2 || !hours.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("SRT 小时字段无效：{raw:?}"));
    }
    if minutes.len() != 2 || !minutes.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("SRT 分钟字段无效：{raw:?}"));
    }
    let Some((seconds, millis)) = seconds_part.split_once(',') else {
        return Err(format!("SRT 时间码缺少毫秒逗号：{raw:?}"));
    };
    if seconds.len() != 2
        || !seconds.bytes().all(|byte| byte.is_ascii_digit())
        || millis.len() != 3
        || !millis.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(format!("SRT 秒/毫秒字段无效：{raw:?}"));
    }
    let hour_value: u64 = hours
        .parse()
        .map_err(|_| format!("SRT 小时数值无效：{raw:?}"))?;
    let minute_value: u64 = minutes
        .parse()
        .map_err(|_| format!("SRT 分钟数值无效：{raw:?}"))?;
    let second_value: u64 = seconds
        .parse()
        .map_err(|_| format!("SRT 秒数值无效：{raw:?}"))?;
    let millis_value: u64 = millis
        .parse()
        .map_err(|_| format!("SRT 毫秒数值无效：{raw:?}"))?;
    if minute_value >= 60 || second_value >= 60 {
        return Err(format!("SRT 时间码分/秒超出范围：{raw:?}"));
    }
    hour_value
        .checked_mul(3_600_000)
        .and_then(|value| value.checked_add(minute_value * 60_000))
        .and_then(|value| value.checked_add(second_value * 1_000))
        .and_then(|value| value.checked_add(millis_value))
        .ok_or_else(|| format!("SRT 时间码溢出：{raw:?}"))
}

/// Validate SRT timecode syntax. An empty SRT (no captions) is valid with 0
/// cues; non-empty text must contain sequential blocks with numeric index and
/// `HH:MM:SS,mmm --> HH:MM:SS,mmm` where end > start.
pub fn validate_srt_export_text(text: &str) -> Result<SrtTextValidation, Vec<String>> {
    let raw = text.strip_prefix('\u{feff}').unwrap_or(text);
    if raw.trim().is_empty() {
        return Ok(SrtTextValidation { cue_count: 0 });
    }
    let lines: Vec<&str> = raw
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let mut errors = Vec::new();
    let mut index = 0usize;
    let mut cues = 0usize;
    let mut previous_number = 0u64;
    while index < lines.len() {
        while index < lines.len() && lines[index].trim().is_empty() {
            index += 1;
        }
        if index >= lines.len() {
            break;
        }
        let number_line = lines[index].trim();
        index += 1;
        match number_line.parse::<u64>() {
            Ok(number) if number > 0 && (cues == 0 || number > previous_number) => {
                previous_number = number;
            }
            Ok(_) => errors.push(format!(
                "SRT cue 序号必须为正且递增：{number_line:?}"
            )),
            Err(_) => errors.push(format!("SRT cue 缺少有效数字序号：{number_line:?}")),
        }
        if index >= lines.len() {
            errors.push("SRT cue 缺少时间码行".to_string());
            break;
        }
        let time_line = lines[index].trim();
        index += 1;
        let Some((left, right)) = time_line.split_once("-->") else {
            errors.push(format!("SRT cue 时间码缺少 -->：{time_line:?}"));
            while index < lines.len() && !lines[index].trim().is_empty() {
                index += 1;
            }
            cues += 1;
            if errors.len() > 8 {
                break;
            }
            continue;
        };
        let start = parse_srt_timestamp(left.trim());
        let right_end = right.trim().split_whitespace().next().unwrap_or("");
        let end = parse_srt_timestamp(right_end);
        match (start, end) {
            (Ok(start_ms), Ok(end_ms)) if end_ms > start_ms => {}
            (Ok(_), Ok(_)) => {
                errors.push(format!("SRT cue 结束时间必须晚于开始时间：{time_line:?}"));
            }
            (Err(error), _) | (_, Err(error)) => errors.push(error),
        }
        while index < lines.len() && !lines[index].trim().is_empty() {
            index += 1;
        }
        cues += 1;
        if errors.len() > 8 {
            break;
        }
    }
    if errors.is_empty() {
        Ok(SrtTextValidation { cue_count: cues })
    } else {
        errors.sort();
        errors.dedup();
        Err(errors)
    }
}

// ---------------------------------------------------------------------------
// Internal publish state
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct RunFailure {
    kind: DeliveryPublishFailureKind,
    message: String,
    entry_id: Option<String>,
    relative_path: Option<String>,
}

impl RunFailure {
    fn new(kind: DeliveryPublishFailureKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into(), entry_id: None, relative_path: None }
    }

    fn with_entry(mut self, entry: &DeliveryEntry) -> Self {
        if self.entry_id.is_none() {
            self.entry_id = Some(entry.id.clone());
        }
        if self.relative_path.is_none() {
            self.relative_path = Some(entry.relative_path.clone());
        }
        self
    }

    fn with_relative(mut self, relative_path: &str) -> Self {
        if self.relative_path.is_none() {
            self.relative_path = Some(relative_path.to_string());
        }
        self
    }
}

#[derive(Clone, Debug)]
struct PendingExport {
    relative_path: &'static str,
    format: DeliveryExportFormat,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetState {
    Absent,
    ExistingDir,
}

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

    fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "staging".to_string())
    }

    fn cleanup(mut self) -> io::Result<()> {
        self.armed = false;
        remove_owned_staging_dir(&self.path)
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = remove_owned_staging_dir(&self.path);
        }
    }
}

/// RAII guard for the old package moved aside during explicit replacement.
/// Armed after `target -> backup` succeeds and disarmed only once the new
/// package has been published (or after an explicit rollback/leftover report).
/// On panic unwind (for example an `AfterBackupMove` hook panic) Drop best-
/// effort renames the backup back to the target path while the target is
/// absent, so the old delivery is restored; if the target is occupied or the
/// rename fails the backup is preserved untouched for manual recovery.
struct BackupGuard {
    backup: PathBuf,
    target: PathBuf,
    parent: PathBuf,
    armed: bool,
}

impl BackupGuard {
    fn new(backup: PathBuf, target: PathBuf, parent: PathBuf) -> Self {
        Self { backup, target, parent, armed: true }
    }

    fn path(&self) -> &Path {
        &self.backup
    }

    fn file_name(&self) -> String {
        self.backup
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "backup".to_string())
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn rollback(&mut self) -> io::Result<()> {
        if fs::symlink_metadata(&self.target).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "目标路径已被占用，无法自动回滚旧交付备份",
            ));
        }
        fs::rename(&self.backup, &self.target)?;
        sync_parent_directory(&self.parent);
        self.armed = false;
        Ok(())
    }
}

impl Drop for BackupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Never overwrite a published/occupied target on unwind; only restore
        // when the target path is still absent. If this best-effort rename
        // fails, the hidden backup remains intact for manual recovery.
        if fs::symlink_metadata(&self.target).is_err()
            && fs::rename(&self.backup, &self.target).is_ok()
        {
            sync_parent_directory(&self.parent);
        }
    }
}

fn remove_owned_staging_dir(path: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "暂存路径不是普通目录，拒绝清理",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != current_euid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "暂存目录属主不是当前用户，拒绝清理",
            ));
        }
    }
    fs::remove_dir_all(path)
}

fn preflight_removable_dir(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "旧交付备份路径不是普通目录",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != current_euid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "旧交付备份目录属主不是当前用户，拒绝清理",
            ));
        }
        // Require owner read/write/execute on every directory before deleting
        // anything: a partially deleted backup is worse than a preserved one.
        if metadata.mode() & 0o700 != 0o700 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "旧交付备份目录不可写，保留完整备份",
            ));
        }
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let child = entry.path();
        let child_metadata = fs::symlink_metadata(&child)?;
        if child_metadata.file_type().is_dir() && !child_metadata.file_type().is_symlink() {
            preflight_removable_dir(&child)?;
        }
    }
    Ok(())
}

fn remove_old_backup_dir(path: &Path) -> io::Result<()> {
    // Preflight the whole tree before unlinking anything so a permission
    // failure leaves the old delivery backup complete and restorable.
    preflight_removable_dir(path)?;
    fs::remove_dir_all(path)
}

struct ReportTempGuard {
    path: PathBuf,
    armed: bool,
}

impl ReportTempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ReportTempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn report_io_code(error: &io::Error) -> &'static str {
    if is_disk_full(error) {
        "disk_full"
    } else if error.kind() == io::ErrorKind::PermissionDenied {
        "permission_denied"
    } else if error.kind() == io::ErrorKind::NotFound {
        "not_found"
    } else if error.kind() == io::ErrorKind::AlreadyExists {
        "temp_conflict"
    } else {
        "report_write_failed"
    }
}

/// Atomically rewrite one already-published report file in its own directory.
/// On Unix a sibling temp file + fsync + rename replaces the destination even
/// when that file is read-only (0444), as long as the containing directory is
/// writable. Non-Unix falls back to `ArtifactPublisher` (static, not run on
/// Windows here) and failures propagate so the caller can mark the package
/// report stale instead of silently claiming consistency.
fn rewrite_report_file(
    destination: &Path,
    content: &[u8],
    file_mode: u32,
) -> Result<(), &'static str> {
    let parent = destination.parent().ok_or("report_parent_missing")?;
    let parent_metadata = fs::symlink_metadata(parent).map_err(|error| report_io_code(&error))?;
    if parent_metadata.file_type().is_symlink() || !parent_metadata.file_type().is_dir() {
        return Err("report_parent_unsafe");
    }
    match fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return Err("report_target_unsafe");
            }
        }
        Err(error) => return Err(report_io_code(&error)),
    }

    #[cfg(unix)]
    {
        let mut candidate = None;
        let mut file = None;
        for _ in 0..16 {
            let path = parent.join(format!(
                ".report-update-{}.tmp",
                Uuid::new_v4().simple()
            ));
            match open_new_write_mode(&path, 0o600) {
                Ok(opened) => {
                    candidate = Some(path);
                    file = Some(opened);
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(report_io_code(&error)),
            }
        }
        let Some(temp_path) = candidate else {
            return Err("temp_conflict");
        };
        let mut file = file.expect("temp file opened with candidate");
        let mut guard = ReportTempGuard::new(temp_path.clone());
        file.write_all(content).map_err(|error| report_io_code(&error))?;
        file.flush().map_err(|error| report_io_code(&error))?;
        file.sync_all().map_err(|error| report_io_code(&error))?;
        drop(file);
        set_mode(&temp_path, file_mode).map_err(|error| report_io_code(&error))?;
        fs::rename(&temp_path, destination).map_err(|error| {
            if is_disk_full(&error) {
                "disk_full"
            } else if error.kind() == io::ErrorKind::PermissionDenied {
                "permission_denied"
            } else {
                "report_rename_failed"
            }
        })?;
        sync_parent_directory(parent);
        guard.disarm();
        Ok(())
    }

    #[cfg(not(unix))]
    {
        use crate::session::publish::{ArtifactPublisher, PublishOptions};
        let options = PublishOptions::new()
            .with_overwrite(true)
            .with_stage_label("delivery_report")
            .with_file_mode(file_mode);
        ArtifactPublisher::publish_bytes_with(destination, content, options)
            .map(|_| ())
            .map_err(|error| error.code())
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn is_disk_full(error: &io::Error) -> bool {
    if matches!(error.raw_os_error(), Some(28 | 112)) {
        return true;
    }
    matches!(error.kind(), io::ErrorKind::StorageFull)
}

fn io_failure(
    error: io::Error,
    operation: &str,
    relative_path: Option<&str>,
    permission_as_busy: bool,
) -> RunFailure {
    let kind = if is_disk_full(&error) {
        DeliveryPublishFailureKind::DiskFull
    } else if error.kind() == io::ErrorKind::PermissionDenied {
        if permission_as_busy {
            DeliveryPublishFailureKind::TargetBusy
        } else {
            DeliveryPublishFailureKind::PermissionDenied
        }
    } else if error.kind() == io::ErrorKind::Interrupted {
        DeliveryPublishFailureKind::CopyInterrupted
    } else if matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) || error.raw_os_error() == Some(30)
    {
        DeliveryPublishFailureKind::TargetBusy
    } else {
        // Generic filesystem NotFound/other errors are I/O failures; source-
        // specific NotFound paths map to SourceMissing at their call sites.
        DeliveryPublishFailureKind::IoError
    };
    let suffix = relative_path
        .map(|path| format!("（{path}）"))
        .unwrap_or_default();
    let mut failure = RunFailure::new(kind, format!("{operation}失败{suffix}：{error}"));
    if let Some(path) = relative_path {
        failure.relative_path = Some(path.to_string());
    }
    failure
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn sync_parent_directory(parent: &Path) {
    if let Ok(handle) = File::open(parent) {
        let _ = handle.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent_directory(_parent: &Path) {}

fn open_read_nofollow(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(all(unix, any(target_os = "macos", target_os = "linux")))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(O_NOFOLLOW);
    }
    options.open(path)
}

fn open_new_write_mode(path: &Path, mode: u32) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    options.open(path)
}

fn staging_relative_path(staging: &Path, relative_path: &str) -> PathBuf {
    let mut path = staging.to_path_buf();
    for component in relative_path.split('/') {
        path.push(component);
    }
    path
}

fn is_reserved_package_path(relative_path: &str) -> bool {
    relative_path == DELIVERY_MANIFEST_FILENAME
        || relative_path == DELIVERY_COMPATIBILITY_DIR
        || relative_path.starts_with("compatibility/")
        || relative_path == DELIVERY_EXPORTS_DIR
        || relative_path.starts_with("exports/")
}

fn validate_target_shape(target: &Path) -> Result<PathBuf, RunFailure> {
    if target.as_os_str().is_empty() {
        return Err(RunFailure::new(
            DeliveryPublishFailureKind::InvalidTarget,
            "目标路径为空",
        ));
    }
    if target.file_name().is_none()
        || !matches!(target.components().next_back(), Some(Component::Normal(_)))
    {
        return Err(RunFailure::new(
            DeliveryPublishFailureKind::InvalidTarget,
            "目标路径最后一部分必须是普通目录名",
        ));
    }
    let parent = match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let metadata = match fs::symlink_metadata(&parent) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::ParentMissing,
                "目标父目录不存在",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::TargetBusy,
                format!("目标父目录不可读：{error}"),
            ));
        }
        Err(error) => {
            return Err(io_failure(
                error,
                "检查目标父目录",
                None,
                true,
            ));
        }
    };
    if metadata.file_type().is_symlink() {
        return Err(RunFailure::new(
            DeliveryPublishFailureKind::TargetUnsafe,
            "目标父目录是符号链接，拒绝跟随或发布",
        ));
    }
    if !metadata.is_dir() {
        return Err(RunFailure::new(
            DeliveryPublishFailureKind::ParentNotDirectory,
            "目标父路径不是目录",
        ));
    }
    Ok(parent)
}

fn inspect_target(target: &Path) -> Result<(PathBuf, TargetState), RunFailure> {
    let parent = validate_target_shape(target)?;
    match fs::symlink_metadata(target) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((parent, TargetState::Absent)),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Err(RunFailure::new(
            DeliveryPublishFailureKind::TargetBusy,
            format!("无法检查目标路径：{error}"),
        )),
        Err(error) => Err(io_failure(error, "检查目标路径", None, true)),
        Ok(metadata) => {
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                Err(RunFailure::new(
                    DeliveryPublishFailureKind::TargetBusy,
                    "目标路径是符号链接，拒绝跟随或替换",
                ))
            } else if file_type.is_dir() {
                Ok((parent, TargetState::ExistingDir))
            } else {
                Err(RunFailure::new(
                    DeliveryPublishFailureKind::TargetBusy,
                    "目标路径已被文件或其他对象占用",
                ))
            }
        }
    }
}

fn normalize_string_list(list: &mut Vec<String>) {
    list.sort();
    list.dedup();
}

fn report_notes() -> Vec<String> {
    vec![
        "本报告与 manifest.json 仅包含相对路径，不写入本机绝对路径；可选 FCPXML/SRT 导出文件内容可能保留调用方或 render 生成的本地 file:// URI（文件内容例外）。".to_string(),
        "自动重连校验只证明包内文件与清单大小/SHA-256 一致，不代表 Final Cut Pro、Premiere Pro、剪映专业版或 CapCut 已实际导入或重开。".to_string(),
        "当前仓库只提供 FCPXML/SRT 文件层；Premiere 原生 .prproj/XMEML 与剪映/CapCut 草稿未实现、未伪造。".to_string(),
        "Windows 权限与 rename/替换分支仅按标准库静态实现，本轮未在 Windows 实跑；非 Unix 平台忽略 Unix 权限位。".to_string(),
    ]
}

fn success_recovery_steps() -> (Vec<String>, Vec<String>) {
    let mut automatic = vec![
        "发布前已在暂存目录完成全部文件大小/SHA-256 读回校验与 reconnect 自动重连验证。".to_string(),
        "校验通过后才原子 rename 发布；默认拒绝覆盖已有交付，显式 replace_existing 才执行备份交换与失败回滚。".to_string(),
        "任何失败或取消都由暂存 Drop guard 清理本次暂存目录，不发布半成品。".to_string(),
    ];
    let mut manual = vec![
        "搬移交付包后运行 reconnect_delivery_manifest 或参考 compatibility/reconnect-report.* 处理缺失、大小/哈希变化素材。".to_string(),
        "按 compatibility/reconnect-report.* 的分目标状态手动导入/重连；真实 Final Cut Pro/Premiere Pro/剪映/CapCut 重开未验证。".to_string(),
    ];
    normalize_string_list(&mut automatic);
    normalize_string_list(&mut manual);
    (automatic, manual)
}

fn failure_recovery_steps(
    kind: DeliveryPublishFailureKind,
    backup_leftover: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    let mut automatic = vec![
        "已清理或未创建本次暂存目录，未发布半成品，已有旧交付保持原样（若存在）。".to_string(),
        "旧交付目录本身未被删除或改写，可继续通过 reconnect_delivery_manifest 使用。".to_string(),
    ];
    let mut manual: Vec<String> = match kind {
        DeliveryPublishFailureKind::SourceMissing => vec![
            "恢复缺失的源文件并确认大小与清单 SHA-256 一致后重试；禁止用同名但内容不同的文件替代。".to_string(),
            "如旧交付存在，可继续使用并重新运行重连校验。".to_string(),
        ],
        DeliveryPublishFailureKind::SourceNotRegular => vec![
            "将源路径恢复为普通文件（拒绝跟随符号链接、目录或特殊文件）后重试。".to_string(),
        ],
        DeliveryPublishFailureKind::SourceChanged => vec![
            "核对源文件大小与 SHA-256 与清单一致；内容变化时重新收集并生成新的交付清单后再发布。".to_string(),
        ],
        DeliveryPublishFailureKind::SourceIo => vec![
            "检查源文件读取权限、占用或损坏情况后重试。".to_string(),
        ],
        DeliveryPublishFailureKind::OutputConflict => vec![
            "选择新的目标目录重新发布。".to_string(),
            "如确需替换旧交付，显式启用 replace_existing=true（备份交换，失败自动回滚）并确认旧交付备份。".to_string(),
            "旧交付保持完整，可继续 reconnect_delivery_manifest 验证或使用。".to_string(),
        ],
        DeliveryPublishFailureKind::DiskFull => vec![
            "释放目标卷磁盘空间后重试同一目标；本次未发布任何半成品，旧交付不变。".to_string(),
        ],
        DeliveryPublishFailureKind::TargetBusy => vec![
            "解除目标或父目录占用、只读属性，或移除占用目标路径的文件/符号链接后重试。".to_string(),
            "禁止强制关闭第三方应用或删除旧交付。".to_string(),
        ],
        DeliveryPublishFailureKind::TargetUnsafe => vec![
            "目标路径或父目录为符号链接/不安全对象，请改用普通真实目录后重试。".to_string(),
        ],
        DeliveryPublishFailureKind::ParentMissing => vec![
            "创建目标父目录后重试；禁止替换旧交付。".to_string(),
        ],
        DeliveryPublishFailureKind::ParentNotDirectory => vec![
            "将目标父路径改为真实目录后重试。".to_string(),
        ],
        DeliveryPublishFailureKind::CopyInterrupted => vec![
            "重新运行发布；如源文件持续中断，检查源文件可读性与磁盘状态。".to_string(),
        ],
        DeliveryPublishFailureKind::VerificationFailed => vec![
            "重新运行发布以重新暂存校验；若重复失败，检查源文件与磁盘状态。".to_string(),
        ],
        DeliveryPublishFailureKind::PermissionDenied => vec![
            "修正目标父目录与暂存目录读写权限后重试；旧交付保持不变。".to_string(),
        ],
        DeliveryPublishFailureKind::InvalidManifest => vec![
            "修正交付清单/项目引用（schema、重复条目、非法相对路径、保留路径冲突、悬空引用）后重新收集并重试。".to_string(),
        ],
        DeliveryPublishFailureKind::InvalidExport => vec![
            "修正 FCPXML/SRT 导出文本后重试（FCPXML 需 XML 良构且根元素为 fcpxml；SRT 需有效时间码）。".to_string(),
        ],
        DeliveryPublishFailureKind::InvalidTarget => vec![
            "提供合法的目标目录路径（父目录存在，最后一段为目录名）后重试。".to_string(),
        ],
        DeliveryPublishFailureKind::InvalidOptions => vec![
            "修正发布选项（权限位仅允许 0o777、request_id 非空无控制字符且无首尾空白）后重试。".to_string(),
        ],
        DeliveryPublishFailureKind::IoError => vec![
            "检查文件系统状态与路径后重试；旧交付未改动。".to_string(),
        ],
        DeliveryPublishFailureKind::RevisionNotFound => vec![
            "确认要导出的固定版本 ID 属于该项目后重试；不跟随 current 自动换版。".to_string(),
        ],
    };
    if let Some(backup) = backup_leftover {
        manual.push(format!(
            "旧交付备份未能自动回滚，仍保存在目标父目录的隐藏备份目录 {backup}；确认后手动重命名回目标。"
        ));
    }
    normalize_string_list(&mut automatic);
    normalize_string_list(&mut manual);
    (automatic, manual)
}

pub(crate) fn summarize_reconnect(report: &crate::export::delivery::DeliveryReconnectReport) -> DeliveryPackageReconnectSummary {
    let mut entries: Vec<DeliveryPackageReconnectEntry> = report
        .entries
        .iter()
        .map(|entry| DeliveryPackageReconnectEntry {
            entry_id: entry.entry_id.clone(),
            kind: entry.kind,
            logical_name: entry.logical_name.clone(),
            relative_path: entry.relative_path.clone(),
            expected_size_bytes: entry.expected_size_bytes,
            actual_size_bytes: entry.actual_size_bytes,
            expected_sha256: entry.expected_sha256.clone(),
            actual_sha256: entry.actual_sha256.clone(),
            status: entry.status,
            issue: entry.issue.clone(),
        })
        .collect();
    entries.sort_by(|left, right| {
        left.relative_path
            .cmp(&right.relative_path)
            .then_with(|| left.entry_id.cmp(&right.entry_id))
    });
    let mut manifest_errors = report.manifest_errors.clone();
    normalize_string_list(&mut manifest_errors);
    let mut automatic_reconnect = report.automatic_reconnect.clone();
    normalize_string_list(&mut automatic_reconnect);
    let mut manual_reconnect: Vec<String> = report
        .manual_reconnect
        .iter()
        .map(|item| item.entry_id.clone())
        .collect();
    normalize_string_list(&mut manual_reconnect);
    let mut unsupported: Vec<String> = report
        .unsupported
        .iter()
        .map(|item| item.entry_id.clone())
        .collect();
    normalize_string_list(&mut unsupported);
    let mut unresolved = report.unresolved.clone();
    normalize_string_list(&mut unresolved);
    let mut unresolved_sources = report.unresolved_sources.clone();
    unresolved_sources.sort_by(|left, right| left.id.cmp(&right.id));
    DeliveryPackageReconnectSummary {
        schema_version: 1,
        all_reconnected: report.all_reconnected,
        manifest_errors,
        automatic_reconnect,
        manual_reconnect,
        unsupported,
        unresolved,
        entries,
        unresolved_sources,
    }
}

fn build_target_statuses(checks: &[DeliveryExportFileCheck]) -> Vec<DeliveryTargetStatus> {
    let fcpxml = checks
        .iter()
        .find(|check| check.format == DeliveryExportFormat::Fcpxml && check.valid)
        .cloned();
    let srt = checks
        .iter()
        .find(|check| check.format == DeliveryExportFormat::Srt && check.valid)
        .cloned();

    let mut final_cut_auto = Vec::new();
    let mut final_cut_manual = Vec::new();
    let mut final_cut_unsupported = Vec::new();
    let mut final_cut_files = Vec::new();
    let mut final_cut_checks = Vec::new();
    let final_cut_notes = vec![
        "本仓库仅提供 FCPXML/SRT 文本文件层，不代表 Final Cut Pro 已验证可导入或重开。".to_string(),
        "FCPXML 由现有 render 只读生成，媒体 URI 为原素材路径；搬移后需按重连报告手动重连/重映射。".to_string(),
    ];
    let (fcp_support, fcp_mode, fcp_reopen) = if let Some(check) = &fcpxml {
        final_cut_files.push(DELIVERY_FCPXML_RELATIVE_PATH.to_string());
        final_cut_checks.push(check.clone());
        final_cut_auto.push("生成 exports/handoff.fcpxml（FCPXML 1.10 文件层）".to_string());
        final_cut_auto.push(
            "FCPXML 通过 XML 良构/根元素校验（未运行 Apple DTD/xmllint 与真机导入验证）".to_string(),
        );
        if let Some(srt_check) = &srt {
            final_cut_files.push(DELIVERY_SRT_RELATIVE_PATH.to_string());
            final_cut_checks.push(srt_check.clone());
            final_cut_auto.push("生成 exports/handoff.srt（字幕文件）".to_string());
        }
        final_cut_manual.push("在 Final Cut Pro 中手动导入 exports/handoff.fcpxml（真机导入/重开未验证）".to_string());
        final_cut_manual.push(
            "若搬移交付包，按 compatibility/reconnect-report.* 手动重连/重映射 FCPXML 中的媒体路径".to_string(),
        );
        final_cut_unsupported.push("未生成 Final Cut Pro 原生 .fcpxmld bundle 或资源库".to_string());
        final_cut_unsupported.push("真实 Final Cut Pro 打开、修改、保存重开未在本环境验证".to_string());
        (
            DeliveryTargetSupport::SupportedFileOnly,
            DeliveryTargetMode::AutomaticFileOnly,
            DeliveryReopenStatus::Unverified,
        )
    } else if let Some(srt_check) = &srt {
        final_cut_files.push(DELIVERY_SRT_RELATIVE_PATH.to_string());
        final_cut_checks.push(srt_check.clone());
        final_cut_auto.push("生成 exports/handoff.srt（字幕文件）".to_string());
        final_cut_manual.push("在 Final Cut Pro 中手动导入 SRT；本次未提供 FCPXML 时间线".to_string());
        final_cut_unsupported.push("本次交付未生成 FCPXML 时间线".to_string());
        final_cut_unsupported.push("未生成 Final Cut Pro 原生 .fcpxmld bundle 或资源库".to_string());
        final_cut_unsupported.push("真实 Final Cut Pro 打开/重开未在本环境验证".to_string());
        (
            DeliveryTargetSupport::ManualOnly,
            DeliveryTargetMode::Manual,
            DeliveryReopenStatus::Unverified,
        )
    } else {
        final_cut_manual.push("如需 FCP 交付，请提供 FCPXML/SRT 导出文本后重新发布".to_string());
        final_cut_unsupported.push("本次交付未提供 FCPXML/SRT 文本".to_string());
        final_cut_unsupported.push("未生成 Final Cut Pro 原生 .fcpxmld bundle 或资源库".to_string());
        final_cut_unsupported.push("真实 Final Cut Pro 打开/重开未在本环境验证".to_string());
        (
            DeliveryTargetSupport::Unsupported,
            DeliveryTargetMode::Unsupported,
            DeliveryReopenStatus::Unsupported,
        )
    };
    normalize_string_list(&mut final_cut_files);
    normalize_string_list(&mut final_cut_auto);
    normalize_string_list(&mut final_cut_manual);
    normalize_string_list(&mut final_cut_unsupported);
    let mut final_cut_notes = final_cut_notes;
    normalize_string_list(&mut final_cut_notes);

    let mut premiere_auto = Vec::new();
    let mut premiere_manual = vec![
        "在 Premiere Pro 中手动导入 exports/handoff.srt（SRT 字幕）并另行重建/导入时间线（未自动生成时间线）".to_string(),
        "按 compatibility/reconnect-report.* 手动恢复或重连包内媒体".to_string(),
    ];
    let mut premiere_unsupported = vec![
        "未生成 Premiere 原生 .prproj 工程".to_string(),
        "未生成 FCP7 XMEML（.xml）时间线".to_string(),
        "Premiere Pro 无法直接导入 FCPXML；真实 Premiere Pro 打开/重开未验证".to_string(),
    ];
    let mut premiere_files = Vec::new();
    let mut premiere_checks = Vec::new();
    if let Some(srt_check) = &srt {
        premiere_files.push(DELIVERY_SRT_RELATIVE_PATH.to_string());
        premiere_checks.push(srt_check.clone());
        premiere_auto.push("生成 exports/handoff.srt（仅字幕文件；通过 SRT 时间码校验）".to_string());
    } else {
        premiere_unsupported.push("本次交付未提供 SRT 字幕文件".to_string());
    }
    normalize_string_list(&mut premiere_files);
    normalize_string_list(&mut premiere_auto);
    normalize_string_list(&mut premiere_manual);
    normalize_string_list(&mut premiere_unsupported);
    let mut premiere_notes = vec![
        "当前仅有 SRT 文件层；不得标为 Premiere 原生交付。".to_string(),
        "真实 Premiere Pro 导入/保存重开未在本环境验证。".to_string(),
    ];
    normalize_string_list(&mut premiere_notes);

    let mut capcut_manual = vec![
        "当前无经适配、可导入的剪映/CapCut 草稿；通用素材包手工重建亦未验证".to_string(),
    ];
    let mut capcut_unsupported = vec![
        "剪映专业版/CapCut 草稿未适配，未生成可导入草稿".to_string(),
        "真实剪映专业版/CapCut 打开/重开未在本环境验证".to_string(),
    ];
    normalize_string_list(&mut capcut_manual);
    normalize_string_list(&mut capcut_unsupported);
    let mut capcut_notes = vec![
        "CapCut/剪映专业版不在本仓库当前交付能力内，未伪造可导入结果。".to_string(),
    ];
    normalize_string_list(&mut capcut_notes);

    vec![
        DeliveryTargetStatus {
            target: DeliveryTargetId::FinalCutPro,
            support: fcp_support,
            mode: fcp_mode,
            reopen: fcp_reopen,
            generated_files: final_cut_files,
            file_checks: final_cut_checks,
            automatic: final_cut_auto,
            manual: final_cut_manual,
            unsupported: final_cut_unsupported,
            notes: final_cut_notes,
        },
        DeliveryTargetStatus {
            target: DeliveryTargetId::PremierePro,
            support: DeliveryTargetSupport::ManualOnly,
            mode: DeliveryTargetMode::Manual,
            reopen: DeliveryReopenStatus::Unverified,
            generated_files: premiere_files,
            file_checks: premiere_checks,
            automatic: premiere_auto,
            manual: premiere_manual,
            unsupported: premiere_unsupported,
            notes: premiere_notes,
        },
        DeliveryTargetStatus {
            target: DeliveryTargetId::CapCut,
            support: DeliveryTargetSupport::Unsupported,
            mode: DeliveryTargetMode::Unsupported,
            reopen: DeliveryReopenStatus::Unsupported,
            generated_files: Vec::new(),
            file_checks: Vec::new(),
            automatic: Vec::new(),
            manual: capcut_manual,
            unsupported: capcut_unsupported,
            notes: capcut_notes,
        },
    ]
}

struct PublishState<'a> {
    plan: &'a DeliveryCollectionPlan,
    target: &'a Path,
    options: DeliveryPackageOptions,
    file_mode: u32,
    dir_mode: u32,
    parent: Option<PathBuf>,
    staging: Option<StagingGuard>,
    staging_path: Option<PathBuf>,
    backup: Option<BackupGuard>,
    current_step: DeliveryPublishStepId,
    steps: Vec<DeliveryPublishStep>,
    entries: Vec<DeliveryEntry>,
    files: Vec<DeliveryPublishedFile>,
    export_checks: Vec<DeliveryExportFileCheck>,
    pending_exports: Vec<PendingExport>,
    targets: Vec<DeliveryTargetStatus>,
    reconnect: Option<DeliveryPackageReconnectSummary>,
    manifest_sha256: Option<String>,
    report_files: Vec<String>,
    extra_artifacts: Vec<DeliveryExtraFile>,
    final_report: Option<DeliveryPublishReport>,
    replaced_existing: bool,
    warnings: Vec<String>,
}

impl<'a> PublishState<'a> {
    fn new(
        plan: &'a DeliveryCollectionPlan,
        target: &'a Path,
        options: DeliveryPackageOptions,
    ) -> Self {
        let steps = all_publish_steps()
            .into_iter()
            .map(|step| DeliveryPublishStep {
                step,
                status: DeliveryPublishStepStatus::Pending,
                detail: None,
            })
            .collect();
        Self {
            plan,
            target,
            options,
            file_mode: DEFAULT_DELIVERY_FILE_MODE,
            dir_mode: DEFAULT_DELIVERY_DIR_MODE,
            parent: None,
            staging: None,
            staging_path: None,
            backup: None,
            current_step: DeliveryPublishStepId::ValidateOptions,
            steps,
            entries: Vec::new(),
            files: Vec::new(),
            export_checks: Vec::new(),
            pending_exports: Vec::new(),
            targets: Vec::new(),
            reconnect: None,
            manifest_sha256: None,
            report_files: Vec::new(),
            extra_artifacts: Vec::new(),
            final_report: None,
            replaced_existing: false,
            warnings: Vec::new(),
        }
    }

    fn run(mut self) -> Result<PublishedDeliveryPackage, DeliveryPublishError> {
        match self.run_inner() {
            Ok(()) => Ok(self.finish_success()),
            Err(failure) => Err(self.finish_failure(failure)),
        }
    }

    fn begin(&mut self, step: DeliveryPublishStepId) {
        self.current_step = step;
    }

    fn complete(&mut self, step: DeliveryPublishStepId, detail: impl Into<String>) {
        if let Some(entry) = self.steps.iter_mut().find(|entry| entry.step == step) {
            entry.status = DeliveryPublishStepStatus::Completed;
            entry.detail = Some(detail.into());
        }
    }

    fn fail_step(&mut self, step: DeliveryPublishStepId, detail: impl Into<String>) {
        if let Some(entry) = self.steps.iter_mut().find(|entry| entry.step == step) {
            entry.status = DeliveryPublishStepStatus::Failed;
            entry.detail = Some(detail.into());
        }
    }

    fn checkpoint(&self, event: PackagePublishEvent<'_>) -> Result<(), RunFailure> {
        if let Some(hook) = &self.options.fault_hook {
            hook.checkpoint(&event).map_err(|injected| RunFailure {
                kind: injected.kind,
                message: injected.message,
                entry_id: event.entry_id.map(str::to_owned),
                relative_path: event.relative_path.map(str::to_owned),
            })?;
        }
        Ok(())
    }

    fn run_inner(&mut self) -> Result<(), RunFailure> {
        self.begin(DeliveryPublishStepId::ValidateOptions);
        self.validate_options_step()?;
        self.complete(
            DeliveryPublishStepId::ValidateOptions,
            "发布选项与权限位校验通过",
        );

        self.begin(DeliveryPublishStepId::ValidateManifest);
        let entries = self.validate_manifest_step()?;
        let entry_count = entries.len();
        self.entries = entries;
        self.complete(
            DeliveryPublishStepId::ValidateManifest,
            format!(
                "清单 schema v{} 校验通过，{entry_count} 个媒体条目，无未解决/悬空引用",
                DELIVERY_MANIFEST_SCHEMA_VERSION
            ),
        );

        self.begin(DeliveryPublishStepId::ValidateExports);
        self.validate_exports_step()?;
        let export_detail = if self.export_checks.is_empty() {
            "未提供 FCPXML/SRT 导出文本".to_string()
        } else {
            let mut parts = Vec::new();
            for check in &self.export_checks {
                match check.format {
                    DeliveryExportFormat::Fcpxml => {
                        parts.push("FCPXML XML 良构校验通过".to_string());
                    }
                    DeliveryExportFormat::Srt => {
                        parts.push(format!(
                            "SRT 时间码校验通过（{} 条 cue）",
                            check.cue_count.unwrap_or(0)
                        ));
                    }
                }
            }
            parts.join("；")
        };
        self.complete(DeliveryPublishStepId::ValidateExports, export_detail);

        self.begin(DeliveryPublishStepId::ValidateTarget);
        self.validate_target_step()?;
        let target_detail = if self.options.replace_existing {
            "目标路径与父目录检查通过（显式 replace_existing 模式）"
        } else {
            "目标路径与父目录检查通过（默认不覆盖已有交付）"
        };
        self.complete(DeliveryPublishStepId::ValidateTarget, target_detail);

        self.begin(DeliveryPublishStepId::CreateStaging);
        self.create_staging_step()?;
        let staging_detail = if cfg!(unix) {
            "已在目标父目录创建唯一暂存目录（Unix 0700）"
        } else {
            "已在目标父目录创建唯一暂存目录"
        };
        self.complete(DeliveryPublishStepId::CreateStaging, staging_detail);

        self.begin(DeliveryPublishStepId::CopyMedia);
        let entries = self.entries.clone();
        for entry in &entries {
            let file = self.copy_media_entry(entry)?;
            self.files.push(file);
        }
        self.sort_files();
        let media_detail = if entries.is_empty() {
            "无媒体文件（0 条）".to_string()
        } else {
            format!(
                "已复制并校验 {} 个媒体文件（大小/SHA-256）",
                entries.len()
            )
        };
        self.complete(DeliveryPublishStepId::CopyMedia, media_detail);

        self.begin(DeliveryPublishStepId::WriteExports);
        self.write_exports_step()?;
        let export_write_detail = if self.pending_exports.is_empty() {
            "未提供导出文件".to_string()
        } else {
            format!("已写入 {} 个导出文本文件并同步", self.pending_exports.len())
        };
        self.complete(DeliveryPublishStepId::WriteExports, export_write_detail);

        self.begin(DeliveryPublishStepId::WriteManifest);
        self.write_manifest_step()?;
        self.complete(
            DeliveryPublishStepId::WriteManifest,
            "已写入 manifest.json 并同步",
        );

        self.begin(DeliveryPublishStepId::VerifyPayload);
        self.verify_payload_step()?;
        let verified_files = self.files.len();
        let verified_entries = self
            .reconnect
            .as_ref()
            .map(|summary| summary.entries.len())
            .unwrap_or(0);
        self.complete(
            DeliveryPublishStepId::VerifyPayload,
            format!(
                "{verified_files} 个包内文件读回大小/SHA-256 校验通过；暂存包自动重连验证全部通过（{verified_entries} 条清单条目）"
            ),
        );

        self.begin(DeliveryPublishStepId::WriteReports);
        self.write_reports_step()?;
        self.steps
            .iter_mut()
            .find(|entry| entry.step == DeliveryPublishStepId::WriteReports)
            .expect("report step exists")
            .status = DeliveryPublishStepStatus::Completed;

        self.begin(DeliveryPublishStepId::Publish);
        self.publish_step()?;
        Ok(())
    }

    fn finish_success(mut self) -> PublishedDeliveryPackage {
        let report = self
            .final_report
            .take()
            .expect("successful publish always builds its final report");
        PublishedDeliveryPackage {
            root: self.target.to_path_buf(),
            manifest: self.plan.manifest.clone(),
            manifest_sha256: self.manifest_sha256.clone().unwrap_or_default(),
            report,
            replaced_existing: self.replaced_existing,
            warnings: std::mem::take(&mut self.warnings),
        }
    }

    fn finish_failure(mut self, failure: RunFailure) -> DeliveryPublishError {
        self.fail_step(self.current_step, failure.message.clone());

        let staging_leftover = match self.staging.take() {
            Some(guard) => {
                let name = guard.file_name();
                match guard.cleanup() {
                    Ok(()) => {
                        self.complete(
                            DeliveryPublishStepId::Cleanup,
                            "已删除本次暂存目录（无暂存残留）",
                        );
                        None
                    }
                    Err(error) => {
                        self.fail_step(
                            DeliveryPublishStepId::Cleanup,
                            format!("暂存目录清理失败（{name}）：{error}"),
                        );
                        Some(name)
                    }
                }
            }
            None => {
                self.complete(
                    DeliveryPublishStepId::Cleanup,
                    "未创建暂存目录，无需清理",
                );
                None
            }
        };

        let backup_leftover = if let Some(mut guard) = self.backup.take() {
            // Normal error paths already attempted rollback in publish_step;
            // retry once here for transient failures (e.g. a busy target
            // cleared between the two calls) before preserving/reporting it.
            if guard.rollback().is_ok() {
                None
            } else {
                let name = guard.file_name();
                guard.disarm();
                Some(name)
            }
        } else {
            None
        };
        if let Some(name) = &backup_leftover {
            self.fail_step(
                DeliveryPublishStepId::Cleanup,
                format!("旧交付备份未能自动回滚，保留隐藏备份目录：{name}"),
            );
        }

        let (automatic_recovery, manual_recovery) =
            failure_recovery_steps(failure.kind, backup_leftover.as_deref());
        let backup_leftover_for_report = backup_leftover.clone();
        let failure_info = DeliveryPublishFailure {
            kind: failure.kind,
            code: failure.kind.code().to_string(),
            retryable: failure.kind.is_retryable(),
            message: failure.message,
            entry_id: failure.entry_id,
            relative_path: failure.relative_path,
            staging_leftover,
            backup_leftover,
            automatic_recovery: automatic_recovery.clone(),
            manual_recovery: manual_recovery.clone(),
        };
        self.files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        self.export_checks
            .sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        self.report_files.clear();
        self.final_report = None;
        let report = DeliveryPublishReport {
            schema_version: DELIVERY_PUBLISH_REPORT_SCHEMA_VERSION,
            package_schema_version: DELIVERY_PACKAGE_SCHEMA_VERSION,
            status: DeliveryPublishStatus::NotPublished,
            published: false,
            project_id: self.plan.manifest.project_id,
            project_name: self.plan.manifest.project_name.clone(),
            revision_id: self.plan.manifest.revision_id,
            revision_number: self.plan.manifest.revision_number,
            manifest_schema_version: self.plan.manifest.schema_version,
            manifest_sha256: self.manifest_sha256.clone(),
            files: self.files.clone(),
            report_files: Vec::new(),
            steps: self.steps.clone(),
            export_checks: self.export_checks.clone(),
            targets: self.targets.clone(),
            reconnect: self.reconnect.clone(),
            failure: Some(failure_info),
            backup_leftover: backup_leftover_for_report,
            warnings: Vec::new(),
            package_report_updated: false,
            package_report_stale: false,
            package_report_warning: None,
            automatic_recovery,
            manual_recovery,
            notes: report_notes(),
        };
        DeliveryPublishError { report }
    }

    fn validate_options_step(&mut self) -> Result<(), RunFailure> {
        let file_mode = self
            .options
            .file_mode
            .unwrap_or(DEFAULT_DELIVERY_FILE_MODE);
        if file_mode & !0o777 != 0 {
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::InvalidOptions,
                "file_mode 只能包含 0o777 范围内的权限位",
            ));
        }
        let dir_mode = self.options.dir_mode.unwrap_or(DEFAULT_DELIVERY_DIR_MODE);
        if dir_mode & !0o777 != 0 {
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::InvalidOptions,
                "dir_mode 只能包含 0o777 范围内的权限位",
            ));
        }
        if let Some(request_id) = &self.options.request_id {
            if request_id.trim().is_empty()
                || request_id.len() > MAX_REQUEST_ID_LEN
                || request_id != request_id.trim()
                || request_id.chars().any(char::is_control)
            {
                return Err(RunFailure::new(
                    DeliveryPublishFailureKind::InvalidOptions,
                    format!(
                        "request_id 必须非空、无控制字符、无首尾空白且不超过 {MAX_REQUEST_ID_LEN} 字节"
                    ),
                ));
            }
        }
        let mut seen_extra = BTreeSet::new();
        let mut extra_artifacts = Vec::with_capacity(self.options.extra_files.len());
        for extra in &self.options.extra_files {
            if let Err(reason) = validate_portable_relative_path(&extra.relative_path) {
                return Err(RunFailure::new(
                    DeliveryPublishFailureKind::InvalidOptions,
                    format!(
                        "附加报告相对路径不安全（{}）：{}",
                        reason, extra.relative_path
                    ),
                ));
            }
            if !extra.relative_path.starts_with("compatibility/") {
                return Err(RunFailure::new(
                    DeliveryPublishFailureKind::InvalidOptions,
                    format!(
                        "附加报告只能写入 compatibility/ 目录：{}",
                        extra.relative_path
                    ),
                ));
            }
            if matches!(
                extra.relative_path.as_str(),
                DELIVERY_RECONNECT_REPORT_JSON
                    | DELIVERY_RECONNECT_REPORT_TEXT
                    | DELIVERY_PUBLISH_REPORT_JSON
                    | DELIVERY_PUBLISH_REPORT_TEXT
            ) {
                return Err(RunFailure::new(
                    DeliveryPublishFailureKind::InvalidOptions,
                    format!(
                        "附加报告不得覆盖内置报告文件：{}",
                        extra.relative_path
                    ),
                ));
            }
            if !seen_extra.insert(extra.relative_path.clone()) {
                return Err(RunFailure::new(
                    DeliveryPublishFailureKind::InvalidOptions,
                    format!("附加报告相对路径重复：{}", extra.relative_path),
                ));
            }
            extra_artifacts.push(extra.clone());
        }
        extra_artifacts.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        self.file_mode = file_mode;
        self.dir_mode = dir_mode;
        self.extra_artifacts = extra_artifacts;
        Ok(())
    }

    fn validate_manifest_step(&mut self) -> Result<Vec<DeliveryEntry>, RunFailure> {
        let manifest = &self.plan.manifest;
        let mut problems: Vec<String> = Vec::new();
        if manifest.schema_version != DELIVERY_MANIFEST_SCHEMA_VERSION {
            problems.push(format!(
                "不支持的交付清单版本：{}（当前支持 {}）",
                manifest.schema_version, DELIVERY_MANIFEST_SCHEMA_VERSION
            ));
        }
        let mut seen_ids = BTreeSet::new();
        let mut seen_paths = BTreeSet::new();
        let mut seen_aliases = BTreeSet::new();
        for entry in &manifest.entries {
            if entry.id.trim().is_empty() {
                problems.push(format!(
                    "清单条目缺少有效 ID（相对路径 {}）",
                    entry.relative_path
                ));
            }
            if !seen_ids.insert(entry.id.clone()) {
                problems.push(format!("清单包含重复条目 ID：{}", entry.id));
            }
            if entry.sha256.len() != 64
                || !entry.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                problems.push(format!(
                    "清单条目 {} 的 SHA-256 无效（需 64 位十六进制）",
                    entry.relative_path
                ));
            }
            if let Err(reason) = validate_portable_relative_path(&entry.relative_path) {
                problems.push(format!(
                    "清单相对路径不安全（{}）：{}",
                    reason, entry.relative_path
                ));
                continue;
            }
            if is_reserved_package_path(&entry.relative_path) {
                problems.push(format!(
                    "清单相对路径与交付包保留路径冲突：{}",
                    entry.relative_path
                ));
            }
            if !seen_paths.insert(entry.relative_path.clone()) {
                problems.push(format!(
                    "清单包含重复相对路径：{}",
                    entry.relative_path
                ));
            }
            let alias: String = entry
                .relative_path
                .chars()
                .flat_map(char::to_lowercase)
                .collect();
            if !seen_aliases.insert(alias) {
                problems.push(format!(
                    "清单相对路径存在大小写/规范化别名冲突：{}",
                    entry.relative_path
                ));
            }
        }
        if !problems.is_empty() {
            problems.sort();
            problems.dedup();
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::InvalidManifest,
                format!("交付清单校验失败：{}", problems.join("；")),
            ));
        }

        if !manifest.unresolved_sources.is_empty() {
            let dangling = manifest
                .unresolved_sources
                .iter()
                .any(|source| source.reason == DeliveryUnresolvedReason::DanglingReference);
            let first = &manifest.unresolved_sources[0];
            if dangling {
                return Err(RunFailure {
                    kind: DeliveryPublishFailureKind::InvalidManifest,
                    message: format!(
                        "交付清单存在 {} 个未解决/悬空素材引用，禁止发布为成功（首先：{}）",
                        manifest.unresolved_sources.len(),
                        first.logical_name
                    ),
                    entry_id: Some(first.id.clone()),
                    relative_path: None,
                });
            }
            return Err(RunFailure {
                kind: DeliveryPublishFailureKind::SourceMissing,
                message: format!(
                    "交付清单存在 {} 个源文件缺失/不可用素材，禁止发布为成功（首先：{}）",
                    manifest.unresolved_sources.len(),
                    first.logical_name
                ),
                entry_id: Some(first.id.clone()),
                relative_path: None,
            });
        }

        let mut entries = manifest.entries.clone();
        entries.sort_by(|left, right| {
            left.relative_path
                .cmp(&right.relative_path)
                .then_with(|| left.id.cmp(&right.id))
        });
        for entry in &entries {
            match self.plan.sources.get(&entry.id) {
                Some(source) if !source.as_os_str().is_empty() => {}
                _ => {
                    return Err(RunFailure::new(
                        DeliveryPublishFailureKind::SourceMissing,
                        format!(
                            "清单条目缺少本地源文件路径映射：{}（{}）",
                            entry.relative_path, entry.id
                        ),
                    )
                    .with_entry(entry));
                }
            }
        }
        Ok(entries)
    }

    fn validate_exports_step(&mut self) -> Result<(), RunFailure> {
        let mut checks = Vec::new();
        let mut pending = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        let mut first_failing_path: Option<&'static str> = None;

        if let Some(text) = &self.options.exports.fcpxml {
            let bytes = text.as_bytes().to_vec();
            let sha256 = package_sha256_hex(&bytes);
            let (valid, summary, details, cue_count) = match validate_fcpxml_export_text(text) {
                Ok(validation) => (
                    true,
                    format!(
                        "XML 良构且根元素为 fcpxml（version {}）；{} 个元素",
                        validation.version.unwrap_or_default(),
                        validation.element_count
                    ),
                    vec![
                        format!(
                            "含 resources={} library={} sequence={} spine={}",
                            validation.has_resources,
                            validation.has_library,
                            validation.has_sequence,
                            validation.has_spine
                        ),
                        "已检查标签/属性引号/重复属性/实体与字符引用/注释/CDATA/处理指令及简单 DOCTYPE；不替代 Apple DTD/xmllint 或 Final Cut Pro 真机导入验证".to_string(),
                    ],
                    None,
                ),
                Err(problems) => {
                    errors.push(format!(
                        "FCPXML（{DELIVERY_FCPXML_RELATIVE_PATH}）：{}",
                        problems.join("；")
                    ));
                    if first_failing_path.is_none() {
                        first_failing_path = Some(DELIVERY_FCPXML_RELATIVE_PATH);
                    }
                    (
                        false,
                        "FCPXML XML 良构校验失败".to_string(),
                        problems,
                        None,
                    )
                }
            };
            let check = DeliveryExportFileCheck {
                relative_path: DELIVERY_FCPXML_RELATIVE_PATH.to_string(),
                format: DeliveryExportFormat::Fcpxml,
                valid,
                size_bytes: bytes.len() as u64,
                sha256,
                cue_count,
                summary,
                details,
            };
            checks.push(check.clone());
            if valid {
                pending.push(PendingExport {
                    relative_path: DELIVERY_FCPXML_RELATIVE_PATH,
                    format: DeliveryExportFormat::Fcpxml,
                    bytes,
                });
            }
        }

        if let Some(text) = &self.options.exports.srt {
            let bytes = text.as_bytes().to_vec();
            let sha256 = package_sha256_hex(&bytes);
            let (valid, summary, details, cue_count) = match validate_srt_export_text(text) {
                Ok(validation) => (
                    true,
                    format!("SRT 时间码校验通过（{} 条 cue）", validation.cue_count),
                    vec![if validation.cue_count == 0 {
                        "空 SRT 视为 0 条字幕 cue".to_string()
                    } else {
                        "每条 cue 均含递增序号、开始/结束时间码且结束晚于开始".to_string()
                    }],
                    Some(validation.cue_count),
                ),
                Err(problems) => {
                    errors.push(format!(
                        "SRT（{DELIVERY_SRT_RELATIVE_PATH}）：{}",
                        problems.join("；")
                    ));
                    if first_failing_path.is_none() {
                        first_failing_path = Some(DELIVERY_SRT_RELATIVE_PATH);
                    }
                    (
                        false,
                        "SRT 时间码校验失败".to_string(),
                        problems,
                        None,
                    )
                }
            };
            let check = DeliveryExportFileCheck {
                relative_path: DELIVERY_SRT_RELATIVE_PATH.to_string(),
                format: DeliveryExportFormat::Srt,
                valid,
                size_bytes: bytes.len() as u64,
                sha256,
                cue_count,
                summary,
                details,
            };
            checks.push(check.clone());
            if valid {
                pending.push(PendingExport {
                    relative_path: DELIVERY_SRT_RELATIVE_PATH,
                    format: DeliveryExportFormat::Srt,
                    bytes,
                });
            }
        }

        checks.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        self.export_checks = checks;
        self.pending_exports = pending;
        if !errors.is_empty() {
            let mut failure = RunFailure::new(
                DeliveryPublishFailureKind::InvalidExport,
                format!("导出文本校验失败：{}", errors.join("；")),
            );
            if let Some(path) = first_failing_path {
                failure.relative_path = Some(path.to_string());
            }
            return Err(failure);
        }
        Ok(())
    }

    fn validate_target_step(&mut self) -> Result<(), RunFailure> {
        let (parent, state) = inspect_target(self.target)?;
        if state == TargetState::ExistingDir && !self.options.replace_existing {
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::OutputConflict,
                "目标目录已存在；默认拒绝覆盖旧交付（不删除、不半覆盖旧包）",
            ));
        }
        self.parent = Some(parent);
        Ok(())
    }

    fn create_staging_step(&mut self) -> Result<(), RunFailure> {
        self.checkpoint(PackagePublishEvent {
            kind: PackagePublishEventKind::BeforeStaging,
            relative_path: None,
            entry_id: None,
            bytes_written: None,
            total_bytes: None,
            staging_dir: None,
        })?;
        let parent = self
            .parent
            .clone()
            .or_else(|| self.target.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let request_tag = format!(
            "{:016x}",
            fnv1a_64(self.options.request_id.as_deref().unwrap_or("").as_bytes())
        );
        let mut last_error: Option<io::Error> = None;
        for _ in 0..16 {
            let name = format!(
                "{DELIVERY_STAGING_PREFIX}{request_tag}-{}{DELIVERY_STAGING_SUFFIX}",
                Uuid::new_v4().simple()
            );
            let path = parent.join(name);
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(DELIVERY_STAGING_DIR_MODE);
            }
            match builder.create(&path) {
                Ok(()) => {
                    let guard = StagingGuard::new(path.clone());
                    self.staging = Some(guard);
                    self.staging_path = Some(path.clone());
                    if let Err(error) = set_mode(&path, DELIVERY_STAGING_DIR_MODE) {
                        return Err(io_failure(
                            error,
                            "设置暂存目录权限",
                            None,
                            false,
                        ));
                    }
                    self.checkpoint(PackagePublishEvent {
                        kind: PackagePublishEventKind::AfterStagingCreated,
                        relative_path: None,
                        entry_id: None,
                        bytes_written: None,
                        total_bytes: None,
                        staging_dir: Some(path.as_path()),
                    })?;
                    return Ok(());
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    last_error = Some(error);
                    continue;
                }
                Err(error) => {
                    let kind = if is_disk_full(&error) {
                        DeliveryPublishFailureKind::DiskFull
                    } else if error.kind() == io::ErrorKind::PermissionDenied
                        || error.raw_os_error() == Some(30)
                    {
                        DeliveryPublishFailureKind::TargetBusy
                    } else if error.kind() == io::ErrorKind::NotFound {
                        DeliveryPublishFailureKind::ParentMissing
                    } else {
                        DeliveryPublishFailureKind::IoError
                    };
                    let message = if kind == DeliveryPublishFailureKind::TargetBusy {
                        format!("目标父目录不可写或只读，无法创建暂存目录：{error}")
                    } else if kind == DeliveryPublishFailureKind::ParentMissing {
                        "目标父目录在发布期间消失".to_string()
                    } else if kind == DeliveryPublishFailureKind::DiskFull {
                        format!("创建暂存目录失败（磁盘空间不足）：{error}")
                    } else {
                        format!("创建暂存目录失败：{error}")
                    };
                    return Err(RunFailure::new(kind, message));
                }
            }
        }
        Err(RunFailure::new(
            DeliveryPublishFailureKind::IoError,
            format!(
                "创建唯一暂存目录多次命名冲突：{}",
                last_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "AlreadyExists".to_string())
            ),
        ))
    }

    fn ensure_package_dirs(&self, relative_path: &str) -> Result<(), RunFailure> {
        let staging = self
            .staging_path
            .as_deref()
            .ok_or_else(|| RunFailure::new(DeliveryPublishFailureKind::IoError, "暂存目录未初始化"))?;
        let components: Vec<&str> = relative_path.split('/').collect();
        if components.len() <= 1 {
            return Ok(());
        }
        let mut current = staging.to_path_buf();
        for component in &components[..components.len() - 1] {
            current.push(component);
            match fs::symlink_metadata(&current) {
                Ok(metadata) => {
                    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                        return Err(RunFailure::new(
                            DeliveryPublishFailureKind::IoError,
                            format!("暂存目录组件不是普通目录：{component}"),
                        )
                        .with_relative(relative_path));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let mut builder = fs::DirBuilder::new();
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::DirBuilderExt;
                        builder.mode(self.dir_mode);
                    }
                    match builder.create(&current) {
                        Ok(()) => {
                            set_mode(&current, self.dir_mode).map_err(|error| {
                                io_failure(
                                    error,
                                    "设置暂存子目录权限",
                                    Some(relative_path),
                                    false,
                                )
                            })?;
                        }
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                            let metadata = fs::symlink_metadata(&current).map_err(|error| {
                                io_failure(
                                    error,
                                    "检查暂存子目录",
                                    Some(relative_path),
                                    false,
                                )
                            })?;
                            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                                return Err(RunFailure::new(
                                    DeliveryPublishFailureKind::IoError,
                                    format!("暂存目录组件不是普通目录：{component}"),
                                )
                                .with_relative(relative_path));
                            }
                        }
                        Err(error) => {
                            return Err(io_failure(
                                error,
                                "创建暂存子目录",
                                Some(relative_path),
                                false,
                            ));
                        }
                    }
                }
                Err(error) => {
                    return Err(io_failure(
                        error,
                        "检查暂存子目录",
                        Some(relative_path),
                        false,
                    ));
                }
            }
        }
        Ok(())
    }

    fn copy_media_entry(&self, entry: &DeliveryEntry) -> Result<DeliveryPublishedFile, RunFailure> {
        let staging = self.staging_path.as_deref().ok_or_else(|| {
            RunFailure::new(DeliveryPublishFailureKind::IoError, "暂存目录未初始化")
                .with_entry(entry)
        })?;
        let source = self
            .plan
            .sources
            .get(&entry.id)
            .filter(|path| !path.as_os_str().is_empty())
            .ok_or_else(|| {
                RunFailure::new(
                    DeliveryPublishFailureKind::SourceMissing,
                    format!("缺少源文件路径映射：{}", entry.relative_path),
                )
                .with_entry(entry)
            })?;

        self.checkpoint(PackagePublishEvent {
            kind: PackagePublishEventKind::BeforeCopyFile,
            relative_path: Some(&entry.relative_path),
            entry_id: Some(&entry.id),
            bytes_written: None,
            total_bytes: Some(entry.size_bytes),
            staging_dir: Some(staging),
        })
        .map_err(|failure| failure.with_entry(entry))?;

        let metadata = match fs::symlink_metadata(source) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(RunFailure::new(
                    DeliveryPublishFailureKind::SourceMissing,
                    format!("源文件缺失：{}", entry.relative_path),
                )
                .with_entry(entry));
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Err(RunFailure::new(
                    DeliveryPublishFailureKind::PermissionDenied,
                    format!("无法读取源文件属性：{}（{error}）", entry.relative_path),
                )
                .with_entry(entry));
            }
            Err(error) => {
                return Err(io_failure(
                    error,
                    "检查源文件",
                    Some(&entry.relative_path),
                    false,
                )
                .with_entry(entry));
            }
        };
        if metadata.file_type().is_symlink() {
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::SourceNotRegular,
                format!("源文件是符号链接，拒绝跟随：{}", entry.relative_path),
            )
            .with_entry(entry));
        }
        if !metadata.file_type().is_file() {
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::SourceNotRegular,
                format!("源路径不是普通文件：{}", entry.relative_path),
            )
            .with_entry(entry));
        }

        let mut source_file = match open_read_nofollow(source) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(RunFailure::new(
                    DeliveryPublishFailureKind::SourceMissing,
                    format!("源文件在复制前消失：{}", entry.relative_path),
                )
                .with_entry(entry));
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Err(RunFailure::new(
                    DeliveryPublishFailureKind::PermissionDenied,
                    format!("无法打开源文件：{}（{error}）", entry.relative_path),
                )
                .with_entry(entry));
            }
            Err(error)
                if error.raw_os_error() == Some(62) || error.raw_os_error() == Some(40) =>
            {
                return Err(RunFailure::new(
                    DeliveryPublishFailureKind::SourceNotRegular,
                    format!("源文件是符号链接，拒绝跟随：{}", entry.relative_path),
                )
                .with_entry(entry));
            }
            Err(error) => {
                return Err(io_failure(
                    error,
                    "打开源文件",
                    Some(&entry.relative_path),
                    false,
                )
                .with_entry(entry));
            }
        };
        let opened_metadata = source_file
            .metadata()
            .map_err(|error| {
                io_failure(
                    error,
                    "读取源文件属性",
                    Some(&entry.relative_path),
                    false,
                )
                .with_entry(entry)
            })?;
        if !opened_metadata.file_type().is_file() {
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::SourceNotRegular,
                format!("源路径不是普通文件：{}", entry.relative_path),
            )
            .with_entry(entry));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.dev() != opened_metadata.dev() || metadata.ino() != opened_metadata.ino() {
                return Err(RunFailure::new(
                    DeliveryPublishFailureKind::SourceChanged,
                    format!("源文件在检查与打开之间被替换：{}", entry.relative_path),
                )
                .with_entry(entry));
            }
        }
        if opened_metadata.len() != entry.size_bytes {
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::SourceChanged,
                format!(
                    "源文件大小与清单不一致：{}（期望 {} 字节，实际 {} 字节）",
                    entry.relative_path,
                    entry.size_bytes,
                    opened_metadata.len()
                ),
            )
            .with_entry(entry));
        }

        self.ensure_package_dirs(&entry.relative_path)?;
        let destination = staging_relative_path(staging, &entry.relative_path);
        let mut destination_file = open_new_write_mode(&destination, 0o600).map_err(|error| {
            io_failure(
                error,
                "创建暂存媒体文件",
                Some(&entry.relative_path),
                false,
            )
            .with_entry(entry)
        })?;

        let mut hasher = PackageSha256::new();
        let mut buffer = [0u8; STREAM_CHUNK];
        let mut total: u64 = 0;
        let mut read_error: Option<RunFailure> = None;
        loop {
            let read = match source_file.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    read_error = Some(
                        io_failure(
                            error,
                            "读取源文件内容",
                            Some(&entry.relative_path),
                            false,
                        )
                        .with_entry(entry),
                    );
                    break;
                }
            };
            let next_total = match total.checked_add(read as u64) {
                Some(value) if value <= entry.size_bytes => value,
                _ => {
                    read_error = Some(
                        RunFailure::new(
                            DeliveryPublishFailureKind::SourceChanged,
                            format!("源文件在复制期间变长，超出清单大小：{}", entry.relative_path),
                        )
                        .with_entry(entry),
                    );
                    break;
                }
            };
            if let Err(error) = destination_file.write_all(&buffer[..read]) {
                read_error = Some(
                    io_failure(
                        error,
                        "写入暂存媒体文件",
                        Some(&entry.relative_path),
                        false,
                    )
                    .with_entry(entry),
                );
                break;
            }
            hasher.update(&buffer[..read]);
            total = next_total;
            if let Err(failure) = self.checkpoint(PackagePublishEvent {
                kind: PackagePublishEventKind::DuringCopyFile,
                relative_path: Some(&entry.relative_path),
                entry_id: Some(&entry.id),
                bytes_written: Some(total),
                total_bytes: Some(entry.size_bytes),
                staging_dir: Some(staging),
            }) {
                read_error = Some(failure.with_entry(entry));
                break;
            }
        }
        if let Some(failure) = read_error {
            return Err(failure);
        }
        if total != entry.size_bytes {
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::SourceChanged,
                format!(
                    "源文件在复制期间变短：{}（期望 {} 字节，实际 {} 字节）",
                    entry.relative_path, entry.size_bytes, total
                ),
            )
            .with_entry(entry));
        }
        let actual_sha256 = hex_bytes(&hasher.finalize());
        if !actual_sha256.eq_ignore_ascii_case(&entry.sha256) {
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::SourceChanged,
                format!(
                    "源文件内容与清单 SHA-256 不一致：{}（期望 {}，实际 {}）",
                    entry.relative_path, entry.sha256, actual_sha256
                ),
            )
            .with_entry(entry));
        }
        destination_file.flush().map_err(|error| {
            io_failure(
                error,
                "刷新暂存媒体文件",
                Some(&entry.relative_path),
                false,
            )
            .with_entry(entry)
        })?;
        destination_file.sync_all().map_err(|error| {
            io_failure(
                error,
                "同步暂存媒体文件",
                Some(&entry.relative_path),
                false,
            )
            .with_entry(entry)
        })?;
        drop(destination_file);
        set_mode(&destination, self.file_mode).map_err(|error| {
            io_failure(
                error,
                "设置暂存媒体文件权限",
                Some(&entry.relative_path),
                false,
            )
            .with_entry(entry)
        })?;

        let file = DeliveryPublishedFile {
            relative_path: entry.relative_path.clone(),
            role: DeliveryPublishedFileRole::Media,
            size_bytes: total,
            sha256: actual_sha256,
            entry_id: Some(entry.id.clone()),
            material_kind: Some(entry.kind),
        };
        self.checkpoint(PackagePublishEvent {
            kind: PackagePublishEventKind::AfterCopyFile,
            relative_path: Some(&entry.relative_path),
            entry_id: Some(&entry.id),
            bytes_written: Some(total),
            total_bytes: Some(entry.size_bytes),
            staging_dir: Some(staging),
        })
        .map_err(|failure| failure.with_entry(entry))?;
        Ok(file)
    }

    fn sort_files(&mut self) {
        self.files
            .sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    }

    fn write_bytes_file(
        &self,
        relative_path: &str,
        bytes: &[u8],
        before: Option<PackagePublishEventKind>,
        after: Option<PackagePublishEventKind>,
    ) -> Result<(u64, String), RunFailure> {
        let staging = self.staging_path.as_deref().ok_or_else(|| {
            RunFailure::new(DeliveryPublishFailureKind::IoError, "暂存目录未初始化")
                .with_relative(relative_path)
        })?;
        if let Some(kind) = before {
            self.checkpoint(PackagePublishEvent {
                kind,
                relative_path: Some(relative_path),
                entry_id: None,
                bytes_written: None,
                total_bytes: Some(bytes.len() as u64),
                staging_dir: Some(staging),
            })
            .map_err(|failure| failure.with_relative(relative_path))?;
        }
        self.ensure_package_dirs(relative_path)?;
        let destination = staging_relative_path(staging, relative_path);
        let mut file = open_new_write_mode(&destination, 0o600)
            .map_err(|error| {
                io_failure(
                    error,
                    "创建暂存文件",
                    Some(relative_path),
                    false,
                )
                .with_relative(relative_path)
            })?;
        file.write_all(bytes).map_err(|error| {
            io_failure(
                error,
                "写入暂存文件",
                Some(relative_path),
                false,
            )
            .with_relative(relative_path)
        })?;
        file.flush().map_err(|error| {
            io_failure(
                error,
                "刷新暂存文件",
                Some(relative_path),
                false,
            )
            .with_relative(relative_path)
        })?;
        file.sync_all().map_err(|error| {
            io_failure(
                error,
                "同步暂存文件",
                Some(relative_path),
                false,
            )
            .with_relative(relative_path)
        })?;
        drop(file);
        set_mode(&destination, self.file_mode).map_err(|error| {
            io_failure(
                error,
                "设置暂存文件权限",
                Some(relative_path),
                false,
            )
            .with_relative(relative_path)
        })?;
        if let Some(kind) = after {
            self.checkpoint(PackagePublishEvent {
                kind,
                relative_path: Some(relative_path),
                entry_id: None,
                bytes_written: Some(bytes.len() as u64),
                total_bytes: Some(bytes.len() as u64),
                staging_dir: Some(staging),
            })
            .map_err(|failure| failure.with_relative(relative_path))?;
        }
        Ok((
            bytes.len() as u64,
            package_sha256_hex(bytes),
        ))
    }

    fn write_exports_step(&mut self) -> Result<(), RunFailure> {
        let pending = std::mem::take(&mut self.pending_exports);
        for item in &pending {
            let (size, sha) = self.write_bytes_file(
                item.relative_path,
                &item.bytes,
                Some(PackagePublishEventKind::BeforeExportWrite),
                Some(PackagePublishEventKind::AfterExportWrite),
            )?;
            let role = match item.format {
                DeliveryExportFormat::Fcpxml => DeliveryPublishedFileRole::ExportFcpxml,
                DeliveryExportFormat::Srt => DeliveryPublishedFileRole::ExportSrt,
            };
            self.files.push(DeliveryPublishedFile {
                relative_path: item.relative_path.to_string(),
                role,
                size_bytes: size,
                sha256: sha,
                entry_id: None,
                material_kind: None,
            });
        }
        self.pending_exports = pending;
        self.sort_files();
        Ok(())
    }

    fn write_manifest_step(&mut self) -> Result<(), RunFailure> {
        let mut manifest_json = serde_json::to_string_pretty(&self.plan.manifest).map_err(|error| {
            RunFailure::new(
                DeliveryPublishFailureKind::InvalidManifest,
                format!("清单 JSON 序列化失败：{error}"),
            )
        })?;
        manifest_json.push('\n');
        let (size, sha) = self.write_bytes_file(
            DELIVERY_MANIFEST_FILENAME,
            manifest_json.as_bytes(),
            Some(PackagePublishEventKind::BeforeManifestWrite),
            Some(PackagePublishEventKind::AfterManifestWrite),
        )?;
        self.manifest_sha256 = Some(sha.clone());
        self.files.push(DeliveryPublishedFile {
            relative_path: DELIVERY_MANIFEST_FILENAME.to_string(),
            role: DeliveryPublishedFileRole::Manifest,
            size_bytes: size,
            sha256: sha,
            entry_id: None,
            material_kind: None,
        });
        self.sort_files();
        Ok(())
    }

    fn verify_payload_step(&mut self) -> Result<(), RunFailure> {
        let staging = self.staging_path.clone().ok_or_else(|| {
            RunFailure::new(DeliveryPublishFailureKind::IoError, "暂存目录未初始化")
        })?;
        self.checkpoint(PackagePublishEvent {
            kind: PackagePublishEventKind::BeforeVerify,
            relative_path: None,
            entry_id: None,
            bytes_written: None,
            total_bytes: None,
            staging_dir: Some(staging.as_path()),
        })?;
        let files = self.files.clone();
        for file in &files {
            let path = staging_relative_path(&staging, &file.relative_path);
            let (size, sha) = hash_regular_file_nofollow(&path).map_err(|error| {
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) {
                    RunFailure::new(
                        DeliveryPublishFailureKind::VerificationFailed,
                        format!(
                            "暂存文件回读校验失败：{}（{error}）",
                            file.relative_path
                        ),
                    )
                    .with_relative(&file.relative_path)
                } else {
                    io_failure(
                        error,
                        "回读暂存文件",
                        Some(&file.relative_path),
                        false,
                    )
                    .with_relative(&file.relative_path)
                }
            })?;
            if size != file.size_bytes || !sha.eq_ignore_ascii_case(&file.sha256) {
                return Err(RunFailure::new(
                    DeliveryPublishFailureKind::VerificationFailed,
                    format!(
                        "暂存文件回读校验失败：{}（期望 {} 字节/{}，实际 {} 字节/{}）",
                        file.relative_path, file.size_bytes, file.sha256, size, sha
                    ),
                )
                .with_relative(&file.relative_path));
            }
            if file.role == DeliveryPublishedFileRole::Manifest {
                let bytes = fs::read(&path).map_err(|error| {
                    io_failure(
                        error,
                        "回读清单文件",
                        Some(&file.relative_path),
                        false,
                    )
                    .with_relative(&file.relative_path)
                })?;
                let parsed: DeliveryManifest = serde_json::from_slice(&bytes).map_err(|error| {
                    RunFailure::new(
                        DeliveryPublishFailureKind::VerificationFailed,
                        format!("暂存 manifest.json 解析失败：{error}"),
                    )
                    .with_relative(&file.relative_path)
                })?;
                if parsed != self.plan.manifest {
                    return Err(RunFailure::new(
                        DeliveryPublishFailureKind::VerificationFailed,
                        "暂存 manifest.json 回读内容与输入清单不一致",
                    )
                    .with_relative(&file.relative_path));
                }
            }
            self.checkpoint(PackagePublishEvent {
                kind: PackagePublishEventKind::AfterVerifyFile,
                relative_path: Some(&file.relative_path),
                entry_id: file.entry_id.as_deref(),
                bytes_written: Some(size),
                total_bytes: Some(file.size_bytes),
                staging_dir: Some(staging.as_path()),
            })
            .map_err(|failure| {
                let failure = failure.with_relative(&file.relative_path);
                if failure.relative_path.is_none() {
                    failure.with_relative(&file.relative_path)
                } else {
                    failure
                }
            })?;
        }

        let reconnect_report = reconnect_delivery_manifest(&self.plan.manifest, &staging);
        let summary = summarize_reconnect(&reconnect_report);
        let all_reconnected = summary.all_reconnected;
        self.reconnect = Some(summary.clone());
        if !all_reconnected {
            let detail = summary
                .manifest_errors
                .first()
                .cloned()
                .unwrap_or_else(|| {
                    format!(
                        "未重连条目 {} 个，未解决 {} 个",
                        summary
                            .entries
                            .iter()
                            .filter(|entry| !entry.status.is_matched())
                            .count(),
                        summary.unresolved.len()
                    )
                });
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::VerificationFailed,
                format!("暂存交付包自动重连校验未通过：{detail}"),
            ));
        }
        Ok(())
    }

    fn write_reports_step(&mut self) -> Result<(), RunFailure> {
        let staging = self.staging_path.clone().ok_or_else(|| {
            RunFailure::new(DeliveryPublishFailureKind::IoError, "暂存目录未初始化")
        })?;
        self.targets = build_target_statuses(&self.export_checks);
        let reconnect = self.reconnect.clone().ok_or_else(|| {
            RunFailure::new(
                DeliveryPublishFailureKind::VerificationFailed,
                "写入报告前缺少自动重连校验结果",
            )
        })?;
        let manifest_sha256 = self.manifest_sha256.clone().ok_or_else(|| {
            RunFailure::new(
                DeliveryPublishFailureKind::VerificationFailed,
                "写入报告前缺少 manifest SHA-256",
            )
        })?;
        let extra_artifacts = self.extra_artifacts.clone();
        let mut report_files = vec![
            DELIVERY_RECONNECT_REPORT_JSON.to_string(),
            DELIVERY_RECONNECT_REPORT_TEXT.to_string(),
            DELIVERY_PUBLISH_REPORT_JSON.to_string(),
            DELIVERY_PUBLISH_REPORT_TEXT.to_string(),
        ];
        for extra in &extra_artifacts {
            report_files.push(extra.relative_path.clone());
            let sha = package_sha256_hex(&extra.bytes);
            self.files.push(DeliveryPublishedFile {
                relative_path: extra.relative_path.clone(),
                role: DeliveryPublishedFileRole::CompatibilityReport,
                size_bytes: extra.bytes.len() as u64,
                sha256: sha,
                entry_id: None,
                material_kind: None,
            });
        }
        self.sort_files();
        normalize_string_list(&mut report_files);
        self.report_files = report_files;

        let (automatic_recovery, manual_recovery) = success_recovery_steps();
        let notes = report_notes();
        let compatibility = DeliveryPackageCompatibilityReport {
            schema_version: DELIVERY_COMPATIBILITY_REPORT_SCHEMA_VERSION,
            package_schema_version: DELIVERY_PACKAGE_SCHEMA_VERSION,
            project_id: self.plan.manifest.project_id,
            project_name: self.plan.manifest.project_name.clone(),
            revision_id: self.plan.manifest.revision_id,
            revision_number: self.plan.manifest.revision_number,
            manifest_sha256: manifest_sha256.clone(),
            reconnect: reconnect.clone(),
            targets: self.targets.clone(),
            notes: notes.clone(),
        };

        let mut success_steps = self.steps.clone();
        for (step, detail) in [
            (
                DeliveryPublishStepId::WriteReports,
                "已写入 compatibility/reconnect-report.* 与 publish-report.*（仅相对路径）".to_string(),
            ),
            (
                DeliveryPublishStepId::Publish,
                "暂存校验完成后原子发布新交付包（默认不覆盖旧交付；显式 replace_existing 使用备份交换与回滚）".to_string(),
            ),
            (
                DeliveryPublishStepId::Cleanup,
                "无暂存残留（失败时由 Drop guard 清理暂存；显式替换成功时清理旧包备份）".to_string(),
            ),
        ] {
            if let Some(entry) = success_steps.iter_mut().find(|entry| entry.step == step) {
                entry.status = DeliveryPublishStepStatus::Completed;
                entry.detail = Some(detail);
            }
        }
        let success_report = DeliveryPublishReport {
            schema_version: DELIVERY_PUBLISH_REPORT_SCHEMA_VERSION,
            package_schema_version: DELIVERY_PACKAGE_SCHEMA_VERSION,
            status: DeliveryPublishStatus::Published,
            published: true,
            project_id: self.plan.manifest.project_id,
            project_name: self.plan.manifest.project_name.clone(),
            revision_id: self.plan.manifest.revision_id,
            revision_number: self.plan.manifest.revision_number,
            manifest_schema_version: self.plan.manifest.schema_version,
            manifest_sha256: Some(manifest_sha256),
            files: self.files.clone(),
            report_files: self.report_files.clone(),
            steps: success_steps.clone(),
            export_checks: self.export_checks.clone(),
            targets: self.targets.clone(),
            reconnect: Some(reconnect.clone()),
            failure: None,
            backup_leftover: None,
            warnings: Vec::new(),
            package_report_updated: true,
            package_report_stale: false,
            package_report_warning: None,
            automatic_recovery,
            manual_recovery,
            notes,
        };

        let mut files_to_write: Vec<(String, Vec<u8>)> = vec![
            (
                DELIVERY_RECONNECT_REPORT_JSON.to_string(),
                format!("{}\n", compatibility.to_json_pretty()).into_bytes(),
            ),
            (
                DELIVERY_RECONNECT_REPORT_TEXT.to_string(),
                compatibility.to_text().into_bytes(),
            ),
            (
                DELIVERY_PUBLISH_REPORT_JSON.to_string(),
                format!("{}\n", success_report.to_json_pretty()).into_bytes(),
            ),
            (
                DELIVERY_PUBLISH_REPORT_TEXT.to_string(),
                success_report.to_text().into_bytes(),
            ),
        ];
        for extra in &extra_artifacts {
            files_to_write.push((extra.relative_path.clone(), extra.bytes.clone()));
        }
        for (relative_path, content) in &files_to_write {
            self.write_bytes_file(
                relative_path,
                content,
                Some(PackagePublishEventKind::BeforeReportWrite),
                Some(PackagePublishEventKind::AfterReportWrite),
            )?;
        }
        // Read back all report files (JSON and text) byte-for-byte before
        // touching the target path, then re-parse the built-in JSON structures.
        for (relative_path, content) in &files_to_write {
            let path = staging_relative_path(&staging, relative_path);
            let written = fs::read(&path).map_err(|error| {
                io_failure(error, "回读报告文件", Some(relative_path), false)
                    .with_relative(relative_path)
            })?;
            if written != *content {
                return Err(RunFailure::new(
                    DeliveryPublishFailureKind::VerificationFailed,
                    format!("报告文件回读内容不一致：{relative_path}"),
                )
                .with_relative(relative_path));
            }
        }

        // Read back both JSON reports and ensure they deserialize to the exact
        // deterministic values written into the package before publishing.
        let compat_path = staging_relative_path(&staging, DELIVERY_RECONNECT_REPORT_JSON);
        let compat_bytes = fs::read(&compat_path).map_err(|error| {
            io_failure(
                error,
                "回读兼容性报告",
                Some(DELIVERY_RECONNECT_REPORT_JSON),
                false,
            )
            .with_relative(DELIVERY_RECONNECT_REPORT_JSON)
        })?;
        let parsed_compat: DeliveryPackageCompatibilityReport =
            serde_json::from_slice(&compat_bytes).map_err(|error| {
                RunFailure::new(
                    DeliveryPublishFailureKind::VerificationFailed,
                    format!("兼容性报告 JSON 回读解析失败：{error}"),
                )
                .with_relative(DELIVERY_RECONNECT_REPORT_JSON)
            })?;
        if parsed_compat != compatibility {
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::VerificationFailed,
                "兼容性报告回读内容与生成内容不一致",
            )
            .with_relative(DELIVERY_RECONNECT_REPORT_JSON));
        }
        let publish_path = staging_relative_path(&staging, DELIVERY_PUBLISH_REPORT_JSON);
        let publish_bytes = fs::read(&publish_path).map_err(|error| {
            io_failure(
                error,
                "回读发布报告",
                Some(DELIVERY_PUBLISH_REPORT_JSON),
                false,
            )
            .with_relative(DELIVERY_PUBLISH_REPORT_JSON)
        })?;
        let parsed_report: DeliveryPublishReport =
            serde_json::from_slice(&publish_bytes).map_err(|error| {
                RunFailure::new(
                    DeliveryPublishFailureKind::VerificationFailed,
                    format!("发布报告 JSON 回读解析失败：{error}"),
                )
                .with_relative(DELIVERY_PUBLISH_REPORT_JSON)
            })?;
        if parsed_report != success_report {
            return Err(RunFailure::new(
                DeliveryPublishFailureKind::VerificationFailed,
                "发布报告回读内容与生成内容不一致",
            )
            .with_relative(DELIVERY_PUBLISH_REPORT_JSON));
        }

        self.steps = success_steps;
        self.final_report = Some(success_report);
        Ok(())
    }

    fn unique_backup_path(&self, parent: &Path) -> Result<PathBuf, RunFailure> {
        for _ in 0..16 {
            let candidate = parent.join(format!(
                "{DELIVERY_BACKUP_PREFIX}{}{DELIVERY_BACKUP_SUFFIX}",
                Uuid::new_v4().simple()
            ));
            match fs::symlink_metadata(&candidate) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(candidate),
                Err(error) => {
                    return Err(io_failure(
                        error,
                        "检查旧交付备份路径",
                        None,
                        true,
                    ));
                }
                Ok(_) => continue,
            }
        }
        Err(RunFailure::new(
            DeliveryPublishFailureKind::IoError,
            "无法生成唯一旧交付备份路径",
        ))
    }

    fn rollback_backup(&mut self) -> io::Result<()> {
        let result = match self.backup.as_mut() {
            Some(guard) => guard.rollback(),
            None => Ok(()),
        };
        if result.is_ok() {
            self.backup = None;
        }
        result
    }

    fn rewrite_published_reports(
        &self,
        report: &DeliveryPublishReport,
    ) -> Result<(), &'static str> {
        let items = [
            (
                DELIVERY_PUBLISH_REPORT_JSON,
                format!("{}\n", report.to_json_pretty()),
            ),
            (DELIVERY_PUBLISH_REPORT_TEXT, report.to_text()),
        ];
        for (relative_path, content) in items {
            let destination = staging_relative_path(self.target, relative_path);
            rewrite_report_file(&destination, content.as_bytes(), self.file_mode)?;
            let readback = fs::read(&destination).map_err(|error| {
                if error.kind() == io::ErrorKind::PermissionDenied {
                    "permission_denied"
                } else {
                    "report_readback_failed"
                }
            })?;
            if readback != content.as_bytes() {
                return Err("report_readback_mismatch");
            }
        }
        Ok(())
    }

    fn record_backup_cleanup_failure(&mut self, backup_name: &str, warning: &str) {
        let Some(mut report) = self.final_report.clone() else {
            return;
        };
        report.warnings.push(warning.to_string());
        normalize_string_list(&mut report.warnings);
        report.backup_leftover = Some(backup_name.to_string());
        let cleanup_detail = format!(
            "旧交付备份清理失败，保留隐藏备份目录 {backup_name}；新交付已发布，旧交付仍完整保存在该备份中"
        );
        if let Some(step) = report
            .steps
            .iter_mut()
            .find(|step| step.step == DeliveryPublishStepId::Cleanup)
        {
            step.status = DeliveryPublishStepStatus::Failed;
            step.detail = Some(cleanup_detail);
        }
        report.manual_recovery.push(format!(
            "旧交付备份未能删除，仍保留在目标父目录的隐藏目录 {backup_name}（含完整旧交付）；确认新交付可用后可手动删除该备份，或按需恢复。"
        ));
        normalize_string_list(&mut report.manual_recovery);
        match self.rewrite_published_reports(&report) {
            Ok(()) => {
                report.package_report_updated = true;
                report.package_report_stale = false;
                report.package_report_warning = None;
            }
            Err(rewrite_code) => {
                let update_warning = format!(
                    "包内发布报告未能原子更新（{rewrite_code}，旧交付备份 {backup_name}）；包内文件仍为初始成功状态，请以本返回报告/warnings 为准并手动核对清理"
                );
                self.warnings.push(update_warning.clone());
                report.warnings.push(update_warning.clone());
                normalize_string_list(&mut report.warnings);
                report.package_report_updated = false;
                report.package_report_stale = true;
                report.package_report_warning = Some(update_warning);
                report.notes.push(format!(
                    "包内 compatibility/publish-report.json/.txt 未能更新：包内文件仍显示初始成功状态（Cleanup Completed、无 backup_leftover）；旧交付备份 {backup_name} 仍保留在目标父目录，请按返回报告 warnings 手动处理。"
                ));
                normalize_string_list(&mut report.notes);
            }
        }
        self.steps = report.steps.clone();
        self.final_report = Some(report);
    }

    fn map_publish_rename_error(error: io::Error, target: &Path) -> RunFailure {
        if is_disk_full(&error) {
            return RunFailure::new(
                DeliveryPublishFailureKind::DiskFull,
                format!("原子发布时磁盘空间不足：{error}"),
            );
        }
        if let Ok(metadata) = fs::symlink_metadata(target) {
            if metadata.file_type().is_dir() {
                return RunFailure::new(
                    DeliveryPublishFailureKind::OutputConflict,
                    "目标目录在发布期间已存在或非空，拒绝覆盖旧交付",
                );
            }
            return RunFailure::new(
                DeliveryPublishFailureKind::TargetBusy,
                "目标路径在发布期间被文件或符号链接占用",
            );
        }
        if error.kind() == io::ErrorKind::PermissionDenied
            || matches!(
                error.raw_os_error(),
                Some(1 | 5 | 13 | 16 | 20 | 21 | 26 | 30 | 32 | 33 | 39 | 66)
            )
        {
            return RunFailure::new(
                DeliveryPublishFailureKind::TargetBusy,
                format!("原子发布目标时目标被占用或不可写：{error}"),
            );
        }
        RunFailure::new(
            DeliveryPublishFailureKind::IoError,
            format!("原子发布暂存交付包失败：{error}"),
        )
    }

    fn publish_step(&mut self) -> Result<(), RunFailure> {
        let staging_path = self.staging_path.clone().ok_or_else(|| {
            RunFailure::new(DeliveryPublishFailureKind::IoError, "暂存目录未初始化")
        })?;
        set_mode(&staging_path, self.dir_mode).map_err(|error| {
            io_failure(
                error,
                "设置交付包目录权限",
                None,
                false,
            )
        })?;
        self.checkpoint(PackagePublishEvent {
            kind: PackagePublishEventKind::BeforeRename,
            relative_path: None,
            entry_id: None,
            bytes_written: None,
            total_bytes: None,
            staging_dir: Some(staging_path.as_path()),
        })?;

        let (parent, state) = inspect_target(self.target)?;
        self.parent = Some(parent.clone());
        match state {
            TargetState::Absent => {
                if let Err(error) = fs::rename(&staging_path, self.target) {
                    return Err(Self::map_publish_rename_error(error, self.target));
                }
                sync_parent_directory(&parent);
                if let Some(mut guard) = self.staging.take() {
                    guard.disarm();
                }
                self.replaced_existing = false;
                Ok(())
            }
            TargetState::ExistingDir => {
                if !self.options.replace_existing {
                    return Err(RunFailure::new(
                        DeliveryPublishFailureKind::OutputConflict,
                        "目标目录在发布期间已存在；默认拒绝覆盖旧交付",
                    ));
                }
                let backup = self.unique_backup_path(&parent)?;
                if let Err(error) = fs::rename(self.target, &backup) {
                    return Err(RunFailure::new(
                        if is_disk_full(&error) {
                            DeliveryPublishFailureKind::DiskFull
                        } else if error.kind() == io::ErrorKind::PermissionDenied
                            || error.raw_os_error() == Some(30)
                        {
                            DeliveryPublishFailureKind::TargetBusy
                        } else {
                            DeliveryPublishFailureKind::IoError
                        },
                        format!("移动旧交付到隐藏备份目录失败：{error}"),
                    ));
                }
                // Arm the RAII rollback guard immediately after target ->
                // backup succeeds. Hook errors/panics and later rename errors
                // restore the old package instead of losing it.
                self.backup = Some(BackupGuard::new(
                    backup.clone(),
                    self.target.to_path_buf(),
                    parent.clone(),
                ));
                sync_parent_directory(&parent);
                if let Err(failure) = self.checkpoint(PackagePublishEvent {
                    kind: PackagePublishEventKind::AfterBackupMove,
                    relative_path: None,
                    entry_id: None,
                    bytes_written: None,
                    total_bytes: None,
                    staging_dir: Some(staging_path.as_path()),
                }) {
                    let _ = self.rollback_backup();
                    return Err(failure);
                }
                if fs::symlink_metadata(self.target).is_ok() {
                    let _ = self.rollback_backup();
                    return Err(RunFailure::new(
                        DeliveryPublishFailureKind::OutputConflict,
                        "目标路径在备份交换期间被占用；旧交付备份未能自动回滚",
                    ));
                }
                if let Err(error) = fs::rename(&staging_path, self.target) {
                    let failure = Self::map_publish_rename_error(error, self.target);
                    let _ = self.rollback_backup();
                    return Err(failure);
                }
                sync_parent_directory(&parent);
                if let Some(mut guard) = self.staging.take() {
                    guard.disarm();
                }
                self.replaced_existing = true;
                if let Some(mut backup_guard) = self.backup.take() {
                    // The new package is published; disarm rollback before
                    // deleting/reporting the old backup so no unwind can ever
                    // move the backup back over the new target.
                    backup_guard.disarm();
                    let backup_path = backup_guard.path().to_path_buf();
                    let backup_name = backup_guard.file_name();
                    match remove_old_backup_dir(&backup_path) {
                        Ok(()) => {
                            sync_parent_directory(&parent);
                        }
                        Err(error) => {
                            let warning = format!(
                                "旧交付备份清理失败（{backup_name}）：{error}"
                            );
                            self.warnings.push(warning.clone());
                            self.record_backup_cleanup_failure(&backup_name, &warning);
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

fn hash_regular_file_nofollow(path: &Path) -> io::Result<(u64, String)> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "路径不是普通文件",
        ));
    }
    let mut file = open_read_nofollow(path)?;
    let opened = file.metadata()?;
    if !opened.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "打开的文件不是普通文件",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.dev() != opened.dev() || metadata.ino() != opened.ino() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "文件在检查与打开之间被替换",
            ));
        }
    }
    let mut hasher = PackageSha256::new();
    let mut buffer = [0u8; STREAM_CHUNK];
    let mut total: u64 = 0;
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        hasher.update(&buffer[..read]);
        total = total
            .checked_add(read as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "文件长度溢出"))?;
    }
    Ok((total, hex_bytes(&hasher.finalize())))
}

fn text_safe(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(&mut out, "\\u{{{:X}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn step_status_label(status: DeliveryPublishStepStatus) -> &'static str {
    match status {
        DeliveryPublishStepStatus::Pending => "pending",
        DeliveryPublishStepStatus::Completed => "completed",
        DeliveryPublishStepStatus::Failed => "failed",
        DeliveryPublishStepStatus::Skipped => "skipped",
    }
}

fn step_id_label(step: DeliveryPublishStepId) -> &'static str {
    match step {
        DeliveryPublishStepId::ValidateOptions => "validate_options",
        DeliveryPublishStepId::ValidateManifest => "validate_manifest",
        DeliveryPublishStepId::ValidateExports => "validate_exports",
        DeliveryPublishStepId::ValidateTarget => "validate_target",
        DeliveryPublishStepId::CreateStaging => "create_staging",
        DeliveryPublishStepId::CopyMedia => "copy_media",
        DeliveryPublishStepId::WriteExports => "write_exports",
        DeliveryPublishStepId::WriteManifest => "write_manifest",
        DeliveryPublishStepId::VerifyPayload => "verify_payload",
        DeliveryPublishStepId::WriteReports => "write_reports",
        DeliveryPublishStepId::Publish => "publish",
        DeliveryPublishStepId::Cleanup => "cleanup",
    }
}

fn role_label(role: DeliveryPublishedFileRole) -> &'static str {
    match role {
        DeliveryPublishedFileRole::Manifest => "manifest",
        DeliveryPublishedFileRole::Media => "media",
        DeliveryPublishedFileRole::ExportFcpxml => "export_fcpxml",
        DeliveryPublishedFileRole::ExportSrt => "export_srt",
        DeliveryPublishedFileRole::CompatibilityReport => "compatibility_report",
    }
}

fn format_label(format: DeliveryExportFormat) -> &'static str {
    match format {
        DeliveryExportFormat::Fcpxml => "fcpxml",
        DeliveryExportFormat::Srt => "srt",
    }
}

fn reconnect_status_label(status: DeliveryReconnectStatus) -> &'static str {
    match status {
        DeliveryReconnectStatus::Matched => "matched",
        DeliveryReconnectStatus::Missing => "missing",
        DeliveryReconnectStatus::SizeMismatch => "size_mismatch",
        DeliveryReconnectStatus::HashMismatch => "hash_mismatch",
        DeliveryReconnectStatus::NotRegularFile => "not_regular_file",
        DeliveryReconnectStatus::ReadError => "read_error",
        DeliveryReconnectStatus::InvalidRelativePath => "invalid_relative_path",
        DeliveryReconnectStatus::SymlinkEscape => "symlink_escape",
        DeliveryReconnectStatus::DuplicateEntry => "duplicate_entry",
        DeliveryReconnectStatus::InvalidEntry => "invalid_entry",
    }
}

fn target_label(target: DeliveryTargetId) -> &'static str {
    match target {
        DeliveryTargetId::FinalCutPro => "final_cut_pro",
        DeliveryTargetId::PremierePro => "premiere_pro",
        DeliveryTargetId::CapCut => "capcut",
    }
}

fn target_support_label(support: DeliveryTargetSupport) -> &'static str {
    match support {
        DeliveryTargetSupport::SupportedFileOnly => "supported_file_only",
        DeliveryTargetSupport::ManualOnly => "manual_only",
        DeliveryTargetSupport::Unsupported => "unsupported",
    }
}

fn target_mode_label(mode: DeliveryTargetMode) -> &'static str {
    match mode {
        DeliveryTargetMode::AutomaticFileOnly => "automatic_file_only",
        DeliveryTargetMode::Manual => "manual",
        DeliveryTargetMode::Unsupported => "unsupported",
    }
}

fn reopen_label(reopen: DeliveryReopenStatus) -> &'static str {
    match reopen {
        DeliveryReopenStatus::Unverified => "unverified",
        DeliveryReopenStatus::Unsupported => "unsupported",
    }
}

fn write_target_text(out: &mut String, target: &DeliveryTargetStatus) {
    let _ = writeln!(
        out,
        "  [{}] support={} mode={} reopen={}",
        target_label(target.target),
        target_support_label(target.support),
        target_mode_label(target.mode),
        reopen_label(target.reopen)
    );
    if !target.generated_files.is_empty() {
        let _ = writeln!(out, "    生成文件:");
        for file in &target.generated_files {
            let _ = writeln!(out, "      - {}", text_safe(file));
        }
    }
    for check in &target.file_checks {
        let _ = writeln!(
            out,
            "    文件校验: [{}] {} valid={} {}",
            format_label(check.format),
            text_safe(&check.relative_path),
            check.valid,
            text_safe(&check.summary)
        );
    }
    if !target.automatic.is_empty() {
        let _ = writeln!(out, "    自动:");
        for item in &target.automatic {
            let _ = writeln!(out, "      - {}", text_safe(item));
        }
    }
    if !target.manual.is_empty() {
        let _ = writeln!(out, "    手动:");
        for item in &target.manual {
            let _ = writeln!(out, "      - {}", text_safe(item));
        }
    }
    if !target.unsupported.is_empty() {
        let _ = writeln!(out, "    不支持/未验证:");
        for item in &target.unsupported {
            let _ = writeln!(out, "      - {}", text_safe(item));
        }
    }
    if !target.notes.is_empty() {
        let _ = writeln!(out, "    备注:");
        for note in &target.notes {
            let _ = writeln!(out, "      - {}", text_safe(note));
        }
    }
}

// ---------------------------------------------------------------------------
// SHA-256 (streaming, no extra dependency)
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

struct PackageSha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_bytes: u64,
}

impl PackageSha256 {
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

fn hex_bytes(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn package_sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = PackageSha256::new();
    hasher.update(bytes);
    hex_bytes(&hasher.finalize())
}
