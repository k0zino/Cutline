//! D01 fixed-version delivery bundle: one explicit revision packaged as
//! FCPXML + UTF-8 SRT + media manifest + per-object compatibility report +
//! version information, published through the existing T20-A/T20-B staged
//! manifest/publish pipeline.
//!
//! This module intentionally reuses:
//! - `export::snapshot` for the immutable fixed-revision view (never `current`);
//! - `export::delivery` for the portable manifest/reconnect rules;
//! - `export::package::render_delivery_package_exports` and
//!   `publish_delivery_package_with` for staged verification/publication;
//! - `render::export_fcpxml` / `render::export_srt` through the public wrapper.
//!
//! It does not modify `render.rs` or `reuse.rs`, does not invoke FFmpeg or the
//! preview worker, and never encodes the full timeline. The FCPXML references
//! point to the packaged media copies via same-host absolute `file://` URIs;
//! moving a package requires `relink_delivery_package_fcpxml` and validation
//! reports unresolved references instead of claiming portable success.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    fmt::Write as _,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    delivery::{
        DELIVERY_MANIFEST_SCHEMA_VERSION, DeliveryCollectionPlan, DeliveryEntry,
        DeliveryManifest, DeliveryReconnectStatus, DeliveryUnresolvedReason,
        collect_delivery_plan_from_snapshot,
        decode_delivery_file_uri, delivery_file_uri, reconnect_delivery_manifest,
        validate_portable_relative_path,
    },
    package::{
        DELIVERY_FCPXML_RELATIVE_PATH, DELIVERY_MANIFEST_FILENAME,
        DELIVERY_PUBLISH_REPORT_JSON, DELIVERY_PUBLISH_REPORT_TEXT,
        DELIVERY_RECONNECT_REPORT_JSON, DELIVERY_RECONNECT_REPORT_TEXT,
        DELIVERY_SRT_RELATIVE_PATH,
        DeliveryExportFileCheck, DeliveryExtraFile,
        DeliveryPackageCompatibilityReport, DeliveryPackageExports, DeliveryPackageOptions,
        DeliveryPackageReconnectSummary, DeliveryPublishError, DeliveryPublishFailureKind,
        DeliveryPublishReport, DeliveryPublishedFile, DeliveryPublishedFileRole, DeliveryTargetStatus,
        PublishedDeliveryPackage, preflight_delivery_error, publish_delivery_package_with,
        render_delivery_package_exports, summarize_reconnect,
    },
    snapshot::{
        EXPORT_SNAPSHOT_SCHEMA_VERSION, ExportSnapshot, SnapshotDeliveryStatus, SnapshotOptions,
        SnapshotSourceStatus, build_export_snapshot_for_revision_with_options,
    },
};
use crate::{
    project::Project,
    session::publish::sha256_hex,
    store::Workspace,
};

pub const DELIVERY_VERSION_INFO_RELATIVE_PATH: &str = "compatibility/version.json";
pub const DELIVERY_COMPATIBILITY_DETAIL_JSON: &str = "compatibility/compatibility-report.json";
pub const DELIVERY_COMPATIBILITY_DETAIL_TEXT: &str = "compatibility/compatibility-report.txt";
pub const DELIVERY_RELINK_REPORT_JSON: &str = "compatibility/relink-report.json";
pub const DELIVERY_RELINK_REPORT_TEXT: &str = "compatibility/relink-report.txt";

const PACKAGE_REFERENCE_SCHEMA_VERSION: u32 = 1;
const RELINK_REPORT_SCHEMA_VERSION: u32 = 1;
const KNOWN_COMPATIBILITY_REPORT_FILES: [&str; 9] = [
    "reconnect-report.json",
    "reconnect-report.txt",
    "publish-report.json",
    "publish-report.txt",
    "version.json",
    "compatibility-report.json",
    "compatibility-report.txt",
    "relink-report.json",
    "relink-report.txt",
];

// ---------------------------------------------------------------------------
// Fixed bundle public inputs / outputs
// ---------------------------------------------------------------------------

/// Options for [`publish_fixed_delivery_package`]. A fixed revision id is a
/// required argument; there is no `current` fallback.
#[derive(Clone)]
pub struct FixedDeliveryPackageOptions {
    pub replace_existing: bool,
    pub request_id: Option<String>,
    pub file_mode: Option<u32>,
    pub dir_mode: Option<u32>,
    pub fault_hook: Option<Arc<dyn super::package::DeliveryPublishHook>>,
    pub snapshot_options: SnapshotOptions,
}

impl Default for FixedDeliveryPackageOptions {
    fn default() -> Self {
        Self {
            replace_existing: false,
            request_id: None,
            file_mode: None,
            dir_mode: None,
            fault_hook: None,
            snapshot_options: SnapshotOptions::default(),
        }
    }
}

impl FixedDeliveryPackageOptions {
    pub fn new() -> Self {
        Self::default()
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

    pub fn with_hook(mut self, hook: Arc<dyn super::package::DeliveryPublishHook>) -> Self {
        self.fault_hook = Some(hook);
        self
    }

    pub fn with_start_time_ticks(mut self, start_time_ticks: i64) -> Self {
        self.snapshot_options = SnapshotOptions::at_start_time_ticks(start_time_ticks);
        self
    }
}

/// Successful fixed-version package publication result.
#[derive(Clone, Debug)]
pub struct FixedDeliveryPackageResult {
    pub published: PublishedDeliveryPackage,
    pub version_info: DeliveryPackageVersionInfo,
    pub compatibility: DeliveryPackageCompatibilityDetail,
}

// ---------------------------------------------------------------------------
// Compatibility / version info types (portable JSON, no local abs paths)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryVersionSequence {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub frames: i64,
    pub last_frame: i64,
    pub start_time_ticks: i64,
    pub time_representable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryVersionCounts {
    pub materials: usize,
    pub media_entries: usize,
    pub clips: usize,
    pub overlays: usize,
    pub captions: usize,
    pub cues: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryVersionExportHashes {
    pub fcpxml_sha256: String,
    pub srt_sha256: String,
}

/// Version information written into `compatibility/version.json` so the
/// delivered package can be traced to one fixed revision and snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPackageVersionInfo {
    pub schema_version: u32,
    pub package_schema_version: u32,
    pub manifest_schema_version: u32,
    pub export_snapshot_schema_version: u32,
    pub producer: String,
    pub project_id: Uuid,
    pub project_name: String,
    pub revision_id: Uuid,
    pub revision_number: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_revision_id: Option<Uuid>,
    pub revision_actor: String,
    pub sequence: DeliveryVersionSequence,
    pub snapshot_sha256: String,
    pub manifest_sha256: String,
    pub exports: DeliveryVersionExportHashes,
    pub counts: DeliveryVersionCounts,
    pub deterministic: bool,
    pub notes: Vec<String>,
}

impl DeliveryPackageVersionInfo {
    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryDtdStatus {
    /// Always false: this Rust packaging path never runs the Apple DTD.
    pub checked: bool,
    /// `unverified_missing_local_dtd` or `unverified_local_dtd_available`.
    pub status: String,
    pub message: String,
}

impl DeliveryDtdStatus {
    pub fn unverified_current_host() -> Self {
        let env_present = std::env::var_os("FCPXML_DTD")
            .map(PathBuf::from)
            .is_some_and(|path| path.is_file());
        let common_present = Path::new(
            "/Applications/Final Cut Pro Creator Studio.app/Contents/Frameworks/Interchange.framework/Versions/A/Resources/FCPXMLv1_10.dtd",
        )
        .is_file();
        let present = env_present || common_present;
        Self {
            checked: false,
            status: if present {
                "unverified_local_dtd_available".to_string()
            } else {
                "unverified_missing_local_dtd".to_string()
            },
            message: if present {
                "检测到本机可能有 Apple FCPXMLv1_10.dtd，但 Rust 打包过程未执行 DTD 校验（仅完成 XML 良构/结构轻量校验）；请在目标主机运行 scripts/verify_fcpxml.py --dtd <路径> 记录实际结果，不能把本报告当作 DTD 通过。".to_string()
            } else {
                "本机未提供 Apple FCPXMLv1_10.dtd，Rust 打包过程未执行 DTD 校验（仅完成 XML 良构/结构轻量校验）；请在有 DTD 的主机运行 scripts/verify_fcpxml.py --dtd <路径>，DTD 实际状态为未校验/缺失，不是通过。".to_string()
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryMarkerCompatibility {
    pub model_supports_markers: bool,
    pub xml_markers_emitted: usize,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryXmlReferenceSummary {
    pub total: usize,
    pub resolved: usize,
    pub all_resolved: bool,
    pub inside_package_root: bool,
    pub checked_against: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryObjectCompatibility {
    /// `material`, `clip`, `overlay`, `caption` or `cue`.
    pub object_kind: String,
    pub object_id: String,
    pub label: String,
    pub delivery_status: SnapshotDeliveryStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub emitted_in_fcpxml: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<String>,
}

/// Per-object compatibility document written into the package next to the
/// FCPXML/SRT/manifest/version info.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPackageCompatibilityDetail {
    pub schema_version: u32,
    pub package_schema_version: u32,
    pub project_id: Uuid,
    pub project_name: String,
    pub revision_id: Uuid,
    pub revision_number: usize,
    pub format_version: Option<String>,
    pub file_layer_only: bool,
    pub real_final_cut_pro_verified: bool,
    pub dtd: DeliveryDtdStatus,
    pub markers: DeliveryMarkerCompatibility,
    pub xml_references: DeliveryXmlReferenceSummary,
    pub objects: Vec<DeliveryObjectCompatibility>,
    pub gaps: Vec<String>,
    pub unsupported: Vec<String>,
    pub notes: Vec<String>,
}

impl DeliveryPackageCompatibilityDetail {
    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "交付包逐对象兼容性报告 (schema {} / package schema {})",
            self.schema_version, self.package_schema_version
        );
        let _ = writeln!(
            out,
            "项目: {} · {} · 固定版本: {} (#{})",
            self.project_id,
            text_safe(&self.project_name),
            self.revision_id,
            self.revision_number
        );
        let _ = writeln!(
            out,
            "层级: {}（真实 Final Cut Pro 导入/修改/重开未验证）",
            if self.real_final_cut_pro_verified {
                "真机已验证"
            } else {
                "仅文件层"
            }
        );
        let _ = writeln!(out, "FCPXML 格式版本: {}", self.format_version.as_deref().unwrap_or("-"));
        let _ = writeln!(
            out,
            "DTD 状态: status={} checked={} :: {}",
            text_safe(&self.dtd.status),
            self.dtd.checked,
            text_safe(&self.dtd.message)
        );
        let _ = writeln!(
            out,
            "同步 marker: model_supports={} xml_markers_emitted={} :: {}",
            self.markers.model_supports_markers,
            self.markers.xml_markers_emitted,
            text_safe(&self.markers.message)
        );
        let _ = writeln!(
            out,
            "XML 媒体引用: {}/{} resolved all_resolved={} inside_package_root={} ({})",
            self.xml_references.resolved,
            self.xml_references.total,
            self.xml_references.all_resolved,
            self.xml_references.inside_package_root,
            text_safe(&self.xml_references.checked_against)
        );
        let _ = writeln!(out, "逐对象兼容性 ({}):", self.objects.len());
        for object in &self.objects {
            let reason = object
                .reason
                .as_deref()
                .map(|reason| format!(" reason={}", text_safe(reason)))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "  [{}] {} {} status={} emitted_in_fcpxml={}{}",
                object.object_kind,
                object.object_id,
                text_safe(&object.label),
                status_label(object.delivery_status),
                object.emitted_in_fcpxml,
                reason
            );
            for detail in &object.details {
                let _ = writeln!(out, "    - {}", text_safe(detail));
            }
        }
        let _ = writeln!(out, "缺口 ({}):", self.gaps.len());
        for gap in &self.gaps {
            let _ = writeln!(out, "  - {}", text_safe(gap));
        }
        let _ = writeln!(out, "不支持/未验证 ({}):", self.unsupported.len());
        for item in &self.unsupported {
            let _ = writeln!(out, "  - {}", text_safe(item));
        }
        let _ = writeln!(out, "备注:");
        for note in &self.notes {
            let _ = writeln!(out, "  - {}", text_safe(note));
        }
        out
    }
}

fn status_label(status: SnapshotDeliveryStatus) -> &'static str {
    match status {
        SnapshotDeliveryStatus::Editable => "editable",
        SnapshotDeliveryStatus::External => "external",
        SnapshotDeliveryStatus::PartialRender => "partial_render",
        SnapshotDeliveryStatus::Undelivered => "undelivered",
    }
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

// ---------------------------------------------------------------------------
// Fixed package publish
// ---------------------------------------------------------------------------

/// Publish one explicit fixed revision as a self-contained, verifiable and
/// reconnectable delivery package. Never reads `project.current`, never calls
/// FFmpeg/preview worker, never encodes the film, and never overwrites an
/// existing target unless explicitly requested (with backup rollback).
pub fn publish_fixed_delivery_package(
    workspace: &Workspace,
    project: &Project,
    revision_id: Uuid,
    target: &Path,
    options: FixedDeliveryPackageOptions,
) -> Result<FixedDeliveryPackageResult, DeliveryPublishError> {
    let Some(revision) = project.revisions.iter().find(|revision| revision.id == revision_id) else {
        return Err(preflight_delivery_error(
            DeliveryPublishFailureKind::RevisionNotFound,
            format!("找不到要导出的固定版本 {revision_id}；不会跟随 current 自动换版"),
            project.id,
            &project.name,
            revision_id,
            0,
            DELIVERY_MANIFEST_SCHEMA_VERSION,
        ));
    };

    let snapshot = build_export_snapshot_for_revision_with_options(
        workspace,
        project,
        revision_id,
        options.snapshot_options,
    )
    .map_err(|error| {
        preflight_delivery_error(
            DeliveryPublishFailureKind::RevisionNotFound,
            format!("无法为固定版本 {revision_id} 建立只读导出快照：{error}"),
            project.id,
            &project.name,
            revision_id,
            0,
            DELIVERY_MANIFEST_SCHEMA_VERSION,
        )
    })?;
    let plan = collect_delivery_plan_from_snapshot(&snapshot);
    if !plan.manifest.unresolved_sources.is_empty() {
        let dangling = plan
            .manifest
            .unresolved_sources
            .iter()
            .any(|source| source.reason == DeliveryUnresolvedReason::DanglingReference);
        let kind = if dangling {
            DeliveryPublishFailureKind::InvalidManifest
        } else {
            DeliveryPublishFailureKind::SourceMissing
        };
        let first = &plan.manifest.unresolved_sources[0];
        let message = format!(
            "固定版本 {revision_id} 有 {} 个未解决/缺失素材引用，禁止发布为成功（首先：{}）",
            plan.manifest.unresolved_sources.len(),
            first.logical_name
        );
        return Err(preflight_delivery_error(
            kind,
            message,
            project.id,
            &project.name,
            revision.id,
            revision.number,
            plan.manifest.schema_version,
        ));
    }

    if let Err(message) = validate_fixed_target_against_data(
        workspace,
        project,
        &snapshot,
        &plan,
        target,
        options.replace_existing,
    ) {
        return Err(preflight_delivery_error(
            DeliveryPublishFailureKind::InvalidTarget,
            message,
            project.id,
            &project.name,
            revision.id,
            revision.number,
            plan.manifest.schema_version,
        ));
    }

    let exports = render_delivery_package_exports(workspace, project, revision);
    let base_fcpxml = exports
        .fcpxml
        .unwrap_or_else(|| crate::render::export_fcpxml(workspace, project, revision));
    let srt = exports
        .srt
        .unwrap_or_else(|| crate::render::export_srt(revision));

    let absolute_target = if target.is_absolute() {
        target.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|dir| dir.join(target))
            .unwrap_or_else(|_| target.to_path_buf())
    };
    let source_map = build_source_to_entry_map(&snapshot, &plan);
    let mut rewrite_error: Option<String> = None;
    let rewritten = rewrite_fcpxml_media_refs(&base_fcpxml, |old_src| {
        match map_rendered_media_uri(old_src, &source_map, &plan) {
            Ok(relative_path) => {
                let new_uri = delivery_file_uri(&absolute_target.join(&relative_path));
                Ok((new_uri, Some(relative_path)))
            }
            Err(error) => {
                if rewrite_error.is_none() {
                    rewrite_error = Some(error.clone());
                }
                Err(error)
            }
        }
    });
    let (rewritten_fcpxml, _rewritten_used) = match rewritten {
        Ok(result) => result,
        Err(error) => {
            return Err(preflight_delivery_error(
                DeliveryPublishFailureKind::InvalidExport,
                format!("无法把 FCPXML 媒体引用映射到交付包内媒体：{error}"),
                project.id,
                &project.name,
                revision.id,
                revision.number,
                plan.manifest.schema_version,
            ));
        }
    };
    if let Some(error) = rewrite_error {
        return Err(preflight_delivery_error(
            DeliveryPublishFailureKind::InvalidExport,
            format!("无法把 FCPXML 媒体引用映射到交付包内媒体：{error}"),
            project.id,
            &project.name,
            revision.id,
            revision.number,
            plan.manifest.schema_version,
        ));
    }
    let (fcpxml, merged_alias_resources) = match deduplicate_fcpxml_media_resources(&rewritten_fcpxml) {
        Ok(result) => result,
        Err(error) => {
            return Err(preflight_delivery_error(
                DeliveryPublishFailureKind::InvalidExport,
                format!("FCPXML 物理别名资源去重失败：{error}"),
                project.id,
                &project.name,
                revision.id,
                revision.number,
                plan.manifest.schema_version,
            ));
        }
    };
    let final_media_refs = extract_fcpxml_media_refs(&fcpxml);
    let mut used_relative_paths: Vec<String> = Vec::new();
    for media_ref in &final_media_refs {
        let Ok((_, raw_path)) = decode_uri_path_for_check(&media_ref.src) else {
            return Err(preflight_delivery_error(
                DeliveryPublishFailureKind::InvalidExport,
                "FCPXML 媒体引用 URI 无法解码".to_string(),
                project.id,
                &project.name,
                revision.id,
                revision.number,
                plan.manifest.schema_version,
            ));
        };
        let Ok(entry) = match_entry_for_uri(&plan.manifest, &raw_path) else {
            return Err(preflight_delivery_error(
                DeliveryPublishFailureKind::InvalidExport,
                "FCPXML 媒体引用无法映射到交付清单条目".to_string(),
                project.id,
                &project.name,
                revision.id,
                revision.number,
                plan.manifest.schema_version,
            ));
        };
        if used_relative_paths.contains(&entry.relative_path) {
            return Err(preflight_delivery_error(
                DeliveryPublishFailureKind::InvalidExport,
                "FCPXML 去重后仍存在重复的包内媒体引用".to_string(),
                project.id,
                &project.name,
                revision.id,
                revision.number,
                plan.manifest.schema_version,
            ));
        }
        used_relative_paths.push(entry.relative_path.clone());
    }
    let _ = merged_alias_resources;

    let manifest_json = {
        let mut text = match serde_json::to_string_pretty(&plan.manifest) {
            Ok(text) => text,
            Err(error) => {
                return Err(preflight_delivery_error(
                    DeliveryPublishFailureKind::InvalidManifest,
                    format!("交付清单序列化失败：{error}"),
                    project.id,
                    &project.name,
                    revision.id,
                    revision.number,
                    plan.manifest.schema_version,
                ));
            }
        };
        text.push('\n');
        text
    };
    let manifest_sha256 = sha256_hex(manifest_json.as_bytes());
    let fcpxml_sha256 = sha256_hex(fcpxml.as_bytes());
    let srt_sha256 = sha256_hex(srt.as_bytes());
    let snapshot_sha256 = match serde_json::to_vec(&snapshot) {
        Ok(bytes) => sha256_hex(&bytes),
        Err(_) => String::new(),
    };
    let format_version = extract_fcpxml_version(&fcpxml);
    let marker_count = count_xml_elements(&fcpxml, "marker");
    let refs_summary = DeliveryXmlReferenceSummary {
        total: used_relative_paths.len(),
        resolved: used_relative_paths.len(),
        all_resolved: true,
        inside_package_root: true,
        checked_against: "planned_package_entries_and_staged_media_hashes".to_string(),
    };

    let version_info = build_version_info(
        &snapshot,
        &plan.manifest,
        &snapshot_sha256,
        &manifest_sha256,
        &fcpxml_sha256,
        &srt_sha256,
    );
    let compatibility = build_compatibility_detail(
        &snapshot,
        &plan,
        &used_relative_paths,
        &format_version,
        marker_count,
        refs_summary,
    );

    let extra_files = vec![
        DeliveryExtraFile::new(
            DELIVERY_VERSION_INFO_RELATIVE_PATH,
            format!("{}\n", version_info.to_json_pretty()).into_bytes(),
        ),
        DeliveryExtraFile::new(
            DELIVERY_COMPATIBILITY_DETAIL_JSON,
            format!("{}\n", compatibility.to_json_pretty()).into_bytes(),
        ),
        DeliveryExtraFile::new(
            DELIVERY_COMPATIBILITY_DETAIL_TEXT,
            compatibility.to_text().into_bytes(),
        ),
    ];

    let mut package_options = DeliveryPackageOptions::new()
        .with_exports(DeliveryPackageExports::new().with_fcpxml(fcpxml).with_srt(srt))
        .with_extra_files(extra_files)
        .with_replace_existing(options.replace_existing);
    if let Some(request_id) = options.request_id {
        package_options = package_options.with_request_id(request_id);
    }
    if let Some(file_mode) = options.file_mode {
        package_options = package_options.with_file_mode(file_mode);
    }
    if let Some(dir_mode) = options.dir_mode {
        package_options = package_options.with_dir_mode(dir_mode);
    }
    if let Some(hook) = options.fault_hook {
        package_options = package_options.with_hook(hook);
    }

    let published = publish_delivery_package_with(&plan, target, package_options)?;
    let post_validation = validate_delivery_package_references(&published.root);
    if !post_validation.portable_after_relocation {
        return Err(preflight_delivery_error(
            DeliveryPublishFailureKind::VerificationFailed,
            "发布后复核 FCPXML 媒体引用未全部解析到包内实际媒体；请查看包内兼容性报告并重新发布",
            project.id,
            &project.name,
            revision.id,
            revision.number,
            plan.manifest.schema_version,
        ));
    }
    Ok(FixedDeliveryPackageResult { published, version_info, compatibility })
}

fn absolute_lexical_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|dir| dir.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn resolve_target_path_for_guard(target: &Path) -> Result<PathBuf, String> {
    if target.as_os_str().is_empty() {
        return Err("目标路径为空".to_string());
    }
    if target
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err("目标路径包含 .. 父目录段，拒绝危险路径".to_string());
    }
    if target.file_name().is_none()
        || !matches!(target.components().next_back(), Some(Component::Normal(_)))
    {
        return Err("目标路径最后一部分必须是普通目录名".to_string());
    }
    let absolute = absolute_lexical_path(target);
    // Reject any existing symlink component (target itself or any ancestor).
    let mut current = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::RootDir | Component::Prefix(_) => {
                current.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                return Err("目标路径包含 .. 父目录段，拒绝危险路径".to_string());
            }
            Component::Normal(name) => {
                current.push(name);
                if let Ok(metadata) = fs::symlink_metadata(&current) {
                    if metadata.file_type().is_symlink() {
                        return Err("目标路径包含符号链接组件/危险链接，拒绝发布".to_string());
                    }
                }
            }
        }
    }
    if let Ok(metadata) = fs::symlink_metadata(&absolute) {
        if metadata.file_type().is_symlink() {
            return Err("目标是符号链接，拒绝发布或覆盖".to_string());
        }
        return fs::canonicalize(&absolute)
            .map_err(|error| format!("无法规范化目标路径：{error}"));
    }
    let mut probe = absolute.clone();
    let mut suffix = Vec::new();
    while fs::symlink_metadata(&probe).is_err() {
        let Some(name) = probe.file_name().map(|name| name.to_os_string()) else {
            break;
        };
        suffix.push(name);
        if !probe.pop() {
            break;
        }
    }
    let mut resolved = fs::canonicalize(&probe).unwrap_or(probe);
    for name in suffix.into_iter().rev() {
        resolved.push(name);
    }
    Ok(resolved)
}

#[cfg(unix)]
fn file_identity_key(metadata: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn file_identity_key(_metadata: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

struct ProtectedTargets {
    /// Project data roots: reject target equal, inside, or ancestor of these.
    data_roots: Vec<PathBuf>,
    /// Bound roots (for example project.workspace_dir): reject target equal or
    /// ancestor only; safe authorized subdirectories inside remain allowed.
    exact_roots: Vec<PathBuf>,
    /// Bound source files/directories: reject target equal/inside/containing.
    files: Vec<PathBuf>,
    file_identities: BTreeSet<(u64, u64)>,
}

impl ProtectedTargets {
    fn new(workspace: &Workspace, project: &Project, snapshot: &ExportSnapshot, plan: &DeliveryCollectionPlan) -> Self {
        let mut data_roots = Vec::new();
        let mut exact_roots = Vec::new();
        let mut files = Vec::new();
        let mut file_identities = BTreeSet::new();
        let push_root = |list: &mut Vec<PathBuf>, path: &Path| {
            let lexical = absolute_lexical_path(path);
            if !list.contains(&lexical) {
                list.push(lexical);
            }
            let canonical = fs::canonicalize(path).unwrap_or_else(|_| absolute_lexical_path(path));
            if !list.contains(&canonical) {
                list.push(canonical);
            }
        };
        // Current project data directory, data directory, projects/ directory and
        // every sibling project entry under projects/.
        push_root(&mut data_roots, &workspace.dir);
        if let Some(projects_dir) = workspace.dir.parent() {
            push_root(&mut data_roots, projects_dir);
            if let Ok(entries) = fs::read_dir(projects_dir) {
                for entry in entries.flatten() {
                    push_root(&mut data_roots, &entry.path());
                }
            }
            if let Some(data_dir) = projects_dir.parent() {
                push_root(&mut data_roots, data_dir);
            }
        }
        if let Some(workspace_dir) = &project.workspace_dir {
            push_root(&mut exact_roots, workspace_dir);
        }
        let mut push_file = |path: &Path| {
            if path.as_os_str().is_empty() {
                return;
            }
            let lexical = absolute_lexical_path(path);
            if !files.contains(&lexical) {
                files.push(lexical.clone());
            }
            if let Ok(canonical) = fs::canonicalize(path) {
                if !files.contains(&canonical) {
                    files.push(canonical.clone());
                }
                if let Ok(metadata) = fs::metadata(&canonical) {
                    if metadata.is_dir() {
                        push_root(&mut data_roots, &canonical);
                    } else if let Some(identity) = file_identity_key(&metadata) {
                        file_identities.insert(identity);
                    }
                }
            } else if let Ok(metadata) = fs::metadata(&lexical) {
                if metadata.is_dir() {
                    push_root(&mut data_roots, &lexical);
                } else if let Some(identity) = file_identity_key(&metadata) {
                    file_identities.insert(identity);
                }
            }
        };
        if let Some(workspace_dir) = &project.workspace_dir {
            for relative in &project.workspace_files {
                push_file(&workspace_dir.join(relative));
            }
        }
        for asset in &project.assets {
            if let Some(external) = &asset.external_path {
                push_file(external);
            }
            if let (Some(root), Some(relative)) = (&project.workspace_dir, &asset.workspace_rel) {
                push_file(&root.join(relative));
            }
            push_file(
                &workspace
                    .dir
                    .join("media")
                    .join(format!("{}.{}", asset.id, asset.extension)),
            );
        }
        for artwork in &project.artwork {
            if let (Some(root), Some(relative)) = (&project.workspace_dir, &artwork.workspace_rel) {
                push_file(&root.join(relative));
            }
            push_file(&workspace.dir.join("artwork").join(format!("{}.jpg", artwork.id)));
        }
        for sound in &project.sounds {
            if let (Some(root), Some(relative)) = (&project.workspace_dir, &sound.workspace_rel) {
                push_file(&root.join(relative));
            }
            push_file(&workspace.sound_path(sound.id));
        }
        for material in &snapshot.materials {
            if let Some(path) = &material.original_path {
                push_file(path);
            }
            if let Some(path) = &material.normalized_path {
                push_file(path);
            }
            if let Some(path) = &material.resolved_path {
                push_file(path);
            }
            push_file(&material.path);
        }
        for source in plan.sources.values() {
            push_file(source);
        }
        Self { data_roots, exact_roots, files, file_identities }
    }

    fn check_overlap(&self, target: &Path) -> Result<(), String> {
        for root in &self.data_roots {
            if target == root || target.starts_with(root) || root.starts_with(target) {
                return Err("目标目录与项目数据目录（data/projects/当前或兄弟项目/账本/预览）重叠，拒绝覆盖或写入项目数据".to_string());
            }
        }
        for root in &self.exact_roots {
            // Target may live in an authorized subdirectory of a bound root,
            // but may not be/contain/overwrite the root itself or an ancestor.
            if target == root || root.starts_with(target) {
                return Err("目标目录等于或覆盖已绑定的用户素材根目录/祖先，拒绝覆盖用户源素材目录".to_string());
            }
        }
        for file in &self.files {
            if target == file || target.starts_with(file) || file.starts_with(target) {
                return Err("目标目录与绑定素材源路径/目录重叠（包含或等于源素材/原片/规范化副本/别名），拒绝覆盖".to_string());
            }
        }
        Ok(())
    }

    fn check_existing_tree_aliases(&self, target: &Path) -> Result<(), String> {
        if fs::symlink_metadata(target).is_err() {
            return Ok(());
        }
        let mut stack = vec![target.to_path_buf()];
        while let Some(directory) = stack.pop() {
            let entries = fs::read_dir(&directory)
                .map_err(|error| format!("无法检查目标目录内容：{error}"))?;
            for entry in entries {
                let entry = entry.map_err(|error| format!("无法读取目标目录项：{error}"))?;
                let path = entry.path();
                let metadata = fs::symlink_metadata(&path)
                    .map_err(|error| format!("无法检查目标目录项属性：{error}"))?;
                if metadata.file_type().is_symlink() {
                    return Err("既有目标目录包含符号链接，拒绝显式覆盖".to_string());
                }
                if metadata.file_type().is_dir() {
                    stack.push(path);
                } else if metadata.file_type().is_file() {
                    if let Some(identity) = file_identity_key(&metadata) {
                        if self.file_identities.contains(&identity) {
                            return Err("既有目标目录包含绑定源素材的硬链接/同一 inode 别名，拒绝覆盖".to_string());
                        }
                    }
                } else {
                    return Err("既有目标目录包含非普通文件/目录，拒绝显式覆盖".to_string());
                }
            }
        }
        Ok(())
    }
}

fn validate_owned_delivery_package(
    project: &Project,
    target: &Path,
    protected: &ProtectedTargets,
) -> Result<(), String> {
    protected.check_existing_tree_aliases(target)?;
    let manifest_path = target.join(DELIVERY_MANIFEST_FILENAME);
    let manifest_meta = fs::symlink_metadata(&manifest_path)
        .map_err(|_| "既有目标不是可确认的已发布交付包（缺少安全 manifest.json），拒绝显式覆盖".to_string())?;
    if manifest_meta.file_type().is_symlink() || !manifest_meta.is_file() {
        return Err("既有目标的 manifest.json 不是普通文件，拒绝显式覆盖".to_string());
    }
    let manifest_bytes = fs::read(&manifest_path)
        .map_err(|error| format!("无法读取既有 manifest.json：{error}"))?;
    let manifest: DeliveryManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|_| "既有目标 manifest.json 无效，拒绝把用户目录当旧交付覆盖".to_string())?;
    if manifest.schema_version != DELIVERY_MANIFEST_SCHEMA_VERSION {
        return Err("既有目标交付清单 schema 不受支持，拒绝显式覆盖".to_string());
    }
    if manifest.project_id != project.id {
        return Err("既有目标属于其他项目的交付包，拒绝覆盖".to_string());
    }
    let allowed_root_names = ["manifest.json", "compatibility", "exports", "media", "sounds", "artwork"];
    let allowed_compat_names = [
        "reconnect-report.json",
        "reconnect-report.txt",
        "publish-report.json",
        "publish-report.txt",
        "version.json",
        "compatibility-report.json",
        "compatibility-report.txt",
        "relink-report.json",
        "relink-report.txt",
    ];
    for entry in fs::read_dir(target).map_err(|error| format!("无法读取既有目标目录：{error}"))? {
        let entry = entry.map_err(|error| format!("无法读取既有目标目录项：{error}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !allowed_root_names.contains(&name.as_str()) {
            return Err("既有目标包含未归属的根目录/文件，拒绝显式覆盖".to_string());
        }
    }
    let manifest_paths: BTreeSet<&str> = manifest.entries.iter().map(|entry| entry.relative_path.as_str()).collect();
    let mut walk_stack = vec![target.to_path_buf()];
    while let Some(directory) = walk_stack.pop() {
        for entry in fs::read_dir(&directory).map_err(|error| format!("无法读取既有目标目录：{error}"))? {
            let entry = entry.map_err(|error| format!("无法读取既有目标目录项：{error}"))?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| format!("无法检查既有目标文件属性：{error}"))?;
            if metadata.file_type().is_symlink() {
                return Err("既有目标包含符号链接，拒绝显式覆盖".to_string());
            }
            let relative = path
                .strip_prefix(target)
                .map_err(|_| "既有目标路径越界，拒绝显式覆盖".to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            if metadata.is_dir() {
                if relative == "compatibility" || relative == "exports" || relative == "media" || relative == "sounds" || relative == "artwork" {
                    walk_stack.push(path);
                    continue;
                }
                if relative.starts_with("media/")
                    || relative.starts_with("sounds/")
                    || relative.starts_with("artwork/")
                    || relative == "media"
                    || relative == "sounds"
                    || relative == "artwork"
                {
                    walk_stack.push(path);
                    continue;
                }
                return Err("既有目标包含未知子目录，拒绝显式覆盖".to_string());
            }
            if !metadata.is_file() {
                return Err("既有目标包含非普通文件，拒绝显式覆盖".to_string());
            }
            match relative.as_str() {
                "manifest.json" => {}
                path if path.starts_with("media/")
                    || path.starts_with("sounds/")
                    || path.starts_with("artwork/") => {
                    if !manifest_paths.contains(path) {
                        return Err("既有目标媒体目录包含未登记文件，拒绝显式覆盖".to_string());
                    }
                }
                "exports/handoff.fcpxml" | "exports/handoff.srt" => {}
                path if path.starts_with("exports/") => {
                    return Err("既有目标 exports 目录包含未归属文件，拒绝显式覆盖".to_string());
                }
                path if path.starts_with("compatibility/") => {
                    let Some(name) = path.strip_prefix("compatibility/") else {
                        return Err("既有目标兼容性目录路径无效，拒绝显式覆盖".to_string());
                    };
                    if !allowed_compat_names.contains(&name) {
                        return Err("既有目标 compatibility 目录包含未归属文件，拒绝显式覆盖".to_string());
                    }
                }
                _ => return Err("既有目标包含未归属文件，拒绝显式覆盖".to_string()),
            }
        }
    }
    for entry in &manifest.entries {
        let path = target.join(&entry.relative_path);
        let metadata = fs::symlink_metadata(&path)
            .map_err(|_| "既有交付包缺少清单登记的媒体文件，拒绝显式覆盖".to_string())?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err("既有交付包登记的媒体文件不是普通文件，拒绝显式覆盖".to_string());
        }
    }
    let publish_path = target.join(DELIVERY_PUBLISH_REPORT_JSON);
    let publish_meta = fs::symlink_metadata(&publish_path)
        .map_err(|_| "既有目标缺少发布报告，拒绝把普通目录当旧导出覆盖".to_string())?;
    if publish_meta.file_type().is_symlink() || !publish_meta.is_file() {
        return Err("既有目标发布报告不是普通文件，拒绝显式覆盖".to_string());
    }
    let publish_bytes = fs::read(&publish_path)
        .map_err(|error| format!("无法读取既有发布报告：{error}"))?;
    let publish_report: DeliveryPublishReport = serde_json::from_slice(&publish_bytes)
        .map_err(|_| "既有目标发布报告无效，拒绝显式覆盖".to_string())?;
    if !publish_report.published || publish_report.project_id != project.id {
        return Err("既有目标不是本项目的已发布交付包，拒绝显式覆盖".to_string());
    }
    Ok(())
}

fn validate_fixed_target_against_data(
    workspace: &Workspace,
    project: &Project,
    snapshot: &ExportSnapshot,
    plan: &DeliveryCollectionPlan,
    target: &Path,
    replace_existing: bool,
) -> Result<(), String> {
    let target_path = resolve_target_path_for_guard(target)?;
    let protected = ProtectedTargets::new(workspace, project, snapshot, plan);
    protected.check_overlap(&target_path)?;
    if replace_existing && fs::symlink_metadata(&target_path).is_ok() {
        let metadata = fs::symlink_metadata(&target_path)
            .map_err(|error| format!("无法检查目标路径：{error}"))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err("目标路径已存在但不是普通目录，拒绝显式覆盖".to_string());
        }
        // Also check the raw target path in case of a different lexical alias.
        protected.check_existing_tree_aliases(&target_path)?;
        validate_owned_delivery_package(project, &target_path, &protected)?;
    } else if fs::symlink_metadata(&target_path).is_ok() {
        protected.check_existing_tree_aliases(&target_path)?;
    }
    Ok(())
}

fn build_source_to_entry_map(
    snapshot: &ExportSnapshot,
    plan: &DeliveryCollectionPlan,
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for material in &snapshot.materials {
        let Some(entry) = plan
            .manifest
            .entries
            .iter()
            .find(|entry| entry.kind == material.kind && entry.material_ids.contains(&material.id))
        else {
            continue;
        };
        if let Some(resolved) = &material.resolved_path {
            let canonical = fs::canonicalize(resolved).unwrap_or_else(|_| resolved.clone());
            map.insert(path_key(&canonical), entry.relative_path.clone());
            map.insert(path_key(resolved), entry.relative_path.clone());
        }
    }
    for entry in &plan.manifest.entries {
        if let Some(source) = plan.sources.get(&entry.id) {
            let canonical = fs::canonicalize(source).unwrap_or_else(|_| source.clone());
            map.insert(path_key(&canonical), entry.relative_path.clone());
            map.insert(path_key(source), entry.relative_path.clone());
        }
    }
    map
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn map_rendered_media_uri(
    old_src: &str,
    source_map: &BTreeMap<String, String>,
    plan: &DeliveryCollectionPlan,
) -> Result<String, String> {
    let decoded = decode_delivery_file_uri(old_src)
        .ok_or_else(|| format!("不支持的媒体 URI：{old_src}"))?;
    if decoded.host.is_some() {
        return Err(format!("不支持远程/UNC 媒体引用：{old_src}"));
    }
    let raw_path = if cfg!(windows) {
        decoded.windows_path().unwrap_or(decoded.path)
    } else {
        decoded.path
    };
    let path = PathBuf::from(&raw_path);
    let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    if let Some(relative) = source_map
        .get(&path_key(&canonical))
        .or_else(|| source_map.get(&path_key(&path)))
        .or_else(|| source_map.get(&raw_path))
    {
        return Ok(relative.clone());
    }
    // Defensive fallback: match by exact unique manifest source path string.
    for entry in &plan.manifest.entries {
        if let Some(source) = plan.sources.get(&entry.id)
            && path_key(source) == raw_path
        {
            return Ok(entry.relative_path.clone());
        }
    }
    Err(format!("FCPXML 媒体引用无法匹配已收集素材：{old_src}"))
}

fn build_version_info(
    snapshot: &ExportSnapshot,
    manifest: &DeliveryManifest,
    snapshot_sha256: &str,
    manifest_sha256: &str,
    fcpxml_sha256: &str,
    srt_sha256: &str,
) -> DeliveryPackageVersionInfo {
    DeliveryPackageVersionInfo {
        schema_version: 1,
        package_schema_version: super::package::DELIVERY_PACKAGE_SCHEMA_VERSION,
        manifest_schema_version: manifest.schema_version,
        export_snapshot_schema_version: EXPORT_SNAPSHOT_SCHEMA_VERSION,
        producer: format!("cutline {}", env!("CARGO_PKG_VERSION")),
        project_id: snapshot.project_id,
        project_name: snapshot.project_name.clone(),
        revision_id: snapshot.revision_id,
        revision_number: snapshot.revision_number,
        parent_revision_id: snapshot.parent_revision_id,
        revision_actor: snapshot.actor.clone(),
        sequence: DeliveryVersionSequence {
            width: snapshot.sequence.width,
            height: snapshot.sequence.height,
            fps_num: snapshot.sequence.fps_num,
            fps_den: snapshot.sequence.fps_den,
            frames: snapshot.sequence.frames,
            last_frame: snapshot.sequence.last_frame,
            start_time_ticks: snapshot.sequence.start_time_ticks,
            time_representable: snapshot.sequence.time_representable,
        },
        snapshot_sha256: snapshot_sha256.to_string(),
        manifest_sha256: manifest_sha256.to_string(),
        exports: DeliveryVersionExportHashes {
            fcpxml_sha256: fcpxml_sha256.to_string(),
            srt_sha256: srt_sha256.to_string(),
        },
        counts: DeliveryVersionCounts {
            materials: snapshot.materials.len(),
            media_entries: manifest.entries.len(),
            clips: snapshot.clips.len(),
            overlays: snapshot.overlays.len(),
            captions: snapshot.captions.len(),
            cues: snapshot.mix.cues.len(),
        },
        deterministic: true,
        notes: vec![
            "版本信息与素材清单、FCPXML、UTF-8 SRT 及兼容性报告来自同一次固定版本交付。".to_string(),
            "本次未调用预览 worker 或 FFmpeg 整片编码；包内媒体为源文件校验副本。".to_string(),
        ],
    }
}

fn build_compatibility_detail(
    snapshot: &ExportSnapshot,
    plan: &DeliveryCollectionPlan,
    used_relative_paths: &[String],
    format_version: &Option<String>,
    marker_count: usize,
    xml_references: DeliveryXmlReferenceSummary,
) -> DeliveryPackageCompatibilityDetail {
    let used: BTreeSet<&str> = used_relative_paths.iter().map(String::as_str).collect();
    let mut objects = Vec::new();

    for material in &snapshot.materials {
        let entry = plan.manifest.entries.iter().find(|entry| {
            entry.kind == material.kind && entry.material_ids.contains(&material.id)
        });
        let emitted = entry.is_some_and(|entry| used.contains(entry.relative_path.as_str()));
        let mut details = Vec::new();
        if let Some(entry) = entry {
            details.push(format!("包内相对路径: {}", entry.relative_path));
            details.push(format!("逻辑素材名: {}", entry.logical_name));
        }
        details.push(format!(
            "源状态: {}",
            match material.source_status {
                SnapshotSourceStatus::Available => "available",
                SnapshotSourceStatus::MissingExternal => "missing_external",
                SnapshotSourceStatus::MissingNormalized => "missing_normalized",
                SnapshotSourceStatus::Unknown => "unknown",
            }
        ));
        if material.original_path.is_some() {
            details.push("源链接：按项目声明的源文件/链接收集并校验，原文件不被修改，包内保存独立副本。".to_string());
        }
        if let Some(entry) = entry {
            details.push(format!("引用次数: {}", entry.reference_count));
            if entry.material_ids.len() > 1 {
                details.push(format!(
                    "物理别名合并：{} 个逻辑素材 ID 共享同一清单条目/FCPXML 媒体资源（硬链接或符号链接别名），已去重为单一 media-rep src。",
                    entry.material_ids.len()
                ));
            }
        }
        objects.push(DeliveryObjectCompatibility {
            object_kind: "material".to_string(),
            object_id: material.id.to_string(),
            label: material.name.clone(),
            delivery_status: material.delivery.status,
            reason: portable_reason(material.delivery.reason.as_deref()),
            emitted_in_fcpxml: emitted,
            details,
        });
    }

    for (index, clip) in snapshot.clips.iter().enumerate() {
        let item_id = clip.clip_id;
        let asset_name = snapshot
            .materials
            .iter()
            .find(|material| material.id == clip.asset_id)
            .map(|material| material.name.as_str())
            .unwrap_or("素材缺失");
        let mut details = vec![
            format!(
                "时间线帧 [{}, {}) 时长 {} 帧",
                clip.timeline.start_frame, clip.timeline.end_frame, clip.duration_frames
            ),
            format!(
                "源区间帧 [{}, {}) 素材 {} ({})",
                clip.source.in_frame, clip.source.out_frame, asset_name, clip.asset_id
            ),
            format!("速度 {:.3}，增益 {:.1} dB", clip.speed, clip.gain_db),
        ];
        if (clip.speed - 1.0).abs() >= 1e-4 {
            details.push("FCPXML 以 timeMap 表示变速；文件层已生成，真实 Final Cut Pro 行为未验证。".to_string());
        }
        objects.push(DeliveryObjectCompatibility {
            object_kind: "clip".to_string(),
            object_id: item_id.to_string(),
            label: format!("主轨片段 {}", index + 1),
            delivery_status: clip.delivery.status,
            reason: portable_reason(clip.delivery.reason.as_deref()),
            emitted_in_fcpxml: clip.delivery.status != SnapshotDeliveryStatus::Undelivered,
            details,
        });
    }

    for (index, overlay) in snapshot.overlays.iter().enumerate() {
        let source = match &overlay.source {
            super::snapshot::SnapshotOverlaySource::Asset { asset_id, source } => format!(
                "素材 {} 源区间 [{}, {})",
                asset_id, source.in_frame, source.out_frame
            ),
            super::snapshot::SnapshotOverlaySource::Image { artwork_id } => {
                format!("图片素材 {artwork_id}")
            }
        };
        let mut details = vec![
            format!(
                "时间线帧 [{}, {}) 时长 {} 帧",
                overlay.timeline.start_frame, overlay.timeline.end_frame, overlay.duration_frames
            ),
            format!("轨道 {} 模式 {:?} 静音 {} 增益 {:.1} dB", overlay.track, overlay.mode, overlay.muted, overlay.gain_db),
            format!("来源: {source}"),
            "连接画面/叠画：跨剪点时保持同一连接 lane 连续（文件层）。".to_string(),
        ];
        if overlay.fade_frames > 0 || overlay.opacity != 100 {
            details.push("透明度/淡化等高级属性需目标适配或局部渲染（见交付状态）。".to_string());
        }
        objects.push(DeliveryObjectCompatibility {
            object_kind: "overlay".to_string(),
            object_id: overlay.id.to_string(),
            label: format!("叠画 {}", index + 1),
            delivery_status: overlay.delivery.status,
            reason: portable_reason(overlay.delivery.reason.as_deref()),
            emitted_in_fcpxml: overlay.delivery.status != SnapshotDeliveryStatus::Undelivered,
            details,
        });
    }

    for (index, caption) in snapshot.captions.iter().enumerate() {
        objects.push(DeliveryObjectCompatibility {
            object_kind: "caption".to_string(),
            object_id: caption.id.to_string(),
            label: format!("字幕 {}", index + 1),
            delivery_status: caption.delivery.status,
            reason: portable_reason(caption.delivery.reason.as_deref()),
            emitted_in_fcpxml: caption.delivery.status != SnapshotDeliveryStatus::Undelivered,
            details: vec![
                format!(
                    "时间线帧 [{}, {}) 文本「{}」",
                    caption.timeline.start_frame, caption.timeline.end_frame, caption.text
                ),
                "FCPXML 输出 Basic Title 可编辑标题（不是 FCP 原生字幕对象）；另附独立 UTF-8 SRT。".to_string(),
            ],
        });
    }

    for (index, cue) in snapshot.mix.cues.iter().enumerate() {
        let mut details = vec![
            format!("角色 {}，增益 {:.1} dB", cue.role, cue.gain_db),
            format!("源时间 {} ms 起，时长 {} ms，源入点 {} ms", cue.at_ms, cue.duration_ms, cue.in_ms),
        ];
        if let Some(timeline) = cue.timeline_frames {
            details.push(format!(
                "时间线帧 [{}, {})",
                timeline.start_frame, timeline.end_frame
            ));
        } else {
            details.push("时间线帧无法精确映射为整数帧（见交付状态）。".to_string());
        }
        if let Some(source) = cue.source_frames {
            details.push(format!("源区间帧 [{}, {})", source.in_frame, source.out_frame));
        }
        details.push("独立音乐/声音采用负 lane 音轨，可单独调节（文件层）。".to_string());
        objects.push(DeliveryObjectCompatibility {
            object_kind: "cue".to_string(),
            object_id: format!("cue-{}", index + 1),
            label: format!("声音 cue {} ({})", index + 1, cue.role),
            delivery_status: cue.delivery.status,
            reason: portable_reason(cue.delivery.reason.as_deref()),
            emitted_in_fcpxml: cue.delivery.status != SnapshotDeliveryStatus::Undelivered,
            details,
        });
    }

    let dtd = DeliveryDtdStatus::unverified_current_host();
    let markers = DeliveryMarkerCompatibility {
        model_supports_markers: false,
        xml_markers_emitted: marker_count,
        message: "项目/Revision 模型当前没有时间线同步标记字段，FCPXML 未输出 <marker> 元素；若外部参考期望包含同步 marker，这是元数据/同步指南缺口，不等同于素材或时间线音画失步。真机同步请以源素材脉冲画面/短音与时间线位置核对。".to_string(),
    };

    let mut gaps = vec![
        format!(
            "XML 同步 marker 元数据：模型不支持时间线 marker 字段，实际输出 {} 个 <marker>；若参考期望列出同步点，属于元数据缺口（不等同音画失步）。",
            marker_count
        ),
        "序列音频参数：模型无独立 48 kHz/双声道序列字段，FCPXML sequence 未声明 audioRate/audioLayout；以媒体实际音频格式为准。".to_string(),
        "DTD：Rust 打包过程只做 XML 良构/轻量结构校验，未执行 Apple FCPXMLv1_10.dtd；需用 scripts/verify_fcpxml.py 在具备 DTD 的主机另行校验。".to_string(),
        "FCPXML 媒体引用为同机绝对 file:// URI，指向包内媒体副本；搬移目录后需运行 relink_delivery_package_fcpxml 重写引用，未重映射前不得标为便携完成。".to_string(),
    ];
    if !snapshot.snapshot_warnings.is_empty() {
        gaps.push(format!(
            "只读快照记录 {} 条模型/边界警告（详见工作区/发布结果，不把本机绝对路径写入便携报告）。",
            snapshot.snapshot_warnings.len()
        ));
    }
    gaps.sort();
    gaps.dedup();

    let mut unsupported = vec![
        "真实 Final Cut Pro 导入、修改、保存重开、原生字幕/标题行为与真机录屏均未在本环境验证（仅文件层）。".to_string(),
        "未生成 Final Cut Pro 原生 .fcpxmld bundle/资源库；FCPXML 标题不是 FCP 原生字幕。".to_string(),
        "Premiere Pro 原生 .prproj/XMEML 与剪映/CapCut 草稿未实现、未伪造。".to_string(),
        "未调用 FFmpeg 整片编码或预览 worker；包内不含预览/成片 MP4（纯工程交付）。".to_string(),
    ];
    unsupported.sort();
    unsupported.dedup();

    let notes = vec![
        "本报告仅使用相对路径/稳定标识，不写入本机绝对路径；FCPXML 文件内容本身含同机 file:// 媒体引用。".to_string(),
        "所有对象来自同一固定版本快照（不跟随 current）；状态语义：editable=可编，external=外置，partial_render=局部渲染/目标适配，undelivered=未交付。".to_string(),
        "缺失 marker/DTD 未校验属于元数据或验证环境缺口，不等同于音画失步，也不代表真机导入通过。".to_string(),
    ];

    DeliveryPackageCompatibilityDetail {
        schema_version: 1,
        package_schema_version: super::package::DELIVERY_PACKAGE_SCHEMA_VERSION,
        project_id: snapshot.project_id,
        project_name: snapshot.project_name.clone(),
        revision_id: snapshot.revision_id,
        revision_number: snapshot.revision_number,
        format_version: format_version.clone(),
        file_layer_only: true,
        real_final_cut_pro_verified: false,
        dtd,
        markers,
        xml_references,
        objects,
        gaps,
        unsupported,
        notes,
    }
}

fn portable_reason(reason: Option<&str>) -> Option<String> {
    let reason = reason?;
    if reason.contains('/') || reason.contains('\\') || reason.contains(":/") {
        Some("素材或路径不可用（本机绝对路径不在便携报告中保留）".to_string())
    } else {
        Some(reason.to_string())
    }
}

// ---------------------------------------------------------------------------
// FCPXML scanners / media reference rewriting
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ParsedTag {
    start: usize,
    end: usize,
    name: String,
    attrs: Vec<(String, String)>,
    closing: bool,
    self_closing: bool,
    special: bool,
}

impl ParsedTag {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn parse_xml_tag(xml: &str, start: usize) -> Option<ParsedTag> {
    let bytes = xml.as_bytes();
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    if xml[start..].starts_with("<!--") {
        let end = xml[start + 4..].find("-->").map(|offset| start + 4 + offset + 3)?;
        return Some(ParsedTag {
            start,
            end,
            name: "!--".to_string(),
            attrs: Vec::new(),
            closing: false,
            self_closing: true,
            special: true,
        });
    }
    if xml[start..].starts_with("<![CDATA[") {
        let end = xml[start + 9..]
            .find("]]>")
            .map(|offset| start + 9 + offset + 3)?;
        return Some(ParsedTag {
            start,
            end,
            name: "![CDATA[".to_string(),
            attrs: Vec::new(),
            closing: false,
            self_closing: true,
            special: true,
        });
    }
    if xml[start..].starts_with("<?") {
        let end = xml[start + 2..]
            .find("?>")
            .map(|offset| start + 2 + offset + 2)?;
        return Some(ParsedTag {
            start,
            end,
            name: "?".to_string(),
            attrs: Vec::new(),
            closing: false,
            self_closing: true,
            special: true,
        });
    }
    if xml[start..].starts_with("<!") {
        let mut index = start + 2;
        let mut bracket_depth = 0usize;
        let mut quote: Option<u8> = None;
        while index < bytes.len() {
            let byte = bytes[index];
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
                        index += 1;
                        return Some(ParsedTag {
                            start,
                            end: index,
                            name: "!".to_string(),
                            attrs: Vec::new(),
                            closing: false,
                            self_closing: true,
                            special: true,
                        });
                    }
                    _ => {}
                }
            }
            index += 1;
        }
        return None;
    }
    let mut index = start + 1;
    let closing = bytes.get(index) == Some(&b'/');
    if closing {
        index += 1;
    }
    let name_start = index;
    while index < bytes.len()
        && !bytes[index].is_ascii_whitespace()
        && !matches!(bytes[index], b'/' | b'>')
    {
        index += 1;
    }
    if index == name_start {
        return None;
    }
    let name = xml[name_start..index].to_string();
    let mut attrs = Vec::new();
    let mut self_closing = false;
    loop {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            return None;
        }
        if bytes[index] == b'>' {
            index += 1;
            break;
        }
        if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'>') {
            self_closing = true;
            index += 2;
            break;
        }
        let attr_start = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && !matches!(bytes[index], b'=' | b'/' | b'>')
        {
            index += 1;
        }
        if index == attr_start {
            return None;
        }
        let attr_name = xml[attr_start..index].to_string();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if bytes.get(index) != Some(&b'=') {
            return None;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let quote = *bytes.get(index)?;
        if quote != b'"' && quote != b'\'' {
            return None;
        }
        index += 1;
        let value_start = index;
        while index < bytes.len() && bytes[index] != quote {
            index += 1;
        }
        if index >= bytes.len() {
            return None;
        }
        let value = xml_unescape_attr(&xml[value_start..index]);
        index += 1;
        attrs.push((attr_name, value));
    }
    Some(ParsedTag {
        start,
        end: index,
        name,
        attrs,
        closing,
        self_closing,
        special: false,
    })
}

fn xml_unescape_attr(raw: &str) -> String {
    raw.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#10;", "\n")
        .replace("&#9;", "\t")
        .replace("&#13;", "\r")
        .replace("&amp;", "&")
}

fn xml_escape_attr(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\n' => out.push_str("&#10;"),
            '\t' => out.push_str("&#9;"),
            '\r' => out.push_str("&#13;"),
            other => out.push(other),
        }
    }
    out
}

fn render_start_tag(name: &str, attrs: &[(String, String)], self_closing: bool) -> String {
    let mut tag = format!("<{name}");
    for (key, value) in attrs {
        tag.push_str(&format!(" {key}=\"{}\"", xml_escape_attr(value)));
    }
    if self_closing {
        tag.push_str("/>");
    } else {
        tag.push('>');
    }
    tag
}

fn scan_tags(xml: &str) -> Vec<ParsedTag> {
    let mut tags = Vec::new();
    let mut index = 0usize;
    while index < xml.len() {
        if let Some(relative) = xml[index..].find('<') {
            let start = index + relative;
            match parse_xml_tag(xml, start) {
                Some(tag) => {
                    index = tag.end;
                    if !tag.special {
                        tags.push(tag);
                    }
                }
                None => {
                    index = start + 1;
                }
            }
        } else {
            break;
        }
    }
    tags
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FcpxmlMediaRef {
    pub resource_id: Option<String>,
    pub src: String,
}

pub fn extract_fcpxml_media_refs(xml: &str) -> Vec<FcpxmlMediaRef> {
    let mut current_asset: Option<String> = None;
    let mut refs = Vec::new();
    for tag in scan_tags(xml) {
        if tag.name == "asset" {
            if tag.closing {
                current_asset = None;
            } else if !tag.self_closing {
                current_asset = tag.attr("id").map(str::to_string);
            }
        } else if tag.name == "media-rep" && !tag.closing {
            if let Some(src) = tag.attr("src") {
                refs.push(FcpxmlMediaRef {
                    resource_id: current_asset.clone(),
                    src: src.to_string(),
                });
            }
        }
    }
    refs
}

fn count_xml_elements(xml: &str, name: &str) -> usize {
    scan_tags(xml)
        .iter()
        .filter(|tag| !tag.closing && tag.name == name)
        .count()
}

fn extract_fcpxml_version(xml: &str) -> Option<String> {
    scan_tags(xml)
        .into_iter()
        .find(|tag| tag.name == "fcpxml" && !tag.closing)
        .and_then(|tag| tag.attr("version").map(str::to_string))
}

fn rewrite_fcpxml_media_refs<F>(xml: &str, mut map: F) -> Result<(String, Vec<String>), String>
where
    F: FnMut(&str) -> Result<(String, Option<String>), String>,
{
    let tags = scan_tags(xml);
    let mut out = String::with_capacity(xml.len());
    let mut last_end = 0usize;
    let mut used = Vec::new();
    for tag in tags {
        if tag.name != "media-rep" || tag.closing {
            continue;
        }
        let Some(old_src) = tag.attr("src") else { continue };
        let (new_src, relative) = map(old_src)?;
        if let Some(relative) = relative {
            used.push(relative);
        }
        let mut attrs = tag.attrs.clone();
        let mut replaced = false;
        for (key, value) in &mut attrs {
            if key == "src" {
                *value = new_src.clone();
                replaced = true;
            }
        }
        if !replaced {
            return Err("media-rep 缺少 src 属性".to_string());
        }
        out.push_str(&xml[last_end..tag.start]);
        out.push_str(&render_start_tag("media-rep", &attrs, tag.self_closing));
        last_end = tag.end;
    }
    out.push_str(&xml[last_end..]);
    Ok((out, used))
}

#[derive(Clone, Debug)]
struct XmlEdit {
    start: usize,
    end: usize,
    replacement: String,
}

fn apply_xml_edits(xml: &str, mut edits: Vec<XmlEdit>) -> Result<String, String> {
    edits.sort_by_key(|edit| edit.start);
    let mut out = String::with_capacity(xml.len());
    let mut last_end = 0usize;
    for edit in edits {
        if edit.start < last_end || edit.end < edit.start || edit.end > xml.len() {
            return Err("FCPXML 资源去重编辑区间冲突".to_string());
        }
        if !xml.is_char_boundary(edit.start) || !xml.is_char_boundary(edit.end) {
            return Err("FCPXML 资源去重编辑不在字符边界".to_string());
        }
        out.push_str(&xml[last_end..edit.start]);
        out.push_str(&edit.replacement);
        last_end = edit.end;
    }
    out.push_str(&xml[last_end..]);
    Ok(out)
}

/// Merge `<asset>` resources whose `media-rep src` is identical after URI
/// rewriting (physical hard-link/symlink aliases merged into one manifest
/// entry) and rewrite all `ref` attributes to the kept resource. Removes a
/// duplicate resource's now-unused `<format>` if nothing else references it.
fn deduplicate_fcpxml_media_resources(xml: &str) -> Result<(String, usize), String> {
    let tags = scan_tags(xml);
    struct AssetBlock {
        id: String,
        format: Option<String>,
        src: Option<String>,
        start: usize,
        end: usize,
    }
    let mut blocks = Vec::new();
    for (index, tag) in tags.iter().enumerate() {
        if tag.name != "asset" || tag.closing {
            continue;
        }
        let Some(id) = tag.attr("id").map(str::to_string) else {
            continue;
        };
        if tag.self_closing {
            continue;
        }
        let mut cursor = index + 1;
        let mut closing_end = None;
        let mut src = None;
        while cursor < tags.len() {
            let current = &tags[cursor];
            if current.name == "asset" && current.closing {
                closing_end = Some(current.end);
                break;
            }
            if current.name == "media-rep" && !current.closing && src.is_none() {
                src = current.attr("src").map(str::to_string);
            }
            cursor += 1;
        }
        if let Some(end) = closing_end {
            blocks.push(AssetBlock {
                id,
                format: tag.attr("format").map(str::to_string),
                src,
                start: tag.start,
                end,
            });
        }
    }
    let mut keep_by_src: BTreeMap<String, String> = BTreeMap::new();
    let mut duplicates = Vec::new();
    for block in &blocks {
        let Some(src) = &block.src else { continue };
        match keep_by_src.get(src) {
            Some(keep) if keep != &block.id => {
                duplicates.push((block.id.clone(), keep.clone(), block.format.clone(), block.start, block.end));
            }
            Some(_) => {}
            None => {
                keep_by_src.insert(src.clone(), block.id.clone());
            }
        }
    }
    if duplicates.is_empty() {
        return Ok((xml.to_string(), 0));
    }
    let dup_map: BTreeMap<String, String> = duplicates
        .iter()
        .map(|(dup, keep, _, _, _)| (dup.clone(), keep.clone()))
        .collect();
    let mut removal_ranges: Vec<(usize, usize)> = duplicates
        .iter()
        .map(|(_, _, _, start, end)| (*start, *end))
        .collect();
    let in_removal = |start: usize| removal_ranges.iter().any(|(a, b)| start >= *a && start < *b);
    let mut referenced: BTreeSet<String> = BTreeSet::new();
    for tag in &tags {
        if tag.closing || in_removal(tag.start) {
            continue;
        }
        if let Some(raw) = tag.attr("ref") {
            let mapped = dup_map.get(raw).cloned().unwrap_or_else(|| raw.to_string());
            referenced.insert(mapped);
        }
        if let Some(format) = tag.attr("format") {
            referenced.insert(format.to_string());
        }
    }
    for (_, _, format, _, _) in &duplicates {
        if let Some(format_id) = format {
            if !referenced.contains(format_id) {
                if let Some(format_tag) = tags.iter().find(|tag| {
                    tag.name == "format" && !tag.closing && tag.attr("id") == Some(format_id.as_str())
                }) {
                    let format_end = if format_tag.self_closing {
                        format_tag.end
                    } else {
                        tags.iter()
                            .find(|tag| {
                                tag.name == "format" && tag.closing && tag.start >= format_tag.start
                            })
                            .map(|tag| tag.end)
                            .unwrap_or(format_tag.end)
                    };
                    removal_ranges.push((format_tag.start, format_end));
                }
            }
        }
    }
    let mut edits: Vec<XmlEdit> = removal_ranges
        .iter()
        .map(|(start, end)| XmlEdit {
            start: *start,
            end: *end,
            replacement: String::new(),
        })
        .collect();
    let inside_any_removal = |start: usize| removal_ranges.iter().any(|(a, b)| start >= *a && start < *b);
    for tag in &tags {
        if tag.closing || inside_any_removal(tag.start) {
            continue;
        }
        let Some(raw_ref) = tag.attr("ref") else {
            continue;
        };
        let Some(mapped) = dup_map.get(raw_ref) else {
            continue;
        };
        let mut attrs = tag.attrs.clone();
        for (key, value) in &mut attrs {
            if key == "ref" {
                *value = mapped.clone();
            }
        }
        edits.push(XmlEdit {
            start: tag.start,
            end: tag.end,
            replacement: render_start_tag(&tag.name, &attrs, tag.self_closing),
        });
    }
    let merged = duplicates.len();
    Ok((apply_xml_edits(xml, edits)?, merged))
}

// ---------------------------------------------------------------------------
// Package reference validation / relocation reconnect
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryXmlReferenceStatus {
    Matched,
    Missing,
    OutsidePackageRoot,
    HashMismatch,
    SizeMismatch,
    NotRegularFile,
    Unmapped,
    InvalidUri,
    DuplicateMediaSource,
}

impl DeliveryXmlReferenceStatus {
    pub fn is_matched(self) -> bool {
        self == Self::Matched
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryXmlReferenceCheck {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relative_path: Option<String>,
    pub status: DeliveryXmlReferenceStatus,
    pub inside_package_root: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPackageReferenceReport {
    pub schema_version: u32,
    pub project_id: Option<Uuid>,
    pub revision_id: Option<Uuid>,
    pub reconnect: DeliveryPackageReconnectSummary,
    pub xml_references_total: usize,
    pub xml_references_resolved: usize,
    pub xml_references: Vec<DeliveryXmlReferenceCheck>,
    pub all_manifest_reconnected: bool,
    pub all_xml_references_resolved: bool,
    pub report_consistency_ok: bool,
    pub portable_after_relocation: bool,
    pub markers: DeliveryMarkerCompatibility,
    pub issues: Vec<String>,
    pub recovery_steps: Vec<String>,
}

impl DeliveryPackageReferenceReport {
    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "交付包媒体引用与搬移重连校验 (schema {})", self.schema_version);
        let _ = writeln!(
            out,
            "项目: {} · 版本: {}",
            self.project_id.map(|id| id.to_string()).unwrap_or_else(|| "-".to_string()),
            self.revision_id.map(|id| id.to_string()).unwrap_or_else(|| "-".to_string())
        );
        let _ = writeln!(
            out,
            "清单重连: {} ({} 条)",
            if self.all_manifest_reconnected { "全部匹配" } else { "存在未匹配/未解决" },
            self.reconnect.entries.len()
        );
        let _ = writeln!(
            out,
            "FCPXML 媒体引用: {}/{} resolved; report_consistency_ok={}; portable_after_relocation={}",
            self.xml_references_resolved,
            self.xml_references_total,
            self.report_consistency_ok,
            self.portable_after_relocation
        );
        for check in &self.xml_references {
            let _ = writeln!(
                out,
                "  [{:?}] resource={} relative={} inside_root={} issue={}",
                check.status,
                text_safe(check.resource_id.as_deref().unwrap_or("-")),
                text_safe(check.relative_path.as_deref().unwrap_or("-")),
                check.inside_package_root,
                text_safe(check.issue.as_deref().unwrap_or("-"))
            );
        }
        let _ = writeln!(out, "问题 ({}):", self.issues.len());
        for issue in &self.issues {
            let _ = writeln!(out, "  - {}", text_safe(issue));
        }
        let _ = writeln!(out, "恢复步骤:");
        for step in &self.recovery_steps {
            let _ = writeln!(out, "  - {}", text_safe(step));
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryRelinkReport {
    pub schema_version: u32,
    pub project_id: Option<Uuid>,
    pub revision_id: Option<Uuid>,
    pub succeeded: bool,
    pub relinked_references: usize,
    pub all_manifest_reconnected: bool,
    pub all_xml_references_resolved: bool,
    pub portable_after_relocation: bool,
    pub wrote_fcpxml: bool,
    pub wrote_reports: bool,
    pub reconnect: DeliveryPackageReconnectSummary,
    pub xml_references: Vec<DeliveryXmlReferenceCheck>,
    pub issues: Vec<String>,
    pub recovery_steps: Vec<String>,
}

impl DeliveryRelinkReport {
    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "交付包 FCPXML 重连报告 (schema {})", self.schema_version);
        let _ = writeln!(
            out,
            "项目: {} · 版本: {}",
            self.project_id.map(|id| id.to_string()).unwrap_or_else(|| "-".to_string()),
            self.revision_id.map(|id| id.to_string()).unwrap_or_else(|| "-".to_string())
        );
        let _ = writeln!(
            out,
            "结果: {}",
            if self.succeeded {
                "重连成功（全部 XML 引用解析到包内实际媒体）"
            } else {
                "重连失败（未修改旧 FCPXML，不能标为便携完成）"
            }
        );
        let _ = writeln!(out, "重写引用数: {}", self.relinked_references);
        let _ = writeln!(
            out,
            "清单重连: {}; XML 引用: {}; portable_after_relocation={}",
            self.all_manifest_reconnected,
            self.all_xml_references_resolved,
            self.portable_after_relocation
        );
        for issue in &self.issues {
            let _ = writeln!(out, "  - issue: {}", text_safe(issue));
        }
        for step in &self.recovery_steps {
            let _ = writeln!(out, "  - step: {}", text_safe(step));
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryRelinkError {
    pub report: DeliveryRelinkReport,
}

impl fmt::Display for DeliveryRelinkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "交付包 FCPXML 重连失败：{}",
            if self.report.issues.is_empty() {
                "存在未解决引用或源文件缺失".to_string()
            } else {
                self.report.issues.join("；")
            }
        )
    }
}

impl std::error::Error for DeliveryRelinkError {}

fn empty_reconnect_summary(error: Option<String>) -> DeliveryPackageReconnectSummary {
    DeliveryPackageReconnectSummary {
        schema_version: 1,
        all_reconnected: false,
        manifest_errors: error.into_iter().collect(),
        automatic_reconnect: Vec::new(),
        manual_reconnect: Vec::new(),
        unsupported: Vec::new(),
        unresolved: Vec::new(),
        entries: Vec::new(),
        unresolved_sources: Vec::new(),
    }
}

fn match_entry_for_uri<'a>(
    manifest: &'a DeliveryManifest,
    decoded_path: &str,
) -> Result<&'a DeliveryEntry, String> {
    let normalized = decoded_path.replace('\\', "/");
    let matches: Vec<&DeliveryEntry> = manifest
        .entries
        .iter()
        .filter(|entry| {
            normalized == entry.relative_path
                || normalized.ends_with(&format!("/{}", entry.relative_path))
        })
        .collect();
    match matches.len() {
        0 => Err("FCPXML 媒体引用无法映射到 manifest 条目（缺少重映射）".to_string()),
        1 => Ok(matches[0]),
        _ => Err("FCPXML 媒体引用同时映射到多个 manifest 条目".to_string()),
    }
}

fn decode_uri_path_for_check(src: &str) -> Result<(PathBuf, String), String> {
    let decoded = decode_delivery_file_uri(src).ok_or_else(|| "不是受支持的 file:// URI".to_string())?;
    if decoded.host.is_some() {
        return Err("拒绝 UNC/远程主机 file URI".to_string());
    }
    let raw = if cfg!(windows) {
        decoded.windows_path().unwrap_or(decoded.path)
    } else {
        decoded.path
    };
    Ok((PathBuf::from(&raw), raw))
}

fn check_xml_references(
    manifest: &DeliveryManifest,
    package_root: &Path,
    xml: &str,
) -> (Vec<DeliveryXmlReferenceCheck>, DeliveryXmlReferenceSummary, Vec<String>) {
    let root_canonical = fs::canonicalize(package_root).ok();
    let refs = extract_fcpxml_media_refs(xml);
    let mut src_counts: BTreeMap<String, usize> = BTreeMap::new();
    for media_ref in &refs {
        *src_counts.entry(media_ref.src.clone()).or_insert(0) += 1;
    }
    let mut checks = Vec::with_capacity(refs.len());
    let mut issues = Vec::new();
    for media_ref in refs {
        let duplicate_src = src_counts
            .get(&media_ref.src)
            .copied()
            .unwrap_or(0)
            > 1;
        let base = DeliveryXmlReferenceCheck {
            resource_id: media_ref.resource_id.clone(),
            relative_path: None,
            status: DeliveryXmlReferenceStatus::InvalidUri,
            inside_package_root: false,
            expected_sha256: None,
            actual_sha256: None,
            issue: None,
        };
        let mut check = base;
        match decode_uri_path_for_check(&media_ref.src) {
            Err(reason) => {
                let issue = format!(
                    "资源 {} 的媒体 URI 无法解析（{reason}）",
                    check.resource_id.as_deref().unwrap_or("-")
                );
                check.issue = Some(issue.clone());
                issues.push(issue);
            }
            Ok((actual_path, raw_path)) => match match_entry_for_uri(manifest, &raw_path) {
                Err(reason) => {
                    let issue = format!(
                        "资源 {}：{reason}",
                        check.resource_id.as_deref().unwrap_or("-")
                    );
                    check.status = DeliveryXmlReferenceStatus::Unmapped;
                    check.issue = Some(issue.clone());
                    issues.push(issue);
                }
                Ok(entry) => {
                    check.relative_path = Some(entry.relative_path.clone());
                    check.expected_sha256 = Some(entry.sha256.clone());
                    let current_path = package_root.join(&entry.relative_path);
                    match fs::symlink_metadata(&current_path) {
                        Err(_) => {
                            check.status = DeliveryXmlReferenceStatus::Missing;
                            let issue = format!(
                                "资源 {} 的引用文件不在当前包目录（{}）；搬移后需 relink_delivery_package_fcpxml 重写引用或恢复缺失媒体",
                                check.resource_id.as_deref().unwrap_or("-"),
                                entry.relative_path
                            );
                            check.issue = Some(issue.clone());
                            issues.push(issue);
                        }
                        Ok(metadata) => {
                            let path_inside = root_canonical.as_ref().is_some_and(|root| {
                                fs::canonicalize(&actual_path)
                                    .map(|path| path.starts_with(root))
                                    .unwrap_or(false)
                            });
                            check.inside_package_root = path_inside;
                            if !path_inside {
                                check.status = DeliveryXmlReferenceStatus::OutsidePackageRoot;
                                let issue = format!(
                                    "资源 {} 的 FCPXML 引用指向包外/旧绝对路径（{}）；需重连重映射，不能标为便携完成",
                                    check.resource_id.as_deref().unwrap_or("-"),
                                    entry.relative_path
                                );
                                check.issue = Some(issue.clone());
                                issues.push(issue);
                            } else if metadata.file_type().is_symlink() || !metadata.is_file() {
                                check.status = DeliveryXmlReferenceStatus::NotRegularFile;
                                let issue = format!(
                                    "资源 {} 的包内媒体不是普通文件：{}",
                                    check.resource_id.as_deref().unwrap_or("-"),
                                    entry.relative_path
                                );
                                check.issue = Some(issue.clone());
                                issues.push(issue);
                            } else {
                                match fs::read(&current_path) {
                                    Err(_) => {
                                        check.status = DeliveryXmlReferenceStatus::Missing;
                                        let issue = format!(
                                            "资源 {} 的包内媒体无法读取：{}",
                                            check.resource_id.as_deref().unwrap_or("-"),
                                            entry.relative_path
                                        );
                                        check.issue = Some(issue.clone());
                                        issues.push(issue);
                                    }
                                    Ok(bytes) => {
                                        let actual_sha = sha256_hex(&bytes);
                                        check.actual_sha256 = Some(actual_sha.clone());
                                        if bytes.len() as u64 != entry.size_bytes {
                                            check.status = DeliveryXmlReferenceStatus::SizeMismatch;
                                            let issue = format!(
                                                "资源 {} 的包内媒体大小与清单不一致：{}",
                                                check.resource_id.as_deref().unwrap_or("-"),
                                                entry.relative_path
                                            );
                                            check.issue = Some(issue.clone());
                                            issues.push(issue);
                                        } else if !actual_sha.eq_ignore_ascii_case(&entry.sha256) {
                                            check.status = DeliveryXmlReferenceStatus::HashMismatch;
                                            let issue = format!(
                                                "资源 {} 的包内媒体 SHA-256 与清单不一致（同名不同内容或文件被改写）：{}",
                                                check.resource_id.as_deref().unwrap_or("-"),
                                                entry.relative_path
                                            );
                                            check.issue = Some(issue.clone());
                                            issues.push(issue);
                                        } else if fs::canonicalize(&actual_path)
                                            .map(|path| root_canonical.as_ref().is_some_and(|root| path.starts_with(root)))
                                            .unwrap_or(false)
                                        {
                                            check.status = DeliveryXmlReferenceStatus::Matched;
                                        } else {
                                            check.status = DeliveryXmlReferenceStatus::OutsidePackageRoot;
                                            check.inside_package_root = false;
                                            let issue = format!(
                                                "资源 {} 的引用解析到当前包根目录之外：{}",
                                                check.resource_id.as_deref().unwrap_or("-"),
                                                entry.relative_path
                                            );
                                            check.issue = Some(issue.clone());
                                            issues.push(issue);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Keep the decoded file path representation from leaking:
                    // issues above only name the manifest relative path.
                    let _ = actual_path;
                }
            },
        }
        if duplicate_src {
            let issue = format!(
                "FCPXML 存在重复 media-rep src（资源 {}；相对路径 {}）：违反重复媒体引用规则，必须去重或标为不可交付",
                check.resource_id.as_deref().unwrap_or("-"),
                check.relative_path.as_deref().unwrap_or("-")
            );
            check.status = DeliveryXmlReferenceStatus::DuplicateMediaSource;
            check.inside_package_root = false;
            check.issue = Some(issue.clone());
            issues.push(issue);
        }
        checks.push(check);
    }
    let resolved = checks.iter().filter(|check| check.status.is_matched()).count();
    let inside = checks.iter().all(|check| check.inside_package_root);
    let all_resolved = checks.len() == resolved;
    let summary = DeliveryXmlReferenceSummary {
        total: checks.len(),
        resolved,
        all_resolved,
        inside_package_root: inside,
        checked_against: "package_media_files_and_manifest_sha256".to_string(),
    };
    (checks, summary, issues)
}

fn collect_actual_package_files(
    package_root: &Path,
) -> (BTreeMap<String, Vec<u8>>, Vec<String>) {
    fn walk(
        root: &Path,
        current: &Path,
        files: &mut BTreeMap<String, Vec<u8>>,
        issues: &mut Vec<String>,
    ) {
        let entries = match fs::read_dir(current) {
            Ok(entries) => entries,
            Err(error) => {
                issues.push(format!("无法读取包内目录：{error}"));
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    issues.push(format!("无法读取包内目录项：{error}"));
                    continue;
                }
            };
            let path = entry.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    issues.push(format!("无法读取包内文件属性：{error}"));
                    continue;
                }
            };
            if metadata.file_type().is_symlink() {
                issues.push("包内存在符号链接，拒绝作为可移植交付包".to_string());
                continue;
            }
            let relative = match path.strip_prefix(root) {
                Ok(relative) => relative.to_string_lossy().replace('\\', "/"),
                Err(_) => {
                    issues.push("包内文件路径越界".to_string());
                    continue;
                }
            };
            if metadata.is_dir() {
                walk(root, &path, files, issues);
            } else if metadata.is_file() {
                if let Err(reason) = validate_portable_relative_path(&relative) {
                    issues.push(format!("包内相对路径不安全（{reason}）：{relative}"));
                    continue;
                }
                match fs::read(&path) {
                    Ok(bytes) => {
                        files.insert(relative, bytes);
                    }
                    Err(error) => issues.push(format!("无法读取包内文件（{relative}）：{error}")),
                }
            } else {
                issues.push(format!("包内存在非普通文件/目录：{relative}"));
            }
        }
    }
    let mut files = BTreeMap::new();
    let mut issues = Vec::new();
    if !package_root.is_dir() {
        issues.push("包根目录不存在或不是目录".to_string());
        return (files, issues);
    }
    walk(package_root, package_root, &mut files, &mut issues);
    (files, issues)
}

fn actual_digest(
    actual: &BTreeMap<String, Vec<u8>>,
    relative_path: &str,
) -> Option<(u64, String)> {
    actual
        .get(relative_path)
        .map(|bytes| (bytes.len() as u64, sha256_hex(bytes)))
}

fn check_recorded_digest(
    actual: &BTreeMap<String, Vec<u8>>,
    relative_path: &str,
    recorded_size: u64,
    recorded_sha: &str,
    context: &str,
    issues: &mut Vec<String>,
) {
    if let Err(reason) = validate_portable_relative_path(relative_path) {
        issues.push(format!(
            "报告记录的文件相对路径不安全（{context}：{reason}）：{relative_path}"
        ));
        return;
    }
    let Some((actual_size, actual_sha)) = actual_digest(actual, relative_path) else {
        issues.push(format!(
            "报告记录的文件不存在（{context}）：{relative_path}"
        ));
        return;
    };
    if actual_size != recorded_size || !actual_sha.eq_ignore_ascii_case(recorded_sha) {
        issues.push(format!(
            "报告记录的大小/SHA-256 与包内实际字节不一致（{context}）：{relative_path}"
        ));
    }
}

fn check_export_file_check(
    actual: &BTreeMap<String, Vec<u8>>,
    check: &DeliveryExportFileCheck,
    context: &str,
    issues: &mut Vec<String>,
) {
    if !check.valid {
        issues.push(format!(
            "报告记录的导出文本校验未通过（{context}）：{}",
            check.relative_path
        ));
    }
    check_recorded_digest(
        actual,
        &check.relative_path,
        check.size_bytes,
        &check.sha256,
        context,
        issues,
    );
}

fn update_export_file_check(
    check: &mut DeliveryExportFileCheck,
    final_files: &BTreeMap<String, Vec<u8>>,
) {
    if let Some(bytes) = final_files.get(&check.relative_path) {
        check.size_bytes = bytes.len() as u64;
        check.sha256 = sha256_hex(bytes);
        check.valid = true;
    }
}

fn validate_report_consistency(
    manifest: &DeliveryManifest,
    actual: &BTreeMap<String, Vec<u8>>,
    reconnect_expected: &DeliveryPackageReconnectSummary,
    computed_xml_summary: &DeliveryXmlReferenceSummary,
    computed_xml_checks: &[DeliveryXmlReferenceCheck],
    computed_markers: &DeliveryMarkerCompatibility,
) -> Vec<String> {
    let mut issues = Vec::new();
    let manifest_bytes = match actual.get(DELIVERY_MANIFEST_FILENAME) {
        Some(bytes) => bytes,
        None => {
            issues.push("缺少 manifest.json".to_string());
            return issues;
        }
    };
    let manifest_sha = sha256_hex(manifest_bytes);
    for entry in &manifest.entries {
        check_recorded_digest(
            actual,
            &entry.relative_path,
            entry.size_bytes,
            &entry.sha256,
            "manifest.entries",
            &mut issues,
        );
    }

    // version.json
    match actual.get(DELIVERY_VERSION_INFO_RELATIVE_PATH) {
        Some(bytes) => match serde_json::from_slice::<DeliveryPackageVersionInfo>(bytes) {
            Ok(version) => {
                if version.project_id != manifest.project_id
                    || version.revision_id != manifest.revision_id
                    || version.revision_number != manifest.revision_number
                {
                    issues.push("version.json 的项目/固定版本身份与 manifest.json 不一致".to_string());
                }
                if !version.manifest_sha256.eq_ignore_ascii_case(&manifest_sha) {
                    issues.push("version.json 的 manifest_sha256 与包内实际 manifest.json 不一致".to_string());
                }
                match actual_digest(actual, DELIVERY_FCPXML_RELATIVE_PATH) {
                    Some((_, sha)) if version.exports.fcpxml_sha256.eq_ignore_ascii_case(&sha) => {}
                    _ => issues.push("version.json 的 exports.fcpxml_sha256 与包内实际 FCPXML 不一致".to_string()),
                }
                match actual_digest(actual, DELIVERY_SRT_RELATIVE_PATH) {
                    Some((_, sha)) if version.exports.srt_sha256.eq_ignore_ascii_case(&sha) => {}
                    Some(_) => issues.push("version.json 的 exports.srt_sha256 与包内实际 SRT 不一致".to_string()),
                    None => issues.push("包内缺少 exports/handoff.srt".to_string()),
                }
                if version.counts.media_entries != manifest.entries.len() {
                    issues.push("version.json 的媒体条目数与 manifest.json 不一致".to_string());
                }
            }
            Err(_) => issues.push("version.json 无法解析".to_string()),
        },
        None => issues.push("缺少 compatibility/version.json".to_string()),
    }

    // compatibility-report detail (per-object report)
    match actual.get(DELIVERY_COMPATIBILITY_DETAIL_JSON) {
        Some(bytes) => match serde_json::from_slice::<DeliveryPackageCompatibilityDetail>(bytes) {
            Ok(detail) => {
                if detail.project_id != manifest.project_id
                    || detail.revision_id != manifest.revision_id
                    || detail.revision_number != manifest.revision_number
                {
                    issues.push("compatibility-report.json 的项目/固定版本身份与 manifest.json 不一致".to_string());
                }
                if detail.xml_references.total != computed_xml_summary.total
                    || detail.xml_references.resolved != computed_xml_summary.resolved
                    || detail.xml_references.all_resolved != computed_xml_summary.all_resolved
                    || detail.xml_references.inside_package_root != computed_xml_summary.inside_package_root
                {
                    issues.push("compatibility-report.json 的 xml_references 摘要与当前媒体引用校验不一致".to_string());
                }
                if detail.markers.xml_markers_emitted != computed_markers.xml_markers_emitted
                    || detail.markers.model_supports_markers != computed_markers.model_supports_markers
                {
                    issues.push("compatibility-report.json 的 marker 统计与当前 FCPXML 不一致".to_string());
                }
                match actual.get(DELIVERY_COMPATIBILITY_DETAIL_TEXT) {
                    Some(text) if *text == detail.to_text().into_bytes() => {}
                    Some(_) => issues.push("compatibility-report.txt 与 compatibility-report.json 内容不一致".to_string()),
                    None => issues.push("缺少 compatibility/compatibility-report.txt".to_string()),
                }
            }
            Err(_) => issues.push("compatibility-report.json 无法解析".to_string()),
        },
        None => issues.push("缺少 compatibility/compatibility-report.json".to_string()),
    }

    // reconnect-report (existing compatibility report)
    match actual.get(DELIVERY_RECONNECT_REPORT_JSON) {
        Some(bytes) => match serde_json::from_slice::<DeliveryPackageCompatibilityReport>(bytes) {
            Ok(compat) => {
                if compat.project_id != manifest.project_id
                    || compat.revision_id != manifest.revision_id
                    || compat.revision_number != manifest.revision_number
                {
                    issues.push("reconnect-report.json 的项目/固定版本身份与 manifest.json 不一致".to_string());
                }
                if !compat.manifest_sha256.eq_ignore_ascii_case(&manifest_sha) {
                    issues.push("reconnect-report.json 的 manifest_sha256 与实际 manifest.json 不一致".to_string());
                }
                if compat.reconnect != *reconnect_expected {
                    issues.push("reconnect-report.json 的 reconnect 摘要与包内实际媒体校验不一致".to_string());
                }
                for target in &compat.targets {
                    for check in &target.file_checks {
                        check_export_file_check(
                            actual,
                            check,
                            "reconnect-report.targets.file_checks",
                            &mut issues,
                        );
                    }
                }
                match actual.get(DELIVERY_RECONNECT_REPORT_TEXT) {
                    Some(text) if *text == compat.to_text().into_bytes() => {}
                    Some(_) => issues.push("reconnect-report.txt 与 reconnect-report.json 内容不一致".to_string()),
                    None => issues.push("缺少 compatibility/reconnect-report.txt".to_string()),
                }
            }
            Err(_) => issues.push("reconnect-report.json 无法解析".to_string()),
        },
        None => issues.push("缺少 compatibility/reconnect-report.json".to_string()),
    }

    // publish-report
    match actual.get(DELIVERY_PUBLISH_REPORT_JSON) {
        Some(bytes) => match serde_json::from_slice::<DeliveryPublishReport>(bytes) {
            Ok(publish_report) => {
                if publish_report.project_id != manifest.project_id
                    || publish_report.revision_id != manifest.revision_id
                    || publish_report.revision_number != manifest.revision_number
                {
                    issues.push("publish-report.json 的项目/固定版本身份与 manifest.json 不一致".to_string());
                }
                if !publish_report.published {
                    issues.push("publish-report.json 未记录为已发布状态".to_string());
                }
                match publish_report.manifest_sha256.as_deref() {
                    Some(sha) if sha.eq_ignore_ascii_case(&manifest_sha) => {}
                    _ => issues.push("publish-report.json 的 manifest_sha256 与实际 manifest.json 不一致".to_string()),
                }
                let mut file_paths = BTreeSet::new();
                for file in &publish_report.files {
                    if !file_paths.insert(file.relative_path.clone()) {
                        issues.push(format!(
                            "publish-report.json files 包含重复路径：{}",
                            file.relative_path
                        ));
                    }
                    check_recorded_digest(
                        actual,
                        &file.relative_path,
                        file.size_bytes,
                        &file.sha256,
                        "publish-report.files",
                        &mut issues,
                    );
                }
                for entry in &manifest.entries {
                    if !file_paths.contains(&entry.relative_path) {
                        issues.push(format!(
                            "publish-report.json files 缺少 manifest 媒体条目：{}",
                            entry.relative_path
                        ));
                    }
                }
                let mut report_files_set = BTreeSet::new();
                for path in &publish_report.report_files {
                    if !report_files_set.insert(path.clone()) {
                        issues.push(format!("publish-report.json report_files 包含重复路径：{path}"));
                    }
                    if let Err(reason) = validate_portable_relative_path(path) {
                        issues.push(format!("publish-report.json report_files 路径不安全（{reason}）：{path}"));
                        continue;
                    }
                    if !actual.contains_key(path) {
                        issues.push(format!("publish-report.json report_files 指向不存在的文件：{path}"));
                    }
                }
                for path in actual.keys() {
                    if path.starts_with("compatibility/") && !report_files_set.contains(path) {
                        issues.push(format!(
                            "compatibility 报告文件未登记在 publish-report.json report_files：{path}"
                        ));
                    }
                    if !file_paths.contains(path) && !report_files_set.contains(path) {
                        issues.push(format!("包内存在未登记/未归属文件：{path}"));
                    }
                }
                for check in &publish_report.export_checks {
                    check_export_file_check(
                        actual,
                        check,
                        "publish-report.export_checks",
                        &mut issues,
                    );
                }
                for target in &publish_report.targets {
                    for check in &target.file_checks {
                        check_export_file_check(
                            actual,
                            check,
                            "publish-report.targets.file_checks",
                            &mut issues,
                        );
                    }
                }
                if let Some(reconnect) = &publish_report.reconnect {
                    if reconnect != reconnect_expected {
                        issues.push("publish-report.json 的 reconnect 摘要与实际包内媒体校验不一致".to_string());
                    }
                }
                match actual.get(DELIVERY_PUBLISH_REPORT_TEXT) {
                    Some(text) if *text == publish_report.to_text().into_bytes() => {}
                    Some(_) => issues.push("publish-report.txt 与 publish-report.json 内容不一致".to_string()),
                    None => issues.push("缺少 compatibility/publish-report.txt".to_string()),
                }
            }
            Err(_) => issues.push("publish-report.json 无法解析".to_string()),
        },
        None => issues.push("缺少 compatibility/publish-report.json".to_string()),
    }

    // relink-report (present after a successful relink; both files required)
    let relink_json = actual.get(DELIVERY_RELINK_REPORT_JSON);
    let relink_text = actual.get(DELIVERY_RELINK_REPORT_TEXT);
    if relink_json.is_some() || relink_text.is_some() {
        match (relink_json, relink_text) {
            (Some(json_bytes), Some(text_bytes)) => {
                match serde_json::from_slice::<DeliveryRelinkReport>(json_bytes) {
                    Ok(report) => {
                        if !report.succeeded
                            || !report.portable_after_relocation
                            || !report.all_manifest_reconnected
                            || !report.all_xml_references_resolved
                            || !report.wrote_fcpxml
                            || !report.wrote_reports
                        {
                            issues.push("relink-report.json 未记录为完全成功/可移植状态".to_string());
                        }
                        if report.project_id != Some(manifest.project_id)
                            || report.revision_id != Some(manifest.revision_id)
                        {
                            issues.push("relink-report.json 的项目/固定版本身份与 manifest.json 不一致".to_string());
                        }
                        if report.reconnect != *reconnect_expected {
                            issues.push("relink-report.json 的 reconnect 摘要与实际包内媒体校验不一致".to_string());
                        }
                        if report.xml_references.len() != computed_xml_checks.len()
                            || report.relinked_references != computed_xml_summary.resolved
                        {
                            issues.push("relink-report.json 的引用统计与当前 FCPXML 校验不一致".to_string());
                        }
                        for check in &report.xml_references {
                            if check.status != DeliveryXmlReferenceStatus::Matched
                                || !check.inside_package_root
                            {
                                issues.push("relink-report.json 记录了未解析/包外媒体引用".to_string());
                                continue;
                            }
                            let Some(relative) = check.relative_path.as_deref() else {
                                issues.push("relink-report.json 引用记录缺少相对路径".to_string());
                                continue;
                            };
                            match actual_digest(actual, relative) {
                                Some((actual_size, actual_sha)) => {
                                    if check.actual_sha256.as_deref() != Some(actual_sha.as_str())
                                        || check.expected_sha256.as_deref() != Some(actual_sha.as_str())
                                        || actual_size == 0
                                    {
                                        issues.push(format!(
                                            "relink-report.json 记录的哈希与包内实际媒体不一致：{relative}"
                                        ));
                                    }
                                }
                                None => issues.push(format!(
                                    "relink-report.json 引用的包内媒体不存在：{relative}"
                                )),
                            }
                        }
                        if *text_bytes != report.to_text().into_bytes() {
                            issues.push("relink-report.txt 与 relink-report.json 内容不一致".to_string());
                        }
                    }
                    Err(_) => issues.push("relink-report.json 无法解析".to_string()),
                }
            }
            _ => issues.push("relink-report.json/.txt 必须同时存在".to_string()),
        }
    }
    issues.sort();
    issues.dedup();
    issues
}

/// Validate manifest media files, every `media-rep src`, and every recorded
/// report hash/size against the actual package bytes (recomputed, never trusted
/// from reports). Read-only. After a directory move, stale absolute URIs are
/// reported as unresolved; tampered/missing files or stale report records also
/// block portable success.
pub fn validate_delivery_package_references(package_root: &Path) -> DeliveryPackageReferenceReport {
    let mut issues = Vec::new();
    let (actual, collect_issues) = collect_actual_package_files(package_root);
    issues.extend(collect_issues);

    let manifest_bytes = actual.get(DELIVERY_MANIFEST_FILENAME).cloned();
    let manifest = match manifest_bytes {
        Some(bytes) => match serde_json::from_slice::<DeliveryManifest>(&bytes) {
            Ok(manifest) => Some(manifest),
            Err(error) => {
                issues.push(format!("manifest.json 解析失败：{error}"));
                None
            }
        },
        None => {
            issues.push("manifest.json 无法读取或缺失".to_string());
            None
        }
    };
    let reconnect = match &manifest {
        Some(manifest) => {
            let report = reconnect_delivery_manifest(manifest, package_root);
            summarize_reconnect(&report)
        }
        None => empty_reconnect_summary(Some("manifest.json 不可用".to_string())),
    };
    let fcpxml_path = package_root.join(DELIVERY_FCPXML_RELATIVE_PATH);
    let mut checks = Vec::new();
    let mut xml_total = 0usize;
    let mut xml_resolved = 0usize;
    let mut xml_summary = DeliveryXmlReferenceSummary {
        total: 0,
        resolved: 0,
        all_resolved: false,
        inside_package_root: false,
        checked_against: String::new(),
    };
    let mut markers = DeliveryMarkerCompatibility {
        model_supports_markers: false,
        xml_markers_emitted: 0,
        message: String::new(),
    };
    match (manifest.as_ref(), fs::read_to_string(&fcpxml_path)) {
        (Some(manifest), Ok(xml)) => {
            markers.xml_markers_emitted = count_xml_elements(&xml, "marker");
            markers.message = format!(
                "项目/Revision 模型当前没有时间线同步标记字段，XML 中实际 <marker> 数：{}；若参考期望包含同步 marker，这是元数据缺口，不等同于音画失步。",
                markers.xml_markers_emitted
            );
            let (ref_checks, summary, ref_issues) = check_xml_references(manifest, package_root, &xml);
            xml_total = summary.total;
            xml_resolved = summary.resolved;
            checks = ref_checks;
            xml_summary = summary;
            issues.extend(ref_issues);
        }
        (Some(_), Err(error)) => {
            issues.push(format!("exports/handoff.fcpxml 无法读取：{error}"));
            markers.message = "缺少 exports/handoff.fcpxml，无法核对 marker 元数据。".to_string();
        }
        (None, _) => {
            markers.message = "缺少有效 manifest.json，无法核对 XML 媒体引用。".to_string();
        }
    }
    if !reconnect.manifest_errors.is_empty() {
        issues.extend(reconnect.manifest_errors.clone());
    }
    if let Some(manifest) = &manifest {
        issues.extend(validate_package_layout(package_root, manifest, &actual));
    }
    let all_manifest_reconnected = reconnect.all_reconnected;
    let all_xml_references_resolved = match &manifest {
        Some(manifest) => {
            let referenced: BTreeSet<&str> = checks
                .iter()
                .filter(|check| check.status.is_matched())
                .filter_map(|check| check.relative_path.as_deref())
                .collect();
            let expected: BTreeSet<&str> = manifest
                .entries
                .iter()
                .map(|entry| entry.relative_path.as_str())
                .collect();
            xml_total == xml_resolved
                && referenced == expected
                && fcpxml_path.is_file()
        }
        None => false,
    };
    let inside_root = checks.iter().all(|check| check.inside_package_root);
    let consistency_issues = match &manifest {
        Some(manifest) => validate_report_consistency(
            manifest,
            &actual,
            &reconnect,
            &xml_summary,
            &checks,
            &markers,
        ),
        None => Vec::new(),
    };
    let report_consistency_ok = manifest.is_some() && consistency_issues.is_empty();
    issues.extend(consistency_issues);
    issues.sort();
    issues.dedup();
    let portable_after_relocation = all_manifest_reconnected
        && all_xml_references_resolved
        && inside_root
        && report_consistency_ok
        && issues.is_empty();
    let recovery_steps = if portable_after_relocation {
        vec!["当前包目录内 manifest、FCPXML 引用、报告哈希与包内实际媒体全部一致；可继续在目标机器验证导入。".to_string()]
    } else {
        vec![
            "在当前包根目录运行 relink_delivery_package_fcpxml 重写 FCPXML 引用并重新计算报告哈希。".to_string(),
            "若包内媒体/报告缺失、被篡改、记录哈希与实际字节不一致，恢复原始媒体或从固定版本重新生成交付包；禁止用同名不同内容文件替代。".to_string(),
            "缺重映射/缺源/报告不一致状态下不得标为便携完成或真机通过。".to_string(),
        ]
    };
    DeliveryPackageReferenceReport {
        schema_version: PACKAGE_REFERENCE_SCHEMA_VERSION,
        project_id: manifest.as_ref().map(|manifest| manifest.project_id),
        revision_id: manifest.as_ref().map(|manifest| manifest.revision_id),
        reconnect,
        xml_references_total: xml_total,
        xml_references_resolved: xml_resolved,
        xml_references: checks,
        all_manifest_reconnected,
        all_xml_references_resolved,
        report_consistency_ok,
        portable_after_relocation,
        markers,
        issues,
        recovery_steps,
    }
}

fn relink_failure(
    manifest: Option<&DeliveryManifest>,
    reconnect: DeliveryPackageReconnectSummary,
    checks: Vec<DeliveryXmlReferenceCheck>,
    mut issues: Vec<String>,
) -> DeliveryRelinkError {
    issues.sort();
    issues.dedup();
    DeliveryRelinkError {
        report: DeliveryRelinkReport {
            schema_version: RELINK_REPORT_SCHEMA_VERSION,
            project_id: manifest.map(|manifest| manifest.project_id),
            revision_id: manifest.map(|manifest| manifest.revision_id),
            succeeded: false,
            relinked_references: 0,
            all_manifest_reconnected: reconnect.all_reconnected,
            all_xml_references_resolved: false,
            portable_after_relocation: false,
            wrote_fcpxml: false,
            wrote_reports: false,
            reconnect,
            xml_references: checks,
            issues,
            recovery_steps: vec![
                "旧 FCPXML 与报告未改动；恢复包内缺失/被改写的媒体后重试。".to_string(),
                "禁止用同名不同内容文件替代缺失媒体；必要时从固定版本重新生成交付包。".to_string(),
            ],
        },
    }
}

fn rebuild_publish_file_entries(
    manifest: &DeliveryManifest,
    existing: &[DeliveryPublishedFile],
    final_files: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<DeliveryPublishedFile>, String> {
    let existing_by_path: BTreeMap<&str, &DeliveryPublishedFile> = existing
        .iter()
        .map(|file| (file.relative_path.as_str(), file))
        .collect();
    let mut entries = Vec::new();
    for (relative_path, bytes) in final_files {
        if relative_path == DELIVERY_PUBLISH_REPORT_JSON
            || relative_path == DELIVERY_PUBLISH_REPORT_TEXT
        {
            continue;
        }
        let digest = sha256_hex(bytes);
        if let Some(previous) = existing_by_path.get(relative_path.as_str()) {
            entries.push(DeliveryPublishedFile {
                relative_path: previous.relative_path.clone(),
                role: previous.role,
                size_bytes: bytes.len() as u64,
                sha256: digest,
                entry_id: previous.entry_id.clone(),
                material_kind: previous.material_kind,
            });
            continue;
        }
        let (role, entry_id, material_kind) = if relative_path == DELIVERY_MANIFEST_FILENAME {
            (DeliveryPublishedFileRole::Manifest, None, None)
        } else if relative_path == DELIVERY_FCPXML_RELATIVE_PATH {
            (DeliveryPublishedFileRole::ExportFcpxml, None, None)
        } else if relative_path == DELIVERY_SRT_RELATIVE_PATH {
            (DeliveryPublishedFileRole::ExportSrt, None, None)
        } else if let Some(entry) = manifest
            .entries
            .iter()
            .find(|entry| entry.relative_path == *relative_path)
        {
            (
                DeliveryPublishedFileRole::Media,
                Some(entry.id.clone()),
                Some(entry.kind),
            )
        } else if let Some(name) = relative_path.strip_prefix("compatibility/") {
            if !KNOWN_COMPATIBILITY_REPORT_FILES.contains(&name) {
                return Err(format!(
                    "拒绝将未知 compatibility 文件收编为交付报告：{relative_path}"
                ));
            }
            (DeliveryPublishedFileRole::CompatibilityReport, None, None)
        } else {
            return Err(format!("包内文件无法归属到发布报告文件角色：{relative_path}"));
        };
        entries.push(DeliveryPublishedFile {
            relative_path: relative_path.clone(),
            role,
            size_bytes: bytes.len() as u64,
            sha256: digest,
            entry_id,
            material_kind,
        });
    }
    entries.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok(entries)
}

fn update_targets_file_checks(
    targets: &mut [DeliveryTargetStatus],
    final_files: &BTreeMap<String, Vec<u8>>,
) {
    for target in targets {
        for check in &mut target.file_checks {
            update_export_file_check(check, final_files);
        }
    }
}

fn update_export_checks(
    checks: &mut [DeliveryExportFileCheck],
    final_files: &BTreeMap<String, Vec<u8>>,
) {
    for check in checks {
        update_export_file_check(check, final_files);
    }
}

fn validate_package_layout(
    package_root: &Path,
    manifest: &DeliveryManifest,
    actual: &BTreeMap<String, Vec<u8>>,
) -> Vec<String> {
    let mut issues = Vec::new();
    let allowed_root_dirs = ["compatibility", "exports", "media", "sounds", "artwork"];
    let root_entries = match fs::read_dir(package_root) {
        Ok(entries) => entries,
        Err(error) => {
            issues.push(format!("无法读取旧包根目录：{error}"));
            return issues;
        }
    };
    for entry in root_entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                issues.push(format!("无法读取旧包根目录项：{error}"));
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                issues.push(format!("无法读取旧包条目属性（{name}）：{error}"));
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            issues.push(format!("旧包包含符号链接，拒绝重连：{name}"));
            continue;
        }
        if metadata.is_dir() {
            if !allowed_root_dirs.contains(&name.as_str()) {
                issues.push(format!("旧包包含未登记/未知根目录：{name}"));
                continue;
            }
            let children = match fs::read_dir(&path) {
                Ok(children) => children,
                Err(error) => {
                    issues.push(format!("无法读取旧包目录（{name}）：{error}"));
                    continue;
                }
            };
            let mut child_count = 0usize;
            for child in children {
                let child = match child {
                    Ok(child) => child,
                    Err(error) => {
                        issues.push(format!("无法读取旧包目录项（{name}）：{error}"));
                        continue;
                    }
                };
                let child_name = child.file_name().to_string_lossy().into_owned();
                let child_path = child.path();
                let child_meta = match fs::symlink_metadata(&child_path) {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        issues.push(format!("无法读取旧包条目属性（{name}/{child_name}）：{error}"));
                        continue;
                    }
                };
                if child_meta.file_type().is_symlink() {
                    issues.push(format!("旧包包含符号链接，拒绝重连：{name}/{child_name}"));
                    continue;
                }
                if child_meta.is_dir() {
                    issues.push(format!("旧包包含未登记嵌套目录：{name}/{child_name}"));
                    continue;
                }
                if !child_meta.is_file() {
                    issues.push(format!("旧包包含非普通文件/目录：{name}/{child_name}"));
                    continue;
                }
                child_count += 1;
                let relative = format!("{name}/{child_name}");
                match name.as_str() {
                    "compatibility" => {
                        if !KNOWN_COMPATIBILITY_REPORT_FILES.contains(&child_name.as_str()) {
                            issues.push(format!("旧包 compatibility 包含未登记文件：{relative}"));
                        }
                    }
                    "exports" => {
                        if child_name != "handoff.fcpxml" && child_name != "handoff.srt" {
                            issues.push(format!("旧包 exports 包含未登记文件：{relative}"));
                        }
                    }
                    "media" | "sounds" | "artwork" => {
                        if !manifest.entries.iter().any(|entry| entry.relative_path == relative) {
                            issues.push(format!("旧包媒体目录包含清单外文件：{relative}"));
                        }
                    }
                    _ => {}
                }
            }
            if child_count == 0 {
                issues.push(format!("旧包包含空目录：{name}"));
            }
        } else if metadata.is_file() {
            if name != DELIVERY_MANIFEST_FILENAME {
                issues.push(format!("旧包根目录包含未登记文件：{name}"));
            }
        } else {
            issues.push(format!("旧包包含特殊文件/对象：{name}"));
        }
    }
    let manifest_paths: BTreeSet<&str> = manifest
        .entries
        .iter()
        .map(|entry| entry.relative_path.as_str())
        .collect();
    for entry in &manifest.entries {
        if let Err(reason) = validate_portable_relative_path(&entry.relative_path) {
            issues.push(format!(
                "旧 manifest 条目相对路径不安全（{reason}）：{}",
                entry.relative_path
            ));
        }
        if !actual.contains_key(&entry.relative_path) {
            issues.push(format!("旧包缺少 manifest 登记的媒体文件：{}", entry.relative_path));
        }
    }
    for path in actual.keys() {
        if let Err(reason) = validate_portable_relative_path(path) {
            issues.push(format!("旧包实际文件路径不安全（{reason}）：{path}"));
        }
        if path.starts_with("media/")
            || path.starts_with("sounds/")
            || path.starts_with("artwork/")
        {
            if !manifest_paths.contains(path.as_str()) {
                issues.push(format!("旧包存在 manifest 未登记媒体文件：{path}"));
            }
        }
    }
    issues.sort();
    issues.dedup();
    issues
}

fn preflight_old_xml_summary(
    manifest: &DeliveryManifest,
    actual: &BTreeMap<String, Vec<u8>>,
    old_xml: &str,
) -> (Vec<DeliveryXmlReferenceCheck>, DeliveryXmlReferenceSummary, Vec<String>) {
    let refs = extract_fcpxml_media_refs(old_xml);
    let mut src_counts: BTreeMap<String, usize> = BTreeMap::new();
    for media_ref in &refs {
        *src_counts.entry(media_ref.src.clone()).or_insert(0) += 1;
    }
    let mut checks = Vec::with_capacity(refs.len());
    let mut issues = Vec::new();
    for media_ref in refs {
        let duplicate = src_counts.get(&media_ref.src).copied().unwrap_or(0) > 1;
        let mut check = DeliveryXmlReferenceCheck {
            resource_id: media_ref.resource_id.clone(),
            relative_path: None,
            status: DeliveryXmlReferenceStatus::InvalidUri,
            inside_package_root: false,
            expected_sha256: None,
            actual_sha256: None,
            issue: None,
        };
        match decode_uri_path_for_check(&media_ref.src) {
            Err(reason) => {
                let issue = format!(
                    "旧 FCPXML 资源 {} 的媒体 URI 无法解析（{reason}）",
                    check.resource_id.as_deref().unwrap_or("-")
                );
                check.issue = Some(issue.clone());
                issues.push(issue);
            }
            Ok((_, raw_path)) => match match_entry_for_uri(manifest, &raw_path) {
                Err(reason) => {
                    let issue = format!(
                        "旧 FCPXML 资源 {}：{reason}",
                        check.resource_id.as_deref().unwrap_or("-")
                    );
                    check.status = DeliveryXmlReferenceStatus::Unmapped;
                    check.issue = Some(issue.clone());
                    issues.push(issue);
                }
                Ok(entry) => {
                    check.relative_path = Some(entry.relative_path.clone());
                    check.expected_sha256 = Some(entry.sha256.clone());
                    match actual.get(&entry.relative_path) {
                        Some(bytes) => {
                            let actual_sha = sha256_hex(bytes);
                            check.actual_sha256 = Some(actual_sha.clone());
                            if bytes.len() as u64 != entry.size_bytes {
                                check.status = DeliveryXmlReferenceStatus::SizeMismatch;
                                let issue = format!(
                                    "旧 FCPXML 引用的媒体大小与清单不一致：{}",
                                    entry.relative_path
                                );
                                check.issue = Some(issue.clone());
                                issues.push(issue);
                            } else if !actual_sha.eq_ignore_ascii_case(&entry.sha256) {
                                check.status = DeliveryXmlReferenceStatus::HashMismatch;
                                let issue = format!(
                                    "旧 FCPXML 引用的媒体 SHA-256 与清单不一致：{}",
                                    entry.relative_path
                                );
                                check.issue = Some(issue.clone());
                                issues.push(issue);
                            } else {
                                check.status = DeliveryXmlReferenceStatus::Matched;
                                check.inside_package_root = true;
                            }
                        }
                        None => {
                            check.status = DeliveryXmlReferenceStatus::Missing;
                            let issue = format!(
                                "旧 FCPXML 引用的包内媒体缺失：{}",
                                entry.relative_path
                            );
                            check.issue = Some(issue.clone());
                            issues.push(issue);
                        }
                    }
                }
            },
        }
        if duplicate {
            let issue = format!(
                "旧 FCPXML 存在重复 media-rep src（资源 {}；相对路径 {}）",
                check.resource_id.as_deref().unwrap_or("-"),
                check.relative_path.as_deref().unwrap_or("-")
            );
            check.status = DeliveryXmlReferenceStatus::DuplicateMediaSource;
            check.inside_package_root = false;
            check.issue = Some(issue.clone());
            issues.push(issue);
        }
        checks.push(check);
    }
    let resolved = checks.iter().filter(|check| check.status.is_matched()).count();
    let mut all_resolved = checks.len() == resolved;
    let referenced: BTreeSet<&str> = checks
        .iter()
        .filter(|check| check.status.is_matched())
        .filter_map(|check| check.relative_path.as_deref())
        .collect();
    let expected: BTreeSet<&str> = manifest
        .entries
        .iter()
        .map(|entry| entry.relative_path.as_str())
        .collect();
    if referenced != expected {
        issues.push("旧 FCPXML 媒体引用集合与旧 manifest 条目不一一对应".to_string());
        all_resolved = false;
    }
    let inside = checks.iter().all(|check| check.inside_package_root);
    let summary = DeliveryXmlReferenceSummary {
        total: checks.len(),
        resolved,
        all_resolved,
        inside_package_root: inside,
        checked_against: "preflight_old_package_before_relink".to_string(),
    };
    issues.sort();
    issues.dedup();
    (checks, summary, issues)
}

/// Rewrite a moved package's FCPXML `media-rep` URIs to the current package
/// root, verify every media file against the manifest hashes, recompute and
/// update every report hash/size consistently, and write
/// `compatibility/relink-report.*`. Any failure leaves the old FCPXML/reports
/// untouched and returns a failed report.
pub fn relink_delivery_package_fcpxml(
    package_root: &Path,
) -> Result<DeliveryRelinkReport, DeliveryRelinkError> {
    let manifest_path = package_root.join(DELIVERY_MANIFEST_FILENAME);
    let manifest_bytes = match fs::read(&manifest_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Err(relink_failure(
                None,
                empty_reconnect_summary(Some("manifest.json 不可用".to_string())),
                Vec::new(),
                vec![format!("manifest.json 无法读取：{error}")],
            ));
        }
    };
    let manifest: DeliveryManifest = match serde_json::from_slice(&manifest_bytes) {
        Ok(manifest) => manifest,
        Err(error) => {
            return Err(relink_failure(
                None,
                empty_reconnect_summary(Some("manifest.json 不可用".to_string())),
                Vec::new(),
                vec![format!("manifest.json 解析失败：{error}")],
            ));
        }
    };
    let reconnect_report = reconnect_delivery_manifest(&manifest, package_root);
    let reconnect_summary = summarize_reconnect(&reconnect_report);
    if !reconnect_summary.all_reconnected {
        let issues = if reconnect_summary.manifest_errors.is_empty() {
            vec![format!(
                "manifest 重连未通过：{} 条未匹配/未解决引用",
                reconnect_summary
                    .entries
                    .iter()
                    .filter(|entry| entry.status != DeliveryReconnectStatus::Matched)
                    .count()
                    + reconnect_summary.unresolved.len()
            )]
        } else {
            reconnect_summary.manifest_errors.clone()
        };
        return Err(relink_failure(
            Some(&manifest),
            reconnect_summary,
            Vec::new(),
            issues,
        ));
    }
    let (actual_old, collect_issues) = collect_actual_package_files(package_root);
    if !collect_issues.is_empty() {
        return Err(relink_failure(
            Some(&manifest),
            reconnect_summary,
            Vec::new(),
            collect_issues,
        ));
    }
    let manifest_actual_sha = actual_old
        .get(DELIVERY_MANIFEST_FILENAME)
        .map(|bytes| sha256_hex(bytes))
        .unwrap_or_default();

    // Parse and preflight the existing fixed-package reports before writing.
    let parse_required = |relative: &str,
                          reconnect_summary: &DeliveryPackageReconnectSummary,
                          checks: Vec<DeliveryXmlReferenceCheck>|
     -> Result<Vec<u8>, DeliveryRelinkError> {
        match actual_old.get(relative) {
            Some(bytes) => Ok(bytes.clone()),
            None => Err(relink_failure(
                Some(&manifest),
                reconnect_summary.clone(),
                checks,
                vec![format!("缺少必要报告/元数据（{relative}），无法安全重连")],
            )),
        }
    };
    let version_bytes = parse_required(
        DELIVERY_VERSION_INFO_RELATIVE_PATH,
        &reconnect_summary,
        Vec::new(),
    )?;
    let mut version: DeliveryPackageVersionInfo = serde_json::from_slice(&version_bytes)
        .map_err(|error| {
            relink_failure(
                Some(&manifest),
                reconnect_summary.clone(),
                Vec::new(),
                vec![format!("version.json 解析失败：{error}")],
            )
        })?;
    let detail_bytes = parse_required(
        DELIVERY_COMPATIBILITY_DETAIL_JSON,
        &reconnect_summary,
        Vec::new(),
    )?;
    let mut detail: DeliveryPackageCompatibilityDetail = serde_json::from_slice(&detail_bytes)
        .map_err(|error| {
            relink_failure(
                Some(&manifest),
                reconnect_summary.clone(),
                Vec::new(),
                vec![format!("compatibility-report.json 解析失败：{error}")],
            )
        })?;
    let reconnect_bytes = parse_required(
        DELIVERY_RECONNECT_REPORT_JSON,
        &reconnect_summary,
        Vec::new(),
    )?;
    let mut reconnect_compat: DeliveryPackageCompatibilityReport =
        serde_json::from_slice(&reconnect_bytes).map_err(|error| {
            relink_failure(
                Some(&manifest),
                reconnect_summary.clone(),
                Vec::new(),
                vec![format!("reconnect-report.json 解析失败：{error}")],
            )
        })?;
    let publish_bytes = parse_required(
        DELIVERY_PUBLISH_REPORT_JSON,
        &reconnect_summary,
        Vec::new(),
    )?;
    let mut publish_report: DeliveryPublishReport = serde_json::from_slice(&publish_bytes)
        .map_err(|error| {
            relink_failure(
                Some(&manifest),
                reconnect_summary.clone(),
                Vec::new(),
                vec![format!("publish-report.json 解析失败：{error}")],
            )
        })?;

    // Verify the old package's own report records before repairing a move.
    let mut preflight_issues = Vec::new();
    if !version.manifest_sha256.eq_ignore_ascii_case(&manifest_actual_sha)
        || detail.project_id != manifest.project_id
        || detail.revision_id != manifest.revision_id
        || !reconnect_compat.manifest_sha256.eq_ignore_ascii_case(&manifest_actual_sha)
        || !publish_report.published
        || publish_report.project_id != manifest.project_id
        || publish_report
            .manifest_sha256
            .as_deref()
            .map(|sha| !sha.eq_ignore_ascii_case(&manifest_actual_sha))
            .unwrap_or(true)
    {
        preflight_issues.push("旧交付包的报告身份/清单摘要与实际 manifest.json 不一致，拒绝在损坏包上重连".to_string());
    }
    match actual_digest(&actual_old, DELIVERY_FCPXML_RELATIVE_PATH) {
        Some((_, sha)) if version.exports.fcpxml_sha256.eq_ignore_ascii_case(&sha) => {}
        _ => preflight_issues.push("旧 version.json 的 FCPXML 哈希与实际文件不一致".to_string()),
    }
    match actual_digest(&actual_old, DELIVERY_SRT_RELATIVE_PATH) {
        Some((_, sha)) if version.exports.srt_sha256.eq_ignore_ascii_case(&sha) => {}
        _ => preflight_issues.push("旧 version.json 的 SRT 哈希与实际文件不一致".to_string()),
    }
    for file in &publish_report.files {
        check_recorded_digest(
            &actual_old,
            &file.relative_path,
            file.size_bytes,
            &file.sha256,
            "relink 前 publish-report.files",
            &mut preflight_issues,
        );
    }
    for target in &reconnect_compat.targets {
        for check in &target.file_checks {
            check_export_file_check(
                &actual_old,
                check,
                "relink 前 reconnect-report.targets",
                &mut preflight_issues,
            );
        }
    }
    // Strict old-package layout + full report/actual-file reconciliation
    // before modifying/reporting anything: an unregistered extra file under
    // compatibility/ (or any other layout escape/tamper) must never be
    // adopted or turned into portable success by relink.
    preflight_issues.extend(validate_package_layout(
        package_root,
        &manifest,
        &actual_old,
    ));
    match actual_old
        .get(DELIVERY_FCPXML_RELATIVE_PATH)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
    {
        Some(old_xml_preflight) => {
            let (old_checks, old_summary, old_xml_issues) =
                preflight_old_xml_summary(&manifest, &actual_old, old_xml_preflight);
            preflight_issues.extend(old_xml_issues);
            let old_markers = DeliveryMarkerCompatibility {
                model_supports_markers: false,
                xml_markers_emitted: count_xml_elements(old_xml_preflight, "marker"),
                message: "旧包 FCPXML marker 统计".to_string(),
            };
            preflight_issues.extend(validate_report_consistency(
                &manifest,
                &actual_old,
                &reconnect_summary,
                &old_summary,
                &old_checks,
                &old_markers,
            ));
        }
        None => preflight_issues.push("旧包 exports/handoff.fcpxml 缺失或不是 UTF-8".to_string()),
    }
    preflight_issues.sort();
    preflight_issues.dedup();
    if !preflight_issues.is_empty() {
        return Err(relink_failure(
            Some(&manifest),
            reconnect_summary,
            Vec::new(),
            preflight_issues,
        ));
    }

    let fcpxml_path = package_root.join(DELIVERY_FCPXML_RELATIVE_PATH);
    let old_fcpxml = match fs::read_to_string(&fcpxml_path) {
        Ok(xml) => xml,
        Err(error) => {
            return Err(relink_failure(
                Some(&manifest),
                reconnect_summary,
                Vec::new(),
                vec![format!("exports/handoff.fcpxml 无法读取：{error}")],
            ));
        }
    };
    let root_canonical = fs::canonicalize(package_root).map_err(|error| {
        relink_failure(
            Some(&manifest),
            reconnect_summary.clone(),
            Vec::new(),
            vec![format!("无法规范化当前包根目录：{error}")],
        )
    })?;
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    let mut issues = Vec::new();
    let mut pre_checks = Vec::new();
    for media_ref in extract_fcpxml_media_refs(&old_fcpxml) {
        let mut check = DeliveryXmlReferenceCheck {
            resource_id: media_ref.resource_id.clone(),
            relative_path: None,
            status: DeliveryXmlReferenceStatus::InvalidUri,
            inside_package_root: false,
            expected_sha256: None,
            actual_sha256: None,
            issue: None,
        };
        let decoded = decode_delivery_file_uri(&media_ref.src);
        let Some(decoded) = decoded.filter(|decoded| decoded.host.is_none()) else {
            let issue = format!(
                "资源 {} 的媒体 URI 无法解析",
                check.resource_id.as_deref().unwrap_or("-")
            );
            check.issue = Some(issue.clone());
            issues.push(issue);
            pre_checks.push(check);
            continue;
        };
        let raw_path = if cfg!(windows) {
            decoded.windows_path().unwrap_or(decoded.path)
        } else {
            decoded.path
        };
        let entry = match match_entry_for_uri(&manifest, &raw_path) {
            Ok(entry) => entry,
            Err(reason) => {
                let issue = format!(
                    "资源 {}：{reason}",
                    check.resource_id.as_deref().unwrap_or("-")
                );
                check.status = DeliveryXmlReferenceStatus::Unmapped;
                check.issue = Some(issue.clone());
                issues.push(issue);
                pre_checks.push(check);
                continue;
            }
        };
        check.relative_path = Some(entry.relative_path.clone());
        check.expected_sha256 = Some(entry.sha256.clone());
        let target = package_root.join(&entry.relative_path);
        match fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.file_type().is_file() && !metadata.file_type().is_symlink() => {
                match fs::read(&target) {
                    Ok(bytes) => {
                        let actual_sha = sha256_hex(&bytes);
                        check.actual_sha256 = Some(actual_sha.clone());
                        if bytes.len() as u64 != entry.size_bytes {
                            check.status = DeliveryXmlReferenceStatus::SizeMismatch;
                            let issue = format!(
                                "资源 {} 的包内媒体大小与 manifest 不一致：{}",
                                check.resource_id.as_deref().unwrap_or("-"),
                                entry.relative_path
                            );
                            check.issue = Some(issue.clone());
                            issues.push(issue);
                        } else if !actual_sha.eq_ignore_ascii_case(&entry.sha256) {
                            check.status = DeliveryXmlReferenceStatus::HashMismatch;
                            let issue = format!(
                                "资源 {} 的包内媒体 SHA-256 与 manifest 不一致：{}",
                                check.resource_id.as_deref().unwrap_or("-"),
                                entry.relative_path
                            );
                            check.issue = Some(issue.clone());
                            issues.push(issue);
                        } else {
                            let inside = fs::canonicalize(&target)
                                .map(|path| path.starts_with(&root_canonical))
                                .unwrap_or(false);
                            if inside {
                                check.status = DeliveryXmlReferenceStatus::Matched;
                                check.inside_package_root = true;
                                let new_uri = delivery_file_uri(&target);
                                map.insert(media_ref.src.clone(), new_uri);
                            } else {
                                check.status = DeliveryXmlReferenceStatus::OutsidePackageRoot;
                                let issue = format!(
                                    "资源 {} 的包内媒体解析到包根目录之外：{}",
                                    check.resource_id.as_deref().unwrap_or("-"),
                                    entry.relative_path
                                );
                                check.issue = Some(issue.clone());
                                issues.push(issue);
                            }
                        }
                    }
                    Err(error) => {
                        check.status = DeliveryXmlReferenceStatus::Missing;
                        let issue = format!(
                            "资源 {} 的包内媒体无法读取（{error}）：{}",
                            check.resource_id.as_deref().unwrap_or("-"),
                            entry.relative_path
                        );
                        check.issue = Some(issue.clone());
                        issues.push(issue);
                    }
                }
            }
            Ok(_) => {
                check.status = DeliveryXmlReferenceStatus::NotRegularFile;
                let issue = format!(
                    "资源 {} 的包内媒体不是普通文件：{}",
                    check.resource_id.as_deref().unwrap_or("-"),
                    entry.relative_path
                );
                check.issue = Some(issue.clone());
                issues.push(issue);
            }
            Err(_) => {
                check.status = DeliveryXmlReferenceStatus::Missing;
                let issue = format!(
                    "资源 {} 的包内媒体缺失：{}",
                    check.resource_id.as_deref().unwrap_or("-"),
                    entry.relative_path
                );
                check.issue = Some(issue.clone());
                issues.push(issue);
            }
        }
        pre_checks.push(check);
    }
    if !issues.is_empty() {
        return Err(relink_failure(
            Some(&manifest),
            reconnect_summary,
            pre_checks,
            issues,
        ));
    }
    let (rewritten_fcpxml, _used) = match rewrite_fcpxml_media_refs(&old_fcpxml, |old_src| {
        let new_uri = map
            .get(old_src)
            .cloned()
            .ok_or_else(|| "缺少媒体引用重映射".to_string())?;
        Ok((new_uri, None))
    }) {
        Ok(result) => result,
        Err(error) => {
            return Err(relink_failure(
                Some(&manifest),
                reconnect_summary,
                pre_checks,
                vec![format!("重写 FCPXML 媒体引用失败：{error}")],
            ));
        }
    };
    let new_fcpxml = match deduplicate_fcpxml_media_resources(&rewritten_fcpxml) {
        Ok((xml, _)) => xml,
        Err(error) => {
            return Err(relink_failure(
                Some(&manifest),
                reconnect_summary,
                pre_checks,
                vec![format!("重连后 FCPXML 别名去重失败：{error}")],
            ));
        }
    };
    let (post_checks, post_summary, post_issues) =
        check_xml_references(&manifest, package_root, &new_fcpxml);
    if !post_summary.all_resolved || !post_issues.is_empty() {
        return Err(relink_failure(
            Some(&manifest),
            reconnect_summary,
            post_checks,
            if post_issues.is_empty() {
                vec!["重写后的 FCPXML 媒体引用未全部解析到包内唯一实际媒体".to_string()]
            } else {
                post_issues
            },
        ));
    }
    let new_fcpxml_bytes = new_fcpxml.as_bytes().to_vec();
    let new_fcpxml_sha = sha256_hex(&new_fcpxml_bytes);
    let now_markers = DeliveryMarkerCompatibility {
        model_supports_markers: false,
        xml_markers_emitted: count_xml_elements(&new_fcpxml, "marker"),
        message: "项目/Revision 模型当前没有时间线同步标记字段，若参考期望包含同步 marker 这是元数据缺口，不等同于音画失步。".to_string(),
    };
    let actual_srt_sha = actual_digest(&actual_old, DELIVERY_SRT_RELATIVE_PATH)
        .map(|(_, sha)| sha)
        .unwrap_or_default();

    let mut final_files = actual_old.clone();
    // 1. FCPXML
    final_files.insert(DELIVERY_FCPXML_RELATIVE_PATH.to_string(), new_fcpxml_bytes);
    // 2. Version info
    version.manifest_sha256 = manifest_actual_sha.clone();
    version.exports.fcpxml_sha256 = new_fcpxml_sha.clone();
    version.exports.srt_sha256 = actual_srt_sha;
    let version_new = format!("{}\n", version.to_json_pretty()).into_bytes();
    final_files.insert(DELIVERY_VERSION_INFO_RELATIVE_PATH.to_string(), version_new);
    // 3. Per-object compatibility detail
    detail.project_id = manifest.project_id;
    detail.revision_id = manifest.revision_id;
    detail.revision_number = manifest.revision_number;
    detail.xml_references = DeliveryXmlReferenceSummary {
        total: post_summary.total,
        resolved: post_summary.resolved,
        all_resolved: true,
        inside_package_root: true,
        checked_against: "relinked_package_media_files_and_manifest_sha256".to_string(),
    };
    detail.markers = now_markers.clone();
    detail.notes.push(
        "本包已执行 relink_delivery_package_fcpxml：FCPXML 媒体引用已重连到当前包目录，并已按最终字节重算全部报告哈希/大小；真机导入/重开仍未验证。".to_string(),
    );
    detail.notes.sort();
    detail.notes.dedup();
    final_files.insert(
        DELIVERY_COMPATIBILITY_DETAIL_JSON.to_string(),
        format!("{}\n", detail.to_json_pretty()).into_bytes(),
    );
    final_files.insert(
        DELIVERY_COMPATIBILITY_DETAIL_TEXT.to_string(),
        detail.to_text().into_bytes(),
    );
    // 4. Reconnect/compatibility report (targets file_checks updated to final bytes)
    reconnect_compat.project_id = manifest.project_id;
    reconnect_compat.project_name = manifest.project_name.clone();
    reconnect_compat.revision_id = manifest.revision_id;
    reconnect_compat.revision_number = manifest.revision_number;
    reconnect_compat.manifest_sha256 = manifest_actual_sha.clone();
    reconnect_compat.reconnect = reconnect_summary.clone();
    reconnect_compat
        .notes
        .push("本包已执行 relink_delivery_package_fcpxml：已按当前包根目录重写 FCPXML 引用并按最终字节重算报告哈希/大小。".to_string());
    reconnect_compat.notes.sort();
    reconnect_compat.notes.dedup();
    update_targets_file_checks(&mut reconnect_compat.targets, &final_files);
    for check in &mut reconnect_compat.targets {
        for file_check in &mut check.file_checks {
            update_export_file_check(file_check, &final_files);
        }
    }
    final_files.insert(
        DELIVERY_RECONNECT_REPORT_JSON.to_string(),
        format!("{}\n", reconnect_compat.to_json_pretty()).into_bytes(),
    );
    final_files.insert(
        DELIVERY_RECONNECT_REPORT_TEXT.to_string(),
        reconnect_compat.to_text().into_bytes(),
    );
    // 5. Relink report (deterministic, no self hash)
    let relinked_references = post_summary.resolved;
    let report = DeliveryRelinkReport {
        schema_version: RELINK_REPORT_SCHEMA_VERSION,
        project_id: Some(manifest.project_id),
        revision_id: Some(manifest.revision_id),
        succeeded: true,
        relinked_references,
        all_manifest_reconnected: true,
        all_xml_references_resolved: true,
        portable_after_relocation: true,
        wrote_fcpxml: true,
        wrote_reports: true,
        reconnect: reconnect_summary.clone(),
        xml_references: post_checks.clone(),
        issues: Vec::new(),
        recovery_steps: vec![
            "已把 exports/handoff.fcpxml 的同机 file:// 媒体引用重写到当前包根目录，并逐文件按最终字节重算报告哈希/大小。".to_string(),
            "已更新 compatibility 下全部相关报告；在目标机器仍需完成真实软件导入/重开验证。".to_string(),
        ],
    };
    final_files.insert(
        DELIVERY_RELINK_REPORT_JSON.to_string(),
        format!("{}\n", report.to_json_pretty()).into_bytes(),
    );
    final_files.insert(
        DELIVERY_RELINK_REPORT_TEXT.to_string(),
        report.to_text().into_bytes(),
    );
    // 6. Publish report: rebuild all file digests, report_files, file_checks,
    // targets and reconnect summary from the final package bytes. Publish
    // report itself is listed in report_files (no self SHA in files[]).
    publish_report.project_id = manifest.project_id;
    publish_report.project_name = manifest.project_name.clone();
    publish_report.revision_id = manifest.revision_id;
    publish_report.revision_number = manifest.revision_number;
    publish_report.manifest_sha256 = Some(manifest_actual_sha.clone());
    publish_report.reconnect = Some(reconnect_summary.clone());
    publish_report.files = match rebuild_publish_file_entries(
        &manifest,
        &publish_report.files,
        &final_files,
    ) {
        Ok(files) => files,
        Err(error) => {
            return Err(relink_failure(
                Some(&manifest),
                reconnect_summary,
                post_checks,
                vec![error],
            ));
        }
    };
    update_export_checks(&mut publish_report.export_checks, &final_files);
    update_targets_file_checks(&mut publish_report.targets, &final_files);
    let mut report_files: Vec<String> = final_files
        .keys()
        .filter(|path| path.starts_with("compatibility/"))
        .cloned()
        .collect();
    report_files.push(DELIVERY_PUBLISH_REPORT_JSON.to_string());
    report_files.push(DELIVERY_PUBLISH_REPORT_TEXT.to_string());
    report_files.sort();
    report_files.dedup();
    publish_report.report_files = report_files;
    let publish_json = format!("{}\n", publish_report.to_json_pretty()).into_bytes();
    let publish_text = publish_report.to_text().into_bytes();
    final_files.insert(DELIVERY_PUBLISH_REPORT_JSON.to_string(), publish_json.clone());
    final_files.insert(DELIVERY_PUBLISH_REPORT_TEXT.to_string(), publish_text.clone());

    // Write only our known package files; rollback old bytes on any error or
    // validation failure so a failed relink leaves the old package intact.
    let changed_paths = [
        DELIVERY_FCPXML_RELATIVE_PATH,
        DELIVERY_VERSION_INFO_RELATIVE_PATH,
        DELIVERY_COMPATIBILITY_DETAIL_JSON,
        DELIVERY_COMPATIBILITY_DETAIL_TEXT,
        DELIVERY_RECONNECT_REPORT_JSON,
        DELIVERY_RECONNECT_REPORT_TEXT,
        DELIVERY_RELINK_REPORT_JSON,
        DELIVERY_RELINK_REPORT_TEXT,
        DELIVERY_PUBLISH_REPORT_JSON,
        DELIVERY_PUBLISH_REPORT_TEXT,
    ];
    let updates: Vec<(String, Vec<u8>)> = changed_paths
        .iter()
        .map(|path| {
            (
                (*path).to_string(),
                final_files
                    .get(*path)
                    .cloned()
                    .unwrap_or_default(),
            )
        })
        .collect();
    if let Err(error) = replace_package_files(package_root, &updates) {
        return Err(relink_failure(
            Some(&manifest),
            reconnect_summary,
            post_checks,
            vec![format!("写入重连结果失败，旧 FCPXML/报告已尽力保持原样：{error}")],
        ));
    }
    let validated = validate_delivery_package_references(package_root);
    if !validated.portable_after_relocation {
        // Best-effort restore of the previous package files.
        let restore_updates: Vec<(String, Vec<u8>)> = changed_paths
            .iter()
            .filter_map(|path| {
                actual_old
                    .get(*path)
                    .map(|bytes| ((*path).to_string(), bytes.clone()))
            })
            .collect();
        let _ = replace_package_files(package_root, &restore_updates);
        for path in [DELIVERY_RELINK_REPORT_JSON, DELIVERY_RELINK_REPORT_TEXT] {
            if !actual_old.contains_key(path) {
                let _ = fs::remove_file(package_root.join(path));
            }
        }
        return Err(relink_failure(
            Some(&manifest),
            reconnect_summary,
            post_checks,
            if validated.issues.is_empty() {
                vec!["relink 后自校验未通过，已恢复旧包文件".to_string()]
            } else {
                validated.issues
            },
        ));
    }
    Ok(report)
}

fn replace_package_files(package_root: &Path, updates: &[(String, Vec<u8>)]) -> Result<(), String> {
    let root = fs::canonicalize(package_root).map_err(|error| format!("包根目录无效：{error}"))?;
    let mut prepared = Vec::new();
    for (relative_path, bytes) in updates {
        validate_portable_relative_path(relative_path)?;
        let destination = package_root.join(relative_path);
        let parent = destination
            .parent()
            .ok_or_else(|| format!("目标缺少父目录：{relative_path}"))?;
        let parent_meta = fs::symlink_metadata(parent)
            .map_err(|error| format!("目标父目录无效（{relative_path}）：{error}"))?;
        if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
            return Err(format!("目标父目录不是普通目录：{relative_path}"));
        }
        match fs::symlink_metadata(&destination) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    return Err(format!("目标不是普通文件，拒绝覆盖：{relative_path}"));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("无法检查目标（{relative_path}）：{error}")),
        }
        let canonical_parent = fs::canonicalize(parent)
            .map_err(|error| format!("无法规范化目标父目录（{relative_path}）：{error}"))?;
        if !canonical_parent.starts_with(&root) {
            return Err(format!("目标路径超出包根目录：{relative_path}"));
        }
        prepared.push((relative_path.clone(), destination, bytes.clone()));
    }
    let mut backups: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    let mut temp_files: Vec<PathBuf> = Vec::new();
    for (relative_path, destination, bytes) in &prepared {
        let old = match fs::read(destination) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("无法读取旧文件（{relative_path}）：{error}")),
        };
        let parent = destination.parent().unwrap_or(&root);
        let temp = parent.join(format!(".relink-{}.tmp", Uuid::new_v4().simple()));
        let write_result = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            file.write_all(bytes)?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temp);
            for (previous, previous_old) in backups.into_iter().rev() {
                restore_file(&previous, previous_old);
            }
            return Err(format!("写入暂存文件失败（{relative_path}）：{error}"));
        }
        temp_files.push(temp.clone());
        if let Err(error) = fs::rename(&temp, destination) {
            let _ = fs::remove_file(&temp);
            for (previous, previous_old) in backups.into_iter().rev() {
                restore_file(&previous, previous_old);
            }
            return Err(format!("替换文件失败（{relative_path}）：{error}"));
        }
        backups.push((destination.clone(), old));
    }
    for temp in temp_files {
        let _ = fs::remove_file(temp);
    }
    Ok(())
}

fn restore_file(path: &Path, old: Option<Vec<u8>>) {
    match old {
        Some(bytes) => {
            let _ = fs::write(path, bytes);
        }
        None => {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_reference_scanner_tracks_asset_and_rewrites_src_only() {
        let xml = r#"<fcpxml version="1.10"><resources><asset id="r2" name="A"><media-rep kind="original-media" src="file:///tmp/A.mov"/></asset></resources></fcpxml>"#;
        let refs = extract_fcpxml_media_refs(xml);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].resource_id.as_deref(), Some("r2"));
        let (rewritten, used) = rewrite_fcpxml_media_refs(xml, |_| {
            Ok(("file:///new/A%20B.mov".to_string(), Some("media/A.mov".to_string())))
        })
        .unwrap();
        assert!(rewritten.contains("src=\"file:///new/A%20B.mov\""));
        assert_eq!(used, vec!["media/A.mov".to_string()]);
        assert!(rewritten.contains("name=\"A\""));
    }
}
