//! T20-A delivery manifest, media collection and same-host relocation/reconnect.
//!
//! This module is the read-only manifest/collection/reconnect layer. It reuses
//! the T15 export snapshot (fixed revision, used materials, normalized paths and
//! missing-source states) and keeps media categories (`video`, `image`, `audio`)
//! separate, matching the category semantics of the FCPXML resource table.
//!
//! Scope and non-goals:
//! - Does not write, copy, move, overwrite or publish user files.
//! - Does not change `render::export_fcpxml` / `render::export_srt` or any
//!   exporter/API/CLI entry point.
//! - T20-B fault injection (source missing/output conflict/disk full/file busy
//!   retry), staged publication and reopening the three target applications are
//!   **not implemented here**. No real Final Cut Pro import is verified.
//! - SHA-256 reuses the existing verified `session::publish::sha256_hex`.
//!   Both collection and reconnect read each file whole into memory with
//!   `fs::read`; no streaming digest helper is exposed without editing
//!   `src/session/`. The reconnect path also has the usual
//!   canonicalize -> metadata -> read TOCTOU residual risk (a file replaced
//!   between checks could still be read); staged publication/hardening is T20-B.
//! - Portable manifest JSON contains only relative bundle paths, never local
//!   absolute paths. Reconnect reports are local diagnostics and may include
//!   the resolved absolute path under the explicitly supplied new root.
//!
//! Rules:
//! - One physical source file referenced by multiple clips/overlays/audio cues
//!   is collected once per category. Physical identity is (device, inode) on
//!   Unix (covering hard links and symlink aliases via canonicalization), and
//!   canonical path on other platforms. Different files that merely share a
//!   basename or identical bytes are never merged. The same physical file seen
//!   through different categories keeps one entry per category.
//! - Collected target relative paths are strictly ASCII and always carry the
//!   stable full material-id suffix: `<readable-ascii>-<32hex-id>[.<ext>]`.
//!   Non-ASCII name characters are encoded as `u<hex>` in the target only;
//!   `logical_name`/`original_name` keep the original Unicode text, including
//!   NFC vs NFD distinctions. ASCII targets avoid APFS/HFS+ Unicode
//!   normalization collisions, case-insensitive collisions, Windows reserved
//!   device names, trailing dots/spaces and control characters.
//! - Reconnect validates portable relative paths (controls, trailing dot/space,
//!   Windows reserved device names, `..`, absolute paths, drive/UNC/backslash),
//!   resolves nested symlink chains lexically without reading outside the new
//!   root, verifies size and SHA-256, and rejects entries that resolve to the
//!   same physical file (case/NFC-NFD/symlink/hardlink aliases) as duplicate.
//!   On case-sensitive or normalization-sensitive filesystems distinct physical
//!   files such as `A.mov` and `a.mov` remain allowed; platform semantics are
//!   decided by resolved physical identity, not by name alone. It never
//!   searches by basename and never auto-binds a changed/missing file to
//!   another same-named file.
//! - Dangling revision references (clip/overlay asset, image artwork or cue
//!   sound missing from the project) are reported as unresolved sources instead
//!   of disappearing, and block reconnect success.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::OsString,
    fmt::Write as _,
    fs,
    path::{Component, Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::snapshot::{
    ExportSnapshot, SnapshotMaterial, SnapshotMaterialKind, SnapshotOverlaySource,
    build_export_snapshot, build_export_snapshot_for_revision,
};
use crate::{
    project::{Project, Revision},
    session::publish::sha256_hex,
    store::Workspace,
};

pub const DELIVERY_MANIFEST_SCHEMA_VERSION: u32 = 1;
pub const DELIVERY_RECONNECT_SCHEMA_VERSION: u32 = 1;

const MAX_TARGET_FILENAME_BYTES: usize = 120;

fn kind_rank(kind: SnapshotMaterialKind) -> u8 {
    match kind {
        SnapshotMaterialKind::Video => 0,
        SnapshotMaterialKind::Image => 1,
        SnapshotMaterialKind::Audio => 2,
    }
}

fn kind_slug(kind: SnapshotMaterialKind) -> &'static str {
    match kind {
        SnapshotMaterialKind::Video => "video",
        SnapshotMaterialKind::Image => "image",
        SnapshotMaterialKind::Audio => "audio",
    }
}

fn category_dir(kind: SnapshotMaterialKind) -> &'static str {
    match kind {
        SnapshotMaterialKind::Video => "media",
        SnapshotMaterialKind::Image => "artwork",
        SnapshotMaterialKind::Audio => "sounds",
    }
}

/// A reference to a collected material from a timeline object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryReferrerKind {
    Clip,
    AssetOverlay,
    ImageOverlay,
    AudioCue,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DeliveryReferrer {
    pub kind: DeliveryReferrerKind,
    /// Stable object identifier (clip/overlay UUID, or `cue-<1-based>`).
    pub object_id: String,
    pub label: String,
}

/// One collected physical media file in the portable bundle manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryEntry {
    /// Stable entry id, e.g. `video-<uuidhex>`.
    pub id: String,
    pub kind: SnapshotMaterialKind,
    /// Project-facing material name (original logical name preserved even when
    /// the bundle filename had to be renamed for a collision).
    pub logical_name: String,
    /// Resolved source file basename before conflict renaming.
    pub original_name: String,
    /// Portable ASCII `/`-separated relative path inside the bundle. Always
    /// carries a full stable material-id suffix to avoid Unicode normalization,
    /// case-insensitive and reserved-name collisions.
    pub relative_path: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub reference_count: usize,
    pub referrers: Vec<DeliveryReferrer>,
    /// Material IDs merged into this physical entry (sorted, same category).
    pub material_ids: Vec<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryUnresolvedReason {
    MissingSource,
    NotRegularFile,
    UnreadableSource,
    /// A timeline object references an asset/artwork/sound id that is not in
    /// the project at all (not merely a material with a missing file).
    DanglingReference,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryUnresolvedSource {
    pub id: String,
    pub kind: SnapshotMaterialKind,
    pub logical_name: String,
    pub original_name: String,
    pub material_id: Uuid,
    pub reference_count: usize,
    pub referrers: Vec<DeliveryReferrer>,
    pub reason: DeliveryUnresolvedReason,
    pub message: String,
    pub recovery_steps: Vec<String>,
}

/// Portable delivery manifest. Never contains local absolute paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryManifest {
    pub schema_version: u32,
    pub project_id: Uuid,
    pub project_name: String,
    pub revision_id: Uuid,
    pub revision_number: usize,
    #[serde(default)]
    pub entries: Vec<DeliveryEntry>,
    #[serde(default)]
    pub unresolved_sources: Vec<DeliveryUnresolvedSource>,
}

impl DeliveryManifest {
    pub fn entry(&self, id: &str) -> Option<&DeliveryEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    pub fn entry_by_relative_path(&self, relative_path: &str) -> Option<&DeliveryEntry> {
        self.entries
            .iter()
            .find(|entry| entry.relative_path == relative_path)
    }
}

/// Local collection result. `sources` is intentionally not serialized and must
/// not be written into a portable manifest; it is meant for a later staging /
/// copy step (T20-B) or local diagnostics.
#[derive(Clone, Debug)]
pub struct DeliveryCollectionPlan {
    pub manifest: DeliveryManifest,
    pub sources: BTreeMap<String, PathBuf>,
}

/// Collect a portable manifest for an explicit revision (read-only).
pub fn collect_delivery_manifest(
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
) -> DeliveryManifest {
    collect_delivery_plan(workspace, project, revision).manifest
}

/// Collect a manifest and local source map for an explicit revision (read-only).
pub fn collect_delivery_plan(
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
) -> DeliveryCollectionPlan {
    let snapshot = build_export_snapshot(workspace, project, revision);
    collect_delivery_plan_from_snapshot(&snapshot)
}

/// Resolve an explicit revision id and collect its manifest.
pub fn collect_delivery_manifest_for_revision(
    workspace: &Workspace,
    project: &Project,
    revision_id: Uuid,
) -> anyhow::Result<DeliveryManifest> {
    let snapshot = build_export_snapshot_for_revision(workspace, project, revision_id)?;
    Ok(collect_delivery_plan_from_snapshot(&snapshot).manifest)
}

pub fn collect_delivery_manifest_from_snapshot(snapshot: &ExportSnapshot) -> DeliveryManifest {
    collect_delivery_plan_from_snapshot(snapshot).manifest
}

/// Collect from an already built read-only snapshot.
pub fn collect_delivery_plan_from_snapshot(snapshot: &ExportSnapshot) -> DeliveryCollectionPlan {
    let mut unresolved_sources = Vec::new();
    let mut pending: BTreeMap<String, PendingEntry> = BTreeMap::new();

    for material in &snapshot.materials {
        let referrers = collect_referrers(snapshot, material);
        let logical_name = if material.name.trim().is_empty() {
            material
                .resolved_path
                .as_ref()
                .or(Some(&material.path))
                .and_then(|path| path.file_name())
                .and_then(|name| name.to_str())
                .map(str::to_owned)
                .unwrap_or_else(|| "asset".to_string())
        } else {
            material.name.clone()
        };
        let original_name = material
            .resolved_path
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| logical_name.clone());

        if !material.source_status.is_available() || material.missing {
            unresolved_sources.push(unresolved_source(
                material,
                &logical_name,
                &original_name,
                referrers,
                DeliveryUnresolvedReason::MissingSource,
                format!("素材「{logical_name}」的源文件不可用，无法收集到交付包。"),
            ));
            continue;
        }
        let Some(resolved_path) = material.resolved_path.as_ref() else {
            unresolved_sources.push(unresolved_source(
                material,
                &logical_name,
                &original_name,
                referrers,
                DeliveryUnresolvedReason::MissingSource,
                format!("素材「{logical_name}」没有可用的解析路径。"),
            ));
            continue;
        };

        let canonical = match fs::canonicalize(resolved_path) {
            Ok(path) => path,
            Err(_) => {
                unresolved_sources.push(unresolved_source(
                    material,
                    &logical_name,
                    &original_name,
                    referrers,
                    DeliveryUnresolvedReason::MissingSource,
                    format!("素材「{logical_name}」的源文件缺失或无法规范化路径。"),
                ));
                continue;
            }
        };
        let metadata = match fs::metadata(&canonical) {
            Ok(metadata) => metadata,
            Err(_) => {
                unresolved_sources.push(unresolved_source(
                    material,
                    &logical_name,
                    &original_name,
                    referrers,
                    DeliveryUnresolvedReason::UnreadableSource,
                    format!("无法读取素材「{logical_name}」的文件属性。"),
                ));
                continue;
            }
        };
        if !metadata.is_file() {
            unresolved_sources.push(unresolved_source(
                material,
                &logical_name,
                &original_name,
                referrers,
                DeliveryUnresolvedReason::NotRegularFile,
                format!("素材「{logical_name}」的源路径不是普通文件。"),
            ));
            continue;
        }
        let bytes = match fs::read(&canonical) {
            Ok(bytes) => bytes,
            Err(_) => {
                unresolved_sources.push(unresolved_source(
                    material,
                    &logical_name,
                    &original_name,
                    referrers,
                    DeliveryUnresolvedReason::UnreadableSource,
                    format!("无法读取素材「{logical_name}」的内容。"),
                ));
                continue;
            }
        };
        let size_bytes = bytes.len() as u64;
        let sha256 = sha256_hex(&bytes);
        let identity = format!(
            "{}|{}",
            kind_rank(material.kind),
            file_identity(&metadata, &canonical)
        );

        let entry = pending.entry(identity).or_insert_with(|| PendingEntry {
            kind: material.kind,
            size_bytes,
            sha256: sha256.clone(),
            referrers: Vec::new(),
            sources: BTreeMap::new(),
        });
        // Same physical file (hard link / symlink alias); keep one entry for
        // this category and merge references/material ids deterministically.
        entry.referrers.extend(referrers);
        entry.sources.insert(
            material.id,
            SourceInfo {
                logical_name,
                original_name,
                resolved_path: resolved_path.clone(),
            },
        );
    }

    // Snapshot warnings are plain strings; detect dangling project references
    // directly from the snapshot's public object/material fields so missing
    // asset/artwork/sound ids become structured unresolved sources.
    unresolved_sources.extend(collect_dangling_reference_sources(snapshot));

    let mut drafts = Vec::with_capacity(pending.len());
    for entry in pending.into_values() {
        let primary_id = *entry
            .sources
            .keys()
            .next()
            .expect("pending entries always have at least one source");
        let info = entry
            .sources
            .get(&primary_id)
            .expect("primary source exists");
        let id_suffix = primary_id.simple().to_string();
        let base_name = safe_target_filename(&info.logical_name, &info.original_name, &id_suffix);
        let id = format!("{}-{}", kind_slug(entry.kind), id_suffix);
        let mut referrers = entry.referrers;
        referrers.sort();
        referrers.dedup();
        let material_ids: Vec<Uuid> = entry.sources.keys().copied().collect();
        drafts.push(DraftEntry {
            id,
            id_suffix,
            kind: entry.kind,
            logical_name: info.logical_name.clone(),
            original_name: info.original_name.clone(),
            base_name,
            source_path: info.resolved_path.clone(),
            size_bytes: entry.size_bytes,
            sha256: entry.sha256,
            reference_count: referrers.len(),
            referrers,
            material_ids,
        });
    }

    // Deterministic order before conflict renaming so results do not depend on
    // project map/snapshot iteration order.
    drafts.sort_by(|left, right| {
        kind_rank(left.kind)
            .cmp(&kind_rank(right.kind))
            .then_with(|| left.base_name.to_lowercase().cmp(&right.base_name.to_lowercase()))
            .then_with(|| left.id.cmp(&right.id))
    });

    let mut used_lower = BTreeSet::new();
    let mut entries = Vec::with_capacity(drafts.len());
    let mut sources = BTreeMap::new();
    for draft in drafts {
        let dir = category_dir(draft.kind);
        let preferred = format!("{dir}/{}", draft.base_name);
        let relative_path = if used_lower.insert(preferred.to_lowercase()) {
            preferred
        } else {
            assign_conflict_relative_path(dir, &draft.base_name, &draft.id_suffix, &mut used_lower)
        };
        sources.insert(draft.id.clone(), draft.source_path);
        entries.push(DeliveryEntry {
            id: draft.id,
            kind: draft.kind,
            logical_name: draft.logical_name,
            original_name: draft.original_name,
            relative_path,
            size_bytes: draft.size_bytes,
            sha256: draft.sha256,
            reference_count: draft.reference_count,
            referrers: draft.referrers,
            material_ids: draft.material_ids,
        });
    }
    entries.sort_by(|left, right| {
        kind_rank(left.kind)
            .cmp(&kind_rank(right.kind))
            .then_with(|| left.relative_path.cmp(&right.relative_path))
            .then_with(|| left.id.cmp(&right.id))
    });
    unresolved_sources.sort_by(|left, right| {
        kind_rank(left.kind)
            .cmp(&kind_rank(right.kind))
            .then_with(|| left.logical_name.cmp(&right.logical_name))
            .then_with(|| left.material_id.cmp(&right.material_id))
    });

    DeliveryCollectionPlan {
        manifest: DeliveryManifest {
            schema_version: DELIVERY_MANIFEST_SCHEMA_VERSION,
            project_id: snapshot.project_id,
            project_name: snapshot.project_name.clone(),
            revision_id: snapshot.revision_id,
            revision_number: snapshot.revision_number,
            entries,
            unresolved_sources,
        },
        sources,
    }
}

struct PendingEntry {
    kind: SnapshotMaterialKind,
    size_bytes: u64,
    sha256: String,
    referrers: Vec<DeliveryReferrer>,
    sources: BTreeMap<Uuid, SourceInfo>,
}

struct SourceInfo {
    logical_name: String,
    original_name: String,
    resolved_path: PathBuf,
}

struct DraftEntry {
    id: String,
    id_suffix: String,
    kind: SnapshotMaterialKind,
    logical_name: String,
    original_name: String,
    base_name: String,
    source_path: PathBuf,
    size_bytes: u64,
    sha256: String,
    reference_count: usize,
    referrers: Vec<DeliveryReferrer>,
    material_ids: Vec<Uuid>,
}

fn material_exists(snapshot: &ExportSnapshot, kind: SnapshotMaterialKind, id: Uuid) -> bool {
    snapshot
        .materials
        .iter()
        .any(|material| material.kind == kind && material.id == id)
}

fn dangling_kind_label(kind: SnapshotMaterialKind) -> &'static str {
    match kind {
        SnapshotMaterialKind::Video => "视频",
        SnapshotMaterialKind::Image => "图片",
        SnapshotMaterialKind::Audio => "声音",
    }
}

fn collect_dangling_reference_sources(snapshot: &ExportSnapshot) -> Vec<DeliveryUnresolvedSource> {
    let mut dangling: BTreeMap<(u8, Uuid), (SnapshotMaterialKind, Uuid, Vec<DeliveryReferrer>)> =
        BTreeMap::new();
    for clip in &snapshot.clips {
        if !material_exists(snapshot, SnapshotMaterialKind::Video, clip.asset_id) {
            push_dangling(
                &mut dangling,
                SnapshotMaterialKind::Video,
                clip.asset_id,
                DeliveryReferrer {
                    kind: DeliveryReferrerKind::Clip,
                    object_id: clip.clip_id.to_string(),
                    label: format!("片段 {}", clip.clip_id),
                },
            );
        }
    }
    for overlay in &snapshot.overlays {
        match &overlay.source {
            SnapshotOverlaySource::Asset { asset_id, .. } => {
                if !material_exists(snapshot, SnapshotMaterialKind::Video, *asset_id) {
                    push_dangling(
                        &mut dangling,
                        SnapshotMaterialKind::Video,
                        *asset_id,
                        DeliveryReferrer {
                            kind: DeliveryReferrerKind::AssetOverlay,
                            object_id: overlay.id.to_string(),
                            label: format!("叠画素材 {}", overlay.id),
                        },
                    );
                }
            }
            SnapshotOverlaySource::Image { artwork_id } => {
                if !material_exists(snapshot, SnapshotMaterialKind::Image, *artwork_id) {
                    push_dangling(
                        &mut dangling,
                        SnapshotMaterialKind::Image,
                        *artwork_id,
                        DeliveryReferrer {
                            kind: DeliveryReferrerKind::ImageOverlay,
                            object_id: overlay.id.to_string(),
                            label: format!("图片叠画 {}", overlay.id),
                        },
                    );
                }
            }
        }
    }
    for (index, cue) in snapshot.mix.cues.iter().enumerate() {
        if !material_exists(snapshot, SnapshotMaterialKind::Audio, cue.sound_id) {
            push_dangling(
                &mut dangling,
                SnapshotMaterialKind::Audio,
                cue.sound_id,
                DeliveryReferrer {
                    kind: DeliveryReferrerKind::AudioCue,
                    object_id: format!("cue-{}", index + 1),
                    label: format!("声音 cue {} ({})", index + 1, cue.role),
                },
            );
        }
    }

    let mut sources = Vec::with_capacity(dangling.len());
    for (_, (kind, id, mut referrers)) in dangling {
        referrers.sort();
        referrers.dedup();
        let reference_count = referrers.len();
        let label = format!("悬空引用 {id}");
        let refs_summary = referrers
            .iter()
            .map(|referrer| referrer.label.as_str())
            .collect::<Vec<_>>()
            .join("、");
        sources.push(DeliveryUnresolvedSource {
            id: format!("unresolved-dangling-{}-{}", kind_slug(kind), id.simple()),
            kind,
            logical_name: label.clone(),
            original_name: label,
            material_id: id,
            reference_count,
            referrers,
            reason: DeliveryUnresolvedReason::DanglingReference,
            message: format!(
                "Revision 中有 {reference_count} 处引用指向项目中不存在的{}素材 {id}（{refs_summary}）。",
                dangling_kind_label(kind)
            ),
            recovery_steps: vec![
                format!(
                    "检查并恢复项目中的{}素材引用 {id}，或移除对应悬空对象。",
                    dangling_kind_label(kind)
                ),
                "重新生成交付清单；完成修复前不要发布交付包。".to_string(),
                "禁止用同名但内容不同的文件替代不存在的项目引用。".to_string(),
            ],
        });
    }
    sources
}

fn push_dangling(
    map: &mut BTreeMap<(u8, Uuid), (SnapshotMaterialKind, Uuid, Vec<DeliveryReferrer>)>,
    kind: SnapshotMaterialKind,
    id: Uuid,
    referrer: DeliveryReferrer,
) {
    map.entry((kind_rank(kind), id))
        .or_insert_with(|| (kind, id, Vec::new()))
        .2
        .push(referrer);
}

fn unresolved_source(
    material: &SnapshotMaterial,
    logical_name: &str,
    original_name: &str,
    mut referrers: Vec<DeliveryReferrer>,
    reason: DeliveryUnresolvedReason,
    message: String,
) -> DeliveryUnresolvedSource {
    referrers.sort();
    referrers.dedup();
    DeliveryUnresolvedSource {
        id: format!("unresolved-{}-{}", kind_slug(material.kind), material.id.simple()),
        kind: material.kind,
        logical_name: logical_name.to_string(),
        original_name: original_name.to_string(),
        material_id: material.id,
        reference_count: referrers.len(),
        referrers,
        reason,
        message,
        recovery_steps: vec![
            format!("恢复或重新导入素材「{logical_name}」，确认项目引用仍指向原文件。"),
            "重新生成交付清单；禁止用同名但内容不同的文件替代。".to_string(),
        ],
    }
}

fn collect_referrers(snapshot: &ExportSnapshot, material: &SnapshotMaterial) -> Vec<DeliveryReferrer> {
    let mut referrers = Vec::new();
    match material.kind {
        SnapshotMaterialKind::Video => {
            for clip in &snapshot.clips {
                if clip.asset_id == material.id {
                    referrers.push(DeliveryReferrer {
                        kind: DeliveryReferrerKind::Clip,
                        object_id: clip.clip_id.to_string(),
                        label: format!("片段 {}", clip.clip_id),
                    });
                }
            }
            for overlay in &snapshot.overlays {
                if let SnapshotOverlaySource::Asset { asset_id, .. } = &overlay.source
                    && *asset_id == material.id
                {
                    referrers.push(DeliveryReferrer {
                        kind: DeliveryReferrerKind::AssetOverlay,
                        object_id: overlay.id.to_string(),
                        label: format!("叠画素材 {}", overlay.id),
                    });
                }
            }
        }
        SnapshotMaterialKind::Image => {
            for overlay in &snapshot.overlays {
                if let SnapshotOverlaySource::Image { artwork_id } = &overlay.source
                    && *artwork_id == material.id
                {
                    referrers.push(DeliveryReferrer {
                        kind: DeliveryReferrerKind::ImageOverlay,
                        object_id: overlay.id.to_string(),
                        label: format!("图片叠画 {}", overlay.id),
                    });
                }
            }
        }
        SnapshotMaterialKind::Audio => {
            for (index, cue) in snapshot.mix.cues.iter().enumerate() {
                if cue.sound_id == material.id {
                    referrers.push(DeliveryReferrer {
                        kind: DeliveryReferrerKind::AudioCue,
                        object_id: format!("cue-{}", index + 1),
                        label: format!("声音 cue {} ({})", index + 1, cue.role),
                    });
                }
            }
        }
    }
    referrers.sort();
    referrers.dedup();
    referrers
}

#[cfg(unix)]
fn file_identity(metadata: &fs::Metadata, _canonical: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    format!("unix:{}:{}", metadata.dev(), metadata.ino())
}

#[cfg(not(unix))]
fn file_identity(_metadata: &fs::Metadata, canonical: &Path) -> String {
    let text = canonical.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        format!("path:{}", text.to_lowercase())
    } else {
        format!("path:{text}")
    }
}

/// Split a basename into `(stem, extension)` at the last dot that is not at
/// index 0 (so dotfiles keep their name as stem).
fn split_filename(name: &str) -> (&str, Option<&str>) {
    match name.rfind('.') {
        Some(index) if index > 0 => (&name[..index], Some(&name[index + 1..])),
        _ => (name, None),
    }
}

fn is_windows_reserved_device_name(component: &str) -> bool {
    let trimmed = component.trim_end_matches([' ', '.']);
    let base = trimmed.split('.').next().unwrap_or(trimmed);
    let normalized = base.trim_end_matches([' ', '.']).to_ascii_uppercase();
    match normalized.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        _ => {
            let bytes = normalized.as_bytes();
            bytes.len() == 4
                && (normalized.starts_with("COM") || normalized.starts_with("LPT"))
                && matches!(bytes[3], b'1'..=b'9')
        }
    }
}

/// Convert a filename component into a strictly ASCII component. Non-ASCII
/// characters are escaped as `u<hex>` (the original name stays in
/// `logical_name`/`original_name`), controls and Windows-illegal characters
/// are replaced with `_`, and trailing dots/spaces are removed.
fn sanitize_filename_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control() {
            out.push('_');
        } else if ch.is_ascii() {
            match ch {
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => out.push('_'),
                c => out.push(c),
            }
        } else {
            let codepoint = ch as u32;
            if codepoint <= 0xFFFF {
                let _ = write!(&mut out, "u{codepoint:04X}");
            } else {
                let _ = write!(&mut out, "u{codepoint:X}");
            }
        }
    }
    let trimmed = out.trim_end_matches([' ', '.']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        String::new()
    } else if is_windows_reserved_device_name(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    }
}

fn truncate_utf8(raw: &str, max_bytes: usize) -> &str {
    if raw.len() <= max_bytes {
        return raw;
    }
    let mut end = 0;
    for (index, ch) in raw.char_indices() {
        let next = index + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &raw[..end]
}

fn compose_filename(stem: &str, marker: &str, extension: Option<&str>) -> String {
    let ext = extension.unwrap_or("");
    let ext_truncated = truncate_utf8(ext, 24);
    let ext_part = if ext_truncated.is_empty() {
        String::new()
    } else {
        format!(".{ext_truncated}")
    };
    let marker = truncate_utf8(marker, 48);
    let budget = MAX_TARGET_FILENAME_BYTES
        .saturating_sub(ext_part.len() + marker.len())
        .max(1);
    let stem_truncated = truncate_utf8(stem, budget);
    let mut result = format!("{stem_truncated}{marker}{ext_part}");
    if result.len() > MAX_TARGET_FILENAME_BYTES {
        result = truncate_utf8(&result, MAX_TARGET_FILENAME_BYTES).to_string();
    }
    result
}

fn safe_target_filename(logical_name: &str, original_name: &str, id_suffix: &str) -> String {
    let mut name = sanitize_filename_component(logical_name);
    if name.is_empty() {
        name = sanitize_filename_component(original_name);
    }
    if name.is_empty() {
        name = "asset".to_string();
    }
    // If the logical name has no extension but the source file has one, keep
    // the source extension so downstream importers still see the media type.
    if split_filename(&name).1.is_none()
        && let Some(ext) = split_filename(original_name).1
    {
        let ext = sanitize_filename_component(ext);
        let ext = truncate_utf8(&ext, 24);
        if !ext.is_empty() {
            name = format!("{name}.{ext}");
        }
    }
    let (stem, ext) = split_filename(&name);
    let ext = ext
        .map(|ext| sanitize_filename_component(ext))
        .map(|ext| truncate_utf8(&ext, 24).to_string())
        .filter(|ext| !ext.is_empty());
    let mut stem = stem.trim_end_matches([' ', '.']).to_string();
    if stem.is_empty() {
        stem = "asset".to_string();
    }
    if stem.starts_with('.') || is_windows_reserved_device_name(&stem) {
        stem.insert(0, '_');
    }
    // Every target carries the full stable 32-hex material id suffix. Combined
    // with strict ASCII encoding this prevents NFC/NFD, case-insensitive,
    // Windows-reserved and truncation collisions between distinct entries.
    let marker = format!("-{}", truncate_utf8(id_suffix, 32));
    let candidate = compose_filename(&stem, &marker, ext.as_deref());
    let (final_stem, final_ext) = split_filename(&candidate);
    if final_stem.is_empty()
        || final_stem.starts_with('.')
        || is_windows_reserved_device_name(final_stem)
    {
        let fixed_stem = format!("_{final_stem}");
        return compose_filename(&fixed_stem, "", final_ext);
    }
    candidate
}

fn assign_conflict_relative_path(
    dir: &str,
    base_name: &str,
    id_suffix: &str,
    used_lower: &mut BTreeSet<String>,
) -> String {
    let (stem, ext) = split_filename(base_name);
    for length in [8usize, 12, 16, 32] {
        let short = truncate_utf8(id_suffix, length);
        let candidate_name = compose_filename(stem, &format!("-{short}"), ext);
        let candidate = format!("{dir}/{candidate_name}");
        if used_lower.insert(candidate.to_lowercase()) {
            return candidate;
        }
    }
    let short = truncate_utf8(id_suffix, 32);
    let mut counter = 2usize;
    loop {
        let candidate_name = compose_filename(stem, &format!("-{short}-{counter}"), ext);
        let candidate = format!("{dir}/{candidate_name}");
        if used_lower.insert(candidate.to_lowercase()) {
            return candidate;
        }
        counter += 1;
    }
}

pub fn validate_portable_relative_path(raw: &str) -> Result<(), String> {
    if raw.is_empty() {
        return Err("相对路径为空".to_string());
    }
    if raw.contains('\0') {
        return Err("相对路径包含 NUL 字符".to_string());
    }
    if raw.chars().any(char::is_control) {
        return Err("相对路径包含控制字符".to_string());
    }
    if raw.contains('\\') {
        return Err("相对路径包含反斜杠（Windows 风格路径不受支持，请使用 / 分隔）".to_string());
    }
    if raw.starts_with('/') {
        return Err("相对路径不能是绝对路径".to_string());
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err("相对路径不能包含盘符前缀".to_string());
    }
    for component in raw.split('/') {
        if component.is_empty() {
            return Err("相对路径包含空路径段".to_string());
        }
        if component == "." || component == ".." {
            return Err(format!("相对路径包含不允许的路径段：{component}"));
        }
        if component.contains(':') {
            return Err("相对路径包含跨平台不允许的冒号".to_string());
        }
        if component.ends_with('.') || component.ends_with(' ') {
            return Err(format!(
                "相对路径组件不能以点或空格结尾（Windows 不兼容）：{component}"
            ));
        }
        if is_windows_reserved_device_name(component) {
            return Err(format!(
                "相对路径包含 Windows 保留设备名：{component}"
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryReconnectStatus {
    Matched,
    Missing,
    SizeMismatch,
    HashMismatch,
    NotRegularFile,
    ReadError,
    InvalidRelativePath,
    SymlinkEscape,
    DuplicateEntry,
    InvalidEntry,
}

impl DeliveryReconnectStatus {
    pub fn is_matched(self) -> bool {
        self == Self::Matched
    }

    pub fn is_manual_reconnect(self) -> bool {
        matches!(
            self,
            Self::Missing
                | Self::SizeMismatch
                | Self::HashMismatch
                | Self::NotRegularFile
                | Self::ReadError
        )
    }

    pub fn is_unsupported(self) -> bool {
        matches!(
            self,
            Self::InvalidRelativePath
                | Self::SymlinkEscape
                | Self::DuplicateEntry
                | Self::InvalidEntry
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryReconnectEntry {
    pub entry_id: String,
    pub kind: SnapshotMaterialKind,
    pub logical_name: String,
    pub relative_path: String,
    pub expected_size_bytes: u64,
    pub actual_size_bytes: Option<u64>,
    pub expected_sha256: String,
    pub actual_sha256: Option<String>,
    pub reference_count: usize,
    pub status: DeliveryReconnectStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery_steps: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryManualReconnect {
    pub entry_id: String,
    pub kind: SnapshotMaterialKind,
    pub logical_name: String,
    pub relative_path: String,
    pub expected_size_bytes: u64,
    pub expected_sha256: String,
    pub reference_count: usize,
    pub status: DeliveryReconnectStatus,
    pub message: String,
    pub steps: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryUnsupportedReconnect {
    pub entry_id: String,
    pub relative_path: String,
    pub status: DeliveryReconnectStatus,
    pub message: String,
    pub steps: Vec<String>,
}

/// Structured reconnect result. `all_reconnected` is true only when the
/// manifest schema is supported, the manifest has no unresolved collection
/// sources, and every entry is verified by size + SHA-256 under `new_root`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryReconnectReport {
    pub schema_version: u32,
    pub manifest_schema_version: u32,
    pub project_id: Uuid,
    pub revision_id: Uuid,
    /// Canonicalized new root when available, otherwise the supplied value.
    pub root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manifest_errors: Vec<String>,
    pub all_reconnected: bool,
    pub entries: Vec<DeliveryReconnectEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_sources: Vec<DeliveryUnresolvedSource>,
    pub automatic_reconnect: Vec<String>,
    pub manual_reconnect: Vec<DeliveryManualReconnect>,
    pub unsupported: Vec<DeliveryUnsupportedReconnect>,
    /// Entry ids (and unresolved collection source ids) that were not resolved.
    pub unresolved: Vec<String>,
}

impl DeliveryReconnectReport {
    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }

    /// Stable CLI-readable text report. Dynamic strings are escaped so
    /// manifest fields/logical names cannot inject newlines or control bytes.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "交付包重连报告 (schema {})", self.schema_version);
        let _ = writeln!(out, "项目: {} · 版本: {}", self.project_id, self.revision_id);
        let _ = writeln!(
            out,
            "新根目录: {}",
            text_safe(&self.root.to_string_lossy())
        );
        if let Some(error) = &self.root_error {
            let _ = writeln!(out, "根目录错误: {}", text_safe(error));
        }
        for error in &self.manifest_errors {
            let _ = writeln!(out, "清单错误: {}", text_safe(error));
        }
        let _ = writeln!(
            out,
            "结果: {}",
            if self.all_reconnected {
                "全部重连成功"
            } else {
                "存在未重连引用（未发布为成功）"
            }
        );
        let _ = writeln!(out, "自动重连: {}", self.automatic_reconnect.len());
        for entry in self.entries.iter().filter(|entry| entry.status.is_matched()) {
            let path = entry
                .resolved_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_else(|| "-".to_string());
            let uri = entry.resolved_uri.as_deref().unwrap_or("-");
            let _ = writeln!(
                out,
                "  [{}] {} -> {} ({})",
                text_safe(&entry.entry_id),
                text_safe(&entry.relative_path),
                text_safe(&path),
                text_safe(uri)
            );
        }
        let _ = writeln!(out, "手动重连: {}", self.manual_reconnect.len());
        for item in &self.manual_reconnect {
            let _ = writeln!(
                out,
                "  [{}] {} [{}]: {}",
                text_safe(&item.entry_id),
                text_safe(&item.relative_path),
                status_label(item.status),
                text_safe(&item.message)
            );
            for step in &item.steps {
                let _ = writeln!(out, "    - {}", text_safe(step));
            }
        }
        let _ = writeln!(out, "未支持/拒绝: {}", self.unsupported.len());
        for item in &self.unsupported {
            let _ = writeln!(
                out,
                "  [{}] {} [{}]: {}",
                text_safe(&item.entry_id),
                text_safe(&item.relative_path),
                status_label(item.status),
                text_safe(&item.message)
            );
            for step in &item.steps {
                let _ = writeln!(out, "    - {}", text_safe(step));
            }
        }
        let _ = writeln!(out, "收集阶段未解决素材: {}", self.unresolved_sources.len());
        for item in &self.unresolved_sources {
            let _ = writeln!(
                out,
                "  [{}] {}: {}",
                text_safe(&item.id),
                text_safe(&item.logical_name),
                text_safe(&item.message)
            );
            for step in &item.recovery_steps {
                let _ = writeln!(out, "    - {}", text_safe(step));
            }
        }
        let _ = writeln!(out, "未解决引用: {}", self.unresolved.len());
        for id in &self.unresolved {
            let _ = writeln!(out, "  - {}", text_safe(id));
        }
        out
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

fn normalized_path_alias_key(relative_path: &str) -> String {
    // Case-folded key for detecting suspicious path aliases during validation.
    // It is never sufficient on its own to reject entries: case-sensitive or
    // normalization-sensitive volumes may hold distinct physical files (for
    // example `A.mov` and `a.mov`), so resolved physical identity decides.
    relative_path.chars().flat_map(char::to_lowercase).collect()
}

fn status_label(status: DeliveryReconnectStatus) -> &'static str {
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

/// Verify a manifest against a moved/copied package root. Read-only: the only
/// filesystem reads happen inside the canonicalized new root after lexical and
/// symlink checks.
pub fn reconnect_delivery_manifest(
    manifest: &DeliveryManifest,
    new_root: &Path,
) -> DeliveryReconnectReport {
    let mut manifest_errors = Vec::new();
    let schema_ok = manifest.schema_version == DELIVERY_MANIFEST_SCHEMA_VERSION;
    if !schema_ok {
        manifest_errors.push(format!(
            "不支持的交付清单版本：{}（当前仅支持 {}）；请重新生成交付清单。",
            manifest.schema_version, DELIVERY_MANIFEST_SCHEMA_VERSION
        ));
    }

    let (root_canonical, root_error) = match fs::canonicalize(new_root) {
        Ok(path) if path.is_dir() => (Some(path), None),
        Ok(_) => (
            None,
            Some(format!("新根目录不是目录：{}", new_root.display())),
        ),
        Err(_) => (
            None,
            Some(format!("新根目录不存在或无法读取：{}", new_root.display())),
        ),
    };

    let mut id_counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut path_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for entry in &manifest.entries {
        *id_counts.entry(entry.id.as_str()).or_insert(0) += 1;
        *path_counts
            .entry(entry.relative_path.as_str())
            .or_insert(0) += 1;
    }
    for (id, count) in &id_counts {
        if *count > 1 {
            manifest_errors.push(format!("清单包含重复条目 ID：{id}（{count} 条）"));
        }
    }
    for (path, count) in &path_counts {
        if *count > 1 {
            manifest_errors.push(format!("清单包含重复相对路径：{path}（{count} 条）"));
        }
    }

    let mut alias_key_counts: BTreeMap<String, usize> = BTreeMap::new();
    for entry in &manifest.entries {
        *alias_key_counts
            .entry(normalized_path_alias_key(&entry.relative_path))
            .or_insert(0) += 1;
    }

    let mut sorted_entries: Vec<&DeliveryEntry> = manifest.entries.iter().collect();
    sorted_entries.sort_by(|left, right| {
        kind_rank(left.kind)
            .cmp(&kind_rank(right.kind))
            .then_with(|| left.relative_path.cmp(&right.relative_path))
            .then_with(|| left.id.cmp(&right.id))
    });

    let mut checks: Vec<(&DeliveryEntry, EntryCheck)> = Vec::with_capacity(sorted_entries.len());
    for entry in sorted_entries {
        let duplicate = id_counts.get(entry.id.as_str()).copied().unwrap_or(0) > 1
            || path_counts
                .get(entry.relative_path.as_str())
                .copied()
                .unwrap_or(0)
                > 1;
        let check = if !schema_ok {
            invalid_entry_check(
                entry,
                "交付清单 schema_version 不受支持，未读取包内文件。",
                vec!["重新生成当前格式的交付清单后再重连。".to_string()],
            )
        } else if entry.id.trim().is_empty() || !is_valid_sha256(&entry.sha256) {
            invalid_entry_check(
                entry,
                "清单条目缺少有效 ID 或 SHA-256（需 64 位十六进制）。",
                vec!["重新生成交付清单；不要手工修改条目校验和。".to_string()],
            )
        } else if duplicate {
            let message = format!(
                "清单存在重复条目（重复 ID 或相对路径）：{}；无法确定应使用哪份文件。",
                entry.relative_path
            );
            EntryCheck::fail(
                DeliveryReconnectStatus::DuplicateEntry,
                None,
                Some(message.clone()),
                vec![
                    message,
                    "去重并重新生成交付清单后再运行重连校验。".to_string(),
                ],
            )
        } else if let Err(reason) = validate_portable_relative_path(&entry.relative_path) {
            let message = format!(
                "清单相对路径不安全或不是可移植相对路径（{}）：{}；已拒绝访问包根目录之外的位置。",
                reason, entry.relative_path
            );
            EntryCheck::fail(
                DeliveryReconnectStatus::InvalidRelativePath,
                None,
                Some(message.clone()),
                vec![
                    message,
                    "重新生成交付清单；不要手工写入绝对路径、反斜杠、盘符、UNC、控制字符或 .. 路径段。"
                        .to_string(),
                ],
            )
        } else {
            resolve_entry(
                root_canonical.as_deref(),
                root_error.as_deref(),
                new_root,
                entry,
            )
        };
        checks.push((entry, check));
    }

    // Case / NFC-NFD / hardlink / symlink aliases can make different relative
    // path strings refer to the same physical file on the current volume.
    // The validation stage above rejects exact duplicate id/path keys; alias
    // keys that differ only by case or Unicode normalization are resolved
    // through the filesystem and compared by physical identity (dev+inode on
    // Unix) instead of being rejected by name alone. On a case-sensitive or
    // normalization-sensitive filesystem two distinct files `A.mov`/`a.mov`
    // or NFC/NFD names remain valid separate entries; on an insensitive volume
    // they resolve to one identity and become DuplicateEntry/unsupported.
    let mut identity_groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, (_, check)) in checks.iter().enumerate() {
        if let Some(identity) = &check.identity {
            identity_groups
                .entry(identity.clone())
                .or_default()
                .push(index);
        }
    }
    for indices in identity_groups.values().filter(|indices| indices.len() > 1) {
        let has_normalized_alias = indices.iter().any(|&index| {
            alias_key_counts
                .get(&normalized_path_alias_key(&checks[index].0.relative_path))
                .copied()
                .unwrap_or(0)
                > 1
        });
        let alias_note = if has_normalized_alias {
            "，大小写/规范化键重复"
        } else {
            ""
        };
        for &index in indices {
            let (entry, check) = &mut checks[index];
            let message = format!(
                "多个清单条目解析到同一物理文件（大小写/Unicode 规范化/硬链接或符号链接等价别名{alias_note}）：{}；无法安全重连。",
                entry.relative_path
            );
            check.status = DeliveryReconnectStatus::DuplicateEntry;
            check.resolved_path = None;
            check.resolved_uri = None;
            check.issue = Some(message.clone());
            check.steps = vec![
                message,
                "去重并重新生成交付清单后再运行重连校验。".to_string(),
            ];
        }
    }

    let mut entries = Vec::with_capacity(checks.len());
    let mut automatic_reconnect = Vec::new();
    let mut manual_reconnect = Vec::new();
    let mut unsupported = Vec::new();
    let mut unresolved = Vec::new();

    for (entry, check) in checks {
        let result = DeliveryReconnectEntry {
            entry_id: entry.id.clone(),
            kind: entry.kind,
            logical_name: entry.logical_name.clone(),
            relative_path: entry.relative_path.clone(),
            expected_size_bytes: entry.size_bytes,
            actual_size_bytes: check.actual_size_bytes,
            expected_sha256: entry.sha256.clone(),
            actual_sha256: check.actual_sha256,
            reference_count: entry.reference_count,
            status: check.status,
            resolved_path: check.resolved_path,
            resolved_uri: check.resolved_uri,
            issue: check.issue.clone(),
            recovery_steps: check.steps.clone(),
        };

        if check.status.is_matched() {
            automatic_reconnect.push(entry.id.clone());
        } else {
            unresolved.push(entry.id.clone());
            if check.status.is_manual_reconnect() {
                manual_reconnect.push(DeliveryManualReconnect {
                    entry_id: entry.id.clone(),
                    kind: entry.kind,
                    logical_name: entry.logical_name.clone(),
                    relative_path: entry.relative_path.clone(),
                    expected_size_bytes: entry.size_bytes,
                    expected_sha256: entry.sha256.clone(),
                    reference_count: entry.reference_count,
                    status: check.status,
                    message: check
                        .issue
                        .clone()
                        .unwrap_or_else(|| status_label(check.status).to_string()),
                    steps: check.steps.clone(),
                });
            } else {
                unsupported.push(DeliveryUnsupportedReconnect {
                    entry_id: entry.id.clone(),
                    relative_path: entry.relative_path.clone(),
                    status: check.status,
                    message: check
                        .issue
                        .clone()
                        .unwrap_or_else(|| status_label(check.status).to_string()),
                    steps: check.steps.clone(),
                });
            }
        }
        entries.push(result);
    }

    let mut unresolved_sources = manifest.unresolved_sources.clone();
    unresolved_sources.sort_by(|left, right| {
        kind_rank(left.kind)
            .cmp(&kind_rank(right.kind))
            .then_with(|| left.logical_name.cmp(&right.logical_name))
            .then_with(|| left.material_id.cmp(&right.material_id))
    });
    for source in &unresolved_sources {
        unresolved.push(source.id.clone());
    }
    unresolved.sort();
    unresolved.dedup();

    let all_reconnected = root_error.is_none()
        && manifest_errors.is_empty()
        && unresolved_sources.is_empty()
        && entries.iter().all(|entry| entry.status.is_matched());

    DeliveryReconnectReport {
        schema_version: DELIVERY_RECONNECT_SCHEMA_VERSION,
        manifest_schema_version: manifest.schema_version,
        project_id: manifest.project_id,
        revision_id: manifest.revision_id,
        root: root_canonical.unwrap_or_else(|| new_root.to_path_buf()),
        root_error,
        manifest_errors,
        all_reconnected,
        entries,
        unresolved_sources,
        automatic_reconnect,
        manual_reconnect,
        unsupported,
        unresolved,
    }
}

struct EntryCheck {
    status: DeliveryReconnectStatus,
    actual_size_bytes: Option<u64>,
    actual_sha256: Option<String>,
    resolved_path: Option<PathBuf>,
    resolved_uri: Option<String>,
    issue: Option<String>,
    steps: Vec<String>,
    /// Private resolved physical identity used only for same-file duplicate
    /// detection; never serialized.
    identity: Option<String>,
}

impl EntryCheck {
    fn matched(
        resolved_path: PathBuf,
        actual_size_bytes: u64,
        actual_sha256: String,
        identity: String,
    ) -> Self {
        let resolved_uri = delivery_file_uri(&resolved_path);
        Self {
            status: DeliveryReconnectStatus::Matched,
            actual_size_bytes: Some(actual_size_bytes),
            actual_sha256: Some(actual_sha256),
            resolved_path: Some(resolved_path),
            resolved_uri: Some(resolved_uri),
            issue: None,
            steps: Vec::new(),
            identity: Some(identity),
        }
    }

    fn fail(
        status: DeliveryReconnectStatus,
        actual_size_bytes: Option<u64>,
        issue: Option<String>,
        steps: Vec<String>,
    ) -> Self {
        Self {
            status,
            actual_size_bytes,
            actual_sha256: None,
            resolved_path: None,
            resolved_uri: None,
            issue,
            steps,
            identity: None,
        }
    }
}

fn invalid_entry_check(entry: &DeliveryEntry, message: &str, mut steps: Vec<String>) -> EntryCheck {
    steps.insert(0, format!("清单条目 {} 无效：{message}", entry.relative_path));
    EntryCheck::fail(
        DeliveryReconnectStatus::InvalidEntry,
        None,
        Some(message.to_string()),
        steps,
    )
}

fn is_valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn relative_components(relative_path: &str) -> Vec<&str> {
    relative_path.split('/').collect()
}

fn resolve_entry(
    root_canonical: Option<&Path>,
    root_error: Option<&str>,
    requested_root: &Path,
    entry: &DeliveryEntry,
) -> EntryCheck {
    let Some(root) = root_canonical else {
        let mut steps = vec![format!(
            "确认搬移/复制后的交付包根目录路径正确且可读：{}",
            requested_root.display()
        )];
        steps.extend(missing_steps(entry));
        return EntryCheck::fail(
            DeliveryReconnectStatus::Missing,
            None,
            Some(root_error.unwrap_or("新根目录不可用").to_string()),
            steps,
        );
    };

    let components = relative_components(&entry.relative_path);
    let mut relative = PathBuf::new();
    for component in &components {
        relative.push(component);
    }
    let requested_candidate = root.join(&relative);
    let resolved_inside = match resolve_symlink_chain_within_root(root, &components) {
        Ok(path) => path,
        Err(()) => return symlink_escape_check(entry),
    };
    let canonical = match fs::canonicalize(&resolved_inside) {
        Ok(path) => {
            if !path.starts_with(root) {
                return symlink_escape_check(entry);
            }
            path
        }
        Err(_) => {
            let mut steps = missing_steps(entry);
            let broken_link = fs::symlink_metadata(&requested_candidate)
                .map(|meta| meta.file_type().is_symlink())
                .unwrap_or(false)
                || resolved_inside != requested_candidate;
            if broken_link {
                steps.insert(
                    0,
                    format!(
                        "包内路径 {} 是失效的符号链接；请替换为原始素材文件。",
                        entry.relative_path
                    ),
                );
            }
            return EntryCheck::fail(
                DeliveryReconnectStatus::Missing,
                None,
                Some("包内相对路径对应的文件缺失。".to_string()),
                steps,
            );
        }
    };
    let metadata = match fs::metadata(&canonical) {
        Ok(metadata) => metadata,
        Err(_) => {
            return EntryCheck::fail(
                DeliveryReconnectStatus::ReadError,
                None,
                Some("无法读取包内文件属性。".to_string()),
                read_error_steps(entry),
            );
        }
    };
    if !metadata.is_file() {
        return EntryCheck::fail(
            DeliveryReconnectStatus::NotRegularFile,
            Some(metadata.len()),
            Some("包内路径不是普通文件。".to_string()),
            vec![
                format!(
                    "包内路径 {} 不是普通文件；请换回原始素材文件。",
                    entry.relative_path
                ),
                format!(
                    "确认大小为 {} 字节且 SHA-256 为 {} 后重新运行重连校验。",
                    entry.size_bytes, entry.sha256
                ),
            ],
        );
    }
    let identity = file_identity(&metadata, &canonical);
    let actual_size = metadata.len();
    if actual_size != entry.size_bytes {
        let message = format!(
            "包内文件大小为 {actual_size} 字节，清单记录为 {} 字节。",
            entry.size_bytes
        );
        let mut check = EntryCheck::fail(
            DeliveryReconnectStatus::SizeMismatch,
            Some(actual_size),
            Some(message.clone()),
            mismatch_steps(entry, &message),
        );
        check.identity = Some(identity);
        return check;
    }
    let bytes = match fs::read(&canonical) {
        Ok(bytes) => bytes,
        Err(_) => {
            let mut check = EntryCheck::fail(
                DeliveryReconnectStatus::ReadError,
                Some(actual_size),
                Some("无法读取包内文件内容。".to_string()),
                read_error_steps(entry),
            );
            check.identity = Some(identity);
            return check;
        }
    };
    let actual_size = bytes.len() as u64;
    if actual_size != entry.size_bytes {
        let message = format!(
            "读取到的文件大小为 {actual_size} 字节，清单记录为 {} 字节。",
            entry.size_bytes
        );
        return EntryCheck::fail(
            DeliveryReconnectStatus::SizeMismatch,
            Some(actual_size),
            Some(message.clone()),
            mismatch_steps(entry, &message),
        );
    }
    let actual_sha = sha256_hex(&bytes);
    if !actual_sha.eq_ignore_ascii_case(&entry.sha256) {
        let message = format!(
            "包内文件 SHA-256 为 {actual_sha}，与清单记录 {} 不一致。",
            entry.sha256
        );
        let mut check = EntryCheck::fail(
            DeliveryReconnectStatus::HashMismatch,
            Some(actual_size),
            Some(message.clone()),
            mismatch_steps(entry, &message),
        );
        check.actual_sha256 = Some(actual_sha);
        check.identity = Some(identity);
        return check;
    }
    EntryCheck::matched(requested_candidate, actual_size, actual_sha, identity)
}

fn missing_steps(entry: &DeliveryEntry) -> Vec<String> {
    vec![
        format!(
            "把原始素材「{}」放到新包根目录下的相对路径 {}。",
            entry.logical_name, entry.relative_path
        ),
        format!(
            "确认文件大小为 {} 字节且 SHA-256 为 {}。",
            entry.size_bytes, entry.sha256
        ),
        "不要用同名但内容不同的文件替代；确认后重新运行重连校验。".to_string(),
    ]
}

fn mismatch_steps(entry: &DeliveryEntry, detail: &str) -> Vec<String> {
    vec![
        format!(
            "包内 {} 与清单不一致：{detail}",
            entry.relative_path
        ),
        format!(
            "恢复原始素材，确认大小为 {} 字节且 SHA-256 为 {}。",
            entry.size_bytes, entry.sha256
        ),
        "禁止自动改连到其他同名文件；必要时重新收集并生成新的交付清单。".to_string(),
    ]
}

fn read_error_steps(entry: &DeliveryEntry) -> Vec<String> {
    vec![
        format!("检查包内路径 {} 的读取权限或文件占用。", entry.relative_path),
        format!(
            "确认恢复可读后文件大小为 {} 字节且 SHA-256 为 {}，再重新运行重连校验。",
            entry.size_bytes, entry.sha256
        ),
    ]
}

fn symlink_escape_check(entry: &DeliveryEntry) -> EntryCheck {
    let message = format!(
        "包内路径通过符号链接逃逸出新包根目录：{}；已拒绝读取。",
        entry.relative_path
    );
    EntryCheck::fail(
        DeliveryReconnectStatus::SymlinkEscape,
        None,
        Some(message.clone()),
        vec![
            message,
            "用真实文件替换该符号链接，或重新生成交付包；不要读取包外路径。".to_string(),
        ],
    )
}

/// Resolve a relative path component-by-component inside `root`, expanding
/// symlinks lexically. Any symlink target that escapes `root` (including a
/// nested broken chain whose next hop points outside) returns `Err(())`
/// without ever reading or stat-ing a path outside `root`.
fn resolve_symlink_chain_within_root(root: &Path, components: &[&str]) -> Result<PathBuf, ()> {
    #[derive(Clone)]
    enum Token {
        Normal(OsString),
        CurDir,
        ParentDir,
    }

    let mut queue: VecDeque<Token> = components
        .iter()
        .map(|component| Token::Normal(OsString::from(*component)))
        .collect();
    let mut stack: Vec<OsString> = Vec::new();
    let mut expansions = 0usize;
    while let Some(token) = queue.pop_front() {
        match token {
            Token::CurDir => {}
            Token::ParentDir => {
                if stack.pop().is_none() {
                    return Err(());
                }
            }
            Token::Normal(name) => {
                let mut candidate = root.to_path_buf();
                for part in &stack {
                    candidate.push(part);
                }
                candidate.push(&name);
                match fs::symlink_metadata(&candidate) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        expansions += 1;
                        if expansions > 40 {
                            return Err(());
                        }
                        let target = fs::read_link(&candidate).map_err(|_| ())?;
                        let mut target_tokens = Vec::new();
                        if target.is_absolute() {
                            let normalized = lexical_normalize(&target);
                            if !normalized.starts_with(root) {
                                return Err(());
                            }
                            let relative = normalized.strip_prefix(root).map_err(|_| ())?;
                            stack.clear();
                            for component in relative.components() {
                                match component {
                                    Component::Normal(part) => {
                                        target_tokens.push(Token::Normal(part.to_os_string()))
                                    }
                                    Component::CurDir => {}
                                    Component::ParentDir => target_tokens.push(Token::ParentDir),
                                    Component::Prefix(_) | Component::RootDir => return Err(()),
                                }
                            }
                        } else {
                            for component in target.components() {
                                match component {
                                    Component::Normal(part) => {
                                        target_tokens.push(Token::Normal(part.to_os_string()))
                                    }
                                    Component::CurDir => target_tokens.push(Token::CurDir),
                                    Component::ParentDir => target_tokens.push(Token::ParentDir),
                                    Component::Prefix(_) | Component::RootDir => return Err(()),
                                }
                            }
                        }
                        for token in target_tokens.into_iter().rev() {
                            queue.push_front(token);
                        }
                    }
                    Ok(_) | Err(_) => stack.push(name),
                }
            }
        }
    }
    let mut resolved = root.to_path_buf();
    for part in stack {
        resolved.push(part);
    }
    Ok(resolved)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Explicit path flavor for URI tests and cross-platform planning. This mirrors
/// `render::file_uri` / `render::file_uri_with_context`; the render helpers are
/// private, so the delivery module keeps the same encoding and normalization
/// behavior and tests the same vectors without touching the renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryPathFlavor {
    Posix,
    Windows,
}

pub fn delivery_file_uri(path: &Path) -> String {
    let flavor = if cfg!(windows) {
        DeliveryPathFlavor::Windows
    } else {
        DeliveryPathFlavor::Posix
    };
    let base = std::env::current_dir().ok();
    delivery_file_uri_with_context(path, flavor, base.as_deref())
}

/// Convert a local path into an absolute `file:` URI using explicit path
/// semantics, aligned with `render::file_uri_with_context`.
pub fn delivery_file_uri_with_context(
    path: &Path,
    flavor: DeliveryPathFlavor,
    base: Option<&Path>,
) -> String {
    let raw = path.to_string_lossy();
    match flavor {
        DeliveryPathFlavor::Posix => {
            let absolute = if raw.starts_with('/') {
                normalize_absolute_path(&raw, 0)
            } else {
                let base_raw = base.map(|dir| dir.to_string_lossy().into_owned());
                match base_raw.as_deref().filter(|dir| dir.starts_with('/')) {
                    Some(dir) => join_absolute_tail(dir, &raw, 0),
                    None => normalize_absolute_path(
                        &format!("/{}", raw.trim_start_matches('/')),
                        0,
                    ),
                }
            };
            format!("file://{}", encode_uri_path(&absolute))
        }
        DeliveryPathFlavor::Windows => {
            let slash = raw.replace('\\', "/");
            let folded = fold_windows_extended_prefix(&slash);
            if let Some((host, tail)) = split_windows_unc(&folded) {
                return format!("file://{}{}", encode_uri_path(&host), encode_uri_path(&tail));
            }
            if let Some((drive, tail, absolute)) = split_windows_drive(&folded) {
                if absolute {
                    return format!("file:///{drive}:{}", encode_uri_path(&tail));
                }
                let tail = match windows_base(base) {
                    Some(WindowsBase::Drive(base_drive, base_tail))
                        if base_drive.eq_ignore_ascii_case(&drive) =>
                    {
                        join_absolute_tail(&base_tail, &tail, 0)
                    }
                    _ => normalize_absolute_path(&format!("/{tail}"), 0),
                };
                return format!("file:///{drive}:{}", encode_uri_path(&tail));
            }
            if folded.starts_with('/') {
                if let Some(WindowsBase::Drive(drive, _)) = windows_base(base) {
                    let tail = normalize_absolute_path(&folded, 0);
                    return format!("file:///{drive}:{}", encode_uri_path(&tail));
                }
                return format!("file://{}", encode_uri_path(&normalize_absolute_path(&folded, 0)));
            }
            match windows_base(base) {
                Some(WindowsBase::Drive(drive, base_tail)) => {
                    let tail = join_absolute_tail(&base_tail, &folded, 0);
                    format!("file:///{drive}:{}", encode_uri_path(&tail))
                }
                Some(WindowsBase::Unc(host, base_tail)) => {
                    let tail = join_absolute_tail(&base_tail, &folded, 1);
                    format!("file://{}{}", encode_uri_path(&host), encode_uri_path(&tail))
                }
                None => format!("file:///{}", encode_uri_path(&folded)),
            }
        }
    }
}

enum WindowsBase {
    Drive(char, String),
    Unc(String, String),
}

fn windows_base(base: Option<&Path>) -> Option<WindowsBase> {
    let base = base?;
    let slash = base.to_string_lossy().replace('\\', "/");
    let folded = fold_windows_extended_prefix(&slash);
    if let Some((host, tail)) = split_windows_unc(&folded) {
        return Some(WindowsBase::Unc(host, tail));
    }
    match split_windows_drive(&folded) {
        Some((drive, tail, true)) => Some(WindowsBase::Drive(drive, tail)),
        _ => None,
    }
}

fn fold_windows_extended_prefix(raw: &str) -> String {
    let Some(rest) = raw.strip_prefix("//?/") else {
        return raw.to_string();
    };
    if let Some(unc) = strip_ascii_prefix_ci(rest, "UNC/") {
        return format!("//{unc}");
    }
    rest.to_string()
}

fn strip_ascii_prefix_ci<'a>(raw: &'a str, prefix: &str) -> Option<&'a str> {
    let head = raw.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &raw[prefix.len()..])
}

fn split_windows_unc(raw: &str) -> Option<(String, String)> {
    let rest = raw.strip_prefix("//")?;
    if rest.is_empty() {
        return None;
    }
    let (host, tail) = match rest.split_once('/') {
        Some((host, tail)) => (host, format!("/{tail}")),
        None => (rest, String::new()),
    };
    if host.is_empty() {
        return None;
    }
    Some((host.to_string(), normalize_absolute_path(&tail, 1)))
}

fn split_windows_drive(raw: &str) -> Option<(char, String, bool)> {
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = char::from(bytes[0]);
        let rest = &raw[2..];
        if rest.starts_with('/') {
            Some((drive, normalize_absolute_path(rest, 0), true))
        } else {
            Some((drive, rest.to_string(), false))
        }
    } else {
        None
    }
}

fn normalize_absolute_path(raw: &str, min_depth: usize) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in raw.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if segments.len() > min_depth {
                    segments.pop();
                }
            }
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", segments.join("/"))
    }
}

fn join_absolute_tail(base_tail: &str, relative: &str, min_depth: usize) -> String {
    let mut joined = base_tail.trim_end_matches('/').to_string();
    if joined.is_empty() {
        joined.push('/');
    }
    if !relative.is_empty() {
        if !joined.ends_with('/') {
            joined.push('/');
        }
        joined.push_str(relative);
    }
    normalize_absolute_path(&joined, min_depth)
}

fn encode_uri_path(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for &byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

/// Decode percent-encoded UTF-8 path bytes. Returns `None` on malformed `%`
/// sequences or invalid UTF-8.
pub fn decode_percent_encoded_path(encoded: &str) -> Option<String> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = hex_value(bytes[index + 1])?;
            let low = hex_value(bytes[index + 2])?;
            out.push((high << 4) | low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedFileUri {
    pub host: Option<String>,
    /// Percent-decoded URI path form. For a Windows drive URI
    /// `file:///C:/dir/file.mov` this keeps the URI leading slash
    /// (`/C:/dir/file.mov`); use [`Self::windows_path`] when a Windows path
    /// string is needed.
    pub path: String,
}

impl DecodedFileUri {
    /// Normalize a decoded URI into a Windows path string (`C:/dir/file.mov`
    /// or `\\server\share\file.mov`). Returns `None` for non-drive POSIX paths.
    pub fn windows_path(&self) -> Option<String> {
        if let Some(host) = &self.host {
            let tail = self.path.trim_start_matches('/').replace('/', "\\");
            return Some(format!("\\\\{host}\\{tail}"));
        }
        let bytes = self.path.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
        {
            return Some(self.path[1..].to_string());
        }
        None
    }
}

/// Decode a `file:` URI emitted by [`delivery_file_uri`] back into its host
/// (UNC authority) and percent-decoded path string. This is for round-trip
/// verification and does not touch the filesystem. Windows drive URIs retain
/// the URI path form `/C:/...`; [`DecodedFileUri::windows_path`] converts it
/// to a Windows path string without guessing platform semantics elsewhere.
pub fn decode_delivery_file_uri(uri: &str) -> Option<DecodedFileUri> {
    let rest = uri.strip_prefix("file://")?;
    if rest.starts_with('/') {
        return Some(DecodedFileUri {
            host: None,
            path: decode_percent_encoded_path(rest)?,
        });
    }
    let (host, path) = match rest.split_once('/') {
        Some((host, tail)) => (host, format!("/{tail}")),
        None => (rest, String::new()),
    };
    Some(DecodedFileUri {
        host: Some(decode_percent_encoded_path(host)?),
        path: decode_percent_encoded_path(&path)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows_uri(raw: &str, base: Option<&str>) -> String {
        delivery_file_uri_with_context(
            Path::new(raw),
            DeliveryPathFlavor::Windows,
            base.map(Path::new),
        )
    }

    fn posix_uri(raw: &str, base: Option<&str>) -> String {
        delivery_file_uri_with_context(
            Path::new(raw),
            DeliveryPathFlavor::Posix,
            base.map(Path::new),
        )
    }

    #[test]
    fn uri_encoding_matches_render_vectors_and_roundtrips() {
        let raw = "/tmp/素材 100% #1 (副本) & 'q' \"dq\" ?.mov";
        let expected = concat!(
            "file:///tmp/%E7%B4%A0%E6%9D%90%20100%25%20%231%20%28%E5%89%AF%E6%9C%AC%29%20%26%20%27q%27%20%22dq%22%20%3F.mov"
        );
        assert_eq!(posix_uri(raw, None), expected);
        let uri = posix_uri(raw, None);
        assert!(uri.chars().all(|ch| !matches!(ch, '&' | '<' | '>' | '"' | '\'' | '#' | ' ')));
        assert_eq!(
            decode_delivery_file_uri(&uri).unwrap().path,
            raw
        );
        assert!(decode_delivery_file_uri("file:///bad%2").is_none());
        assert!(decode_delivery_file_uri("file:///bad%ZZ").is_none());

        let expected_drive = "file:///C:/Users/A%20B/%E4%B8%AD%E6%96%87%20%231.mov";
        assert_eq!(windows_uri(r"C:\Users\A B\中文 #1.mov", None), expected_drive);
        assert_eq!(windows_uri(r"C:/Users/A B/中文 #1.mov", None), expected_drive);
        assert_eq!(windows_uri(r"\\?\C:\Users\A B\中文 #1.mov", None), expected_drive);
        assert_eq!(
            windows_uri(r"\\?\c:\Users\A B\中文 #1.mov", None),
            "file:///c:/Users/A%20B/%E4%B8%AD%E6%96%87%20%231.mov"
        );

        let expected_unc = "file://server/share/A%20B/%E4%B8%AD%E6%96%87.mov";
        assert_eq!(windows_uri(r"\\server\share\A B\中文.mov", None), expected_unc);
        assert_eq!(windows_uri(r"\\?\UNC\server\share\A B\中文.mov", None), expected_unc);
        let decoded_unc = decode_delivery_file_uri(expected_unc).unwrap();
        assert_eq!(
            decoded_unc,
            DecodedFileUri {
                host: Some("server".to_string()),
                path: "/share/A B/中文.mov".to_string(),
            }
        );
        assert_eq!(
            decoded_unc.windows_path().as_deref(),
            Some(r"\\server\share\A B\中文.mov")
        );
        let decoded_drive = decode_delivery_file_uri(expected_drive).unwrap();
        assert_eq!(decoded_drive.host, None);
        assert_eq!(decoded_drive.path, "/C:/Users/A B/中文 #1.mov");
        assert_eq!(
            decoded_drive.windows_path().as_deref(),
            Some("C:/Users/A B/中文 #1.mov")
        );
        assert_eq!(
            windows_uri(r"C:relative\file.mov", Some(r"C:\work\project")),
            "file:///C:/work/project/relative/file.mov"
        );
        assert_eq!(
            windows_uri(r"C:relative\file.mov", Some(r"D:\other")),
            "file:///C:/relative/file.mov"
        );
        assert_eq!(
            windows_uri(r"sub\file.mov", Some(r"C:\work\project")),
            "file:///C:/work/project/sub/file.mov"
        );
        assert_eq!(
            windows_uri(r"sub\file.mov", Some(r"\\server\share\dir")),
            "file://server/share/dir/sub/file.mov"
        );
        assert_eq!(encode_uri_path("/a:b"), "/a%3Ab");
        assert_eq!(posix_uri("a:b.mov", Some("/work")), "file:///work/a%3Ab.mov");
        assert_eq!(
            posix_uri("a\\b #1.mov", Some("/work")),
            "file:///work/a%5Cb%20%231.mov"
        );
        assert_eq!(
            windows_uri(r"a\b #1.mov", Some(r"C:\work")),
            "file:///C:/work/a/b%20%231.mov"
        );
    }

    #[test]
    fn portable_relative_path_validation_rejects_escapes_and_accepts_special_names() {
        for valid in [
            "media/A.mov",
            "media/A-0123456789abcdef0123456789abcdef.mov",
            "media/素材 100% #1 (副本).mov",
            "artwork/日本語 🎬.jpg",
            "sounds/M.wav",
        ] {
            assert!(validate_portable_relative_path(valid).is_ok(), "{valid}");
        }
        for invalid in [
            "",
            "/etc/passwd",
            "../secret.mov",
            "media/../../secret.mov",
            "./media/A.mov",
            "media/./A.mov",
            "media\\A.mov",
            "C:/Windows/System32/x.mov",
            "C:relative.mov",
            "\\\\server\\share\\A.mov",
            "//server/share/A.mov",
            "media//A.mov",
            "media/a\0b.mov",
            "media/C:x.mov",
            "media/A\n.mov",
            "media/A\t.mov",
            "media/A\r.mov",
            "media/\u{1}.mov",
            "media/\u{1b}.mov",
            "media/\u{7f}.mov",
            "media/CON.mov",
            "media/NUL.mov",
            "media/COM1.mov",
            "media/LPT9.mov",
            "media/AUX.txt",
            "media/con.MOV",
            "media/CONIN$",
            "media/CONOUT$.txt",
            "media/trailing.",
            "media/trailing ",
        ] {
            assert!(
                validate_portable_relative_path(invalid).is_err(),
                "must reject {invalid:?}"
            );
        }
    }

    #[test]
    fn target_filename_is_ascii_unique_and_safe_across_platforms() {
        let full_id = "0123456789abcdef0123456789abcdef";
        let long = format!("{}.mov", "长文件名".repeat(40));
        let short = safe_target_filename(&long, &long, full_id);
        assert!(short.is_ascii(), "{short}");
        assert!(short.len() <= MAX_TARGET_FILENAME_BYTES, "len {}", short.len());
        assert!(short.ends_with(".mov"));
        assert!(short.contains(full_id));
        assert!(validate_portable_relative_path(&format!("media/{short}")).is_ok());

        let nfc = "caf\u{00E9}.mov";
        let nfd = "cafe\u{0301}.mov";
        let target_nfc = safe_target_filename(nfc, nfc, full_id);
        let target_nfd = safe_target_filename(nfd, nfd, full_id);
        assert!(target_nfc.is_ascii(), "{target_nfc}");
        assert!(target_nfd.is_ascii(), "{target_nfd}");
        assert_ne!(target_nfc, target_nfd);
        assert!(target_nfc.contains("cafu00E9"), "{target_nfc}");
        assert!(target_nfd.contains("cafeu0301"), "{target_nfd}");
        assert!(target_nfc.ends_with(&format!("-{full_id}.mov")));

        let preserved_ascii = safe_target_filename("100% #1 (副本).mov", "x.mov", "abcd");
        assert!(preserved_ascii.is_ascii());
        assert!(preserved_ascii.contains("100% #1 ("));
        assert!(preserved_ascii.ends_with("-abcd.mov"));
        assert!(validate_portable_relative_path(&format!("media/{preserved_ascii}")).is_ok());

        let cleaned = safe_target_filename("../bad:name?.mov", "x.mov", "abcd");
        assert!(cleaned.is_ascii());
        assert!(!cleaned.contains('/'));
        assert!(!cleaned.contains(':'));
        assert!(!cleaned.contains('?'));
        assert!(validate_portable_relative_path(&format!("media/{cleaned}")).is_ok());

        for reserved in [
            "CON.mov",
            "NUL.mov",
            "COM1.mov",
            "LPT9.txt",
            "AUX.txt",
            "con.MOV",
            "CONIN$",
            "CONOUT$.txt",
        ] {
            let target = safe_target_filename(reserved, "x.mov", "abcd");
            assert!(target.is_ascii(), "{target}");
            assert!(!is_windows_reserved_device_name(&target), "{target}");
            assert!(
                validate_portable_relative_path(&format!("media/{target}")).is_ok(),
                "{reserved} -> {target}"
            );
        }
        for weird in ["trail. ", "ctrl\nname.mov", "a\u{1b}b.mov", ".... "] {
            let target = safe_target_filename(weird, "x.mov", "abcd");
            assert!(target.is_ascii(), "{target:?}");
            assert!(!target.ends_with(' ') && !target.ends_with('.'), "{target:?}");
            assert!(!target.chars().any(char::is_control), "{target:?}");
            assert!(!is_windows_reserved_device_name(&target), "{target:?}");
            assert!(validate_portable_relative_path(&format!("media/{target}")).is_ok());
        }
    }
}
