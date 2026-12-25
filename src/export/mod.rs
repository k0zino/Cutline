//! Export snapshots shared by target exporters.
//!
//! T15-A provides a read-only snapshot fixed to one explicit revision.
//! T15-B adds exact fractional-rate/nonzero-start time mapping, normalized
//! material mappings, missing-source states, path collection and per-object
//! delivery statuses. Existing `render::export_fcpxml` and `render::export_srt`
//! remain unchanged; target exporters will migrate to this snapshot in later
//! tasks.

pub mod snapshot;

pub mod delivery;

pub mod package;

pub use snapshot::{
    DEFAULT_START_TIME_TICKS, EXPORT_SNAPSHOT_SCHEMA_VERSION, ExportSnapshot, SnapshotCaption,
    SnapshotClip, SnapshotCue, SnapshotDeliveryStatus, SnapshotMaterial, SnapshotMaterialAudio,
    SnapshotMaterialKind, SnapshotMissingMaterial, SnapshotMix, SnapshotObjectDelivery,
    SnapshotOptions, SnapshotOverlay, SnapshotOverlayMode, SnapshotOverlaySource,
    SnapshotPathCollection, SnapshotSequence, SnapshotSourceStatus, SourceInterval,
    TimelineInterval, build_export_snapshot, build_export_snapshot_at,
    build_export_snapshot_for_revision, build_export_snapshot_for_revision_at,
    build_export_snapshot_for_revision_with_options, build_export_snapshot_with_options,
    collect_material_paths, collect_missing_materials,
};
