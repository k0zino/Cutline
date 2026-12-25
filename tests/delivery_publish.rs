//! T20-B integration tests: staged delivery-package publication, fault
//! injection (source missing, output conflict, simulated disk full, target
//! busy, copy interrupt, verification/permission failures), retry, rollback and
//! honest per-target delivery status.
//!
//! All media is synthetic bytes in temporary directories. No real disk is
//! filled, no real Final Cut Pro/Premiere/Jianying/CapCut is launched and no
//! FFmpeg process is invoked. Real three-application reopen remains explicitly
//! unverified in the report.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Barrier,
    },
    thread,
};

use cutline::{
    audio::{Analysis, Cue, Mix, Sound},
    cover::Artwork,
    export::{
        delivery::{
            collect_delivery_plan, reconnect_delivery_manifest, DeliveryCollectionPlan,
            DeliveryEntry, DeliveryManifest, DeliveryReconnectStatus, DeliveryUnresolvedReason,
            DeliveryUnresolvedSource,
        },
        package::{
            publish_delivery_package, publish_delivery_package_with, validate_fcpxml_export_text,
            validate_srt_export_text, DeliveryExportFormat,
            DeliveryPackageCompatibilityReport, DeliveryPackageExports, DeliveryPackageOptions,
            DeliveryPublishFailureKind, DeliveryPublishReport,
            DeliveryPublishStatus, DeliveryPublishedFileRole, DeliveryReopenStatus,
            DeliveryTargetId, DeliveryTargetMode, DeliveryTargetSupport, InjectedPackageFailure,
            PackagePublishEvent, PackagePublishEventKind, DELIVERY_FCPXML_RELATIVE_PATH,
            DELIVERY_MANIFEST_FILENAME, DELIVERY_PUBLISH_REPORT_JSON, DELIVERY_PUBLISH_REPORT_TEXT,
            DELIVERY_RECONNECT_REPORT_JSON, DELIVERY_RECONNECT_REPORT_TEXT,
            DELIVERY_SRT_RELATIVE_PATH, DELIVERY_STAGING_PREFIX,
        },
        snapshot::SnapshotMaterialKind,
    },
    project::{
        Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, Overlay, OverlayMode,
        OverlaySource, Project, Revision,
    },
    session::publish::sha256_hex,
    store::{Store, Workspace},
    time::Rate,
};
use serde_json::Value;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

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

fn caption(id: Uuid, start_frame: i64, end_frame: i64, text: &str) -> Caption {
    Caption {
        transcript_asset: None,
        id,
        start_frame,
        end_frame,
        text: text.into(),
        style: CaptionStyle::Subtitle,
        position: CaptionPosition::Bottom,
        color: CaptionColor::White,
        size: 100,
        highlight: None,
    }
}

fn revision(
    id: Uuid,
    clips: Vec<Clip>,
    overlays: Vec<Overlay>,
    cues: Vec<Cue>,
    captions: Vec<Caption>,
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
        mix: Mix { source_gain_db: 0.0, duck_music: false, cues },
        overlays,
        captions,
    }
}

async fn new_workspace_fixture(base: &Path, key: &str, name: &str) -> (Arc<Workspace>, Project) {
    let data = base.join("stores").join(key);
    fs::create_dir_all(&data).unwrap();
    let store = Store::open(&data).expect("open store");
    let mut project = store.create(name.to_string()).await.expect("create project");
    let workspace = store.get(project.id).await.expect("workspace");
    drop(store);
    project.name = name.to_string();
    project.rate = Some(Rate { num: 25, den: 1 });
    project.workspace_dir = None;
    project.revisions.clear();
    project.current = None;
    (workspace, project)
}

#[allow(dead_code)]
struct PlanFixture {
    workspace: Arc<Workspace>,
    project: Project,
    revision: Revision,
    plan: DeliveryCollectionPlan,
}

impl PlanFixture {
    fn exports(&self) -> DeliveryPackageExports {
        DeliveryPackageExports::from_revision(&self.workspace, &self.project, &self.revision)
    }

    fn source_path(&self, entry: &DeliveryEntry) -> PathBuf {
        self.plan
            .sources
            .get(&entry.id)
            .unwrap_or_else(|| panic!("missing source for {}", entry.id))
            .clone()
    }
}

/// Rich fixture exercising video dedupe, artwork, sound, special-character
/// logical names, captions and render exports.
async fn special_plan_fixture(base: &Path, key: &str) -> PlanFixture {
    let (workspace, mut project) = new_workspace_fixture(base, key, "特殊字符交付包测试").await;
    let asset_a = Uuid::from_u128(0x1001);
    let asset_b = Uuid::from_u128(0x1002);
    let music_id = Uuid::from_u128(0x1003);
    let art_id = Uuid::from_u128(0x1004);
    let rev_id = Uuid::from_u128(0x2001);

    let bytes_a = format!("source-A-{key}");
    let bytes_b = format!("source-B-{key}");
    let bytes_music = format!("music-{key}");
    let bytes_art = format!("art-{key}");
    fs::create_dir_all(workspace.dir.join("media")).unwrap();
    fs::create_dir_all(workspace.dir.join("sounds")).unwrap();
    fs::create_dir_all(workspace.dir.join("artwork")).unwrap();
    fs::write(
        workspace.dir.join("media").join(format!("{asset_a}.mov")),
        bytes_a.as_bytes(),
    )
    .unwrap();
    fs::write(
        workspace.dir.join("media").join(format!("{asset_b}.mov")),
        bytes_b.as_bytes(),
    )
    .unwrap();
    fs::write(workspace.sound_path(music_id), bytes_music.as_bytes()).unwrap();
    fs::write(
        workspace
            .dir
            .join("artwork")
            .join(format!("{art_id}.jpg")),
        bytes_art.as_bytes(),
    )
    .unwrap();

    project.assets = vec![
        video_asset(asset_a, "素材 100% #1 (终版).mov", "mov", 1500, None),
        video_asset(asset_b, "日本語 🎬 & 空格.mov", "mov", 1500, None),
    ];
    project.sounds = vec![sound(music_id, "配乐 100%.wav", 5_000)];
    project.artwork = vec![artwork(art_id, "封面 #1.png")];
    let rev = revision(
        rev_id,
        vec![
            clip(Uuid::from_u128(0x2101), asset_a, 0, 100, 0),
            clip(Uuid::from_u128(0x2102), asset_b, 0, 50, 100),
            clip(Uuid::from_u128(0x2103), asset_a, 100, 150, 150),
        ],
        vec![
            overlay(
                Uuid::from_u128(0x2201),
                OverlaySource::Asset { id: asset_b, in_frame: 0 },
                50,
                75,
            ),
            overlay(
                Uuid::from_u128(0x2202),
                OverlaySource::Image { id: art_id },
                0,
                25,
            ),
        ],
        vec![Cue::from_parts(music_id, "music", 1_000, 0, 0, 2_000, -12.0, 0, 0).unwrap()],
        vec![
            caption(Uuid::from_u128(0x2301), 0, 50, "第一句 Cutline #1 100%"),
            caption(Uuid::from_u128(0x2302), 60, 110, "第二句字幕"),
        ],
        200,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);
    let plan = collect_delivery_plan(&workspace, &project, &rev);
    PlanFixture { workspace, project, revision: rev, plan }
}

/// Single external video fixture, optionally with one caption, for fault and
/// edge-case scenarios.
async fn external_video_plan(
    base: &Path,
    key: &str,
    logical_name: &str,
    source_filename: &str,
    bytes: &[u8],
    with_caption: bool,
) -> PlanFixture {
    let (workspace, mut project) =
        new_workspace_fixture(base, key, &format!("外部媒体测试-{key}")).await;
    let source_dir = base.join("sources").join(key);
    fs::create_dir_all(&source_dir).unwrap();
    let source_path = source_dir.join(source_filename);
    if let Some(parent) = source_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&source_path, bytes).unwrap();

    let asset_id = Uuid::from_u128(0x5001);
    let rev_id = Uuid::from_u128(0x7001);
    project.assets = vec![video_asset(
        asset_id,
        logical_name,
        "mov",
        250,
        Some(source_path),
    )];
    let captions = if with_caption {
        vec![caption(Uuid::from_u128(0x7101), 0, 40, "字幕 A #1 100%")]
    } else {
        Vec::new()
    };
    let rev = revision(
        rev_id,
        vec![clip(Uuid::from_u128(0x6001), asset_id, 0, 100, 0)],
        Vec::new(),
        Vec::new(),
        captions,
        200,
    );
    project.revisions = vec![rev.clone()];
    project.current = Some(rev_id);
    let plan = collect_delivery_plan(&workspace, &project, &rev);
    PlanFixture { workspace, project, revision: rev, plan }
}

fn make_out_dir(base: &Path) -> (PathBuf, PathBuf) {
    let out = base.join("out");
    fs::create_dir_all(&out).unwrap();
    let target = out.join("delivery-package");
    (out, target)
}

fn snapshot_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, current: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let mut entries: Vec<_> = fs::read_dir(current)
            .unwrap_or_else(|error| panic!("read_dir {}: {error}", current.display()))
            .map(|entry| entry.expect("entry"))
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).expect("metadata");
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if metadata.file_type().is_symlink() {
                out.insert(format!("{relative}@symlink"), b"SYMLINK".to_vec());
            } else if metadata.is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(relative, fs::read(&path).expect("read snapshot file"));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn entry_names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .expect("read directory")
        .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn transient_entries(directory: &Path) -> Vec<String> {
    entry_names(directory)
        .into_iter()
        .filter(|name| {
            name.starts_with(DELIVERY_STAGING_PREFIX) || name.starts_with(".backup-delivery-")
        })
        .collect()
}

fn assert_no_transients(directory: &Path) {
    let leftovers = transient_entries(directory);
    assert!(leftovers.is_empty(), "staging/backup leftovers: {leftovers:?}");
}

fn assert_no_local_path(text: &str, base: &Path, label: &str) {
    let base_text = base.to_string_lossy();
    assert!(
        !text.contains(base_text.as_ref()),
        "{label} leaked temp root {base_text}: {text}"
    );
    if let Ok(canonical) = fs::canonicalize(base) {
        let canonical_text = canonical.to_string_lossy();
        assert!(
            !text.contains(canonical_text.as_ref()),
            "{label} leaked canonical temp root {canonical_text}: {text}"
        );
    }
    assert!(
        !text.contains("/var/folders/") && !text.contains("/private/var/"),
        "{label} leaked local absolute temp path: {text}"
    );
}

fn hook_fail_at(
    event_kind: PackagePublishEventKind,
    kind: DeliveryPublishFailureKind,
    message: &'static str,
) -> Arc<dyn cutline::export::package::DeliveryPublishHook> {
    Arc::new(move |event: &PackagePublishEvent<'_>| {
        if event.kind == event_kind {
            Err(InjectedPackageFailure::new(kind, message))
        } else {
            Ok(())
        }
    })
}

fn parse_publish_report(path: &Path) -> DeliveryPublishReport {
    serde_json::from_slice::<DeliveryPublishReport>(&fs::read(path).expect("read report"))
        .expect("parse publish report")
}

fn parse_compat_report(path: &Path) -> DeliveryPackageCompatibilityReport {
    serde_json::from_slice::<DeliveryPackageCompatibilityReport>(&fs::read(path).expect("read compat"))
        .expect("parse compatibility report")
}

// ---------------------------------------------------------------------------
// Success, checksums, permissions, reconnect and move
// ---------------------------------------------------------------------------

#[tokio::test]
async fn publishes_complete_package_with_checksums_permissions_and_reconnectable_move() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = special_plan_fixture(temp.path(), "success").await;
    assert_eq!(fixture.plan.manifest.entries.len(), 4);
    let exports = fixture.exports();
    let (out, _) = make_out_dir(temp.path());
    let target = out.join("交付 包 #1 100%");

    let saw_staging = Arc::new(AtomicBool::new(false));
    let out_for_hook = out.clone();
    let saw_for_hook = saw_staging.clone();
    let hook: Arc<dyn cutline::export::package::DeliveryPublishHook> =
        Arc::new(move |event: &PackagePublishEvent<'_>| {
            if event.kind == PackagePublishEventKind::AfterStagingCreated {
                let staging = event.staging_dir.expect("staging dir in event");
                assert_eq!(staging.parent(), Some(out_for_hook.as_path()));
                assert_ne!(staging, out_for_hook.join("delivery-package"));
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = fs::metadata(staging).unwrap().permissions().mode() & 0o777;
                    assert_eq!(mode, 0o700, "staging dir must be 0700");
                }
                saw_for_hook.store(true, Ordering::SeqCst);
            }
            Ok(())
        });

    let original_sources: BTreeMap<String, (PathBuf, Vec<u8>)> = fixture
        .plan
        .manifest
        .entries
        .iter()
        .map(|entry| {
            let path = fixture.source_path(entry);
            let bytes = fs::read(&path).unwrap();
            (entry.id.clone(), (path, bytes))
        })
        .collect();

    let options = DeliveryPackageOptions::new()
        .with_exports(exports.clone())
        .with_hook(hook);
    let published =
        publish_delivery_package_with(&fixture.plan, &target, options).expect("publish succeeds");

    assert!(saw_staging.load(Ordering::SeqCst));
    assert_eq!(published.root, target);
    assert!(!published.replaced_existing);
    assert!(published.warnings.is_empty());
    assert!(published.report.published);
    assert_eq!(published.report.status, DeliveryPublishStatus::Published);
    assert!(published.report.failure.is_none());
    assert_eq!(published.report.steps.len(), 12);
    assert!(
        published
            .report
            .steps
            .iter()
            .all(|step| step.status == cutline::export::package::DeliveryPublishStepStatus::Completed)
    );
    assert_eq!(
        published.report.report_files,
        vec![
            DELIVERY_PUBLISH_REPORT_JSON.to_string(),
            DELIVERY_PUBLISH_REPORT_TEXT.to_string(),
            DELIVERY_RECONNECT_REPORT_JSON.to_string(),
            DELIVERY_RECONNECT_REPORT_TEXT.to_string(),
        ]
    );
    let mut sorted_paths: Vec<String> = published
        .report
        .files
        .iter()
        .map(|file| file.relative_path.clone())
        .collect();
    let reported_paths = sorted_paths.clone();
    sorted_paths.sort();
    assert_eq!(reported_paths, sorted_paths, "files report must be sorted");

    let manifest_bytes = fs::read(target.join(DELIVERY_MANIFEST_FILENAME)).unwrap();
    let manifest: DeliveryManifest = serde_json::from_slice(&manifest_bytes).unwrap();
    assert_eq!(manifest, fixture.plan.manifest);
    assert_eq!(published.manifest, fixture.plan.manifest);
    assert_eq!(
        published.manifest_sha256,
        sha256_hex(&manifest_bytes),
        "manifest sha must cover exact file bytes"
    );
    assert_eq!(
        published.report.manifest_sha256.as_deref(),
        Some(published.manifest_sha256.as_str())
    );
    let manifest_record = published
        .report
        .files
        .iter()
        .find(|file| file.relative_path == DELIVERY_MANIFEST_FILENAME)
        .expect("manifest file record");
    assert_eq!(manifest_record.role, DeliveryPublishedFileRole::Manifest);
    assert_eq!(manifest_record.sha256, sha256_hex(&manifest_bytes));
    assert_eq!(manifest_record.size_bytes, manifest_bytes.len() as u64);

    for entry in &fixture.plan.manifest.entries {
        let package_path = target.join(&entry.relative_path);
        let package_bytes = fs::read(&package_path).expect("package media exists");
        assert_eq!(package_bytes.len() as u64, entry.size_bytes);
        assert_eq!(sha256_hex(&package_bytes), entry.sha256);
        let (source_path, source_bytes) = original_sources.get(&entry.id).unwrap();
        assert_eq!(&package_bytes, source_bytes, "package content matches source");
        assert_eq!(
            fs::read(source_path).unwrap(),
            *source_bytes,
            "source must never be modified"
        );
        let record = published
            .report
            .files
            .iter()
            .find(|file| file.relative_path == entry.relative_path)
            .expect("media record");
        assert_eq!(record.role, DeliveryPublishedFileRole::Media);
        assert_eq!(record.entry_id.as_deref(), Some(entry.id.as_str()));
        assert_eq!(record.material_kind, Some(entry.kind));
        assert_eq!(record.sha256, entry.sha256);
        assert_eq!(record.size_bytes, entry.size_bytes);
    }

    let fcpxml_path = target.join(DELIVERY_FCPXML_RELATIVE_PATH);
    let srt_path = target.join(DELIVERY_SRT_RELATIVE_PATH);
    let fcpxml_bytes = fs::read(&fcpxml_path).unwrap();
    let srt_bytes = fs::read(&srt_path).unwrap();
    assert_eq!(
        String::from_utf8(fcpxml_bytes.clone()).unwrap(),
        exports.fcpxml.clone().unwrap()
    );
    assert_eq!(
        String::from_utf8(srt_bytes.clone()).unwrap(),
        exports.srt.clone().unwrap()
    );
    assert_eq!(sha256_hex(&fcpxml_bytes), sha256_hex(exports.fcpxml.as_ref().unwrap().as_bytes()));
    assert_eq!(sha256_hex(&srt_bytes), sha256_hex(exports.srt.as_ref().unwrap().as_bytes()));
    let fcpxml_check = published
        .report
        .export_checks
        .iter()
        .find(|check| check.format == DeliveryExportFormat::Fcpxml)
        .unwrap();
    assert!(fcpxml_check.valid);
    assert_eq!(fcpxml_check.relative_path, DELIVERY_FCPXML_RELATIVE_PATH);
    assert_eq!(fcpxml_check.sha256, sha256_hex(&fcpxml_bytes));
    let srt_check = published
        .report
        .export_checks
        .iter()
        .find(|check| check.format == DeliveryExportFormat::Srt)
        .unwrap();
    assert!(srt_check.valid);
    assert_eq!(srt_check.cue_count, Some(2));
    assert_eq!(srt_check.sha256, sha256_hex(&srt_bytes));
    assert!(validate_fcpxml_export_text(&exports.fcpxml.clone().unwrap()).is_ok());
    let srt_validation = validate_srt_export_text(&exports.srt.clone().unwrap()).unwrap();
    assert_eq!(srt_validation.cue_count, 2);

    let compat_path = target.join(DELIVERY_RECONNECT_REPORT_JSON);
    let compat = parse_compat_report(&compat_path);
    assert_eq!(compat.schema_version, 1);
    assert!(compat.reconnect.all_reconnected);
    assert_eq!(compat.reconnect.entries.len(), 4);
    for entry in &compat.reconnect.entries {
        assert_eq!(entry.status, DeliveryReconnectStatus::Matched);
        assert_eq!(
            entry.actual_sha256.as_deref(),
            Some(entry.expected_sha256.as_str())
        );
    }
    assert_eq!(compat.reconnect.automatic_reconnect.len(), 4);
    assert!(compat.reconnect.manual_reconnect.is_empty());
    assert!(compat.reconnect.unsupported.is_empty());
    assert!(compat.reconnect.unresolved.is_empty());
    assert_eq!(compat.targets, published.report.targets);
    assert_eq!(
        fs::read_to_string(target.join(DELIVERY_RECONNECT_REPORT_TEXT)).unwrap(),
        compat.to_text()
    );
    assert_eq!(
        fs::read_to_string(target.join(DELIVERY_PUBLISH_REPORT_TEXT)).unwrap(),
        published.report.to_text()
    );
    let report_json = fs::read_to_string(target.join(DELIVERY_PUBLISH_REPORT_JSON)).unwrap();
    let parsed_report: DeliveryPublishReport = serde_json::from_str(&report_json).unwrap();
    assert_eq!(parsed_report, published.report);
    assert_eq!(report_json, format!("{}\n", published.report.to_json_pretty()));

    // Stable report text/JSON and no local absolute paths in portable JSON/text.
    assert_eq!(published.report.to_text(), published.report.to_text());
    assert_eq!(
        published.report.to_json_pretty(),
        published.report.to_json_pretty()
    );
    for (label, text) in [
        ("manifest", String::from_utf8(manifest_bytes).unwrap()),
        ("publish-report.json", report_json.clone()),
        ("publish-report.txt", published.report.to_text()),
        (
            "reconnect-report.json",
            fs::read_to_string(&compat_path).unwrap(),
        ),
        (
            "reconnect-report.txt",
            fs::read_to_string(target.join(DELIVERY_RECONNECT_REPORT_TEXT)).unwrap(),
        ),
    ] {
        assert_no_local_path(&text, temp.path(), label);
        assert_no_local_path(&text, &fixture.workspace.dir, label);
    }
    assert!(
        published
            .report
            .notes
            .iter()
            .any(|note| note.contains("file://") && note.contains("例外")),
        "report must document the FCPXML local URI exception"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(
            fs::metadata(target.join("media")).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(target.join(DELIVERY_MANIFEST_FILENAME))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(target.join(&fixture.plan.manifest.entries[0].relative_path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(&fcpxml_path).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }
    assert_no_transients(&out);
    assert_eq!(entry_names(&out), vec!["交付 包 #1 100%".to_string()]);

    // Reconnect at the original root and after a move to a path with spaces,
    // Chinese, '#', '%' and parentheses.
    let report = reconnect_delivery_manifest(&fixture.plan.manifest, &target);
    assert!(report.all_reconnected, "{report:?}");
    assert_eq!(report.entries.len(), 4);
    for entry in &report.entries {
        assert_eq!(entry.status, DeliveryReconnectStatus::Matched);
        let resolved = entry.resolved_path.as_ref().unwrap();
        assert!(resolved.is_file());
        assert_eq!(
            sha256_hex(&fs::read(resolved).unwrap()),
            entry.expected_sha256
        );
    }
    let moved = out.join("搬移 目标 #2 50% (中文)");
    fs::rename(&target, &moved).unwrap();
    let moved_report = reconnect_delivery_manifest(&fixture.plan.manifest, &moved);
    assert!(moved_report.all_reconnected, "{moved_report:?}");
    assert_eq!(moved_report.entries.len(), 4);
    for entry in &moved_report.entries {
        assert_eq!(entry.status, DeliveryReconnectStatus::Matched);
        let resolved = entry.resolved_path.as_ref().unwrap();
        assert_eq!(sha256_hex(&fs::read(resolved).unwrap()), entry.expected_sha256);
    }
}

// ---------------------------------------------------------------------------
// Output conflict and explicit replace backup swap
// ---------------------------------------------------------------------------

#[tokio::test]
async fn default_publish_conflict_preserves_old_and_explicit_replace_rolls_back() {
    let temp = tempfile::tempdir().unwrap();
    let old_fixture = external_video_plan(
        temp.path(),
        "old",
        "旧片.mov",
        "old.mov",
        b"OLD-PACKAGE-BYTES",
        false,
    )
    .await;
    let (out, target) = make_out_dir(temp.path());
    let old_published = publish_delivery_package(&old_fixture.plan, &target).expect("old publish");
    assert!(!old_published.replaced_existing);
    let old_tree = snapshot_tree(&target);
    assert!(reconnect_delivery_manifest(&old_fixture.plan.manifest, &target).all_reconnected);

    // Repeating the same target without replace_existing is an output conflict.
    let conflict = publish_delivery_package(&old_fixture.plan, &target).unwrap_err();
    assert_eq!(conflict.kind(), DeliveryPublishFailureKind::OutputConflict);
    assert_eq!(conflict.code(), "output_conflict");
    assert!(!conflict.retryable());
    assert_eq!(conflict.report.status, DeliveryPublishStatus::NotPublished);
    assert!(!conflict.report.published);
    let failure = conflict.failure();
    assert_eq!(failure.kind, DeliveryPublishFailureKind::OutputConflict);
    assert!(!failure.retryable);
    assert!(failure.staging_leftover.is_none());
    assert!(failure.backup_leftover.is_none());
    assert!(
        failure
            .manual_recovery
            .iter()
            .any(|step| step.contains("replace_existing"))
    );
    let error_json = conflict.to_json_pretty();
    let parsed_error_report: DeliveryPublishReport = serde_json::from_str(&error_json).unwrap();
    assert_eq!(parsed_error_report, conflict.report);
    assert_no_local_path(&error_json, temp.path(), "conflict report json");
    assert_no_local_path(&conflict.to_text(), temp.path(), "conflict report text");
    assert_eq!(snapshot_tree(&target), old_tree);
    assert_no_transients(&out);
    assert!(reconnect_delivery_manifest(&old_fixture.plan.manifest, &target).all_reconnected);

    // Existing empty directory is also an output conflict and is not removed.
    let empty_target = out.join("empty-existing");
    fs::create_dir_all(&empty_target).unwrap();
    let empty_conflict = publish_delivery_package(&old_fixture.plan, &empty_target).unwrap_err();
    assert_eq!(empty_conflict.kind(), DeliveryPublishFailureKind::OutputConflict);
    assert!(empty_target.is_dir());
    assert!(entry_names(&empty_target).is_empty());
    assert_no_transients(&out);
    fs::remove_dir(&empty_target).unwrap();

    // Explicit replace_existing publishes a new package after backup swap.
    let new_fixture = external_video_plan(
        temp.path(),
        "new",
        "新片.mov",
        "new.mov",
        b"NEW-PACKAGE-BYTES-LONGER",
        false,
    )
    .await;
    let replaced = publish_delivery_package_with(
        &new_fixture.plan,
        &target,
        DeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect("explicit replace succeeds");
    assert!(replaced.replaced_existing);
    assert!(replaced.report.published);
    assert!(replaced.report.backup_leftover.is_none());
    assert!(replaced.report.warnings.is_empty());
    assert_eq!(
        replaced
            .report
            .steps
            .iter()
            .find(|step| {
                step.step == cutline::export::package::DeliveryPublishStepId::Cleanup
            })
            .unwrap()
            .status,
        cutline::export::package::DeliveryPublishStepStatus::Completed
    );
    assert_no_transients(&out);
    assert_eq!(entry_names(&out), vec!["delivery-package".to_string()]);
    let new_tree = snapshot_tree(&target);
    assert_ne!(new_tree, old_tree);
    assert!(reconnect_delivery_manifest(&new_fixture.plan.manifest, &target).all_reconnected);
    assert!(!reconnect_delivery_manifest(&old_fixture.plan.manifest, &target).all_reconnected);

    // Fail after the old target was moved to backup: rollback restores the
    // old package byte-for-byte and leaves no staging/backup entries.
    let third_fixture = external_video_plan(
        temp.path(),
        "third",
        "第三次.mov",
        "third.mov",
        b"THIRD-PACKAGE-BYTES",
        false,
    )
    .await;
    let fail_after_backup = hook_fail_at(
        PackagePublishEventKind::AfterBackupMove,
        DeliveryPublishFailureKind::TargetBusy,
        "模拟备份交换后目标被占用",
    );
    let rolled_back = publish_delivery_package_with(
        &third_fixture.plan,
        &target,
        DeliveryPackageOptions::new()
            .with_replace_existing(true)
            .with_hook(fail_after_backup),
    )
    .unwrap_err();
    assert_eq!(rolled_back.kind(), DeliveryPublishFailureKind::TargetBusy);
    assert!(rolled_back.retryable());
    assert!(!rolled_back.report.published);
    assert!(rolled_back.failure().backup_leftover.is_none());
    assert_eq!(snapshot_tree(&target), new_tree, "old package bytes must survive rollback");
    assert_no_transients(&out);
    assert!(reconnect_delivery_manifest(&new_fixture.plan.manifest, &target).all_reconnected);

    // Retry after releasing the fault succeeds and replaces the old package.
    let retried = publish_delivery_package_with(
        &third_fixture.plan,
        &target,
        DeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect("retry replace succeeds");
    assert!(retried.replaced_existing);
    assert!(reconnect_delivery_manifest(&third_fixture.plan.manifest, &target).all_reconnected);
    assert_no_transients(&out);
}

// ---------------------------------------------------------------------------
// Source missing and output conflict mid-publish
// ---------------------------------------------------------------------------

#[tokio::test]
async fn source_missing_and_output_conflict_mid_publish_retry_cleanly() {
    let temp = tempfile::tempdir().unwrap();
    let old_fixture = external_video_plan(
        temp.path(),
        "base",
        "旧包.mov",
        "base.mov",
        b"BASE-OLD-PACKAGE",
        false,
    )
    .await;
    let (out, target) = make_out_dir(temp.path());
    publish_delivery_package(&old_fixture.plan, &target).expect("base publish");
    let old_tree = snapshot_tree(&target);
    let old_manifest = old_fixture.plan.manifest.clone();

    // Injected SourceMissing before copy on explicit-replace staging path.
    let injected_fixture = external_video_plan(
        temp.path(),
        "missing-hook",
        "缺失测试.mov",
        "missing-hook.mov",
        b"MISSING-HOOK-SOURCE",
        false,
    )
    .await;
    let source_missing_hook = hook_fail_at(
        PackagePublishEventKind::BeforeCopyFile,
        DeliveryPublishFailureKind::SourceMissing,
        "模拟拷贝前源缺失",
    );
    let error = publish_delivery_package_with(
        &injected_fixture.plan,
        &target,
        DeliveryPackageOptions::new()
            .with_replace_existing(true)
            .with_hook(source_missing_hook),
    )
    .unwrap_err();
    assert_eq!(error.kind(), DeliveryPublishFailureKind::SourceMissing);
    assert_eq!(error.code(), "source_missing");
    assert!(error.retryable());
    assert!(!error.report.published);
    assert_eq!(
        error
            .report
            .steps
            .iter()
            .find(|step| step.step == cutline::export::package::DeliveryPublishStepId::CopyMedia)
            .unwrap()
            .status,
        cutline::export::package::DeliveryPublishStepStatus::Failed
    );
    assert_eq!(snapshot_tree(&target), old_tree);
    assert_no_transients(&out);
    assert!(reconnect_delivery_manifest(&old_manifest, &target).all_reconnected);
    assert_no_local_path(&error.to_json_pretty(), temp.path(), "source missing report");

    // Retry without fault succeeds and replaces the old package.
    let retried = publish_delivery_package_with(
        &injected_fixture.plan,
        &target,
        DeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect("retry after injected source missing succeeds");
    assert!(retried.report.published);
    assert!(reconnect_delivery_manifest(&injected_fixture.plan.manifest, &target).all_reconnected);
    assert_no_transients(&out);

    // Real source deletion after collection: structured SourceMissing, target
    // absent stays absent, restore source and retry succeeds.
    let missing_fixture = external_video_plan(
        temp.path(),
        "missing-real",
        "真实缺失.mov",
        "real-missing.mov",
        b"REAL-MISSING-BYTES",
        false,
    )
    .await;
    let source_path = missing_fixture.source_path(&missing_fixture.plan.manifest.entries[0]);
    fs::remove_file(&source_path).unwrap();
    let absent_target = out.join("absent-target");
    let error = publish_delivery_package(&missing_fixture.plan, &absent_target).unwrap_err();
    assert_eq!(error.kind(), DeliveryPublishFailureKind::SourceMissing);
    assert!(error.retryable());
    assert!(!absent_target.exists());
    assert_no_transients(&out);
    fs::write(&source_path, b"REAL-MISSING-BYTES").unwrap();
    let recovered = publish_delivery_package(&missing_fixture.plan, &absent_target)
        .expect("retry after restoring source succeeds");
    assert!(recovered.report.published);
    assert!(reconnect_delivery_manifest(&missing_fixture.plan.manifest, &absent_target).all_reconnected);
    assert_no_transients(&out);

    // Target created mid-publish after staging completed -> OutputConflict;
    // newly created target directory and its sentinel are preserved.
    let mid_target = out.join("mid-created-target");
    let mid_fixture = external_video_plan(
        temp.path(),
        "mid",
        "中途冲突.mov",
        "mid.mov",
        b"MID-CONFLICT-SOURCE",
        false,
    )
    .await;
    let mid_for_hook = mid_target.clone();
    let create_mid_hook: Arc<dyn cutline::export::package::DeliveryPublishHook> =
        Arc::new(move |event: &PackagePublishEvent<'_>| {
            if event.kind == PackagePublishEventKind::BeforeRename {
                fs::create_dir_all(&mid_for_hook).unwrap();
                fs::write(mid_for_hook.join("sentinel.txt"), b"user-file-must-stay").unwrap();
            }
            Ok(())
        });
    let conflict = publish_delivery_package_with(
        &mid_fixture.plan,
        &mid_target,
        DeliveryPackageOptions::new().with_hook(create_mid_hook),
    )
    .unwrap_err();
    assert_eq!(conflict.kind(), DeliveryPublishFailureKind::OutputConflict);
    assert!(!conflict.retryable());
    assert!(!conflict.report.published);
    assert_eq!(fs::read(mid_target.join("sentinel.txt")).unwrap(), b"user-file-must-stay");
    assert_eq!(entry_names(&mid_target), vec!["sentinel.txt".to_string()]);
    assert_no_transients(&out);

    // Explicit retry requires clearing the conflicting target first.
    assert_eq!(publish_delivery_package(&mid_fixture.plan, &mid_target).unwrap_err().kind(), DeliveryPublishFailureKind::OutputConflict);
    fs::remove_dir_all(&mid_target).unwrap();
    let mid_retry = publish_delivery_package(&mid_fixture.plan, &mid_target)
        .expect("retry after removing mid-created conflict succeeds");
    assert!(mid_retry.report.published);
    assert!(reconnect_delivery_manifest(&mid_fixture.plan.manifest, &mid_target).all_reconnected);
}

// ---------------------------------------------------------------------------
// Simulated disk full and busy injector
// ---------------------------------------------------------------------------

fn deterministic_bytes(seed: u8, size: usize) -> Vec<u8> {
    let mut state: u32 = 0x9e37_79b9 ^ u32::from(seed);
    let mut out = Vec::with_capacity(size);
    for _ in 0..size {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        out.push(((state >> 24) as u8) ^ seed);
    }
    out
}

#[tokio::test]
async fn simulated_disk_full_mid_copy_and_busy_faults_clean_staging_and_retry() {
    let temp = tempfile::tempdir().unwrap();
    let old_fixture = external_video_plan(
        temp.path(),
        "full-old",
        "旧片.mov",
        "old.mov",
        b"OLD-FOR-DISK-FULL",
        false,
    )
    .await;
    let (out, target) = make_out_dir(temp.path());
    publish_delivery_package(&old_fixture.plan, &target).expect("old publish");
    let old_tree = snapshot_tree(&target);

    // Source larger than two copy chunks; inject ENOSPC-style DiskFull after
    // the first chunk, without touching the real disk capacity.
    let big_bytes = deterministic_bytes(7, 200 * 1024);
    let big_fixture = external_video_plan(
        temp.path(),
        "full-big",
        "大文件.mov",
        "big.mov",
        &big_bytes,
        false,
    )
    .await;
    let saw_partial_write = Arc::new(AtomicBool::new(false));
    let saw_for_hook = saw_partial_write.clone();
    let disk_full_hook: Arc<dyn cutline::export::package::DeliveryPublishHook> =
        Arc::new(move |event: &PackagePublishEvent<'_>| {
            if event.kind == PackagePublishEventKind::DuringCopyFile {
                let bytes_written = event.bytes_written.unwrap_or(0);
                if bytes_written >= 64 * 1024 && bytes_written < event.total_bytes.unwrap_or(0) {
                    saw_for_hook.store(true, Ordering::SeqCst);
                    return Err(InjectedPackageFailure::new(
                        DeliveryPublishFailureKind::DiskFull,
                        "模拟写入暂存媒体时磁盘空间不足（ENOSPC）",
                    ));
                }
            }
            Ok(())
        });
    let disk_full_error = publish_delivery_package_with(
        &big_fixture.plan,
        &target,
        DeliveryPackageOptions::new()
            .with_replace_existing(true)
            .with_hook(disk_full_hook),
    )
    .unwrap_err();
    assert!(saw_partial_write.load(Ordering::SeqCst), "hook must fire mid-copy");
    assert_eq!(disk_full_error.kind(), DeliveryPublishFailureKind::DiskFull);
    assert_eq!(disk_full_error.code(), "disk_full");
    assert!(disk_full_error.retryable());
    assert!(!disk_full_error.report.published);
    assert!(disk_full_error.failure().staging_leftover.is_none());
    assert_eq!(snapshot_tree(&target), old_tree);
    assert_no_transients(&out);
    assert!(reconnect_delivery_manifest(&old_fixture.plan.manifest, &target).all_reconnected);
    assert_no_local_path(&disk_full_error.to_json_pretty(), temp.path(), "disk full report");

    // Retry succeeds and verifies the full large media hash.
    let retried = publish_delivery_package_with(
        &big_fixture.plan,
        &target,
        DeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect("retry after disk full succeeds");
    assert!(retried.report.published);
    assert!(reconnect_delivery_manifest(&big_fixture.plan.manifest, &target).all_reconnected);
    let big_entry = &big_fixture.plan.manifest.entries[0];
    assert_eq!(fs::read(target.join(&big_entry.relative_path)).unwrap(), big_bytes);
    assert_eq!(big_entry.sha256, sha256_hex(&big_bytes));
    assert_no_transients(&out);

    // Explicit TargetBusy injected during rename with replace_existing:
    // old delivery (the big package) is unchanged and retry succeeds.
    let busy_tree = snapshot_tree(&target);
    let busy_fixture = external_video_plan(
        temp.path(),
        "busy",
        "占用测试.mov",
        "busy.mov",
        b"BUSY-SOURCE-BYTES",
        false,
    )
    .await;
    let busy_hook = hook_fail_at(
        PackagePublishEventKind::BeforeRename,
        DeliveryPublishFailureKind::TargetBusy,
        "模拟原子发布时目标被占用",
    );
    let busy_error = publish_delivery_package_with(
        &busy_fixture.plan,
        &target,
        DeliveryPackageOptions::new()
            .with_replace_existing(true)
            .with_hook(busy_hook),
    )
    .unwrap_err();
    assert_eq!(busy_error.kind(), DeliveryPublishFailureKind::TargetBusy);
    assert_eq!(busy_error.code(), "target_busy");
    assert!(busy_error.retryable());
    assert!(!busy_error.report.published);
    assert_eq!(snapshot_tree(&target), busy_tree);
    assert_no_transients(&out);
    assert!(reconnect_delivery_manifest(&big_fixture.plan.manifest, &target).all_reconnected);

    let busy_retry = publish_delivery_package_with(
        &busy_fixture.plan,
        &target,
        DeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect("retry after TargetBusy succeeds");
    assert!(busy_retry.report.published);
    assert!(reconnect_delivery_manifest(&busy_fixture.plan.manifest, &target).all_reconnected);
    assert_no_transients(&out);
}

#[tokio::test]
async fn repeated_transient_failures_are_idempotent_and_retry_eventually_publishes() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = external_video_plan(
        temp.path(),
        "retry-many",
        "重试.mov",
        "retry.mov",
        b"RETRY-SOURCE-BYTES",
        false,
    )
    .await;
    let (out, target) = make_out_dir(temp.path());
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_for_hook = attempts.clone();
    let hook: Arc<dyn cutline::export::package::DeliveryPublishHook> =
        Arc::new(move |event: &PackagePublishEvent<'_>| {
            if event.kind == PackagePublishEventKind::DuringCopyFile {
                let count = attempts_for_hook.fetch_add(1, Ordering::SeqCst);
                if count < 3 {
                    return Err(InjectedPackageFailure::new(
                        DeliveryPublishFailureKind::DiskFull,
                        "模拟连续三次写入失败",
                    ));
                }
            }
            Ok(())
        });
    for attempt in 0..3 {
        let error = publish_delivery_package_with(
            &fixture.plan,
            &target,
            DeliveryPackageOptions::new().with_hook(hook.clone()),
        )
        .unwrap_err();
        assert_eq!(error.kind(), DeliveryPublishFailureKind::DiskFull, "attempt {attempt}");
        assert!(error.retryable());
        assert!(!target.exists());
        assert_no_transients(&out);
    }
    let published = publish_delivery_package_with(
        &fixture.plan,
        &target,
        DeliveryPackageOptions::new().with_hook(hook),
    )
    .expect("fourth attempt succeeds");
    assert!(published.report.published);
    assert!(reconnect_delivery_manifest(&fixture.plan.manifest, &target).all_reconnected);
    assert_no_transients(&out);
    // A subsequent retry against the published target is a structured conflict.
    let conflict = publish_delivery_package(&fixture.plan, &target).unwrap_err();
    assert_eq!(conflict.kind(), DeliveryPublishFailureKind::OutputConflict);
    assert_no_transients(&out);
}

// ---------------------------------------------------------------------------
// Every publish stage fault injection matrix
// ---------------------------------------------------------------------------

#[tokio::test]
async fn injected_faults_at_copy_export_manifest_verify_and_rename_keep_old_intact() {
    let temp = tempfile::tempdir().unwrap();
    let old_fixture = external_video_plan(
        temp.path(),
        "matrix-old",
        "旧交付.mov",
        "old.mov",
        b"MATRIX-OLD-PACKAGE",
        false,
    )
    .await;
    let (out, target) = make_out_dir(temp.path());
    publish_delivery_package(&old_fixture.plan, &target).expect("old publish");
    let old_tree = snapshot_tree(&target);
    let old_manifest = old_fixture.plan.manifest.clone();

    let new_fixture = external_video_plan(
        temp.path(),
        "matrix-new",
        "新交付.mov",
        "new.mov",
        b"MATRIX-NEW-PACKAGE-CONTENT",
        true,
    )
    .await;
    let exports = new_fixture.exports();

    let scenarios: Vec<(&str, PackagePublishEventKind, DeliveryPublishFailureKind)> = vec![
        (
            "staging permission",
            PackagePublishEventKind::AfterStagingCreated,
            DeliveryPublishFailureKind::PermissionDenied,
        ),
        (
            "mid-copy interrupted",
            PackagePublishEventKind::DuringCopyFile,
            DeliveryPublishFailureKind::CopyInterrupted,
        ),
        (
            "after copy disk full",
            PackagePublishEventKind::AfterCopyFile,
            DeliveryPublishFailureKind::DiskFull,
        ),
        (
            "before export write disk full",
            PackagePublishEventKind::BeforeExportWrite,
            DeliveryPublishFailureKind::DiskFull,
        ),
        (
            "after manifest write permission",
            PackagePublishEventKind::AfterManifestWrite,
            DeliveryPublishFailureKind::PermissionDenied,
        ),
        (
            "verification mismatch",
            PackagePublishEventKind::AfterVerifyFile,
            DeliveryPublishFailureKind::VerificationFailed,
        ),
        (
            "rename busy",
            PackagePublishEventKind::BeforeRename,
            DeliveryPublishFailureKind::TargetBusy,
        ),
        (
            "backup move rollback",
            PackagePublishEventKind::AfterBackupMove,
            DeliveryPublishFailureKind::TargetBusy,
        ),
    ];

    for (label, event_kind, failure_kind) in scenarios {
        let hook = hook_fail_at(event_kind, failure_kind, label);
        let error = publish_delivery_package_with(
            &new_fixture.plan,
            &target,
            DeliveryPackageOptions::new()
                .with_exports(exports.clone())
                .with_replace_existing(true)
                .with_hook(hook),
        )
        .unwrap_err();
        assert_eq!(error.kind(), failure_kind, "scenario {label}");
        assert!(error.retryable(), "scenario {label} should be retryable");
        assert!(!error.report.published, "scenario {label}");
        assert_eq!(error.report.status, DeliveryPublishStatus::NotPublished);
        assert!(error.report.failure.is_some(), "scenario {label}");
        assert!(
            error.failure().backup_leftover.is_none(),
            "scenario {label} must roll back backup"
        );
        assert_eq!(snapshot_tree(&target), old_tree, "scenario {label} changed old package");
        assert_no_transients(&out);
        assert!(
            reconnect_delivery_manifest(&old_manifest, &target).all_reconnected,
            "scenario {label} broke old package reconnect"
        );
        assert_no_local_path(
            &error.to_json_pretty(),
            temp.path(),
            &format!("scenario {label} json"),
        );
        assert_no_local_path(
            &error.to_text(),
            temp.path(),
            &format!("scenario {label} text"),
        );
    }

    // After clearing the injected faults, the same plan publishes successfully.
    let published = publish_delivery_package_with(
        &new_fixture.plan,
        &target,
        DeliveryPackageOptions::new()
            .with_exports(exports)
            .with_replace_existing(true),
    )
    .expect("clean retry succeeds");
    assert!(published.report.published);
    assert!(reconnect_delivery_manifest(&new_fixture.plan.manifest, &target).all_reconnected);
    assert_no_transients(&out);
}

// ---------------------------------------------------------------------------
// Occupied target paths, parents and Unix permissions/symlinks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn occupied_targets_parent_failures_and_readonly_parent_are_retryable_structured() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = external_video_plan(
        temp.path(),
        "occupied",
        "占用.mov",
        "occupied.mov",
        b"OCCUPIED-SOURCE",
        false,
    )
    .await;
    let (out, _) = make_out_dir(temp.path());

    // Existing regular file at target path: TargetBusy retryable, bytes intact.
    let file_target = out.join("target-is-file");
    fs::write(&file_target, b"occupied-file-bytes").unwrap();
    let error = publish_delivery_package(&fixture.plan, &file_target).unwrap_err();
    assert_eq!(error.kind(), DeliveryPublishFailureKind::TargetBusy);
    assert!(error.retryable());
    assert!(!error.report.published);
    assert_eq!(fs::read(&file_target).unwrap(), b"occupied-file-bytes");
    assert_no_transients(&out);
    fs::remove_file(&file_target).unwrap();
    let retried = publish_delivery_package(&fixture.plan, &file_target).expect("retry after removing file");
    assert!(retried.report.published);
    assert!(reconnect_delivery_manifest(&fixture.plan.manifest, &file_target).all_reconnected);

    // Missing parent is structured ParentMissing (non-retryable) and leaves no files.
    let missing_parent_target = out.join("missing-parent").join("delivery");
    let error = publish_delivery_package(&fixture.plan, &missing_parent_target).unwrap_err();
    assert_eq!(error.kind(), DeliveryPublishFailureKind::ParentMissing);
    assert!(!error.retryable());
    assert!(!missing_parent_target.exists());
    assert_no_transients(&out);
    fs::create_dir_all(missing_parent_target.parent().unwrap()).unwrap();
    let retried = publish_delivery_package(&fixture.plan, &missing_parent_target)
        .expect("retry after creating parent");
    assert!(retried.report.published);
    assert!(reconnect_delivery_manifest(&fixture.plan.manifest, &missing_parent_target).all_reconnected);

    // Parent is a regular file.
    let parent_file = out.join("parent-is-file");
    fs::write(&parent_file, b"parent-file-bytes").unwrap();
    let error = publish_delivery_package(&fixture.plan, &parent_file.join("delivery")).unwrap_err();
    assert_eq!(error.kind(), DeliveryPublishFailureKind::ParentNotDirectory);
    assert!(!error.retryable());
    assert_eq!(fs::read(&parent_file).unwrap(), b"parent-file-bytes");
    assert_no_transients(&out);

    // Invalid target shape (trailing semantic "." or "..").
    let error = publish_delivery_package(&fixture.plan, &out.join("..")).unwrap_err();
    assert_eq!(error.kind(), DeliveryPublishFailureKind::InvalidTarget);
    assert!(!error.retryable());
    assert_no_transients(&out);

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};

        // Target is a symlink: TargetBusy retryable; never followed or replaced.
        let real_dir = out.join("real-dir");
        fs::create_dir_all(&real_dir).unwrap();
        fs::write(real_dir.join("keep.txt"), b"keep-real-dir").unwrap();
        let link_target = out.join("target-is-symlink");
        symlink(&real_dir, &link_target).unwrap();
        let error = publish_delivery_package(&fixture.plan, &link_target).unwrap_err();
        assert_eq!(error.kind(), DeliveryPublishFailureKind::TargetBusy);
        assert!(error.retryable());
        assert!(fs::symlink_metadata(&link_target).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(real_dir.join("keep.txt")).unwrap(), b"keep-real-dir");
        assert_eq!(entry_names(&real_dir), vec!["keep.txt".to_string()]);
        assert_no_transients(&out);
        fs::remove_file(&link_target).unwrap();
        let retried = publish_delivery_package(&fixture.plan, &link_target)
            .expect("retry after removing symlink");
        assert!(retried.report.published);
        assert!(reconnect_delivery_manifest(&fixture.plan.manifest, &link_target).all_reconnected);

        // Parent directory is a symlink: TargetUnsafe non-retryable, no writes.
        let real_parent = out.join("real-parent");
        fs::create_dir_all(&real_parent).unwrap();
        let parent_link = out.join("parent-link");
        symlink(&real_parent, &parent_link).unwrap();
        let error = publish_delivery_package(&fixture.plan, &parent_link.join("delivery")).unwrap_err();
        assert_eq!(error.kind(), DeliveryPublishFailureKind::TargetUnsafe);
        assert!(!error.retryable());
        assert!(entry_names(&real_parent).is_empty());
        assert!(fs::symlink_metadata(&parent_link).unwrap().file_type().is_symlink());
        assert_no_transients(&out);

        // Read-only parent directory: TargetBusy retryable, then success after chmod.
        let readonly_parent = out.join("readonly-parent");
        fs::create_dir_all(&readonly_parent).unwrap();
        fs::set_permissions(&readonly_parent, fs::Permissions::from_mode(0o555)).unwrap();
        let readonly_target = readonly_parent.join("delivery");
        let result = publish_delivery_package(&fixture.plan, &readonly_target);
        fs::set_permissions(&readonly_parent, fs::Permissions::from_mode(0o755)).unwrap();
        let error = result.expect_err("read-only parent must fail");
        assert_eq!(error.kind(), DeliveryPublishFailureKind::TargetBusy);
        assert!(error.retryable());
        assert!(!readonly_target.exists());
        assert!(entry_names(&readonly_parent).is_empty());
        let retried = publish_delivery_package(&fixture.plan, &readonly_target)
            .expect("retry after restoring parent permissions");
        assert!(retried.report.published);
        assert!(reconnect_delivery_manifest(&fixture.plan.manifest, &readonly_target).all_reconnected);
        assert_no_transients(&out);
    }
}

// ---------------------------------------------------------------------------
// Per-target status, export validation and determinism
// ---------------------------------------------------------------------------

#[tokio::test]
async fn target_status_is_file_only_honest_and_reports_deterministic_without_abs_paths() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = external_video_plan(
        temp.path(),
        "targets",
        "目标状态.mov",
        "targets.mov",
        b"TARGET-STATUS-BYTES",
        true,
    )
    .await;
    let exports = fixture.exports();
    let (out, _) = make_out_dir(temp.path());
    let target_one = out.join("pkg-one");
    let target_two = out.join("pkg-two");

    let first = publish_delivery_package_with(
        &fixture.plan,
        &target_one,
        DeliveryPackageOptions::new().with_exports(exports.clone()),
    )
    .expect("publish target one");
    let second = publish_delivery_package_with(
        &fixture.plan,
        &target_two,
        DeliveryPackageOptions::new().with_exports(exports.clone()),
    )
    .expect("publish target two");
    assert_eq!(first.report, second.report, "report must be deterministic and path-free");
    assert_eq!(
        first.report.to_json_pretty(),
        second.report.to_json_pretty()
    );
    assert_eq!(first.report.to_text(), second.report.to_text());
    for relative in [
        DELIVERY_MANIFEST_FILENAME,
        DELIVERY_FCPXML_RELATIVE_PATH,
        DELIVERY_SRT_RELATIVE_PATH,
        DELIVERY_PUBLISH_REPORT_JSON,
        DELIVERY_PUBLISH_REPORT_TEXT,
        DELIVERY_RECONNECT_REPORT_JSON,
        DELIVERY_RECONNECT_REPORT_TEXT,
    ] {
        if relative == DELIVERY_FCPXML_RELATIVE_PATH {
            continue;
        }
        assert_eq!(
            fs::read(target_one.join(relative)).unwrap(),
            fs::read(target_two.join(relative)).unwrap(),
            "deterministic package file {relative}"
        );
    }

    let report = parse_publish_report(&target_one.join(DELIVERY_PUBLISH_REPORT_JSON));
    assert_eq!(report, first.report);
    assert_eq!(report.targets.len(), 3);
    let targets: BTreeMap<DeliveryTargetId, _> = report
        .targets
        .iter()
        .map(|target| (target.target, target.clone()))
        .collect();
    assert_eq!(
        report
            .targets
            .iter()
            .map(|target| target.target)
            .collect::<Vec<_>>(),
        vec![
            DeliveryTargetId::FinalCutPro,
            DeliveryTargetId::PremierePro,
            DeliveryTargetId::CapCut
        ]
    );

    let fcp = targets.get(&DeliveryTargetId::FinalCutPro).unwrap();
    assert_eq!(fcp.support, DeliveryTargetSupport::SupportedFileOnly);
    assert_eq!(fcp.mode, DeliveryTargetMode::AutomaticFileOnly);
    assert_eq!(fcp.reopen, DeliveryReopenStatus::Unverified);
    assert_eq!(
        fcp.generated_files,
        vec![
            DELIVERY_FCPXML_RELATIVE_PATH.to_string(),
            DELIVERY_SRT_RELATIVE_PATH.to_string()
        ]
    );
    assert_eq!(fcp.file_checks.len(), 2);
    assert!(fcp.file_checks.iter().all(|check| check.valid));
    let fcpxml_check = fcp
        .file_checks
        .iter()
        .find(|check| check.format == DeliveryExportFormat::Fcpxml)
        .unwrap();
    assert!(fcpxml_check.summary.contains("XML 良构"), "{}", fcpxml_check.summary);
    assert!(
        fcpxml_check
            .details
            .iter()
            .any(|detail| detail.contains("XML 良构") || detail.contains("实体")),
        "{:?}",
        fcpxml_check.details
    );
    assert!(
        fcp.file_checks
            .iter()
            .all(|check| !check.summary.contains("轻量") && !check.summary.contains("基本良构")),
        "report wording must not claim a weaker/different check"
    );
    assert!(!fcp.automatic.is_empty());
    assert!(
        fcp.manual
            .iter()
            .any(|step| step.contains("Final Cut Pro") && step.contains("手动"))
    );
    assert!(
        fcp.unsupported
            .iter()
            .any(|item| item.contains("fcpxmld") || item.contains("资源库"))
    );
    assert!(
        fcp.unsupported
            .iter()
            .any(|item| item.contains("未在本环境验证"))
    );

    let premiere = targets.get(&DeliveryTargetId::PremierePro).unwrap();
    assert_eq!(premiere.support, DeliveryTargetSupport::ManualOnly);
    assert_eq!(premiere.mode, DeliveryTargetMode::Manual);
    assert_eq!(premiere.reopen, DeliveryReopenStatus::Unverified);
    assert_eq!(
        premiere.generated_files,
        vec![DELIVERY_SRT_RELATIVE_PATH.to_string()],
        "Premiere must not claim FCPXML import support"
    );
    assert!(premiere.file_checks.iter().all(|check| check.format == DeliveryExportFormat::Srt));
    assert!(
        premiere.unsupported.iter().any(|item| item.contains(".prproj")),
        "{:?}",
        premiere.unsupported
    );
    assert!(
        premiere.unsupported.iter().any(|item| item.contains("XMEML")),
        "{:?}",
        premiere.unsupported
    );
    assert!(premiere.manual.iter().any(|step| step.contains("SRT")));
    assert!(!premiere.unsupported.is_empty());

    let capcut = targets.get(&DeliveryTargetId::CapCut).unwrap();
    assert_eq!(capcut.support, DeliveryTargetSupport::Unsupported);
    assert_eq!(capcut.mode, DeliveryTargetMode::Unsupported);
    assert_eq!(capcut.reopen, DeliveryReopenStatus::Unsupported);
    assert!(capcut.generated_files.is_empty());
    assert!(capcut.file_checks.is_empty());
    assert!(capcut.automatic.is_empty());
    assert!(
        capcut
            .unsupported
            .iter()
            .any(|item| item.contains("剪映") || item.contains("CapCut"))
    );
    assert!(!capcut.unsupported.is_empty());

    let report_json = report.to_json_pretty();
    for expected in ["\"final_cut_pro\"", "\"premiere_pro\"", "\"capcut\""] {
        assert!(report_json.contains(expected), "missing {expected} in {report_json}");
    }
    assert!(report_json.contains("\"supported_file_only\""));
    assert!(report_json.contains("\"manual_only\""));
    assert!(report_json.contains("\"unverified\""));
    assert!(report_json.contains("\"unsupported\""));
    assert!(!report_json.to_ascii_lowercase().contains("native_project_verified"));

    let compat = parse_compat_report(&target_one.join(DELIVERY_RECONNECT_REPORT_JSON));
    assert_eq!(compat.targets, report.targets);
    assert!(compat.reconnect.all_reconnected);
    assert_eq!(compat.reconnect.entries.len(), 1);
    assert_eq!(compat.reconnect.entries[0].status, DeliveryReconnectStatus::Matched);

    // No local absolute paths in portable package JSON/text (FCPXML content is
    // the documented exception because the existing renderer emits file:// URIs).
    for relative in [
        DELIVERY_MANIFEST_FILENAME,
        DELIVERY_PUBLISH_REPORT_JSON,
        DELIVERY_PUBLISH_REPORT_TEXT,
        DELIVERY_RECONNECT_REPORT_JSON,
        DELIVERY_RECONNECT_REPORT_TEXT,
    ] {
        let text = fs::read_to_string(target_one.join(relative)).unwrap();
        assert_no_local_path(&text, temp.path(), relative);
    }

    // Package without exports: FCP is unsupported for this package, Premiere
    // stays manual with no SRT, CapCut stays unsupported; package still reconnects.
    let no_exports_target = out.join("pkg-no-exports");
    let no_exports = publish_delivery_package(&fixture.plan, &no_exports_target)
        .expect("publish without exports");
    assert!(no_exports.report.published);
    let no_exports_targets: BTreeMap<DeliveryTargetId, _> = no_exports
        .report
        .targets
        .iter()
        .map(|target| (target.target, target.clone()))
        .collect();
    let fcp_none = no_exports_targets.get(&DeliveryTargetId::FinalCutPro).unwrap();
    assert_eq!(fcp_none.support, DeliveryTargetSupport::Unsupported);
    assert_eq!(fcp_none.mode, DeliveryTargetMode::Unsupported);
    assert_eq!(fcp_none.reopen, DeliveryReopenStatus::Unsupported);
    assert!(fcp_none.generated_files.is_empty());
    let premiere_none = no_exports_targets.get(&DeliveryTargetId::PremierePro).unwrap();
    assert_eq!(premiere_none.mode, DeliveryTargetMode::Manual);
    assert!(premiere_none.generated_files.is_empty());
    assert!(!premiere_none.unsupported.is_empty());
    let capcut_none = no_exports_targets.get(&DeliveryTargetId::CapCut).unwrap();
    assert_eq!(capcut_none.mode, DeliveryTargetMode::Unsupported);
    assert!(!no_exports_target.join("exports").exists());
    assert!(reconnect_delivery_manifest(&fixture.plan.manifest, &no_exports_target).all_reconnected);

    // Invalid export texts fail before staging and never create a target.
    let bad_target = out.join("bad-export");
    let bad_xml_error = publish_delivery_package_with(
        &fixture.plan,
        &bad_target,
        DeliveryPackageOptions::new().with_exports(
            DeliveryPackageExports::new().with_fcpxml("<fcpxml version=\"1.10\"><resources>"),
        ),
    )
    .unwrap_err();
    assert_eq!(bad_xml_error.kind(), DeliveryPublishFailureKind::InvalidExport);
    assert!(!bad_xml_error.retryable());
    assert!(!bad_target.exists());
    assert_no_transients(&out);
    assert_eq!(bad_xml_error.report.export_checks.len(), 1);
    assert!(!bad_xml_error.report.export_checks[0].valid);

    let bad_srt_error = publish_delivery_package_with(
        &fixture.plan,
        &bad_target,
        DeliveryPackageOptions::new().with_exports(
            DeliveryPackageExports::new()
                .with_srt("1\n00:00:02,000 --> 00:00:01,000\n结束早于开始\n"),
        ),
    )
    .unwrap_err();
    assert_eq!(bad_srt_error.kind(), DeliveryPublishFailureKind::InvalidExport);
    assert!(!bad_target.exists());
    assert_no_transients(&out);

    // Direct lightweight validators: reject external declarations/malformed SRT.
    assert!(validate_fcpxml_export_text("<fcpxml version=\"1.10\"><resources/></fcpxml>").is_ok());
    assert!(
        validate_fcpxml_export_text(
            "<!DOCTYPE fcpxml SYSTEM \"http://127.0.0.1:9/evil.dtd\"><fcpxml version=\"1.10\"/>"
        )
        .is_err()
    );
    assert!(validate_fcpxml_export_text("<notfcpxml version=\"1.10\"/>").is_err());
    assert!(validate_fcpxml_export_text("<fcpxml><a></b></fcpxml>").is_err());
    assert!(validate_srt_export_text("").is_ok());
    assert_eq!(
        validate_srt_export_text("1\n00:00:00,000 --> 00:00:01,500\n你好\n")
            .unwrap()
            .cue_count,
        1
    );
    assert!(validate_srt_export_text("1\n00:61:00,000 --> 00:62:00,000\nbad\n").is_err());
}

// ---------------------------------------------------------------------------
// Negative manifest/source/edge cases
// ---------------------------------------------------------------------------

#[tokio::test]
async fn invalid_manifests_missing_refs_and_source_mutations_fail_structurally() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = external_video_plan(
        temp.path(),
        "neg",
        "反例.mov",
        "neg.mov",
        b"NEGATIVE-SOURCE-BYTES",
        false,
    )
    .await;
    let (out, _) = make_out_dir(temp.path());
    let original_entry = fixture.plan.manifest.entries[0].clone();
    let _ = &original_entry;
    let base_target = out.join("neg-target");

    // Invalid options: no staging, structured error.
    let err = publish_delivery_package_with(
        &fixture.plan,
        &base_target,
        DeliveryPackageOptions::new().with_file_mode(0o1000),
    )
    .unwrap_err();
    assert_eq!(err.kind(), DeliveryPublishFailureKind::InvalidOptions);
    assert!(!base_target.exists());
    let err = publish_delivery_package_with(
        &fixture.plan,
        &base_target,
        DeliveryPackageOptions::new().with_request_id(" padded "),
    )
    .unwrap_err();
    assert_eq!(err.kind(), DeliveryPublishFailureKind::InvalidOptions);
    assert_no_transients(&out);

    // Manifest schema mismatch.
    let mut bad_schema = fixture.plan.clone();
    bad_schema.manifest.schema_version = 99;
    let err = publish_delivery_package(&bad_schema, &base_target).unwrap_err();
    assert_eq!(err.kind(), DeliveryPublishFailureKind::InvalidManifest);
    assert!(!err.retryable());
    assert!(!base_target.exists());
    assert_no_transients(&out);

    // Duplicate path / invalid hash / traversal / reserved path / control path.
    for (label, mutate) in [
        (
            "duplicate path",
            (|plan: &mut DeliveryCollectionPlan| {
                let mut copy = plan.manifest.entries[0].clone();
                copy.id = "video-duplicate-id".into();
                plan.manifest.entries.push(copy);
            }) as fn(&mut DeliveryCollectionPlan),
        ),
        (
            "bad sha",
            (|plan| plan.manifest.entries[0].sha256 = "xyz".into()) as fn(&mut DeliveryCollectionPlan),
        ),
        (
            "traversal",
            (|plan| plan.manifest.entries[0].relative_path = "../escape.mov".into())
                as fn(&mut DeliveryCollectionPlan),
        ),
        (
            "backslash",
            (|plan| plan.manifest.entries[0].relative_path = "media\\escape.mov".into())
                as fn(&mut DeliveryCollectionPlan),
        ),
        (
            "reserved manifest path",
            (|plan| plan.manifest.entries[0].relative_path = DELIVERY_MANIFEST_FILENAME.into())
                as fn(&mut DeliveryCollectionPlan),
        ),
        (
            "reserved exports path",
            (|plan| plan.manifest.entries[0].relative_path = DELIVERY_FCPXML_RELATIVE_PATH.into())
                as fn(&mut DeliveryCollectionPlan),
        ),
        (
            "control path",
            (|plan| plan.manifest.entries[0].relative_path = "media/a\nb.mov".into())
                as fn(&mut DeliveryCollectionPlan),
        ),
    ] {
        let mut mutated = fixture.plan.clone();
        mutate(&mut mutated);
        let err = publish_delivery_package(&mutated, &base_target).unwrap_err();
        assert_eq!(err.kind(), DeliveryPublishFailureKind::InvalidManifest, "case {label}");
        assert!(!err.retryable(), "case {label}");
        assert!(!base_target.exists(), "case {label}");
        assert_no_transients(&out);
        assert_no_local_path(&err.to_json_pretty(), temp.path(), label);
    }

    // Unresolved dangling reference vs missing source classification.
    let mut dangling = fixture.plan.clone();
    dangling.manifest.unresolved_sources.push(DeliveryUnresolvedSource {
        id: "unresolved-dangling-video-x".into(),
        kind: SnapshotMaterialKind::Video,
        logical_name: "悬空".into(),
        original_name: "悬空".into(),
        material_id: Uuid::from_u128(0xdead),
        reference_count: 1,
        referrers: Vec::new(),
        reason: DeliveryUnresolvedReason::DanglingReference,
        message: "悬空引用".into(),
        recovery_steps: vec!["修复引用".into()],
    });
    let err = publish_delivery_package(&dangling, &base_target).unwrap_err();
    assert_eq!(err.kind(), DeliveryPublishFailureKind::InvalidManifest);
    assert!(!base_target.exists());

    let mut missing_unresolved = fixture.plan.clone();
    missing_unresolved.manifest.unresolved_sources.push(DeliveryUnresolvedSource {
        id: "unresolved-video-y".into(),
        kind: SnapshotMaterialKind::Video,
        logical_name: "缺失".into(),
        original_name: "missing.mov".into(),
        material_id: Uuid::from_u128(0xbeef),
        reference_count: 1,
        referrers: Vec::new(),
        reason: DeliveryUnresolvedReason::MissingSource,
        message: "源缺失".into(),
        recovery_steps: vec!["恢复源文件".into()],
    });
    let err = publish_delivery_package(&missing_unresolved, &base_target).unwrap_err();
    assert_eq!(err.kind(), DeliveryPublishFailureKind::SourceMissing);
    assert!(err.retryable());
    assert!(!base_target.exists());
    assert_no_transients(&out);

    // Missing source mapping in plan.sources.
    let mut missing_mapping = fixture.plan.clone();
    missing_mapping.sources.clear();
    let err = publish_delivery_package(&missing_mapping, &base_target).unwrap_err();
    assert_eq!(err.kind(), DeliveryPublishFailureKind::SourceMissing);
    assert!(!base_target.exists());
    assert_no_transients(&out);

    // Source content changed (same size): SourceChanged, retry after restore.
    let source_path = fixture.source_path(&fixture.plan.manifest.entries[0]);
    fs::write(&source_path, b"CHANGED-SOURCE-BYTES-X").unwrap(); // same length as original
    let err = publish_delivery_package(&fixture.plan, &base_target).unwrap_err();
    assert_eq!(err.kind(), DeliveryPublishFailureKind::SourceChanged);
    assert!(err.retryable());
    assert!(!base_target.exists());
    assert_no_transients(&out);
    fs::write(&source_path, b"CHANGED-SHORT").unwrap();
    let err = publish_delivery_package(&fixture.plan, &base_target).unwrap_err();
    assert_eq!(err.kind(), DeliveryPublishFailureKind::SourceChanged);
    assert_no_transients(&out);
    fs::write(&source_path, b"NEGATIVE-SOURCE-BYTES").unwrap();
    let recovered = publish_delivery_package(&fixture.plan, &base_target).expect("restored source publishes");
    assert!(recovered.report.published);
    assert!(reconnect_delivery_manifest(&fixture.plan.manifest, &base_target).all_reconnected);
    assert_no_transients(&out);

    // Source is no longer a regular file (directory) -> SourceNotRegular.
    let dir_fixture = external_video_plan(
        temp.path(),
        "neg-dir",
        "目录源.mov",
        "dir-source.mov",
        b"TEMP-FILE",
        false,
    )
    .await;
    let dir_source_path = dir_fixture.source_path(&dir_fixture.plan.manifest.entries[0]);
    fs::remove_file(&dir_source_path).unwrap();
    fs::create_dir_all(&dir_source_path).unwrap();
    let err = publish_delivery_package(&dir_fixture.plan, &out.join("dir-target")).unwrap_err();
    assert_eq!(err.kind(), DeliveryPublishFailureKind::SourceNotRegular);
    assert!(err.retryable());
    assert!(!out.join("dir-target").exists());
    assert_no_transients(&out);

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        // Source replaced by a symlink with matching bytes must not be followed.
        let link_fixture = external_video_plan(
            temp.path(),
            "neg-link",
            "链接源.mov",
            "link-source.mov",
            b"SYMLINK-SOURCE-BYTES",
            false,
        )
        .await;
        let link_source_path = link_fixture.source_path(&link_fixture.plan.manifest.entries[0]);
        let outside = temp.path().join("outside-same-bytes.mov");
        fs::write(&outside, b"SYMLINK-SOURCE-BYTES").unwrap();
        fs::remove_file(&link_source_path).unwrap();
        symlink(&outside, &link_source_path).unwrap();
        let link_target = out.join("link-source-target");
        let err = publish_delivery_package(&link_fixture.plan, &link_target).unwrap_err();
        assert_eq!(err.kind(), DeliveryPublishFailureKind::SourceNotRegular);
        assert!(err.retryable());
        assert!(!link_target.exists());
        assert_eq!(fs::read(&outside).unwrap(), b"SYMLINK-SOURCE-BYTES");
        assert_no_transients(&out);
        fs::remove_file(&link_source_path).unwrap();
        fs::write(&link_source_path, b"SYMLINK-SOURCE-BYTES").unwrap();
        let recovered = publish_delivery_package(&link_fixture.plan, &link_target)
            .expect("regular source retry succeeds");
        assert!(recovered.report.published);
        assert!(reconnect_delivery_manifest(&link_fixture.plan.manifest, &link_target).all_reconnected);
    }
}

#[tokio::test]
async fn empty_zero_byte_control_character_and_foreign_staging_edge_cases_do_not_panic() {
    let temp = tempfile::tempdir().unwrap();
    let (out, _) = make_out_dir(temp.path());

    // Zero-byte source: valid empty SHA-256 and successful reconnect.
    let zero_fixture = external_video_plan(
        temp.path(),
        "zero",
        "零字节.mov",
        "zero.mov",
        b"",
        false,
    )
    .await;
    let zero_target = out.join("zero-target");
    let zero_published = publish_delivery_package(&zero_fixture.plan, &zero_target)
        .expect("zero-byte source publishes");
    assert!(zero_published.report.published);
    let zero_entry = &zero_fixture.plan.manifest.entries[0];
    assert_eq!(zero_entry.size_bytes, 0);
    assert_eq!(zero_entry.sha256, sha256_hex(b""));
    assert_eq!(fs::read(zero_target.join(&zero_entry.relative_path)).unwrap(), Vec::<u8>::new());
    assert!(reconnect_delivery_manifest(&zero_fixture.plan.manifest, &zero_target).all_reconnected);

    // Empty manifest (zero entries, no exports) publishes and reconnects.
    let empty_plan = DeliveryCollectionPlan {
        manifest: DeliveryManifest {
            schema_version: 1,
            project_id: Uuid::from_u128(0x9001),
            project_name: "空包".into(),
            revision_id: Uuid::from_u128(0x9002),
            revision_number: 1,
            entries: Vec::new(),
            unresolved_sources: Vec::new(),
        },
        sources: BTreeMap::new(),
    };
    let empty_target = out.join("empty-target");
    let empty_published = publish_delivery_package(&empty_plan, &empty_target)
        .expect("empty package publishes");
    assert!(empty_published.report.published);
    assert_eq!(empty_published.report.files.len(), 1);
    assert_eq!(empty_published.report.files[0].relative_path, DELIVERY_MANIFEST_FILENAME);
    let empty_report = reconnect_delivery_manifest(&empty_plan.manifest, &empty_target);
    assert!(empty_report.all_reconnected);
    assert!(empty_report.entries.is_empty());
    assert_no_transients(&out);

    // Long control-character logical/project names: no panic, text report
    // escapes newlines/control chars so they cannot forge report lines.
    let control_source = temp.path().join("control-source.mov");
    let control_bytes = b"CONTROL-NAME-BYTES";
    fs::write(&control_source, control_bytes).unwrap();
    let control_id = "video-0123456789abcdef0123456789abcdef";
    let long_logical = format!("控制\n伪造: 已发布\u{1b}{}", "很长的名称".repeat(30));
    let control_plan = DeliveryCollectionPlan {
        manifest: DeliveryManifest {
            schema_version: 1,
            project_id: Uuid::from_u128(0x9101),
            project_name: "项目\n伪造: 已发布\u{7}".into(),
            revision_id: Uuid::from_u128(0x9102),
            revision_number: 3,
            entries: vec![DeliveryEntry {
                id: control_id.into(),
                kind: SnapshotMaterialKind::Video,
                logical_name: long_logical.clone(),
                original_name: "control-source.mov".into(),
                relative_path: "media/Control-0123456789abcdef0123456789abcdef.mov".into(),
                size_bytes: control_bytes.len() as u64,
                sha256: sha256_hex(control_bytes),
                reference_count: 1,
                referrers: Vec::new(),
                material_ids: vec![Uuid::from_u128(0x9103)],
            }],
            unresolved_sources: Vec::new(),
        },
        sources: BTreeMap::from([(control_id.to_string(), control_source)]),
    };
    let control_target = out.join("control-target");
    let control_published = publish_delivery_package(&control_plan, &control_target)
        .expect("control-character names publish safely");
    assert!(control_published.report.published);
    assert!(reconnect_delivery_manifest(&control_plan.manifest, &control_target).all_reconnected);
    let text = control_published.report.to_text();
    assert!(!text.contains("\n伪造: 已发布"), "{text}");
    assert!(text.contains("\\n伪造: 已发布"), "{text}");
    let json = control_published.report.to_json_pretty();
    let parsed: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["published"], Value::Bool(true));
    let package_manifest: DeliveryManifest =
        serde_json::from_slice(&fs::read(control_target.join(DELIVERY_MANIFEST_FILENAME)).unwrap())
            .unwrap();
    assert_eq!(package_manifest.entries[0].logical_name, long_logical);
    assert!(validate_fcpxml_export_text("").is_err());

    // Foreign/pre-existing staging-looking directory is never reused or deleted.
    let foreign_staging = out.join(format!(
        "{DELIVERY_STAGING_PREFIX}0123456789abcdef-0123456789abcdef0123456789abcdef.tmp"
    ));
    fs::create_dir_all(&foreign_staging).unwrap();
    fs::write(foreign_staging.join("sentinel"), b"foreign-staging-keep").unwrap();
    let foreign_target = out.join("foreign-test-target");
    let foreign_fixture = external_video_plan(
        temp.path(),
        "foreign",
        "外来暂存冲突.mov",
        "foreign.mov",
        b"FOREIGN-STAGING-TEST",
        false,
    )
    .await;
    let published = publish_delivery_package(&foreign_fixture.plan, &foreign_target)
        .expect("interesting staging name conflict still publishes");
    assert!(published.report.published);
    assert!(foreign_staging.is_dir());
    assert_eq!(fs::read(foreign_staging.join("sentinel")).unwrap(), b"foreign-staging-keep");
    let foreign_name = foreign_staging
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(
        transient_entries(&out)
            .iter()
            .all(|name| name == &foreign_name),
        "only the foreign staging dir may remain"
    );
    // Failure cleanup also leaves the foreign staging directory untouched.
    let failing_target = out.join("foreign-failing-target");
    let failing_hook = hook_fail_at(
        PackagePublishEventKind::BeforeCopyFile,
        DeliveryPublishFailureKind::SourceMissing,
        "模拟源缺失",
    );
    let error = publish_delivery_package_with(
        &foreign_fixture.plan,
        &failing_target,
        DeliveryPackageOptions::new().with_hook(failing_hook),
    )
    .unwrap_err();
    assert_eq!(error.kind(), DeliveryPublishFailureKind::SourceMissing);
    assert!(!failing_target.exists());
    assert!(foreign_staging.is_dir());
    assert_eq!(fs::read(foreign_staging.join("sentinel")).unwrap(), b"foreign-staging-keep");
    assert_eq!(
        transient_entries(&out)
            .into_iter()
            .filter(|name| name != &foreign_name)
            .collect::<Vec<_>>(),
        Vec::<String>::new()
    );
    fs::remove_dir_all(&foreign_staging).unwrap();

    // Invalid target shapes do not panic.
    for invalid in [PathBuf::new(), PathBuf::from("."), PathBuf::from("/")] {
        let err = publish_delivery_package(&empty_plan, &invalid).unwrap_err();
        assert!(
            matches!(
                err.kind(),
                DeliveryPublishFailureKind::InvalidTarget
                    | DeliveryPublishFailureKind::ParentNotDirectory
            ),
            "unexpected kind for {:?}: {:?}",
            invalid,
            err.kind()
        );
        assert!(!err.report.published);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn undeletable_staging_cleanup_failure_is_reported_without_absolute_paths() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let fixture = external_video_plan(
        temp.path(),
        "cleanup-fail",
        "清理失败.mov",
        "cleanup.mov",
        b"CLEANUP-FAILURE-SOURCE",
        false,
    )
    .await;
    let (out, target) = make_out_dir(temp.path());
    let cleanup_hook: Arc<dyn cutline::export::package::DeliveryPublishHook> =
        Arc::new(move |event: &PackagePublishEvent<'_>| {
            if event.kind == PackagePublishEventKind::AfterCopyFile {
                let staging = event.staging_dir.expect("staging dir");
                fs::set_permissions(staging, fs::Permissions::from_mode(0o500)).unwrap();
                return Err(InjectedPackageFailure::new(
                    DeliveryPublishFailureKind::DiskFull,
                    "模拟写入后磁盘空间不足",
                ));
            }
            Ok(())
        });
    let error = publish_delivery_package_with(
        &fixture.plan,
        &target,
        DeliveryPackageOptions::new().with_hook(cleanup_hook),
    )
    .unwrap_err();
    assert_eq!(error.kind(), DeliveryPublishFailureKind::DiskFull);
    assert!(!error.report.published);
    let leftover = error
        .failure()
        .staging_leftover
        .clone()
        .expect("undeletable staging must be reported");
    assert!(leftover.starts_with(DELIVERY_STAGING_PREFIX), "{leftover}");
    assert!(!leftover.contains('/'), "leftover must be a relative name: {leftover}");
    assert_eq!(
        error
            .report
            .steps
            .iter()
            .find(|step| step.step == cutline::export::package::DeliveryPublishStepId::Cleanup)
            .unwrap()
            .status,
        cutline::export::package::DeliveryPublishStepStatus::Failed
    );
    assert_no_local_path(&error.to_json_pretty(), temp.path(), "cleanup failure json");
    assert_no_local_path(&error.to_text(), temp.path(), "cleanup failure text");
    assert!(!target.exists());
    let leftovers = transient_entries(&out);
    assert_eq!(leftovers, vec![leftover.clone()]);
    // Restore permissions and remove the test-created leftover manually.
    let leftover_path = out.join(&leftover);
    assert!(leftover_path.is_dir());
    fs::set_permissions(&leftover_path, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir_all(&leftover_path).unwrap();
    assert_no_transients(&out);
}

// ---------------------------------------------------------------------------
// Concurrent same-target publish
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrent_publish_same_target_yields_one_complete_package_and_one_conflict() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = external_video_plan(
        temp.path(),
        "concurrent",
        "并发.mov",
        "concurrent.mov",
        &deterministic_bytes(11, 80 * 1024),
        false,
    )
    .await;
    let (out, target) = make_out_dir(temp.path());
    let barrier = Arc::new(Barrier::new(2));

    let mut handles = Vec::new();
    for _ in 0..2 {
        let plan = fixture.plan.clone();
        let target = target.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            let hook: Arc<dyn cutline::export::package::DeliveryPublishHook> =
                Arc::new(move |event: &PackagePublishEvent<'_>| {
                    if event.kind == PackagePublishEventKind::BeforeRename {
                        barrier.wait();
                    }
                    Ok(())
                });
            publish_delivery_package_with(
                &plan,
                &target,
                DeliveryPackageOptions::new().with_hook(hook),
            )
        }));
    }
    let mut successes = Vec::new();
    let mut failures = Vec::new();
    for handle in handles {
        match handle.join().expect("worker thread") {
            Ok(published) => successes.push(published),
            Err(error) => failures.push(error),
        }
    }
    assert_eq!(successes.len(), 1, "exactly one publisher may win");
    assert_eq!(failures.len(), 1, "the other publisher must get a structured conflict");
    assert!(successes[0].report.published);
    let failure = &failures[0];
    assert_eq!(failure.kind(), DeliveryPublishFailureKind::OutputConflict);
    assert!(!failure.retryable());
    assert!(!failure.report.published);
    assert!(failure.failure().staging_leftover.is_none());
    assert!(failure.failure().backup_leftover.is_none());

    // Final package is complete and unique; no torn files or staging remnants.
    assert_no_transients(&out);
    assert_eq!(entry_names(&out), vec!["delivery-package".to_string()]);
    let reconnect = reconnect_delivery_manifest(&fixture.plan.manifest, &target);
    assert!(reconnect.all_reconnected, "{reconnect:?}");
    for entry in &reconnect.entries {
        assert_eq!(entry.status, DeliveryReconnectStatus::Matched);
        assert_eq!(
            sha256_hex(&fs::read(entry.resolved_path.as_ref().unwrap()).unwrap()),
            entry.expected_sha256
        );
    }
    let report = parse_publish_report(&target.join(DELIVERY_PUBLISH_REPORT_JSON));
    assert!(report.published);
    assert!(report.failure.is_none());
}

// ---------------------------------------------------------------------------
// Panic / cancellation Drop guard and manual FCPXML verification sample
// ---------------------------------------------------------------------------

#[tokio::test]
async fn panicking_hook_unwinds_through_staging_drop_guard_and_retry_succeeds() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = external_video_plan(
        temp.path(),
        "panic-hook",
        "中断.mov",
        "panic.mov",
        b"PANIC-HOOK-SOURCE-BYTES",
        false,
    )
    .await;
    let (out, target) = make_out_dir(temp.path());
    let hook: Arc<dyn cutline::export::package::DeliveryPublishHook> =
        Arc::new(|event: &PackagePublishEvent<'_>| {
            if event.kind == PackagePublishEventKind::DuringCopyFile {
                panic!("模拟发布中途取消/崩溃");
            }
            Ok(())
        });
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        publish_delivery_package_with(
            &fixture.plan,
            &target,
            DeliveryPackageOptions::new().with_hook(hook),
        )
    }));
    assert!(result.is_err(), "panic must unwind");
    assert!(!target.exists(), "unfinished package must not be published");
    assert_no_transients(&out);
    let retried = publish_delivery_package(&fixture.plan, &target)
        .expect("retry after unwinding succeeds");
    assert!(retried.report.published);
    assert!(reconnect_delivery_manifest(&fixture.plan.manifest, &target).all_reconnected);
    assert_no_transients(&out);
}

#[tokio::test]
async fn replace_existing_after_backup_move_panic_restores_old_package_and_retries() {
    let temp = tempfile::tempdir().unwrap();
    let old_fixture = external_video_plan(
        temp.path(),
        "panic-backup-old",
        "旧包.mov",
        "old.mov",
        b"PANIC-BACKUP-OLD-PACKAGE",
        false,
    )
    .await;
    let (out, target) = make_out_dir(temp.path());
    publish_delivery_package(&old_fixture.plan, &target).expect("old publish");
    let old_tree = snapshot_tree(&target);
    let old_manifest = old_fixture.plan.manifest.clone();

    let new_fixture = external_video_plan(
        temp.path(),
        "panic-backup-new",
        "新包.mov",
        "new.mov",
        b"PANIC-BACKUP-NEW-PACKAGE",
        false,
    )
    .await;
    let panic_hook: Arc<dyn cutline::export::package::DeliveryPublishHook> =
        Arc::new(|event: &PackagePublishEvent<'_>| {
            if event.kind == PackagePublishEventKind::AfterBackupMove {
                panic!("模拟备份移动后取消/崩溃");
            }
            Ok(())
        });
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        publish_delivery_package_with(
            &new_fixture.plan,
            &target,
            DeliveryPackageOptions::new()
                .with_replace_existing(true)
                .with_hook(panic_hook),
        )
    }));
    assert!(result.is_err(), "panic must unwind");
    assert_eq!(
        snapshot_tree(&target),
        old_tree,
        "BackupGuard Drop must restore the old package after panic"
    );
    assert_no_transients(&out);
    assert_eq!(entry_names(&out), vec!["delivery-package".to_string()]);
    assert!(reconnect_delivery_manifest(&old_manifest, &target).all_reconnected);

    let retried = publish_delivery_package_with(
        &new_fixture.plan,
        &target,
        DeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect("retry replace after panic succeeds");
    assert!(retried.replaced_existing);
    assert!(retried.report.published);
    assert!(retried.report.backup_leftover.is_none());
    assert!(retried.report.warnings.is_empty());
    assert!(reconnect_delivery_manifest(&new_fixture.plan.manifest, &target).all_reconnected);
    assert_no_transients(&out);
}

#[cfg(unix)]
#[tokio::test]
async fn replace_existing_backup_cleanup_failure_is_disclosed_inside_package_reports() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let old_fixture = external_video_plan(
        temp.path(),
        "cleanup-report-old",
        "旧交付.mov",
        "old.mov",
        b"OLD-PACKAGE-FOR-CLEANUP-REPORT",
        false,
    )
    .await;
    let (out, target) = make_out_dir(temp.path());
    publish_delivery_package(&old_fixture.plan, &target).expect("old publish");
    let old_tree = snapshot_tree(&target);

    // Make the old package root non-writable so old-backup deletion fails;
    // preflight must refuse before partially deleting any old file.
    fs::set_permissions(&target, fs::Permissions::from_mode(0o555)).unwrap();
    let new_fixture = external_video_plan(
        temp.path(),
        "cleanup-report-new",
        "新交付.mov",
        "new.mov",
        b"NEW-PACKAGE-FOR-CLEANUP-REPORT",
        false,
    )
    .await;
    let published = publish_delivery_package_with(
        &new_fixture.plan,
        &target,
        DeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect("new package still publishes when old backup cleanup fails");
    assert!(published.replaced_existing);
    assert!(published.report.published);
    assert_eq!(published.report.status, DeliveryPublishStatus::Published);
    assert!(published.report.failure.is_none());
    assert!(published.report.package_report_updated);
    assert!(!published.report.package_report_stale);
    assert!(published.report.package_report_warning.is_none());
    let backup_name = published
        .report
        .backup_leftover
        .clone()
        .expect("cleanup failure must disclose backup_leftover");
    assert!(backup_name.starts_with(".backup-delivery-"), "{backup_name}");
    assert!(!backup_name.contains('/'), "{backup_name}");
    assert!(
        published.report.warnings.iter().any(|warning| warning.contains(&backup_name)),
        "{:?}",
        published.report.warnings
    );
    assert!(
        published.warnings.iter().any(|warning| warning.contains(&backup_name)),
        "{:?}",
        published.warnings
    );
    let cleanup_step = published
        .report
        .steps
        .iter()
        .find(|step| step.step == cutline::export::package::DeliveryPublishStepId::Cleanup)
        .unwrap();
    assert_eq!(
        cleanup_step.status,
        cutline::export::package::DeliveryPublishStepStatus::Failed,
        "Cleanup must not be reported Completed when backup remains"
    );
    assert!(
        cleanup_step
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains(&backup_name)),
        "{cleanup_step:?}"
    );
    assert!(
        published
            .report
            .manual_recovery
            .iter()
            .any(|step| step.contains(&backup_name) && (step.contains("手动删除") || step.contains("恢复"))),
        "{:?}",
        published.report.manual_recovery
    );

    // Package-internal publish-report.json/.txt were atomically updated and
    // match the returned report without local absolute paths.
    let report_json = fs::read_to_string(target.join(DELIVERY_PUBLISH_REPORT_JSON)).unwrap();
    let report_txt = fs::read_to_string(target.join(DELIVERY_PUBLISH_REPORT_TEXT)).unwrap();
    let parsed: DeliveryPublishReport = serde_json::from_str(&report_json).unwrap();
    assert_eq!(parsed, published.report);
    assert_eq!(report_json, format!("{}\n", published.report.to_json_pretty()));
    assert_eq!(report_txt, published.report.to_text());
    assert!(report_json.contains("\"backup_leftover\""));
    assert!(report_json.contains(&backup_name));
    assert!(report_txt.contains(&backup_name));
    assert!(report_txt.contains("旧交付备份残留"));
    assert!(report_txt.contains("[failed] cleanup"), "{report_txt}");
    assert_no_local_path(&report_json, temp.path(), "cleanup report json");
    assert_no_local_path(&report_txt, temp.path(), "cleanup report text");
    for relative in [
        DELIVERY_RECONNECT_REPORT_JSON,
        DELIVERY_RECONNECT_REPORT_TEXT,
        DELIVERY_MANIFEST_FILENAME,
    ] {
        let text = fs::read_to_string(target.join(relative)).unwrap();
        assert_no_local_path(&text, temp.path(), relative);
    }

    // New package is valid/reconnectable; the old package remains complete in
    // the hidden backup directory and no staging directory remains.
    assert!(reconnect_delivery_manifest(&new_fixture.plan.manifest, &target).all_reconnected);
    let backup_path = out.join(&backup_name);
    assert!(backup_path.is_dir(), "backup directory must be retained");
    assert_eq!(
        snapshot_tree(&backup_path),
        old_tree,
        "failed cleanup preflight must not partially delete the old package"
    );
    assert_eq!(transient_entries(&out), vec![backup_name.clone()]);

    // Restore permissions and remove the test-created backup, then verify a
    // normal replace cleans up and reports Cleanup Completed with no warning.
    fs::set_permissions(&backup_path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(&backup_path).unwrap();
    assert_no_transients(&out);
    let third_fixture = external_video_plan(
        temp.path(),
        "cleanup-report-third",
        "第三次.mov",
        "third.mov",
        b"THIRD-PACKAGE-FOR-CLEANUP-REPORT",
        false,
    )
    .await;
    let third = publish_delivery_package_with(
        &third_fixture.plan,
        &target,
        DeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect("normal replace after backup removal succeeds");
    assert!(third.replaced_existing);
    assert!(third.report.backup_leftover.is_none());
    assert!(third.report.warnings.is_empty());
    assert!(third.warnings.is_empty());
    assert!(third.report.package_report_updated);
    assert!(!third.report.package_report_stale);
    assert!(third.report.package_report_warning.is_none());
    assert_eq!(
        third
            .report
            .steps
            .iter()
            .find(|step| step.step == cutline::export::package::DeliveryPublishStepId::Cleanup)
            .unwrap()
            .status,
        cutline::export::package::DeliveryPublishStepStatus::Completed
    );
    assert_eq!(
        parse_publish_report(&target.join(DELIVERY_PUBLISH_REPORT_JSON)),
        third.report
    );
    assert!(reconnect_delivery_manifest(&third_fixture.plan.manifest, &target).all_reconnected);
    assert_no_transients(&out);
}

#[cfg(unix)]
#[tokio::test]
async fn backup_cleanup_failure_rewrites_readonly_report_files_atomically() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let old_fixture = external_video_plan(
        temp.path(),
        "readonly-report-old",
        "旧交付.mov",
        "old.mov",
        b"OLD-PACKAGE-READONLY-REPORT",
        false,
    )
    .await;
    let (out, target) = make_out_dir(temp.path());
    publish_delivery_package(&old_fixture.plan, &target).expect("old publish");
    let old_tree = snapshot_tree(&target);
    fs::set_permissions(&target, fs::Permissions::from_mode(0o555)).unwrap();

    let new_fixture = external_video_plan(
        temp.path(),
        "readonly-report-new",
        "新交付.mov",
        "new.mov",
        b"NEW-PACKAGE-READONLY-REPORT",
        false,
    )
    .await;
    // All published files (including both report files) are read-only 0444.
    let published = publish_delivery_package_with(
        &new_fixture.plan,
        &target,
        DeliveryPackageOptions::new()
            .with_replace_existing(true)
            .with_file_mode(0o444),
    )
    .expect("new package publishes with 0444 report files");
    assert!(published.replaced_existing);
    assert!(published.report.published);
    assert!(published.report.package_report_updated);
    assert!(!published.report.package_report_stale);
    assert!(published.report.package_report_warning.is_none());
    let backup_name = published
        .report
        .backup_leftover
        .clone()
        .expect("backup cleanup failure must be disclosed");
    assert!(published.report.warnings.iter().any(|w| w.contains(&backup_name)));
    let cleanup = published
        .report
        .steps
        .iter()
        .find(|step| step.step == cutline::export::package::DeliveryPublishStepId::Cleanup)
        .unwrap();
    assert_eq!(
        cleanup.status,
        cutline::export::package::DeliveryPublishStepStatus::Failed
    );

    // Sibling temp + rename replaced the read-only report files; returned
    // report and package-internal JSON/TXT match exactly and stay readable.
    let json_path = target.join(DELIVERY_PUBLISH_REPORT_JSON);
    let txt_path = target.join(DELIVERY_PUBLISH_REPORT_TEXT);
    assert_eq!(
        fs::metadata(&json_path).unwrap().permissions().mode() & 0o777,
        0o444
    );
    assert_eq!(
        fs::metadata(&txt_path).unwrap().permissions().mode() & 0o777,
        0o444
    );
    let report_json = fs::read_to_string(&json_path).unwrap();
    let report_txt = fs::read_to_string(&txt_path).unwrap();
    let parsed: DeliveryPublishReport = serde_json::from_str(&report_json).unwrap();
    assert_eq!(parsed, published.report);
    assert_eq!(report_json, format!("{}\n", published.report.to_json_pretty()));
    assert_eq!(report_txt, published.report.to_text());
    assert!(report_json.contains("\"backup_leftover\""));
    assert!(report_json.contains(&backup_name));
    assert!(report_txt.contains(&backup_name));
    assert!(report_txt.contains("旧交付备份残留"));
    assert!(report_txt.contains("[failed] cleanup"));
    assert_no_local_path(&report_json, temp.path(), "readonly report json");
    assert_no_local_path(&report_txt, temp.path(), "readonly report text");

    assert!(reconnect_delivery_manifest(&new_fixture.plan.manifest, &target).all_reconnected);
    let backup_path = out.join(&backup_name);
    assert_eq!(snapshot_tree(&backup_path), old_tree);
    assert_eq!(transient_entries(&out), vec![backup_name.clone()]);
    fs::set_permissions(&backup_path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(&backup_path).unwrap();
    assert_no_transients(&out);
}

#[cfg(unix)]
#[tokio::test]
async fn backup_cleanup_failure_with_readonly_compatibility_dir_marks_report_stale() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let old_fixture = external_video_plan(
        temp.path(),
        "stale-report-old",
        "旧交付.mov",
        "old.mov",
        b"OLD-PACKAGE-STALE-REPORT",
        false,
    )
    .await;
    let (out, target) = make_out_dir(temp.path());
    publish_delivery_package(&old_fixture.plan, &target).expect("old publish");
    let old_tree = snapshot_tree(&target);
    fs::set_permissions(&target, fs::Permissions::from_mode(0o555)).unwrap();

    let new_fixture = external_video_plan(
        temp.path(),
        "stale-report-new",
        "新交付.mov",
        "new.mov",
        b"NEW-PACKAGE-STALE-REPORT",
        false,
    )
    .await;
    // After the last report write completes in staging, make the package's
    // compatibility directory read-only (0555) before publishing. The new
    // package publishes, backup cleanup fails, and the post-publish report
    // rewrite cannot create its temp file in the read-only directory.
    let readonly_compat_hook: Arc<dyn cutline::export::package::DeliveryPublishHook> =
        Arc::new(|event: &PackagePublishEvent<'_>| {
            if event.kind == PackagePublishEventKind::AfterReportWrite
                && event.relative_path == Some(DELIVERY_PUBLISH_REPORT_TEXT)
            {
                let staging = event.staging_dir.expect("staging dir");
                let compat = staging.join("compatibility");
                fs::set_permissions(&compat, fs::Permissions::from_mode(0o555)).unwrap();
            }
            Ok(())
        });
    let published = publish_delivery_package_with(
        &new_fixture.plan,
        &target,
        DeliveryPackageOptions::new()
            .with_replace_existing(true)
            .with_hook(readonly_compat_hook),
    )
    .expect("new package publishes even when report rewrite will fail");
    assert!(published.replaced_existing);
    assert!(published.report.published);
    assert_eq!(published.report.status, DeliveryPublishStatus::Published);
    assert!(!published.report.package_report_updated);
    assert!(published.report.package_report_stale);
    let package_warning = published
        .report
        .package_report_warning
        .clone()
        .expect("stale report must carry structured warning");
    assert!(
        package_warning.contains("初始成功状态") || package_warning.contains("未能"),
        "{package_warning}"
    );
    assert!(
        published
            .report
            .warnings
            .iter()
            .any(|warning| warning.contains("初始成功状态") || warning.contains("未能")),
        "{:?}",
        published.report.warnings
    );
    assert!(
        published
            .warnings
            .iter()
            .any(|warning| warning.contains("初始成功状态") || warning.contains("未能")),
        "{:?}",
        published.warnings
    );
    assert!(
        published
            .report
            .notes
            .iter()
            .any(|note| note.contains("初始成功状态")),
        "{:?}",
        published.report.notes
    );
    let backup_name = published
        .report
        .backup_leftover
        .clone()
        .expect("backup cleanup failure must still be in returned report");
    assert!(published.report.warnings.iter().any(|w| w.contains(&backup_name)));

    // Returned report clearly discloses stale package files; package JSON/TXT
    // remain the initial successful state because the directory was read-only.
    let disk_json = fs::read_to_string(target.join(DELIVERY_PUBLISH_REPORT_JSON)).unwrap();
    let disk_txt = fs::read_to_string(target.join(DELIVERY_PUBLISH_REPORT_TEXT)).unwrap();
    let disk_report: DeliveryPublishReport = serde_json::from_str(&disk_json).unwrap();
    assert_ne!(disk_report, published.report);
    assert!(disk_report.backup_leftover.is_none());
    assert!(disk_report.package_report_updated);
    assert!(!disk_report.package_report_stale);
    assert_eq!(
        disk_report
            .steps
            .iter()
            .find(|step| step.step == cutline::export::package::DeliveryPublishStepId::Cleanup)
            .unwrap()
            .status,
        cutline::export::package::DeliveryPublishStepStatus::Completed
    );
    assert!(!disk_json.contains(&backup_name));
    assert!(!disk_txt.contains(&backup_name));
    assert!(disk_txt.contains("包内报告已更新: true"));
    assert!(published.report.to_text().contains("包内报告陈旧"));
    assert_no_local_path(&published.report.to_json_pretty(), temp.path(), "stale report json");
    assert_no_local_path(&published.report.to_text(), temp.path(), "stale report text");
    assert_no_local_path(&package_warning, temp.path(), "stale report warning");

    // New package is usable/reconnectable; old backup is complete.
    assert!(reconnect_delivery_manifest(&new_fixture.plan.manifest, &target).all_reconnected);
    let backup_path = out.join(&backup_name);
    assert_eq!(snapshot_tree(&backup_path), old_tree);
    assert_eq!(transient_entries(&out), vec![backup_name.clone()]);

    // Restore read-only directory permissions so the test can clean up.
    fs::set_permissions(
        target.join("compatibility"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::set_permissions(&backup_path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(&backup_path).unwrap();
    assert_no_transients(&out);
}

#[test]
fn xml_well_formedness_validator_rejects_malformed_and_accepts_valid_documents() {
    let valid = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<!DOCTYPE fcpxml>\n",
        "<!-- single - dash comment -->\n",
        "<fcpxml version=\"1.10\">\n",
        "  <resources/>\n",
        "  <library><text>Tom &amp; Jerry &#65; &#x20; &#x1F600; &lt;tag&gt; &quot;q&quot; &apos;a&apos;",
        "<![CDATA[raw < & stuff]]></text>\n",
        "    <?some-pi data?>\n",
        "  </library>\n",
        "</fcpxml>\n",
    );
    let validation = validate_fcpxml_export_text(valid).expect("valid XML accepted");
    assert_eq!(validation.version.as_deref(), Some("1.10"));
    assert!(validation.has_resources);
    assert!(validation.has_library);
    for valid_variant in [
        "<?xml version=\"1.0\"?><fcpxml version=\"1.10\"/>",
        "<?xml version='1.1' standalone='yes'?><fcpxml version=\"1.10\"/>",
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"no\" ?><fcpxml version=\"1.10\"/>",
        "<?xml-stylesheet href=\"style.xsl\"?><fcpxml version=\"1.10\"/>",
        "<fcpxml version = '1.10' ><资源 名称 = \"值\"/></fcpxml>",
        "<fcpxml version=\"1.10\" 名称=\"值\"><资源 属性=\"一\">文本</资源></fcpxml>",
        "<fcpxml version=\"1.10\"><a\u{0301}/></fcpxml>",
        // XML 1.0 NameStartChar accepts ':'; this validator intentionally does
        // not enforce XML Namespaces restrictions on <:a/> or prefixes.
        "<fcpxml version=\"1.10\"><:a/><a:b/></fcpxml>",
    ] {
        assert!(
            validate_fcpxml_export_text(valid_variant).is_ok(),
            "valid XML variant must be accepted: {valid_variant}"
        );
    }
    assert!(validate_fcpxml_export_text("<fcpxml version=\"1.10\"><resources/></fcpxml>").is_ok());

    let bad_cases = [
        ("bare amp text", "<fcpxml version=\"1.10\">a & b</fcpxml>"),
        (
            "bare amp attr",
            "<fcpxml version=\"1.10\"><a x=\"a & b\"/></fcpxml>",
        ),
        (
            "undefined entity text",
            "<fcpxml version=\"1.10\">&bogus;</fcpxml>",
        ),
        (
            "undefined entity attr",
            "<fcpxml version=\"1.10\"><a x=\"&bogus;\"/></fcpxml>",
        ),
        (
            "bad hex charref",
            "<fcpxml version=\"1.10\">&#xZZ;</fcpxml>",
        ),
        (
            "empty decimal charref",
            "<fcpxml version=\"1.10\">&#;</fcpxml>",
        ),
        ("zero charref", "<fcpxml version=\"1.10\">&#0;</fcpxml>"),
        (
            "surrogate charref",
            "<fcpxml version=\"1.10\">&#xD800;</fcpxml>",
        ),
        (
            "too large charref",
            "<fcpxml version=\"1.10\">&#x110000;</fcpxml>",
        ),
        (
            "comment double hyphen",
            "<fcpxml version=\"1.10\"><!-- a -- b --></fcpxml>",
        ),
        (
            "comment trailing hyphen",
            "<fcpxml version=\"1.10\"><!-- a ---></fcpxml>",
        ),
        (
            "text CDATA end",
            "<fcpxml version=\"1.10\"><a>text ]]> more</a></fcpxml>",
        ),
        (
            "internal entity subset",
            "<!DOCTYPE fcpxml [<!ENTITY x \"y\">]><fcpxml version=\"1.10\"/>",
        ),
        (
            "internal element subset",
            "<!DOCTYPE fcpxml [<!ELEMENT fcpxml ANY>]><fcpxml version=\"1.10\"/>",
        ),
        (
            "external doctype",
            "<!DOCTYPE fcpxml SYSTEM \"http://127.0.0.1:9/evil.dtd\"><fcpxml version=\"1.10\"/>",
        ),
        (
            "top level entity declaration",
            "<!ENTITY x \"y\"><fcpxml version=\"1.10\"/>",
        ),
        (
            "duplicate attribute",
            "<fcpxml version=\"1.10\" version=\"1.10\"/>",
        ),
        (
            "mismatched tags",
            "<fcpxml version=\"1.10\"><a></b></fcpxml>",
        ),
        (
            "unclosed tag",
            "<fcpxml version=\"1.10\"><a></fcpxml>",
        ),
        (
            "attr raw less than",
            "<fcpxml version=\"1.10\"><a x=\"1 < 2\"/></fcpxml>",
        ),
        (
            "unclosed comment",
            "<fcpxml version=\"1.10\"><!-- oops</fcpxml>",
        ),
        (
            "unclosed pi",
            "<fcpxml version=\"1.10\"><?pi oops</fcpxml>",
        ),
        (
            "empty pi target",
            "<fcpxml version=\"1.10\"><? oops?></fcpxml>",
        ),
        (
            "xml declaration not at start",
            " <?xml version=\"1.0\"?><fcpxml version=\"1.10\"/>",
        ),
        (
            "uppercase xml declaration",
            "<?XML version=\"1.0\"?><fcpxml version=\"1.10\"/>",
        ),
        (
            "raw control char",
            "<fcpxml version=\"1.10\">\u{1}</fcpxml>",
        ),
        (
            "raw FFFF char",
            "<fcpxml version=\"1.10\">\u{FFFF}</fcpxml>",
        ),
        ("missing version", "<fcpxml/>"),
        (
            "wrong root",
            "<project><fcpxml version=\"1.10\"/></project>",
        ),
        (
            "doctype after root",
            "<fcpxml version=\"1.10\"/><!DOCTYPE fcpxml>",
        ),
        (
            "attr missing whitespace double quotes",
            "<fcpxml version=\"1.10\"foo=\"bar\"/>",
        ),
        (
            "attr missing whitespace single quotes",
            "<fcpxml version='1.10'foo='bar'/>",
        ),
        (
            "duplicate doctype",
            "<!DOCTYPE fcpxml><!DOCTYPE fcpxml><fcpxml version=\"1.10\"/>",
        ),
        (
            "xml declaration empty",
            "<?xml?><fcpxml version=\"1.10\"/>",
        ),
        (
            "xml declaration whitespace only",
            "<?xml ?><fcpxml version=\"1.10\"/>",
        ),
        (
            "xml declaration missing version",
            "<?xml encoding=\"UTF-8\"?><fcpxml version=\"1.10\"/>",
        ),
        (
            "xml declaration unsupported version",
            "<?xml version=\"2.0\"?><fcpxml version=\"1.10\"/>",
        ),
        (
            "xml declaration missing space between pseudo attrs",
            "<?xml version=\"1.0\"encoding=\"UTF-8\"?><fcpxml version=\"1.10\"/>",
        ),
        (
            "xml declaration unknown pseudo attr",
            "<?xml version=\"1.0\" foo=\"bar\"?><fcpxml version=\"1.10\"/>",
        ),
        (
            "xml declaration bad standalone",
            "<?xml version=\"1.0\" standalone=\"true\"?><fcpxml version=\"1.10\"/>",
        ),
        (
            "xml declaration wrong order",
            "<?xml encoding=\"UTF-8\" version=\"1.0\"?><fcpxml version=\"1.10\"/>",
        ),
        (
            "xml declaration duplicate version",
            "<?xml version=\"1.0\" version=\"1.1\"?><fcpxml version=\"1.10\"/>",
        ),
        (
            "xml declaration unquoted value",
            "<?xml version=1.0?><fcpxml version=\"1.10\"/>",
        ),
        (
            "xml declaration missing =",
            "<?xml version \"1.0\"?><fcpxml version=\"1.10\"/>",
        ),
        (
            "unicode name digit start",
            "<fcpxml version=\"1.10\"><1a/></fcpxml>",
        ),
        (
            "unicode name excluded multiply sign",
            "<fcpxml version=\"1.10\"><×/></fcpxml>",
        ),
        (
            "unicode combining mark at start",
            "<fcpxml version=\"1.10\"><\u{0301}a/></fcpxml>",
        ),
    ];
    for (label, xml) in bad_cases {
        assert!(
            validate_fcpxml_export_text(xml).is_err(),
            "must reject {label}: {xml}"
        );
    }
    assert!(
        validate_fcpxml_export_text("<fcpxml version=\"1.10\"><![CDATA[x</fcpxml>").is_err()
    );

    // Normal and empty SRT remain valid; malformed SRT remains rejected.
    assert_eq!(
        validate_srt_export_text("").unwrap().cue_count,
        0
    );
    assert_eq!(
        validate_srt_export_text("\u{feff}1\r\n00:00:00,000 --> 00:00:01,500\r\n你好\r\n")
            .unwrap()
            .cue_count,
        1
    );
    assert!(validate_srt_export_text("1\n00:00:02,000 --> 00:00:01,000\nbad\n").is_err());
    assert!(validate_srt_export_text("1\nnot-a-timecode\nbad\n").is_err());
    assert!(validate_srt_export_text("1\n00:00:00,000 --> 00:00:01,000\na\n\n1\n00:00:00,000 --> 00:00:01,000\nb\n").is_err());
}

#[tokio::test]
#[ignore = "manual: set CUTLINE_T20B_PACKAGE_SAMPLE_DIR to a new/empty dir for verify_fcpxml.py --no-expected"]
async fn writes_package_sample_for_external_verification() {
    let dir = PathBuf::from(
        std::env::var_os("CUTLINE_T20B_PACKAGE_SAMPLE_DIR")
            .expect("set CUTLINE_T20B_PACKAGE_SAMPLE_DIR to a new or empty directory"),
    );
    if dir.exists() {
        assert!(
            fs::read_dir(&dir).expect("read sample dir").next().is_none(),
            "sample directory must be empty: {}",
            dir.display()
        );
    } else {
        fs::create_dir_all(&dir).expect("create sample dir");
    }
    let fixture = special_plan_fixture(&dir, "sample").await;
    let exports = fixture.exports();
    let target = dir.join("package");
    let published = publish_delivery_package_with(
        &fixture.plan,
        &target,
        DeliveryPackageOptions::new().with_exports(exports),
    )
    .expect("publish verification sample");
    println!("package: {}", published.root.display());
    println!(
        "fcpxml: {}",
        target.join(DELIVERY_FCPXML_RELATIVE_PATH).display()
    );
    println!("srt: {}", target.join(DELIVERY_SRT_RELATIVE_PATH).display());
    println!(
        "reconnect-report: {}",
        target.join(DELIVERY_RECONNECT_REPORT_JSON).display()
    );
}
