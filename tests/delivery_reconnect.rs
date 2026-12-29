//! T20-A integration tests: delivery manifest collection, media dedupe,
//! same-host package relocation and reconnect validation.
//!
//! All media files are synthetic files created in temp directories. No real
//! Final Cut Pro/Premiere/Jianying import is performed here, and T20-B staged
//! publication / fault injection is intentionally not exercised.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use cutline::{
    audio::{Analysis, Cue, Mix, Sound},
    cover::Artwork,
    export::delivery::{
        DELIVERY_MANIFEST_SCHEMA_VERSION, DeliveryCollectionPlan, DeliveryEntry,
        DeliveryManifest, DeliveryPathFlavor, DeliveryReconnectReport,
        DeliveryReconnectStatus, DeliveryReferrerKind, DeliveryUnresolvedReason,
        DecodedFileUri, collect_delivery_manifest, collect_delivery_manifest_for_revision,
        collect_delivery_plan, decode_delivery_file_uri, delivery_file_uri_with_context,
        reconnect_delivery_manifest, validate_portable_relative_path,
    },
    project::{
        Asset, Clip, Overlay, OverlayMode, OverlaySource, Project, Revision,
    },
    session::publish::sha256_hex,
    store::{Store, Workspace},
    time::Rate,
};
use uuid::Uuid;

fn video_asset(
    id: Uuid,
    name: &str,
    extension: &str,
    frames: i64,
    external_path: Option<PathBuf>,
) -> Asset {
    Asset {
        id,
        name: name.into(),
        extension: extension.into(),
        width: 1920,
        height: 1080,
        frames,
        has_audio: true,
        cuts: Vec::new(),
        samples: Vec::new(),
        external_path,
        workspace_rel: None,
    }
}

fn sound(id: Uuid, name: &str, duration_ms: u32) -> Sound {
    Sound {
        id,
        turn_id: None,
        name: name.into(),
        credit: None,
        synth: None,
        analysis: Analysis {
            duration_ms,
            lufs: None,
            true_peak_db: None,
            strongest_ms: 0,
            rms_bin_ms: 0,
            attacks_ms: Vec::new(),
            quiet_ms: Vec::new(),
            rms_db: Vec::new(),
        },
        workspace_rel: None,
    }
}

fn artwork(id: Uuid, name: &str) -> Artwork {
    Artwork {
        id,
        name: name.into(),
        model: None,
        width: 1280,
        height: 720,
        workspace_rel: None,
    }
}

fn clip(id: Uuid, asset_id: Uuid, in_frame: i64, out_frame: i64, start_frame: i64) -> Clip {
    Clip {
        id,
        asset_id,
        in_frame,
        out_frame,
        start_frame,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: 0.0,
        transition_in: None,
    }
}

fn overlay(id: Uuid, source: OverlaySource, start_frame: i64, end_frame: i64) -> Overlay {
    Overlay {
        id,
        track: 1,
        source,
        start_frame,
        end_frame,
        mode: OverlayMode::Pip,
        x: 72,
        y: 8,
        width_pct: 24,
        opacity: 100,
        fade_frames: 0,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: -96.0,
    }
}

fn revision(
    id: Uuid,
    clips: Vec<Clip>,
    overlays: Vec<Overlay>,
    cues: Vec<Cue>,
    frames: i64,
) -> Revision {
    Revision {
        id,
        number: 1,
        parent: None,
        actor: "assistant".into(),
        turn_id: Uuid::from_u128(0x9999),
        clips,
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames,
        focus_frame: 0,
        mix: Mix {
            source_gain_db: 0.0,
            duck_music: false,
            cues,
        },
        overlays,
        captions: Vec::new(),
    }
}

async fn new_fixture(name: &str) -> (tempfile::TempDir, Arc<Workspace>, Project) {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(&tempdir.path().join("data")).expect("open store");
    let mut project = store.create(name.to_string()).await.expect("create project");
    let workspace = store.get(project.id).await.expect("workspace");
    drop(store);
    project.name = name.to_string();
    project.rate = Some(Rate { num: 25, den: 1 });
    project.workspace_dir = None;
    project.revisions.clear();
    project.current = None;
    (tempdir, workspace, project)
}

fn write_package(plan: &DeliveryCollectionPlan, root: &Path) {
    fs::create_dir_all(root).expect("create package root");
    for entry in &plan.manifest.entries {
        let source = plan
            .sources
            .get(&entry.id)
            .unwrap_or_else(|| panic!("missing source for {}", entry.id));
        let target = root.join(&entry.relative_path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).expect("create package dir");
        }
        fs::copy(source, &target).expect("copy package media");
    }
}

fn entry_for_asset<'a>(
    manifest: &'a DeliveryManifest,
    asset_id: Uuid,
) -> &'a cutline::export::delivery::DeliveryEntry {
    manifest
        .entries
        .iter()
        .find(|entry| entry.material_ids.contains(&asset_id))
        .unwrap_or_else(|| panic!("no entry for material {asset_id}"))
}

fn assert_ascii_target(entry: &DeliveryEntry, dir: &str, material_id: Uuid, extension: &str) {
    let prefix = format!("{dir}/");
    assert!(
        entry.relative_path.starts_with(&prefix),
        "{}",
        entry.relative_path
    );
    let filename = &entry.relative_path[prefix.len()..];
    assert!(filename.is_ascii(), "{}", entry.relative_path);
    assert!(
        filename.ends_with(&format!("-{}.{extension}", material_id.simple())),
        "{}",
        entry.relative_path
    );
    assert!(filename.len() <= 120, "{}", entry.relative_path);
    assert!(validate_portable_relative_path(&entry.relative_path).is_ok());
}

#[tokio::test]
async fn collects_repeated_references_once_and_manifest_roundtrips() {
    let (tempdir, workspace, mut project) = new_fixture("重复引用收集测试").await;
    let a_id = Uuid::from_u128(0x1001);
    let b_id = Uuid::from_u128(0x1002);
    let unused_asset_id = Uuid::from_u128(0x1003);
    let music_id = Uuid::from_u128(0x1004);
    let unused_sound_id = Uuid::from_u128(0x1005);
    let art_id = Uuid::from_u128(0x1006);
    let unused_art_id = Uuid::from_u128(0x1007);
    let rev_id = Uuid::from_u128(0x2001);
    let clip_a1 = Uuid::from_u128(0x2101);
    let clip_a2 = Uuid::from_u128(0x2102);
    let clip_b = Uuid::from_u128(0x2103);
    let ov_b = Uuid::from_u128(0x2201);
    let ov_img1 = Uuid::from_u128(0x2202);
    let ov_img2 = Uuid::from_u128(0x2203);

    let bytes_a = b"source-A bytes";
    let bytes_b = b"source-B bytes";
    let bytes_music = b"music-bytes";
    let bytes_art = b"artwork-bytes";
    fs::create_dir_all(workspace.dir.join("media")).unwrap();
    fs::create_dir_all(workspace.dir.join("sounds")).unwrap();
    fs::create_dir_all(workspace.dir.join("artwork")).unwrap();
    fs::write(
        workspace.dir.join("media").join(format!("{a_id}.mov")),
        bytes_a,
    )
    .unwrap();
    fs::write(
        workspace.dir.join("media").join(format!("{b_id}.mov")),
        bytes_b,
    )
    .unwrap();
    fs::write(workspace.sound_path(music_id), bytes_music).unwrap();
    fs::write(
        workspace
            .dir
            .join("artwork")
            .join(format!("{art_id}.jpg")),
        bytes_art,
    )
    .unwrap();
    // Unused files exist on disk but must never be collected.
    fs::write(
        workspace.dir.join("media").join(format!("{unused_asset_id}.mov")),
        b"unused",
    )
    .unwrap();
    fs::write(workspace.sound_path(unused_sound_id), b"unused").unwrap();
    fs::write(
        workspace
            .dir
            .join("artwork")
            .join(format!("{unused_art_id}.jpg")),
        b"unused",
    )
    .unwrap();

    project.assets = vec![
        video_asset(a_id, "A.mov", "mov", 1500, None),
        video_asset(b_id, "B.mov", "mov", 1500, None),
        video_asset(unused_asset_id, "unused.mov", "mov", 300, None),
    ];
    project.artwork = vec![
        artwork(art_id, "封面.png"),
        artwork(unused_art_id, "unused.png"),
    ];
    project.sounds = vec![
        sound(music_id, "M.wav", 60_000),
        sound(unused_sound_id, "unused.wav", 5_000),
    ];
    let rev = revision(
        rev_id,
        vec![
            clip(clip_a1, a_id, 0, 100, 0),
            clip(clip_a2, a_id, 100, 200, 100),
            clip(clip_b, b_id, 0, 100, 200),
        ],
        vec![
            overlay(ov_b, OverlaySource::Asset { id: b_id, in_frame: 50 }, 300, 350),
            overlay(ov_img1, OverlaySource::Image { id: art_id }, 0, 25),
            overlay(ov_img2, OverlaySource::Image { id: art_id }, 25, 50),
        ],
        vec![
            Cue::from_parts(music_id, "music", 1_000, 0, 0, 2_000, -12.0, 0, 0).unwrap(),
            Cue::from_parts(music_id, "music", 5_000, 1_000, 0, 3_000, -10.0, 0, 0).unwrap(),
        ],
        1_875,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);

    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let manifest = collect_delivery_manifest(&workspace, &project, &rev);
    assert_eq!(manifest, plan.manifest);
    assert_eq!(
        collect_delivery_manifest_for_revision(&workspace, &project, rev_id).unwrap(),
        manifest
    );
    assert!(
        collect_delivery_manifest_for_revision(&workspace, &project, Uuid::from_u128(0xdead))
            .is_err()
    );
    assert_eq!(manifest.schema_version, DELIVERY_MANIFEST_SCHEMA_VERSION);
    assert_eq!(manifest.project_id, project.id);
    assert_eq!(manifest.revision_id, rev_id);
    assert_eq!(manifest.revision_number, 1);
    assert!(manifest.unresolved_sources.is_empty());

    assert_eq!(manifest.entries.len(), 4);
    let entry_a = entry_for_asset(&manifest, a_id);
    assert_eq!(entry_a.kind, cutline::export::SnapshotMaterialKind::Video);
    assert_eq!(entry_a.logical_name, "A.mov");
    assert_eq!(entry_a.original_name, format!("{a_id}.mov"));
    assert_ascii_target(entry_a, "media", a_id, "mov");
    assert!(entry_a.relative_path.starts_with("media/A-"));
    assert_eq!(entry_a.size_bytes, bytes_a.len() as u64);
    assert_eq!(entry_a.sha256, sha256_hex(bytes_a));
    assert_eq!(entry_a.reference_count, 2);
    assert_eq!(entry_a.material_ids, vec![a_id]);
    assert_eq!(
        entry_a.referrers.iter().map(|r| (r.kind, r.object_id.clone())).collect::<Vec<_>>(),
        vec![
            (DeliveryReferrerKind::Clip, clip_a1.to_string()),
            (DeliveryReferrerKind::Clip, clip_a2.to_string()),
        ]
    );

    let entry_b = entry_for_asset(&manifest, b_id);
    assert_eq!(entry_b.logical_name, "B.mov");
    assert_ascii_target(entry_b, "media", b_id, "mov");
    assert!(entry_b.relative_path.starts_with("media/B-"));
    assert_eq!(entry_b.size_bytes, bytes_b.len() as u64);
    assert_eq!(entry_b.sha256, sha256_hex(bytes_b));
    assert_eq!(entry_b.reference_count, 2);
    assert_eq!(entry_b.material_ids, vec![b_id]);
    assert_eq!(
        entry_b.referrers.iter().map(|r| (r.kind, r.object_id.clone())).collect::<Vec<_>>(),
        vec![
            (DeliveryReferrerKind::Clip, clip_b.to_string()),
            (DeliveryReferrerKind::AssetOverlay, ov_b.to_string()),
        ]
    );

    let entry_art = entry_for_asset(&manifest, art_id);
    assert_eq!(entry_art.kind, cutline::export::SnapshotMaterialKind::Image);
    assert_eq!(entry_art.logical_name, "封面.png");
    assert_ascii_target(entry_art, "artwork", art_id, "png");
    assert!(entry_art.relative_path.starts_with("artwork/u5C01u9762-"));
    assert_eq!(entry_art.reference_count, 2);
    assert_eq!(entry_art.sha256, sha256_hex(bytes_art));
    assert_eq!(
        entry_art.referrers.iter().map(|r| (r.kind, r.object_id.clone())).collect::<Vec<_>>(),
        vec![
            (DeliveryReferrerKind::ImageOverlay, ov_img1.to_string()),
            (DeliveryReferrerKind::ImageOverlay, ov_img2.to_string()),
        ]
    );

    let entry_music = entry_for_asset(&manifest, music_id);
    assert_eq!(entry_music.kind, cutline::export::SnapshotMaterialKind::Audio);
    assert_eq!(entry_music.logical_name, "M.wav");
    assert_ascii_target(entry_music, "sounds", music_id, "wav");
    assert!(entry_music.relative_path.starts_with("sounds/M-"));
    assert_eq!(entry_music.reference_count, 2);
    assert_eq!(entry_music.sha256, sha256_hex(bytes_music));
    assert_eq!(
        entry_music.referrers.iter().map(|r| (r.kind, r.object_id.clone())).collect::<Vec<_>>(),
        vec![
            (DeliveryReferrerKind::AudioCue, "cue-1".to_string()),
            (DeliveryReferrerKind::AudioCue, "cue-2".to_string()),
        ]
    );

    for unused in [unused_asset_id, unused_sound_id, unused_art_id] {
        assert!(
            manifest
                .entries
                .iter()
                .all(|entry| !entry.material_ids.contains(&unused)),
            "unused material {unused} must not be collected"
        );
    }
    // Deterministic kind/path ordering.
    let kinds: Vec<_> = manifest.entries.iter().map(|entry| entry.kind).collect();
    assert_eq!(
        kinds,
        vec![
            cutline::export::SnapshotMaterialKind::Video,
            cutline::export::SnapshotMaterialKind::Video,
            cutline::export::SnapshotMaterialKind::Image,
            cutline::export::SnapshotMaterialKind::Audio,
        ]
    );

    let json = serde_json::to_string_pretty(&manifest).unwrap();
    let parsed: DeliveryManifest = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, manifest);
    assert_eq!(serde_json::to_string_pretty(&parsed).unwrap(), json);
    assert_eq!(
        collect_delivery_manifest(&workspace, &project, &rev),
        manifest,
        "collection must be deterministic"
    );
    let temp_text = tempdir.path().to_string_lossy().into_owned();
    assert!(!json.contains(&temp_text), "manifest must not leak temp root: {json}");
    assert!(
        !json.contains(&workspace.dir.to_string_lossy().into_owned()),
        "manifest must not leak workspace path"
    );
    assert!(!json.contains("file://"));
    for entry in &manifest.entries {
        assert!(!entry.relative_path.starts_with('/'));
        assert!(!entry.relative_path.contains('\\'));
        assert!(!entry.relative_path.contains(".."));
    }

    assert_eq!(plan.sources.len(), manifest.entries.len());
    let package = tempdir.path().join("package");
    write_package(&plan, &package);
    let report = reconnect_delivery_manifest(&manifest, &package);
    assert!(report.all_reconnected, "{report:?}");
    let repeated_report = reconnect_delivery_manifest(&manifest, &package);
    assert_eq!(repeated_report, report);
    assert_eq!(repeated_report.to_json_pretty(), report.to_json_pretty());
    assert_eq!(repeated_report.to_text(), report.to_text());
    assert!(report.manifest_errors.is_empty());
    assert!(report.manual_reconnect.is_empty());
    assert!(report.unsupported.is_empty());
    assert!(report.unresolved.is_empty());
    assert!(report.unresolved_sources.is_empty());
    assert_eq!(report.automatic_reconnect.len(), 4);
    let package_canonical = fs::canonicalize(&package).unwrap();
    assert_eq!(report.root, package_canonical);
    for entry in &report.entries {
        assert_eq!(entry.status, DeliveryReconnectStatus::Matched);
        let resolved = entry.resolved_path.as_ref().expect("resolved path");
        assert_eq!(*resolved, package_canonical.join(&entry.relative_path));
        assert!(resolved.is_file());
        let uri = entry.resolved_uri.as_ref().expect("resolved uri");
        let decoded = decode_delivery_file_uri(uri).expect("decode uri");
        assert_eq!(decoded.path, resolved.to_string_lossy());
        assert_eq!(entry.actual_sha256.as_deref(), Some(entry.expected_sha256.as_str()));
    }
    let text = report.to_text();
    assert_eq!(text, report.to_text(), "text report must be stable");
    assert!(text.contains("全部重连成功"), "{text}");
    let report_json = report.to_json_pretty();
    let parsed_report: DeliveryReconnectReport = serde_json::from_str(&report_json).unwrap();
    assert_eq!(parsed_report, report);
}

#[tokio::test]
async fn same_basename_different_content_never_merges_and_reconnect_detects_swap_or_deletion() {
    let (tempdir, workspace, mut project) = new_fixture("同名不同内容测试").await;
    let dir_one = tempdir.path().join("source one");
    let dir_two = tempdir.path().join("source two");
    fs::create_dir_all(&dir_one).unwrap();
    fs::create_dir_all(&dir_two).unwrap();
    let path_one = dir_one.join("A.mov");
    let path_two = dir_two.join("A.mov");
    let bytes_one = b"ALPHA-0001";
    let bytes_two = b"BRAVO-0002";
    assert_eq!(bytes_one.len(), bytes_two.len());
    fs::write(&path_one, bytes_one).unwrap();
    fs::write(&path_two, bytes_two).unwrap();

    let asset_one = Uuid::from_u128(0x1001);
    let asset_two = Uuid::from_u128(0x1002);
    let rev_id = Uuid::from_u128(0x2001);
    let clip_one = Uuid::from_u128(0x2101);
    let clip_two = Uuid::from_u128(0x2102);
    project.assets = vec![
        video_asset(asset_one, "A.mov", "mov", 100, Some(path_one)),
        video_asset(asset_two, "A.mov", "mov", 100, Some(path_two)),
    ];
    let rev = revision(
        rev_id,
        vec![
            clip(clip_one, asset_one, 0, 25, 0),
            clip(clip_two, asset_two, 0, 25, 25),
        ],
        vec![],
        vec![],
        100,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);

    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let manifest = plan.manifest.clone();
    assert_eq!(manifest.entries.len(), 2, "same basename must stay two entries");
    let entry_one = entry_for_asset(&manifest, asset_one).clone();
    let entry_two = entry_for_asset(&manifest, asset_two).clone();
    assert_ne!(entry_one.sha256, entry_two.sha256);
    assert_eq!(entry_one.logical_name, "A.mov");
    assert_eq!(entry_two.logical_name, "A.mov");
    assert_eq!(entry_one.original_name, "A.mov");
    assert_eq!(entry_two.original_name, "A.mov");
    assert_eq!(entry_one.size_bytes, bytes_one.len() as u64);
    assert_eq!(entry_two.size_bytes, bytes_two.len() as u64);
    assert_eq!(entry_one.sha256, sha256_hex(bytes_one));
    assert_eq!(entry_two.sha256, sha256_hex(bytes_two));
    assert_ne!(entry_one.relative_path, entry_two.relative_path);
    assert_ascii_target(&entry_one, "media", asset_one, "mov");
    assert_ascii_target(&entry_two, "media", asset_two, "mov");
    assert!(entry_one.relative_path.starts_with("media/A-"));
    assert!(entry_two.relative_path.starts_with("media/A-"));
    assert_eq!(entry_one.material_ids, vec![asset_one]);
    assert_eq!(entry_two.material_ids, vec![asset_two]);
    assert_eq!(entry_one.reference_count, 1);
    assert_eq!(entry_two.reference_count, 1);

    let json = serde_json::to_string(&manifest).unwrap();
    assert!(!json.contains(&tempdir.path().to_string_lossy().into_owned()));
    assert!(!json.contains("source one"));
    assert!(!json.contains("source two"));

    let package = tempdir.path().join("package");
    write_package(&plan, &package);
    let moved = tempdir.path().join("搬移 目标 #1 100% (空间)");
    fs::rename(&package, &moved).unwrap();
    assert!(!package.exists(), "old root must be gone after move");

    let report = reconnect_delivery_manifest(&manifest, &moved);
    assert!(report.all_reconnected, "{report:?}");
    let moved_canonical = fs::canonicalize(&moved).unwrap();
    let resolved_one = report
        .entries
        .iter()
        .find(|entry| entry.entry_id == entry_one.id)
        .unwrap();
    let resolved_two = report
        .entries
        .iter()
        .find(|entry| entry.entry_id == entry_two.id)
        .unwrap();
    assert_eq!(resolved_one.status, DeliveryReconnectStatus::Matched);
    assert_eq!(resolved_two.status, DeliveryReconnectStatus::Matched);
    assert_ne!(resolved_one.resolved_path, resolved_two.resolved_path);
    let resolved_one_path = resolved_one.resolved_path.clone().unwrap();
    let resolved_two_path = resolved_two.resolved_path.clone().unwrap();
    assert_eq!(resolved_one_path, moved_canonical.join(&entry_one.relative_path));
    assert_eq!(resolved_two_path, moved_canonical.join(&entry_two.relative_path));
    assert_eq!(fs::read(&resolved_one_path).unwrap(), bytes_one);
    assert_eq!(fs::read(&resolved_two_path).unwrap(), bytes_two);
    let uri_one = resolved_one.resolved_uri.as_ref().unwrap();
    assert!(uri_one.contains("%23"), "{uri_one}");
    assert!(uri_one.contains("%25"), "{uri_one}");
    assert!(uri_one.contains("%20"), "{uri_one}");
    assert_eq!(
        decode_delivery_file_uri(uri_one).unwrap().path,
        resolved_one_path.to_string_lossy()
    );

    // Replace one file's content with the same-length content of the other
    // same-basename file: must be HashMismatch, never auto-matched by name.
    fs::write(&resolved_one_path, bytes_two).unwrap();
    let report = reconnect_delivery_manifest(&manifest, &moved);
    assert!(!report.all_reconnected);
    assert_eq!(report.automatic_reconnect, vec![entry_two.id.clone()]);
    assert_eq!(report.manual_reconnect.len(), 1);
    assert_eq!(report.manual_reconnect[0].entry_id, entry_one.id);
    assert_eq!(report.manual_reconnect[0].status, DeliveryReconnectStatus::HashMismatch);
    assert!(report.manual_reconnect[0].steps.iter().any(|step| step.contains(&entry_one.sha256)));
    assert!(report.manual_reconnect[0].steps.iter().any(|step| step.contains("同名")));
    assert_eq!(report.unresolved, vec![entry_one.id.clone()]);
    let swapped = report
        .entries
        .iter()
        .find(|entry| entry.entry_id == entry_one.id)
        .unwrap();
    assert_eq!(swapped.status, DeliveryReconnectStatus::HashMismatch);
    assert_eq!(swapped.actual_sha256.as_deref(), Some(entry_two.sha256.as_str()));
    assert!(swapped.resolved_path.is_none());
    assert!(swapped.resolved_uri.is_none());
    let failure_text = report.to_text();
    assert!(failure_text.contains("手动重连"), "{failure_text}");
    assert!(failure_text.contains("hash_mismatch"), "{failure_text}");
    assert!(failure_text.contains("禁止自动改连到其他同名文件"), "{failure_text}");

    // Put same-named decoys elsewhere in the package, then delete the declared
    // file: reconnect must report Missing and must not pick a decoy.
    fs::write(moved.join("A.mov"), bytes_one).unwrap();
    fs::create_dir_all(moved.join("decoy")).unwrap();
    fs::write(moved.join("decoy").join("A.mov"), bytes_one).unwrap();
    fs::remove_file(&resolved_one_path).unwrap();
    let report = reconnect_delivery_manifest(&manifest, &moved);
    assert!(!report.all_reconnected);
    assert_eq!(report.automatic_reconnect, vec![entry_two.id.clone()]);
    assert_eq!(report.manual_reconnect.len(), 1);
    assert_eq!(report.manual_reconnect[0].entry_id, entry_one.id);
    assert_eq!(report.manual_reconnect[0].status, DeliveryReconnectStatus::Missing);
    assert!(
        report.manual_reconnect[0]
            .steps
            .iter()
            .any(|step| step.contains(&entry_one.relative_path))
    );
    assert!(
        report.manual_reconnect[0]
            .steps
            .iter()
            .any(|step| step.contains(&entry_one.sha256))
    );
    let missing = report
        .entries
        .iter()
        .find(|entry| entry.entry_id == entry_one.id)
        .unwrap();
    assert_eq!(missing.status, DeliveryReconnectStatus::Missing);
    assert!(missing.resolved_path.is_none());
    assert!(missing.resolved_uri.is_none());

    // Different size gives SizeMismatch.
    fs::write(&resolved_one_path, b"short").unwrap();
    let report = reconnect_delivery_manifest(&manifest, &moved);
    assert!(!report.all_reconnected);
    assert_eq!(report.manual_reconnect.len(), 1);
    assert_eq!(report.manual_reconnect[0].status, DeliveryReconnectStatus::SizeMismatch);
    let sized = report
        .entries
        .iter()
        .find(|entry| entry.entry_id == entry_one.id)
        .unwrap();
    assert_eq!(sized.actual_size_bytes, Some(5));
    assert!(sized.resolved_path.is_none());

    // Missing new root is reported structurally, not as success.
    let missing_root = tempdir.path().join("不存在的根目录");
    let report = reconnect_delivery_manifest(&manifest, &missing_root);
    assert!(!report.all_reconnected);
    assert!(report.root_error.is_some());
    assert!(report.manifest_errors.is_empty(), "root error must be reported only via root_error");
    assert!(report.manual_reconnect.len() == 2);
    assert!(report.entries.iter().all(|entry| entry.status == DeliveryReconnectStatus::Missing));
    assert!(report.entries.iter().all(|entry| !entry.recovery_steps.is_empty()));
    let missing_root_text = report.to_text();
    assert_eq!(missing_root_text.matches("根目录错误:").count(), 1);
    assert_eq!(missing_root_text.matches("清单错误:").count(), 0);
    assert!(missing_root_text.contains("存在未重连引用（未发布为成功）"));
}

#[tokio::test]
async fn special_characters_long_names_and_moved_roots_encode_uris_unambiguously() {
    let (tempdir, workspace, mut project) = new_fixture("特殊路径字符测试").await;
    let dir = tempdir.path().join("sources");
    fs::create_dir_all(&dir).unwrap();
    let name_one = "素材 100% #1 (终版).mov";
    let name_two = "日本語 🎬 & 空格.mov";
    // The original fixture used 12 repeats: "很长的中文片段名称" is 9 chars /
    // 27 UTF-8 bytes -> 324 + 4 = 328 bytes. That exceeds Linux ext4 and
    // macOS APFS's 255-UTF-8-byte single-component limit, so fs::write failed
    // (ENAMETOOLONG) before product logic ran. Windows NTFS measures a
    // component in UTF-16 code units, not UTF-8 bytes: this 328-UTF-8-byte
    // name is ~112 UTF-16 units and may be creatable there, so the capability
    // test below runs the original scenario whenever the filesystem accepts
    // it. Five repeats is 135 + 4 = 139 UTF-8 bytes (~49 UTF-16 units): still
    // > 120 so target truncation is exercised, while every target platform can
    // create the source sample. (`str::len()` is UTF-8 byte length.)
    let long_name = format!("{}.mov", "很长的中文片段名称".repeat(5));
    assert_eq!("很长的中文片段名称".chars().count(), 9);
    assert_eq!("很长的中文片段名称".len(), 27);
    assert_eq!(long_name.len(), 139);
    assert!(long_name.len() > 120);
    assert!(long_name.len() <= 255);
    let bytes_one = b"one-special";
    let bytes_two = b"two-unicode";
    let bytes_long = b"three-long";
    for (name, bytes) in [
        (name_one, bytes_one.as_slice()),
        (name_two, bytes_two.as_slice()),
        (long_name.as_str(), bytes_long.as_slice()),
    ] {
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap_or_else(|error| {
            panic!(
                "failed to create source sample {:?} ({} UTF-8 bytes, parent {}): {error}",
                name,
                name.len(),
                dir.display()
            )
        });
    }
    let long_source_path = dir.join(&long_name);
    let long_source_meta = fs::metadata(&long_source_path).expect("long source sample metadata");
    assert!(long_source_meta.is_file());
    assert_eq!(long_source_meta.len(), bytes_long.len() as u64);
    assert_eq!(
        long_source_path.file_name().and_then(|name| name.to_str()),
        Some(long_name.as_str())
    );
    assert!(
        long_source_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.len() > 120),
        "on-disk long component must itself exceed 120 UTF-8 bytes"
    );

    let ids = [
        Uuid::from_u128(0x1001),
        Uuid::from_u128(0x1002),
        Uuid::from_u128(0x1003),
    ];
    let clips = [
        Uuid::from_u128(0x2101),
        Uuid::from_u128(0x2102),
        Uuid::from_u128(0x2103),
    ];
    project.assets = vec![
        video_asset(ids[0], name_one, "mov", 100, Some(dir.join(name_one))),
        video_asset(ids[1], name_two, "mov", 100, Some(dir.join(name_two))),
        video_asset(ids[2], &long_name, "mov", 100, Some(dir.join(&long_name))),
    ];
    let rev_id = Uuid::from_u128(0x2001);
    let rev = revision(
        rev_id,
        vec![
            clip(clips[0], ids[0], 0, 25, 0),
            clip(clips[1], ids[1], 0, 25, 25),
            clip(clips[2], ids[2], 0, 25, 50),
        ],
        vec![],
        vec![],
        100,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);

    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let manifest = plan.manifest.clone();
    assert_eq!(manifest.entries.len(), 3);
    let entry_one = entry_for_asset(&manifest, ids[0]);
    let entry_two = entry_for_asset(&manifest, ids[1]);
    let entry_long = entry_for_asset(&manifest, ids[2]);
    assert_eq!(entry_one.logical_name, name_one);
    assert_eq!(entry_two.logical_name, name_two);
    assert_eq!(entry_long.logical_name, long_name);
    assert_eq!(entry_one.original_name, name_one);
    assert_eq!(entry_two.original_name, name_two);
    assert_ascii_target(entry_one, "media", ids[0], "mov");
    assert_ascii_target(entry_two, "media", ids[1], "mov");
    assert_ascii_target(entry_long, "media", ids[2], "mov");
    assert!(entry_one.relative_path.contains("100% #1 ("));
    assert!(entry_one.relative_path.contains("u7D20u6750"));
    assert!(entry_two.relative_path.contains("u65E5u672Cu8A9E"));
    assert!(entry_long.relative_path.len() < 200, "{}", entry_long.relative_path);
    assert!(entry_long.relative_path.ends_with(".mov"));
    let filename = entry_long.relative_path.trim_start_matches("media/");
    assert!(filename.len() <= 120, "filename bytes {}", filename.len());
    let unique: std::collections::BTreeSet<_> =
        manifest.entries.iter().map(|entry| entry.relative_path.clone()).collect();
    assert_eq!(unique.len(), 3);

    let package = tempdir.path().join("package");
    write_package(&plan, &package);
    let moved = tempdir.path().join("新 根 #2 50% (中文) 🎬");
    fs::rename(&package, &moved).unwrap();
    let report = reconnect_delivery_manifest(&manifest, &moved);
    assert!(report.all_reconnected, "{report:?}");
    let moved_canonical = fs::canonicalize(&moved).unwrap();
    for (entry_id, expected_bytes) in [
        (entry_one.id.as_str(), bytes_one.as_slice()),
        (entry_two.id.as_str(), bytes_two.as_slice()),
        (entry_long.id.as_str(), bytes_long.as_slice()),
    ] {
        let result = report
            .entries
            .iter()
            .find(|entry| entry.entry_id == entry_id)
            .unwrap();
        assert_eq!(result.status, DeliveryReconnectStatus::Matched);
        let resolved = result.resolved_path.as_ref().unwrap();
        assert_eq!(*resolved, moved_canonical.join(&result.relative_path));
        assert_eq!(fs::read(resolved).unwrap(), expected_bytes);
        let uri = result.resolved_uri.as_ref().unwrap();
        assert!(uri.is_ascii(), "URI must be percent-encoded ASCII: {uri}");
        assert!(uri.contains("%23"), "{uri}");
        assert!(uri.contains("%25"), "{uri}");
        assert!(uri.contains("%20"), "{uri}");
        assert_eq!(
            decode_delivery_file_uri(uri).unwrap(),
            DecodedFileUri {
                host: None,
                path: resolved.to_string_lossy().into_owned(),
            }
        );
    }
    let json = serde_json::to_string(&manifest).unwrap();
    assert!(!json.contains(&tempdir.path().to_string_lossy().into_owned()));
    assert!(!json.contains("file://"));

    // Windows/UNC URI strings are interpreted with explicit Windows semantics
    // without touching the filesystem.
    let windows = delivery_file_uri_with_context(
        Path::new(r"C:\Users\A B\中文 #1 (x).mov"),
        DeliveryPathFlavor::Windows,
        None,
    );
    assert_eq!(
        windows,
        "file:///C:/Users/A%20B/%E4%B8%AD%E6%96%87%20%231%20%28x%29.mov"
    );
    let unc = delivery_file_uri_with_context(
        Path::new(r"\\server\share\A B\中文.mov"),
        DeliveryPathFlavor::Windows,
        None,
    );
    assert_eq!(
        decode_delivery_file_uri(&unc).unwrap(),
        DecodedFileUri {
            host: Some("server".to_string()),
            path: "/share/A B/中文.mov".to_string(),
        }
    );
}

#[tokio::test]
async fn deep_multi_component_long_path_collects_moves_and_reconnects() {
    let (tempdir, workspace, mut project) = new_fixture("深层多组件长路径测试").await;
    let mut deep_source_dir = tempdir.path().to_path_buf();
    for index in 0..6 {
        deep_source_dir.push(format!(
            "深层目录_{index:02}_abcdefghijklmnopqrstuvwxyz0123456789"
        ));
    }
    fs::create_dir_all(&deep_source_dir).expect("create deep source dirs");
    let name = "深层素材 100% #1 (终版).mov";
    let source_path = deep_source_dir.join(name);
    let bytes = b"deep-path-source-bytes";
    fs::write(&source_path, bytes).unwrap_or_else(|error| {
        panic!(
            "failed to create deep sample {}: {error}",
            source_path.display()
        )
    });
    // `OsStr::len()` and `str::len()` count encoded bytes, not UTF-16 code
    // units. The >260 assertion exercises a path longer than the legacy
    // Windows MAX_PATH character budget using byte length on the Unix test
    // host; NTFS itself limits components to 255 UTF-16 units, so the
    // <=255-byte component guard is a conservative byte-based budget.
    assert!(
        source_path.as_os_str().len() > 260,
        "deep source path must exceed 260 encoded bytes: {} bytes",
        source_path.as_os_str().len()
    );
    for component in source_path.components() {
        if let std::path::Component::Normal(part) = component {
            assert!(
                part.to_string_lossy().len() <= 255,
                "each path component must stay within the test's 255-byte component guard: {part:?}"
            );
        }
    }

    let asset_id = Uuid::from_u128(0x1001);
    let rev_id = Uuid::from_u128(0x2001);
    project.assets = vec![video_asset(
        asset_id,
        name,
        "mov",
        100,
        Some(source_path.clone()),
    )];
    let rev = revision(
        rev_id,
        vec![clip(Uuid::from_u128(0x2101), asset_id, 0, 25, 0)],
        vec![],
        vec![],
        100,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);

    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let manifest = plan.manifest.clone();
    assert_eq!(manifest.entries.len(), 1);
    assert!(manifest.unresolved_sources.is_empty());
    let entry = entry_for_asset(&manifest, asset_id);
    assert_eq!(entry.logical_name, name);
    assert_eq!(entry.original_name, name);
    assert_ascii_target(entry, "media", asset_id, "mov");
    assert!(entry.relative_path.len() < 200, "{}", entry.relative_path);
    let filename = entry.relative_path.trim_start_matches("media/");
    assert!(filename.len() <= 120, "filename bytes {}", filename.len());
    assert!(filename.ends_with(".mov"));
    assert_eq!(entry.sha256, sha256_hex(bytes));
    let json = serde_json::to_string(&manifest).unwrap();
    assert!(!json.contains(&tempdir.path().to_string_lossy().into_owned()));
    assert!(!json.contains("file://"));

    let package = tempdir.path().join("package-deep");
    write_package(&plan, &package);
    let mut moved_parent = tempdir.path().to_path_buf();
    for index in 0..5 {
        moved_parent.push(format!(
            "搬移目录_{index:02}_abcdefghijklmnopqrstuvwxyz0123456789"
        ));
    }
    fs::create_dir_all(&moved_parent).expect("create deep moved parent");
    let moved = moved_parent.join("新 根 #2 50% (中文) 🎬");
    fs::rename(&package, &moved).expect("move package into deep root");
    assert!(
        moved.as_os_str().len() > 260,
        "moved root must exceed 260 encoded bytes: {}",
        moved.as_os_str().len()
    );
    let report = reconnect_delivery_manifest(&manifest, &moved);
    assert!(report.all_reconnected, "{report:?}");
    let moved_canonical = fs::canonicalize(&moved).unwrap();
    let result = report
        .entries
        .iter()
        .find(|item| item.entry_id == entry.id)
        .unwrap();
    assert_eq!(result.status, DeliveryReconnectStatus::Matched);
    let resolved = result.resolved_path.as_ref().unwrap();
    assert_eq!(*resolved, moved_canonical.join(&entry.relative_path));
    assert!(resolved.as_os_str().len() > 260);
    assert_eq!(fs::read(resolved).unwrap(), bytes);
    let uri = result.resolved_uri.as_ref().unwrap();
    assert!(uri.is_ascii(), "URI must be percent-encoded ASCII: {uri}");
    assert!(uri.contains("%23"), "{uri}");
    assert!(uri.contains("%25"), "{uri}");
    assert!(uri.contains("%20"), "{uri}");
    assert_eq!(
        decode_delivery_file_uri(uri).unwrap(),
        DecodedFileUri {
            host: None,
            path: resolved.to_string_lossy().into_owned(),
        }
    );
}

#[tokio::test]
async fn overlong_logical_names_encode_and_truncate_without_creating_overlong_files() {
    let (tempdir, workspace, mut project) = new_fixture("超长逻辑名编码测试").await;
    let dir = tempdir.path().join("sources");
    fs::create_dir_all(&dir).unwrap();
    // 12 repeats of "很长的中文片段名称" (9 chars / 27 UTF-8 bytes) + ".mov" =
    // 324 + 4 = 328 bytes, exactly the original logical-name fixture. The file
    // on disk uses a short creatable component so this exercises product
    // encoding/truncation on every filesystem without relying on ENAMETOOLONG.
    let logical_one = format!("{}.mov", "很长的中文片段名称".repeat(12));
    let logical_two = format!("{}.mov", "日本語 🎬 很长的中文片段名称".repeat(10));
    assert_eq!(logical_one.len(), 328);
    assert!(logical_one.len() > 255);
    assert!(logical_one.len() > 120);
    assert!(logical_two.len() > 255);
    assert!(logical_two.len() > 120);
    let source_one_name = "short-source-a.mov";
    let source_two_name = "short-source-b.mov";
    let bytes_one = b"overlong-logical-one";
    let bytes_two = b"overlong-logical-two";
    let path_one = dir.join(source_one_name);
    let path_two = dir.join(source_two_name);
    fs::write(&path_one, bytes_one).unwrap();
    fs::write(&path_two, bytes_two).unwrap();
    assert!(source_one_name.len() <= 255);
    assert!(source_two_name.len() <= 255);

    let asset_one = Uuid::from_u128(0x1001);
    let asset_two = Uuid::from_u128(0x1002);
    let rev_id = Uuid::from_u128(0x2001);
    project.assets = vec![
        video_asset(asset_one, &logical_one, "mov", 100, Some(path_one)),
        video_asset(asset_two, &logical_two, "mov", 100, Some(path_two)),
    ];
    let rev = revision(
        rev_id,
        vec![
            clip(Uuid::from_u128(0x2101), asset_one, 0, 25, 0),
            clip(Uuid::from_u128(0x2102), asset_two, 0, 25, 25),
        ],
        vec![],
        vec![],
        100,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);

    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let manifest = plan.manifest.clone();
    assert_eq!(manifest.entries.len(), 2);
    assert!(manifest.unresolved_sources.is_empty());
    let entry_one = entry_for_asset(&manifest, asset_one);
    let entry_two = entry_for_asset(&manifest, asset_two);
    assert_eq!(entry_one.logical_name, logical_one);
    assert_eq!(entry_two.logical_name, logical_two);
    assert_eq!(entry_one.original_name, source_one_name);
    assert_eq!(entry_two.original_name, source_two_name);
    assert_eq!(entry_one.sha256, sha256_hex(bytes_one));
    assert_eq!(entry_two.sha256, sha256_hex(bytes_two));
    assert_ascii_target(entry_one, "media", asset_one, "mov");
    assert_ascii_target(entry_two, "media", asset_two, "mov");
    assert!(entry_one.relative_path.contains("u5F88"), "{}", entry_one.relative_path);
    assert!(entry_two.relative_path.contains("u65E5"), "{}", entry_two.relative_path);
    for entry in [entry_one, entry_two] {
        assert!(entry.relative_path.len() < 200, "{}", entry.relative_path);
        assert!(entry.relative_path.ends_with(".mov"));
        let filename = entry.relative_path.trim_start_matches("media/");
        assert!(filename.len() <= 120, "filename bytes {}", filename.len());
    }
    let unique: std::collections::BTreeSet<_> = manifest
        .entries
        .iter()
        .map(|entry| entry.relative_path.clone())
        .collect();
    assert_eq!(unique.len(), 2);
    let json = serde_json::to_string(&manifest).unwrap();
    assert!(json.contains(&logical_one));
    assert!(json.contains(&logical_two));
    assert!(!json.contains(&tempdir.path().to_string_lossy().into_owned()));
    assert!(!json.contains("file://"));

    let package = tempdir.path().join("package-logical");
    write_package(&plan, &package);
    let moved = tempdir.path().join("新 根 #3 75% (逻辑名) 🎬");
    fs::rename(&package, &moved).unwrap();
    let report = reconnect_delivery_manifest(&manifest, &moved);
    assert!(report.all_reconnected, "{report:?}");
    let moved_canonical = fs::canonicalize(&moved).unwrap();
    for (entry_id, expected_bytes) in [
        (entry_one.id.as_str(), bytes_one.as_slice()),
        (entry_two.id.as_str(), bytes_two.as_slice()),
    ] {
        let result = report
            .entries
            .iter()
            .find(|entry| entry.entry_id == entry_id)
            .unwrap();
        assert_eq!(result.status, DeliveryReconnectStatus::Matched);
        let resolved = result.resolved_path.as_ref().unwrap();
        assert_eq!(*resolved, moved_canonical.join(&result.relative_path));
        assert_eq!(fs::read(resolved).unwrap(), expected_bytes);
        let uri = result.resolved_uri.as_ref().unwrap();
        assert!(uri.is_ascii(), "URI must be percent-encoded ASCII: {uri}");
        assert!(uri.contains("%23"), "{uri}");
        assert!(uri.contains("%25"), "{uri}");
        assert!(uri.contains("%20"), "{uri}");
        assert_eq!(
            decode_delivery_file_uri(uri).unwrap(),
            DecodedFileUri {
                host: None,
                path: resolved.to_string_lossy().into_owned(),
            }
        );
    }
}

// Runs the original 328-UTF-8-byte single-component scenario on filesystems
// that accept it. NTFS limits a component to 255 UTF-16 code units, so this
// ~112-UTF-16-unit Chinese name may be creatable on Windows; Linux ext4 and
// macOS APFS cap components at 255 UTF-8 bytes and reject it.
#[tokio::test]
async fn overlong_single_component_original_scenario_runs_when_filesystem_supports_it() {
    let (tempdir, workspace, mut project) = new_fixture("超长单组件能力测试").await;
    let dir = tempdir.path().join("sources");
    fs::create_dir_all(&dir).unwrap();
    let long_name = format!("{}.mov", "很长的中文片段名称".repeat(12));
    assert_eq!(long_name.len(), 328);
    let source_path = dir.join(&long_name);
    let bytes = b"original-overlong-component";
    if let Err(error) = fs::write(&source_path, bytes) {
        let overlong_rejected = error.kind() == std::io::ErrorKind::InvalidFilename
            || matches!(
                error.raw_os_error(),
                Some(36) | Some(63) | Some(206)
            );
        assert!(
            overlong_rejected,
            "unexpected error creating a 328-byte component under {}: {error:?}",
            dir.display()
        );
        // libtest captures stderr unless --nocapture is passed; this branch is
        // counted as passed on Linux but only verifies the overlong rejection,
        // not product collection logic.
        eprintln!(
            "CAPABILITY A03: filesystem rejected the 328-byte single component ({error}); \
             this capability-only scenario cannot create the source here, while the \
             >120-byte creatable-component test and the overlong logical-name encoding \
             test always run"
        );
        return;
    }

    let asset_id = Uuid::from_u128(0x1001);
    let rev_id = Uuid::from_u128(0x2001);
    project.assets = vec![video_asset(
        asset_id,
        &long_name,
        "mov",
        100,
        Some(source_path),
    )];
    let rev = revision(
        rev_id,
        vec![clip(Uuid::from_u128(0x2101), asset_id, 0, 25, 0)],
        vec![],
        vec![],
        100,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);

    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let manifest = plan.manifest.clone();
    assert_eq!(manifest.entries.len(), 1);
    assert!(manifest.unresolved_sources.is_empty());
    let entry = entry_for_asset(&manifest, asset_id);
    assert_eq!(entry.logical_name, long_name);
    assert_eq!(entry.original_name, long_name);
    assert_ascii_target(entry, "media", asset_id, "mov");
    assert!(entry.relative_path.len() < 200, "{}", entry.relative_path);
    assert!(entry.relative_path.ends_with(".mov"));
    let filename = entry.relative_path.trim_start_matches("media/");
    assert!(filename.len() <= 120, "filename bytes {}", filename.len());
    assert_eq!(entry.sha256, sha256_hex(bytes));
    let json = serde_json::to_string(&manifest).unwrap();
    assert!(!json.contains(&tempdir.path().to_string_lossy().into_owned()));
    assert!(!json.contains("file://"));

    let package = tempdir.path().join("package-overlong");
    write_package(&plan, &package);
    let moved = tempdir.path().join("新 根 #4 50% (超长组件) 🎬");
    fs::rename(&package, &moved).unwrap();
    let report = reconnect_delivery_manifest(&manifest, &moved);
    assert!(report.all_reconnected, "{report:?}");
    let moved_canonical = fs::canonicalize(&moved).unwrap();
    let result = report
        .entries
        .iter()
        .find(|item| item.entry_id == entry.id)
        .unwrap();
    assert_eq!(result.status, DeliveryReconnectStatus::Matched);
    let resolved = result.resolved_path.as_ref().unwrap();
    assert_eq!(*resolved, moved_canonical.join(&entry.relative_path));
    assert_eq!(fs::read(resolved).unwrap(), bytes);
    let uri = result.resolved_uri.as_ref().unwrap();
    assert!(uri.is_ascii(), "URI must be percent-encoded ASCII: {uri}");
    assert!(uri.contains("%23"), "{uri}");
    assert!(uri.contains("%25"), "{uri}");
    assert!(uri.contains("%20"), "{uri}");
    assert_eq!(
        decode_delivery_file_uri(uri).unwrap(),
        DecodedFileUri {
            host: None,
            path: resolved.to_string_lossy().into_owned(),
        }
    );
}

#[tokio::test]
async fn reconnect_rejects_unsafe_paths_duplicates_and_invalid_entries() {
    let (tempdir, workspace, mut project) = new_fixture("越界与重复条目测试").await;
    let asset_id = Uuid::from_u128(0x1001);
    let rev_id = Uuid::from_u128(0x2001);
    let bytes = b"safe package bytes";
    fs::create_dir_all(workspace.dir.join("media")).unwrap();
    fs::write(workspace.dir.join("media").join(format!("{asset_id}.mov")), bytes).unwrap();
    project.assets = vec![video_asset(asset_id, "A.mov", "mov", 100, None)];
    let rev = revision(
        rev_id,
        vec![clip(Uuid::from_u128(0x2101), asset_id, 0, 25, 0)],
        vec![],
        vec![],
        100,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);
    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let manifest = plan.manifest.clone();
    assert_eq!(manifest.entries.len(), 1);
    let entry = manifest.entries[0].clone();
    let package = tempdir.path().join("package");
    write_package(&plan, &package);
    assert!(reconnect_delivery_manifest(&manifest, &package).all_reconnected);

    // Same bytes outside the package root; if traversal were allowed it would
    // hash-match, so every rejection is proven by status/resolution fields.
    let outside = tempdir.path().join("outside-secret.mov");
    fs::write(&outside, bytes).unwrap();
    let outside_str = outside.to_string_lossy().into_owned();
    let bad_paths = [
        String::new(),
        "../outside-secret.mov".to_string(),
        "media/../../outside-secret.mov".to_string(),
        outside_str.clone(),
        "/etc/hosts".to_string(),
        "C:/Windows/System32/x.mov".to_string(),
        "\\\\server\\share\\A.mov".to_string(),
        "media\\A.mov".to_string(),
        "./media/A.mov".to_string(),
        "media/./A.mov".to_string(),
        "media//A.mov".to_string(),
        "media/a\0b.mov".to_string(),
        "media/A\n.mov".to_string(),
        "media/A\t.mov".to_string(),
        "media/A\r.mov".to_string(),
        "media/\u{1}.mov".to_string(),
        "media/\u{1b}.mov".to_string(),
        "media/\u{7f}.mov".to_string(),
        "media/CON.mov".to_string(),
        "media/NUL.mov".to_string(),
        "media/AUX.txt".to_string(),
        "media/COM1.mov".to_string(),
        "media/LPT9.mov".to_string(),
        "media/con.MOV".to_string(),
        "media/CONIN$".to_string(),
        "media/CONOUT$.txt".to_string(),
        "media/trailing.".to_string(),
        "media/trailing ".to_string(),
    ];
    for bad in bad_paths {
        let mut unsafe_manifest = manifest.clone();
        unsafe_manifest.entries[0].relative_path = bad.clone();
        let report = reconnect_delivery_manifest(&unsafe_manifest, &package);
        assert!(!report.all_reconnected, "bad path must fail: {bad:?}");
        assert_eq!(report.entries.len(), 1);
        assert_eq!(
            report.entries[0].status,
            DeliveryReconnectStatus::InvalidRelativePath,
            "bad path: {bad:?}"
        );
        assert!(report.entries[0].resolved_path.is_none());
        assert!(report.entries[0].resolved_uri.is_none());
        assert!(report.entries[0].issue.as_deref().is_some_and(|issue| issue.contains("拒绝")));
        assert!(!report.entries[0].recovery_steps.is_empty());
        assert_eq!(report.unsupported.len(), 1);
        assert_eq!(report.unsupported[0].status, DeliveryReconnectStatus::InvalidRelativePath);
        assert!(report.manual_reconnect.is_empty());
        assert_eq!(report.automatic_reconnect.len(), 0);
        assert!(report.unresolved.contains(&entry.id));
        assert!(report.root_error.is_none());
    }

    // A control character in an unsafe path or logical name must not inject
    // lines into the text report; JSON is escaped by serde.
    let mut injected = manifest.clone();
    injected.entries[0].relative_path = "media/A\nFAKE: 已发布.mov".into();
    let report = reconnect_delivery_manifest(&injected, &package);
    assert!(!report.all_reconnected);
    assert_eq!(report.entries[0].status, DeliveryReconnectStatus::InvalidRelativePath);
    let text = report.to_text();
    assert!(!text.contains("\nFAKE"), "{text}");
    assert!(text.contains("\\nFAKE"), "{text}");
    let parsed: DeliveryReconnectReport =
        serde_json::from_str(&report.to_json_pretty()).unwrap();
    assert_eq!(parsed, report);

    // Logical names reach manual-reconnect steps; a newline there is escaped
    // too and cannot forge a report line.
    let mut injected_logical = manifest.clone();
    injected_logical.entries[0].logical_name = "A\nFORGED".into();
    injected_logical.entries[0].relative_path = "media/missing-for-injection.mov".into();
    let report = reconnect_delivery_manifest(&injected_logical, &package);
    assert!(!report.all_reconnected);
    assert_eq!(report.entries[0].status, DeliveryReconnectStatus::Missing);
    let text = report.to_text();
    assert!(!text.contains("\nFORGED"), "{text}");
    assert!(text.contains("\\nFORGED"), "{text}");

    // Unsupported manifest schema is never treated as success.
    let mut wrong_schema = manifest.clone();
    wrong_schema.schema_version = 99;
    let report = reconnect_delivery_manifest(&wrong_schema, &package);
    assert!(!report.all_reconnected);
    assert!(report.root_error.is_none());
    assert!(report.manifest_errors.iter().any(|error| error.contains("交付清单版本")));
    assert_eq!(report.entries[0].status, DeliveryReconnectStatus::InvalidEntry);
    assert!(report.entries[0].resolved_path.is_none());
    assert_eq!(report.unsupported.len(), 1);

    // Invalid checksum shape is rejected before reading files.
    let mut bad_hash = manifest.clone();
    bad_hash.entries[0].sha256 = "xyz".into();
    let report = reconnect_delivery_manifest(&bad_hash, &package);
    assert!(!report.all_reconnected);
    assert_eq!(report.entries[0].status, DeliveryReconnectStatus::InvalidEntry);
    assert_eq!(report.unsupported.len(), 1);

    // Duplicate id/path entries are structured errors, never partial success.
    let mut duplicate = manifest.clone();
    let mut second = entry.clone();
    second.id = "video-other".into();
    duplicate.entries.push(second);
    let report = reconnect_delivery_manifest(&duplicate, &package);
    assert!(!report.all_reconnected);
    assert!(report.manifest_errors.iter().any(|error| error.contains("重复相对路径")));
    assert_eq!(report.entries.len(), 2);
    assert!(report.entries.iter().all(|entry| entry.status == DeliveryReconnectStatus::DuplicateEntry));
    assert_eq!(report.unsupported.len(), 2);
    assert!(report.automatic_reconnect.is_empty());
    assert!(report.manual_reconnect.is_empty());
    assert_eq!(report.unresolved.len(), 2);
    assert!(report.entries.iter().all(|entry| entry.resolved_path.is_none()));

    // Duplicate entry id is rejected even when relative paths differ.
    let mut duplicate_id = manifest.clone();
    let mut second = entry.clone();
    second.relative_path = "media/A-copy.mov".into();
    duplicate_id.entries.push(second);
    let report = reconnect_delivery_manifest(&duplicate_id, &package);
    assert!(!report.all_reconnected);
    assert!(report.manifest_errors.iter().any(|error| error.contains("重复条目 ID")));
    assert_eq!(report.entries.len(), 2);
    assert!(report.entries.iter().all(|entry| entry.status == DeliveryReconnectStatus::DuplicateEntry));
    assert_eq!(report.unsupported.len(), 2);
    assert!(report.entries.iter().all(|entry| entry.resolved_path.is_none()));
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_escape_rejected_even_when_target_content_matches_inside_link_allowed() {
    use std::os::unix::fs::symlink;

    let (tempdir, workspace, mut project) = new_fixture("符号链接逃逸测试").await;
    let asset_id = Uuid::from_u128(0x1001);
    let rev_id = Uuid::from_u128(0x2001);
    let bytes = b"matching-bytes";
    fs::create_dir_all(workspace.dir.join("media")).unwrap();
    fs::write(workspace.dir.join("media").join(format!("{asset_id}.mov")), bytes).unwrap();
    project.assets = vec![video_asset(asset_id, "A.mov", "mov", 100, None)];
    let rev = revision(
        rev_id,
        vec![clip(Uuid::from_u128(0x2101), asset_id, 0, 25, 0)],
        vec![],
        vec![],
        100,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);
    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let manifest = plan.manifest.clone();
    let entry = manifest.entries[0].clone();
    assert_ascii_target(&entry, "media", asset_id, "mov");
    assert!(entry.relative_path.starts_with("media/A-"));

    let outside_dir = tempdir.path().join("outside");
    fs::create_dir_all(&outside_dir).unwrap();
    let outside_file = outside_dir.join("A.mov");
    fs::write(&outside_file, bytes).unwrap();

    // Final file is a symlink to an outside file with identical bytes.
    let package1 = tempdir.path().join("package-link-file");
    write_package(&plan, &package1);
    let target1 = package1.join(&entry.relative_path);
    fs::remove_file(&target1).unwrap();
    symlink(&outside_file, &target1).unwrap();
    let report = reconnect_delivery_manifest(&manifest, &package1);
    assert!(!report.all_reconnected);
    assert_eq!(report.entries[0].status, DeliveryReconnectStatus::SymlinkEscape);
    assert!(report.entries[0].resolved_path.is_none());
    assert!(report.entries[0].resolved_uri.is_none());
    assert_eq!(report.unsupported.len(), 1);
    assert!(report.unsupported[0].steps.iter().any(|step| step.contains("符号链接")));
    assert!(report.manual_reconnect.is_empty());

    // Intermediate directory is a symlink to an outside directory whose file
    // also matches the checksum.
    let package2 = tempdir.path().join("package-link-dir");
    write_package(&plan, &package2);
    fs::remove_dir_all(package2.join("media")).unwrap();
    symlink(&outside_dir, package2.join("media")).unwrap();
    let report = reconnect_delivery_manifest(&manifest, &package2);
    assert!(!report.all_reconnected);
    assert_eq!(report.entries[0].status, DeliveryReconnectStatus::SymlinkEscape);
    assert!(report.entries[0].resolved_path.is_none());
    assert_eq!(report.unsupported.len(), 1);

    // Intermediate directory symlink escaping even when the final file is
    // missing must still be rejected as an escape (not merely Missing).
    let empty_outside = tempdir.path().join("empty-outside");
    fs::create_dir_all(&empty_outside).unwrap();
    let package3 = tempdir.path().join("package-link-empty");
    write_package(&plan, &package3);
    fs::remove_dir_all(package3.join("media")).unwrap();
    symlink(&empty_outside, package3.join("media")).unwrap();
    let report = reconnect_delivery_manifest(&manifest, &package3);
    assert!(!report.all_reconnected);
    assert_eq!(report.entries[0].status, DeliveryReconnectStatus::SymlinkEscape);
    assert_eq!(report.unsupported.len(), 1);

    // A symlink that stays inside the new root is allowed and verified.
    let package4 = tempdir.path().join("package-link-inside");
    write_package(&plan, &package4);
    fs::create_dir_all(package4.join("media")).unwrap();
    fs::write(package4.join("media/real.mov"), bytes).unwrap();
    fs::remove_file(package4.join(&entry.relative_path)).unwrap();
    symlink("real.mov", package4.join(&entry.relative_path)).unwrap();
    let report = reconnect_delivery_manifest(&manifest, &package4);
    assert!(report.all_reconnected, "{report:?}");
    assert_eq!(report.entries[0].status, DeliveryReconnectStatus::Matched);
    assert_eq!(
        report.entries[0].resolved_path.as_ref().unwrap(),
        &fs::canonicalize(&package4).unwrap().join(&entry.relative_path)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn hardlink_and_symlink_aliases_dedupe_but_distinct_same_content_and_cross_kind_stay_separate() {
    use std::os::unix::fs::symlink;

    let (tempdir, workspace, mut project) = new_fixture("硬链接别名与跨类别测试").await;
    let source_dir = tempdir.path().join("source");
    let other_dir = tempdir.path().join("other");
    fs::create_dir_all(&source_dir).unwrap();
    fs::create_dir_all(&other_dir).unwrap();
    let original = source_dir.join("original.mov");
    let hardlink = source_dir.join("hardlink.mov");
    let symlink_path = source_dir.join("symlink.mov");
    let distinct = other_dir.join("A.mov");
    let bytes = b"SHARED-PHYSICAL-FILE-001";
    fs::write(&original, bytes).unwrap();
    fs::hard_link(&original, &hardlink).unwrap();
    symlink(&original, &symlink_path).unwrap();
    fs::write(&distinct, bytes).unwrap();

    let image_path = workspace.dir.join("artwork").join(format!("{}.jpg", Uuid::from_u128(0x3005)));
    let sound_id = Uuid::from_u128(0x3006);
    let sound_path = workspace.sound_path(sound_id);
    fs::create_dir_all(workspace.dir.join("artwork")).unwrap();
    fs::create_dir_all(workspace.dir.join("sounds")).unwrap();
    fs::hard_link(&original, &image_path).unwrap();
    fs::hard_link(&original, &sound_path).unwrap();

    let alias_orig = Uuid::from_u128(0x3001);
    let alias_hard = Uuid::from_u128(0x3002);
    let alias_sym = Uuid::from_u128(0x3003);
    let distinct_id = Uuid::from_u128(0x3004);
    let image_id = Uuid::from_u128(0x3005);

    let clip_ids = [
        Uuid::from_u128(0x3101),
        Uuid::from_u128(0x3102),
        Uuid::from_u128(0x3103),
        Uuid::from_u128(0x3104),
    ];
    let overlay_id = Uuid::from_u128(0x3201);
    let rev_id = Uuid::from_u128(0x2001);

    project.assets = vec![
        video_asset(alias_orig, "Alias.mov", "mov", 100, Some(original)),
        video_asset(alias_hard, "Alias.mov", "mov", 100, Some(hardlink)),
        video_asset(alias_sym, "Alias.mov", "mov", 100, Some(symlink_path)),
        video_asset(distinct_id, "Alias.mov", "mov", 100, Some(distinct)),
    ];
    project.artwork = vec![artwork(image_id, "SharedArt.png")];
    project.sounds = vec![sound(sound_id, "SharedSound.wav", 5_000)];
    let rev = revision(
        rev_id,
        vec![
            clip(clip_ids[0], alias_orig, 0, 25, 0),
            clip(clip_ids[1], alias_hard, 0, 25, 25),
            clip(clip_ids[2], alias_sym, 0, 25, 50),
            clip(clip_ids[3], distinct_id, 0, 25, 75),
        ],
        vec![overlay(
            overlay_id,
            OverlaySource::Image { id: image_id },
            0,
            25,
        )],
        vec![Cue::from_parts(sound_id, "music", 0, 0, 0, 1_000, -12.0, 0, 0).unwrap()],
        200,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);

    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let manifest = plan.manifest.clone();
    assert_eq!(manifest.entries.len(), 4, "{manifest:?}");
    let video_entries: Vec<_> = manifest
        .entries
        .iter()
        .filter(|entry| entry.kind == cutline::export::SnapshotMaterialKind::Video)
        .collect();
    assert_eq!(video_entries.len(), 2);
    let merged = entry_for_asset(&manifest, alias_orig);
    assert!(video_entries.iter().any(|entry| entry.id == merged.id));
    assert_ascii_target(merged, "media", alias_orig, "mov");
    assert_eq!(merged.relative_path, format!("media/Alias-{}.mov", alias_orig.simple()));
    assert_eq!(
        merged.material_ids,
        vec![alias_orig, alias_hard, alias_sym],
        "hardlink and symlink aliases of one physical file merge within the category"
    );
    assert_eq!(merged.reference_count, 3);
    assert_eq!(
        merged.referrers.iter().map(|r| r.object_id.clone()).collect::<Vec<_>>(),
        clip_ids[..3].iter().map(ToString::to_string).collect::<Vec<_>>()
    );
    let separate = entry_for_asset(&manifest, distinct_id);
    assert_eq!(separate.material_ids, vec![distinct_id]);
    assert_eq!(separate.reference_count, 1);
    assert_ne!(separate.relative_path, merged.relative_path);
    assert_ascii_target(separate, "media", distinct_id, "mov");
    assert_eq!(separate.relative_path, format!("media/Alias-{}.mov", distinct_id.simple()));
    assert_eq!(
        separate.sha256, merged.sha256,
        "identical bytes at a different physical source must still be a separate entry"
    );
    assert_ne!(separate.id, merged.id);

    let image_entry = entry_for_asset(&manifest, image_id);
    assert_eq!(image_entry.kind, cutline::export::SnapshotMaterialKind::Image);
    assert_ascii_target(image_entry, "artwork", image_id, "png");
    assert_eq!(image_entry.relative_path, format!("artwork/SharedArt-{}.png", image_id.simple()));
    assert_eq!(image_entry.material_ids, vec![image_id]);
    assert_eq!(image_entry.reference_count, 1);
    assert_eq!(image_entry.referrers[0].kind, DeliveryReferrerKind::ImageOverlay);
    assert_eq!(image_entry.sha256, sha256_hex(bytes));

    let audio_entry = entry_for_asset(&manifest, sound_id);
    assert_eq!(audio_entry.kind, cutline::export::SnapshotMaterialKind::Audio);
    assert_ascii_target(audio_entry, "sounds", sound_id, "wav");
    assert_eq!(audio_entry.relative_path, format!("sounds/SharedSound-{}.wav", sound_id.simple()));
    assert_eq!(audio_entry.material_ids, vec![sound_id]);
    assert_eq!(audio_entry.reference_count, 1);
    assert_eq!(audio_entry.referrers[0].kind, DeliveryReferrerKind::AudioCue);
    assert_eq!(audio_entry.sha256, sha256_hex(bytes));
    assert_ne!(image_entry.id, merged.id);
    assert_ne!(audio_entry.id, merged.id);
    assert_ne!(image_entry.relative_path, audio_entry.relative_path);

    let package = tempdir.path().join("package-aliases");
    write_package(&plan, &package);
    let report = reconnect_delivery_manifest(&manifest, &package);
    assert!(report.all_reconnected, "{report:?}");
    assert_eq!(report.automatic_reconnect.len(), 4);
    assert_eq!(
        fs::read(package.join(&merged.relative_path)).unwrap(),
        bytes
    );
    assert_eq!(
        fs::read(package.join(&separate.relative_path)).unwrap(),
        bytes
    );
}

#[tokio::test]
async fn missing_source_at_collection_is_reported_and_blocks_success() {
    let (tempdir, workspace, mut project) = new_fixture("收集阶段源缺失测试").await;
    let asset_a = Uuid::from_u128(0x1001);
    let asset_b = Uuid::from_u128(0x1002);
    let rev_id = Uuid::from_u128(0x2001);
    let clip_a = Uuid::from_u128(0x2101);
    let clip_b = Uuid::from_u128(0x2102);
    fs::create_dir_all(workspace.dir.join("media")).unwrap();
    fs::write(workspace.dir.join("media").join(format!("{asset_a}.mov")), b"A").unwrap();
    // asset_b normalized file intentionally missing.
    project.assets = vec![
        video_asset(asset_a, "A.mov", "mov", 100, None),
        video_asset(asset_b, "B.mov", "mov", 100, None),
    ];
    let rev = revision(
        rev_id,
        vec![
            clip(clip_a, asset_a, 0, 25, 0),
            clip(clip_b, asset_b, 0, 25, 25),
        ],
        vec![],
        vec![],
        100,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);

    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let manifest = plan.manifest.clone();
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(manifest.entries[0].material_ids, vec![asset_a]);
    assert_eq!(manifest.unresolved_sources.len(), 1);
    let unresolved = &manifest.unresolved_sources[0];
    assert_eq!(unresolved.material_id, asset_b);
    assert_eq!(unresolved.kind, cutline::export::SnapshotMaterialKind::Video);
    assert_eq!(unresolved.logical_name, "B.mov");
    assert_eq!(unresolved.reference_count, 1);
    assert_eq!(unresolved.referrers[0].kind, DeliveryReferrerKind::Clip);
    assert_eq!(unresolved.referrers[0].object_id, clip_b.to_string());
    assert!(!unresolved.recovery_steps.is_empty());
    assert!(manifest.entries.iter().all(|entry| entry.material_ids != vec![asset_b]));

    let json = serde_json::to_string_pretty(&manifest).unwrap();
    let parsed: DeliveryManifest = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, manifest);
    assert!(!json.contains(&tempdir.path().to_string_lossy().into_owned()));
    assert!(!json.contains(&workspace.dir.to_string_lossy().into_owned()));
    assert!(!json.contains("file://"));

    let package = tempdir.path().join("package-missing");
    write_package(&plan, &package);
    let report = reconnect_delivery_manifest(&manifest, &package);
    assert!(!report.all_reconnected, "collection unresolved must not be success");
    assert_eq!(report.automatic_reconnect, vec![manifest.entries[0].id.clone()]);
    assert!(report.manual_reconnect.is_empty());
    assert!(report.unsupported.is_empty());
    assert_eq!(report.unresolved_sources.len(), 1);
    assert!(report.unresolved.contains(&unresolved.id));
    let text = report.to_text();
    assert!(text.contains("收集阶段未解决素材"), "{text}");
    assert!(text.contains("存在未重连引用"), "{text}");
    assert!(text.contains("B.mov"), "{text}");
}

#[tokio::test]
async fn unicode_nfc_nfd_collection_uses_distinct_ascii_targets_without_overwrite() {
    let (tempdir, workspace, mut project) = new_fixture("NFC NFD 目标名测试").await;
    let dir_nfc = tempdir.path().join("nfc");
    let dir_nfd = tempdir.path().join("nfd");
    fs::create_dir_all(&dir_nfc).unwrap();
    fs::create_dir_all(&dir_nfd).unwrap();
    let name_nfc = "caf\u{00E9}.mov";
    let name_nfd = "cafe\u{0301}.mov";
    assert_ne!(name_nfc, name_nfd);
    let bytes_nfc = b"NFC-CONTENT-1111";
    let bytes_nfd = b"NFD-CONTENT-2222";
    let path_nfc = dir_nfc.join(name_nfc);
    let path_nfd = dir_nfd.join(name_nfd);
    fs::write(&path_nfc, bytes_nfc).unwrap();
    fs::write(&path_nfd, bytes_nfd).unwrap();

    let asset_nfc = Uuid::from_u128(0x1001);
    let asset_nfd = Uuid::from_u128(0x1002);
    let rev_id = Uuid::from_u128(0x2001);
    project.assets = vec![
        video_asset(asset_nfc, name_nfc, "mov", 100, Some(path_nfc)),
        video_asset(asset_nfd, name_nfd, "mov", 100, Some(path_nfd)),
    ];
    let rev = revision(
        rev_id,
        vec![
            clip(Uuid::from_u128(0x2101), asset_nfc, 0, 25, 0),
            clip(Uuid::from_u128(0x2102), asset_nfd, 0, 25, 25),
        ],
        vec![],
        vec![],
        100,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);

    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let manifest = plan.manifest.clone();
    assert_eq!(manifest.entries.len(), 2);
    let entry_nfc = entry_for_asset(&manifest, asset_nfc);
    let entry_nfd = entry_for_asset(&manifest, asset_nfd);
    assert_eq!(entry_nfc.logical_name, name_nfc);
    assert_eq!(entry_nfd.logical_name, name_nfd);
    assert_eq!(entry_nfc.original_name, name_nfc);
    assert_eq!(entry_nfd.original_name, name_nfd);
    assert_ne!(entry_nfc.relative_path, entry_nfd.relative_path);
    assert_ascii_target(entry_nfc, "media", asset_nfc, "mov");
    assert_ascii_target(entry_nfd, "media", asset_nfd, "mov");
    assert!(entry_nfc.relative_path.contains("cafu00E9"));
    assert!(entry_nfd.relative_path.contains("cafeu0301"));
    assert_eq!(entry_nfc.sha256, sha256_hex(bytes_nfc));
    assert_eq!(entry_nfd.sha256, sha256_hex(bytes_nfd));
    let json = serde_json::to_string(&manifest).unwrap();
    assert!(json.contains(name_nfc));
    assert!(json.contains(name_nfd));
    assert!(!json.contains(&tempdir.path().to_string_lossy().into_owned()));

    let package = tempdir.path().join("package-nfc-nfd");
    write_package(&plan, &package);
    assert_eq!(fs::read(package.join(&entry_nfc.relative_path)).unwrap(), bytes_nfc);
    assert_eq!(fs::read(package.join(&entry_nfd.relative_path)).unwrap(), bytes_nfd);
    let moved = tempdir.path().join("搬移 NFC 空格 #9 100%");
    fs::rename(&package, &moved).unwrap();
    let report = reconnect_delivery_manifest(&manifest, &moved);
    assert!(report.all_reconnected, "{report:?}");
    let moved_canonical = fs::canonicalize(&moved).unwrap();
    for (entry, bytes) in [(entry_nfc, bytes_nfc.as_slice()), (entry_nfd, bytes_nfd.as_slice())] {
        let result = report
            .entries
            .iter()
            .find(|result| result.entry_id == entry.id)
            .unwrap();
        assert_eq!(result.status, DeliveryReconnectStatus::Matched);
        let resolved = result.resolved_path.as_ref().unwrap();
        assert_eq!(*resolved, moved_canonical.join(&entry.relative_path));
        assert_eq!(fs::read(resolved).unwrap(), bytes);
    }
}

#[tokio::test]
async fn dangling_project_references_are_reported_and_block_reconnect() {
    let (tempdir, workspace, mut project) = new_fixture("悬空引用测试").await;
    let asset_a = Uuid::from_u128(0x1001);
    let music_id = Uuid::from_u128(0x1002);
    let art_id = Uuid::from_u128(0x1003);
    let unused_asset = Uuid::from_u128(0x1004);
    let missing_asset_a = Uuid::from_u128(0x2001);
    let missing_asset_b = Uuid::from_u128(0x2002);
    let missing_art = Uuid::from_u128(0x2003);
    let missing_sound = Uuid::from_u128(0x2004);
    let rev_id = Uuid::from_u128(0x2010);

    fs::create_dir_all(workspace.dir.join("media")).unwrap();
    fs::create_dir_all(workspace.dir.join("sounds")).unwrap();
    fs::create_dir_all(workspace.dir.join("artwork")).unwrap();
    fs::write(workspace.dir.join("media").join(format!("{asset_a}.mov")), b"valid-video").unwrap();
    fs::write(workspace.sound_path(music_id), b"valid-music").unwrap();
    fs::write(
        workspace.dir.join("artwork").join(format!("{art_id}.jpg")),
        b"valid-art",
    )
    .unwrap();
    // unused_asset has no file and is not referenced by the revision: it must
    // not turn into a blocking unresolved source.
    project.assets = vec![
        video_asset(asset_a, "A.mov", "mov", 100, None),
        video_asset(unused_asset, "unused.mov", "mov", 100, None),
    ];
    project.artwork = vec![artwork(art_id, "封面.png")];
    project.sounds = vec![sound(music_id, "M.wav", 5_000)];
    let valid_clip = Uuid::from_u128(0x2101);
    let dangling_clip = Uuid::from_u128(0x2102);
    let dangling_asset_overlay = Uuid::from_u128(0x2201);
    let dangling_asset_overlay_2 = Uuid::from_u128(0x2202);
    let dangling_image_overlay = Uuid::from_u128(0x2203);
    let valid_image_overlay = Uuid::from_u128(0x2204);
    let rev = revision(
        rev_id,
        vec![
            clip(valid_clip, asset_a, 0, 25, 0),
            clip(dangling_clip, missing_asset_a, 0, 25, 25),
        ],
        vec![
            overlay(
                dangling_asset_overlay,
                OverlaySource::Asset { id: missing_asset_a, in_frame: 0 },
                0,
                25,
            ),
            overlay(
                dangling_asset_overlay_2,
                OverlaySource::Asset { id: missing_asset_b, in_frame: 0 },
                25,
                50,
            ),
            overlay(
                dangling_image_overlay,
                OverlaySource::Image { id: missing_art },
                50,
                75,
            ),
            overlay(valid_image_overlay, OverlaySource::Image { id: art_id }, 75, 100),
        ],
        vec![
            Cue::from_parts(music_id, "music", 0, 0, 0, 1_000, -12.0, 0, 0).unwrap(),
            Cue::from_parts(missing_sound, "effect", 0, 0, 0, 500, -6.0, 0, 0).unwrap(),
        ],
        200,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);

    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let manifest = plan.manifest.clone();
    assert_eq!(manifest.entries.len(), 3, "danglers must not drop valid entries");
    assert_eq!(manifest.unresolved_sources.len(), 4, "{:#?}", manifest.unresolved_sources);
    assert!(
        manifest
            .unresolved_sources
            .iter()
            .all(|source| source.reason == DeliveryUnresolvedReason::DanglingReference)
    );
    assert!(manifest.unresolved_sources.iter().all(|source| !source.recovery_steps.is_empty()));
    assert!(
        manifest
            .unresolved_sources
            .iter()
            .all(|source| source.material_id != unused_asset && source.material_id != asset_a),
        "unused or valid materials must not be reported as dangling"
    );

    let dangling_a = manifest
        .unresolved_sources
        .iter()
        .find(|source| source.material_id == missing_asset_a)
        .unwrap();
    assert_eq!(dangling_a.kind, cutline::export::SnapshotMaterialKind::Video);
    assert_eq!(dangling_a.reference_count, 2);
    assert_eq!(
        dangling_a.referrers.iter().map(|r| r.kind).collect::<Vec<_>>(),
        vec![DeliveryReferrerKind::Clip, DeliveryReferrerKind::AssetOverlay]
    );
    assert!(dangling_a.message.contains(&missing_asset_a.to_string()));
    let dangling_b = manifest
        .unresolved_sources
        .iter()
        .find(|source| source.material_id == missing_asset_b)
        .unwrap();
    assert_eq!(dangling_b.referrers[0].kind, DeliveryReferrerKind::AssetOverlay);
    let dangling_image = manifest
        .unresolved_sources
        .iter()
        .find(|source| source.material_id == missing_art)
        .unwrap();
    assert_eq!(dangling_image.kind, cutline::export::SnapshotMaterialKind::Image);
    assert_eq!(dangling_image.referrers[0].kind, DeliveryReferrerKind::ImageOverlay);
    let dangling_audio = manifest
        .unresolved_sources
        .iter()
        .find(|source| source.material_id == missing_sound)
        .unwrap();
    assert_eq!(dangling_audio.kind, cutline::export::SnapshotMaterialKind::Audio);
    assert_eq!(dangling_audio.referrers[0].kind, DeliveryReferrerKind::AudioCue);

    let json = serde_json::to_string_pretty(&manifest).unwrap();
    let parsed: DeliveryManifest = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, manifest);
    assert!(!json.contains(&tempdir.path().to_string_lossy().into_owned()));

    let package = tempdir.path().join("package-dangling");
    write_package(&plan, &package);
    let report = reconnect_delivery_manifest(&manifest, &package);
    assert!(!report.all_reconnected);
    assert!(report.root_error.is_none());
    assert_eq!(report.automatic_reconnect.len(), 3);
    assert!(report.manual_reconnect.is_empty());
    assert!(report.unsupported.is_empty());
    assert_eq!(report.unresolved_sources.len(), 4);
    for source in &manifest.unresolved_sources {
        assert!(report.unresolved.contains(&source.id), "missing {}", source.id);
    }
    let text = report.to_text();
    assert!(text.contains("收集阶段未解决素材: 4"), "{text}");
    assert!(text.contains("存在未重连引用"), "{text}");
    assert!(text.contains("悬空引用"), "{text}");

    // A revision consisting only of a dangling reference yields an empty
    // entry list but must still fail reconnect (empty package is not success).
    let only_dangling_asset = Uuid::from_u128(0x2099);
    let rev2_id = Uuid::from_u128(0x2011);
    let rev2 = revision(
        rev2_id,
        vec![clip(Uuid::from_u128(0x2199), only_dangling_asset, 0, 25, 0)],
        vec![],
        vec![],
        100,
    );
    let plan2 = collect_delivery_plan(&workspace, &project, &rev2);
    assert!(plan2.manifest.entries.is_empty());
    assert_eq!(plan2.manifest.unresolved_sources.len(), 1);
    assert_eq!(plan2.manifest.unresolved_sources[0].material_id, only_dangling_asset);
    assert_eq!(
        plan2.manifest.unresolved_sources[0].reason,
        DeliveryUnresolvedReason::DanglingReference
    );
    let empty_package = tempdir.path().join("empty-package");
    fs::create_dir_all(&empty_package).unwrap();
    let report2 = reconnect_delivery_manifest(&plan2.manifest, &empty_package);
    assert!(!report2.all_reconnected);
    assert!(report2.entries.is_empty());
    assert!(report2.automatic_reconnect.is_empty());
    assert_eq!(report2.unresolved_sources.len(), 1);
    assert!(report2.unresolved.contains(&plan2.manifest.unresolved_sources[0].id));
    assert!(!report2.to_text().contains("全部重连成功"));
}

#[tokio::test]
async fn reserved_and_hazard_logical_names_collect_to_safe_ascii_targets() {
    let (tempdir, workspace, mut project) = new_fixture("保留设备名目标测试").await;
    let source_dir = tempdir.path().join("sources");
    fs::create_dir_all(&source_dir).unwrap();
    let logical_names = [
        "CON.mov",
        "NUL.mov",
        "COM1.mov",
        "LPT9.txt",
        "AUX.txt",
        "con.MOV",
        "CONIN$",
        "CONOUT$.txt",
        "trail. ",
        "ctrl\nname.mov",
        "素材 #1 50% (终版).mov",
    ];
    let mut assets = Vec::new();
    let mut clips = Vec::new();
    for (index, logical) in logical_names.iter().enumerate() {
        let source_path = source_dir.join(format!("source-{index}.mov"));
        let bytes = format!("hazard-source-{index}");
        fs::write(&source_path, bytes.as_bytes()).unwrap();
        let asset_id = Uuid::from_u128(0x4000 + index as u128 + 1);
        assets.push(video_asset(asset_id, logical, "mov", 100, Some(source_path)));
        clips.push(clip(
            Uuid::from_u128(0x5000 + index as u128 + 1),
            asset_id,
            0,
            25,
            index as i64 * 25,
        ));
    }
    let rev_id = Uuid::from_u128(0x2001);
    project.assets = assets;
    let rev = revision(rev_id, clips, vec![], vec![], 1_000);
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);

    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let manifest = plan.manifest.clone();
    assert_eq!(manifest.entries.len(), logical_names.len());
    assert!(manifest.unresolved_sources.is_empty());
    let mut seen = std::collections::BTreeSet::new();
    for entry in &manifest.entries {
        assert!(entry.relative_path.is_ascii(), "{}", entry.relative_path);
        assert!(validate_portable_relative_path(&entry.relative_path).is_ok());
        assert!(!entry.relative_path.ends_with(' ') && !entry.relative_path.ends_with('.'));
        assert!(seen.insert(entry.relative_path.clone()), "duplicate target {}", entry.relative_path);
        let filename = entry.relative_path.split_once('/').unwrap().1;
        assert!(!filename.chars().any(char::is_control), "{filename:?}");
        let stem = filename
            .trim_end_matches([' ', '.'])
            .split('.')
            .next()
            .unwrap()
            .to_ascii_uppercase();
        assert!(
            !matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            ) && !(stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && matches!(stem.as_bytes()[3], b'1'..=b'9')),
            "reserved target stem: {stem} from {}",
            entry.relative_path
        );
    }
    for (index, logical) in logical_names.iter().enumerate() {
        let asset_id = Uuid::from_u128(0x4000 + index as u128 + 1);
        let entry = entry_for_asset(&manifest, asset_id);
        assert_eq!(entry.logical_name, *logical);
        assert_eq!(entry.original_name, format!("source-{index}.mov"));
    }
    let con_entry = manifest
        .entries
        .iter()
        .find(|entry| entry.logical_name == "CON.mov")
        .unwrap();
    assert!(con_entry.relative_path.starts_with("media/_CON-"), "{}", con_entry.relative_path);
    let nul_entry = manifest
        .entries
        .iter()
        .find(|entry| entry.logical_name == "NUL.mov")
        .unwrap();
    assert!(nul_entry.relative_path.starts_with("media/_NUL-"), "{}", nul_entry.relative_path);

    let package = tempdir.path().join("package-hazards");
    write_package(&plan, &package);
    let report = reconnect_delivery_manifest(&manifest, &package);
    assert!(report.all_reconnected, "{report:?}");
    assert_eq!(report.automatic_reconnect.len(), logical_names.len());
}

#[tokio::test]
async fn reconnect_duplicate_detection_uses_physical_identity_for_case_and_nfc_nfd_aliases() {
    let (tempdir, workspace, mut project) = new_fixture("别名重复检测测试").await;
    let asset_id = Uuid::from_u128(0x1001);
    let rev_id = Uuid::from_u128(0x2001);
    let bytes = b"alias-target-bytes";
    fs::create_dir_all(workspace.dir.join("media")).unwrap();
    fs::write(workspace.dir.join("media").join(format!("{asset_id}.mov")), bytes).unwrap();
    project.assets = vec![video_asset(asset_id, "A.mov", "mov", 100, None)];
    let rev = revision(
        rev_id,
        vec![clip(Uuid::from_u128(0x2101), asset_id, 0, 25, 0)],
        vec![],
        vec![],
        100,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);
    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let base_manifest = plan.manifest.clone();
    let base_entry = base_manifest.entries[0].clone();

    let make_pair = |path_a: &str, path_b: &str| {
        let mut manifest = base_manifest.clone();
        let mut first = base_entry.clone();
        first.id = "video-alias-a".into();
        first.relative_path = path_a.to_string();
        first.material_ids = vec![Uuid::from_u128(0x5101)];
        let mut second = base_entry.clone();
        second.id = "video-alias-b".into();
        second.relative_path = path_b.to_string();
        second.material_ids = vec![Uuid::from_u128(0x5102)];
        manifest.entries = vec![first, second];
        manifest.unresolved_sources.clear();
        manifest
    };

    // Case-insensitive volume: Case.mov and case.mov resolve to one physical
    // file -> duplicate/unsupported. Case-sensitive volume: writing case.mov
    // creates a distinct physical file -> both entries remain valid.
    let package_case = tempdir.path().join("package-case");
    fs::create_dir_all(package_case.join("media")).unwrap();
    let upper = package_case.join("media/Case.mov");
    let lower = package_case.join("media/case.mov");
    fs::write(&upper, bytes).unwrap();
    let case_same_physical = fs::metadata(&lower).is_ok();
    if !case_same_physical {
        fs::write(&lower, bytes).unwrap();
    }
    let case_manifest = make_pair("media/Case.mov", "media/case.mov");
    let report = reconnect_delivery_manifest(&case_manifest, &package_case);
    if case_same_physical {
        assert!(!report.all_reconnected, "{report:?}");
        assert!(report.automatic_reconnect.is_empty());
        assert_eq!(report.unsupported.len(), 2);
        assert!(
            report
                .entries
                .iter()
                .all(|entry| entry.status == DeliveryReconnectStatus::DuplicateEntry)
        );
        assert!(report.entries.iter().all(|entry| entry.resolved_path.is_none()));
        assert!(report.unsupported.iter().all(|item| item.message.contains("物理文件")));

        // Physical duplicate detection still wins if one entry's checksum does
        // not match the shared file.
        let mut wrong_hash = case_manifest.clone();
        wrong_hash.entries[0].sha256 = "0".repeat(64);
        let report = reconnect_delivery_manifest(&wrong_hash, &package_case);
        assert!(!report.all_reconnected);
        assert!(report.automatic_reconnect.is_empty());
        assert_eq!(report.unsupported.len(), 2);
        assert!(
            report
                .entries
                .iter()
                .all(|entry| entry.status == DeliveryReconnectStatus::DuplicateEntry)
        );
    } else {
        assert!(report.all_reconnected, "{report:?}");
        assert_eq!(report.automatic_reconnect.len(), 2);
        assert!(report.unsupported.is_empty());
        assert_ne!(
            report.entries[0].resolved_path,
            report.entries[1].resolved_path
        );
    }

    // NFC/NFD filenames: on a normalization-insensitive volume both paths
    // resolve to the same physical file -> duplicate/unsupported. On a
    // normalization-sensitive volume they are distinct files -> both allowed.
    let name_nfc = "caf\u{00E9}.mov";
    let name_nfd = "cafe\u{0301}.mov";
    let package_norm = tempdir.path().join("package-norm");
    fs::create_dir_all(package_norm.join("media")).unwrap();
    let nfc_path = package_norm.join("media").join(name_nfc);
    let nfd_path = package_norm.join("media").join(name_nfd);
    fs::write(&nfc_path, bytes).unwrap();
    let norm_same_physical = fs::metadata(&nfd_path).is_ok();
    if !norm_same_physical {
        fs::write(&nfd_path, bytes).unwrap();
    }
    let norm_manifest = make_pair(
        &format!("media/{name_nfc}"),
        &format!("media/{name_nfd}"),
    );
    let report = reconnect_delivery_manifest(&norm_manifest, &package_norm);
    if norm_same_physical {
        assert!(!report.all_reconnected, "{report:?}");
        assert!(report.automatic_reconnect.is_empty());
        assert_eq!(report.unsupported.len(), 2);
        assert!(
            report
                .entries
                .iter()
                .all(|entry| entry.status == DeliveryReconnectStatus::DuplicateEntry)
        );
    } else {
        assert!(report.all_reconnected, "{report:?}");
        assert_eq!(report.automatic_reconnect.len(), 2);
    }

    // Hardlink aliases are one physical file even with different relative paths.
    #[cfg(unix)]
    {
        let package_hard = tempdir.path().join("package-hard");
        fs::create_dir_all(package_hard.join("media")).unwrap();
        let real = package_hard.join("media/real.mov");
        let link = package_hard.join("media/link.mov");
        fs::write(&real, bytes).unwrap();
        fs::hard_link(&real, &link).unwrap();
        let hard_manifest = make_pair("media/real.mov", "media/link.mov");
        let report = reconnect_delivery_manifest(&hard_manifest, &package_hard);
        assert!(!report.all_reconnected, "{report:?}");
        assert!(report.automatic_reconnect.is_empty());
        assert_eq!(report.unsupported.len(), 2);
        assert!(
            report
                .entries
                .iter()
                .all(|entry| entry.status == DeliveryReconnectStatus::DuplicateEntry)
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn nested_dangling_symlink_chain_escape_is_unsupported_without_touching_outside() {
    use std::os::unix::fs::symlink;

    let (tempdir, workspace, mut project) = new_fixture("嵌套悬空符号链接测试").await;
    let asset_id = Uuid::from_u128(0x1001);
    let rev_id = Uuid::from_u128(0x2001);
    let bytes = b"nested-symlink-bytes";
    fs::create_dir_all(workspace.dir.join("media")).unwrap();
    fs::write(workspace.dir.join("media").join(format!("{asset_id}.mov")), bytes).unwrap();
    project.assets = vec![video_asset(asset_id, "A.mov", "mov", 100, None)];
    let rev = revision(
        rev_id,
        vec![clip(Uuid::from_u128(0x2101), asset_id, 0, 25, 0)],
        vec![],
        vec![],
        100,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);
    let plan = collect_delivery_plan(&workspace, &project, &rev);
    let manifest = plan.manifest.clone();
    let entry = manifest.entries[0].clone();
    assert_ascii_target(&entry, "media", asset_id, "mov");

    let package = tempdir.path().join("package-nested-link");
    write_package(&plan, &package);
    let target = package.join(&entry.relative_path);
    fs::remove_file(&target).unwrap();
    // Chain: media/A-id.mov -> ../sub/A.mov (inside root), then
    // sub/A.mov -> ../../missing/secret (lexically outside root, missing).
    fs::create_dir_all(package.join("sub")).unwrap();
    symlink("../sub/A.mov", &target).unwrap();
    symlink("../../missing/secret", package.join("sub/A.mov")).unwrap();
    let outside_dir = tempdir.path().join("missing");
    fs::create_dir_all(&outside_dir).unwrap();
    let outside_probe = outside_dir.join("secret");
    fs::write(&outside_probe, bytes).unwrap();

    let report = reconnect_delivery_manifest(&manifest, &package);
    assert!(!report.all_reconnected);
    assert_eq!(report.entries[0].status, DeliveryReconnectStatus::SymlinkEscape);
    assert!(report.entries[0].resolved_path.is_none());
    assert!(report.entries[0].resolved_uri.is_none());
    assert_eq!(report.unsupported.len(), 1);
    assert_eq!(report.unsupported[0].status, DeliveryReconnectStatus::SymlinkEscape);
    assert!(report.unsupported[0].steps.iter().any(|step| step.contains("符号链接")));
    assert!(report.manual_reconnect.is_empty());
    assert_eq!(fs::read(&outside_probe).unwrap(), bytes);
    assert!(fs::symlink_metadata(&target).unwrap().file_type().is_symlink());
    assert!(fs::symlink_metadata(package.join("sub/A.mov")).unwrap().file_type().is_symlink());
}
