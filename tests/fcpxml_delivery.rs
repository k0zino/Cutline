//! D01 integration tests: fixed-version FCPXML/SRT delivery package, per-object
//! compatibility report, version info, staged publication, media relocation /
//! reconnect, special paths and failure preservation. All media are synthetic
//! bytes in isolated temporary directories. No real Final Cut Pro/Premiere/
//! Jianying/CapCut is launched and no FFmpeg full-film encode or preview worker
//! is invoked by the fixed-package path.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use cutline::{
    audio::{Analysis, Cue, Mix, Sound},
    export::{
        bundle::{
            DELIVERY_COMPATIBILITY_DETAIL_JSON, DELIVERY_COMPATIBILITY_DETAIL_TEXT,
            DELIVERY_RELINK_REPORT_JSON, DELIVERY_RELINK_REPORT_TEXT,
            DELIVERY_VERSION_INFO_RELATIVE_PATH, DeliveryDtdStatus, DeliveryPackageCompatibilityDetail,
            DeliveryPackageVersionInfo, DeliveryXmlReferenceStatus, FixedDeliveryPackageOptions,
            extract_fcpxml_media_refs, publish_fixed_delivery_package,
            relink_delivery_package_fcpxml, validate_delivery_package_references,
        },
        delivery::{DeliveryManifest, decode_delivery_file_uri},
        package::{
            DELIVERY_FCPXML_RELATIVE_PATH, DELIVERY_MANIFEST_FILENAME,
            DELIVERY_PUBLISH_REPORT_JSON, DELIVERY_PUBLISH_REPORT_TEXT,
            DELIVERY_RECONNECT_REPORT_JSON, DELIVERY_RECONNECT_REPORT_TEXT,
            DELIVERY_SRT_RELATIVE_PATH, DeliveryPackageCompatibilityReport,
            DeliveryPublishedFile, DeliveryPublishedFileRole, DeliveryPublishFailureKind,
            DeliveryPublishReport,
            InjectedPackageFailure, PackagePublishEvent, PackagePublishEventKind,
            validate_fcpxml_export_text,
        },
        snapshot::{
            SnapshotDeliveryStatus, SnapshotOverlayMode, SnapshotOverlaySource,
            SourceInterval, TimelineInterval, build_export_snapshot_for_revision,
        },
    },
    project::{
        Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, Overlay, OverlayMode,
        OverlaySource, Project, Revision,
    },
    render,
    session::publish::sha256_hex,
    store::{Store, Workspace},
    time::{Rate, TICKS_PER_SECOND},
};
use serde_json::Value;
use tempfile::TempDir;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Shared fixtures / helpers
// ---------------------------------------------------------------------------

// The publisher rejects symlinks in any destination component. macOS TMPDIR
// commonly starts with /var, which is itself a symlink to /private/var.
fn delivery_tempdir() -> TempDir {
    let parent = std::env::temp_dir();
    #[cfg(unix)]
    let parent = parent.canonicalize().expect("resolve temporary directory");
    tempfile::tempdir_in(parent).expect("delivery tempdir")
}

struct Fixture {
    _temp: TempDir,
    workspace: Arc<Workspace>,
    project: Project,
    v1_id: Uuid,
    v2_id: Option<Uuid>,
    a_id: Uuid,
    b_id: Uuid,
    music_id: Uuid,
}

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

fn overlay(
    id: Uuid,
    asset_id: Uuid,
    in_frame: i64,
    start_frame: i64,
    end_frame: i64,
) -> Overlay {
    Overlay {
        id,
        track: 1,
        source: OverlaySource::Asset { id: asset_id, in_frame },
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

async fn init_project(temp: &TempDir, name: &str) -> (Arc<Workspace>, Project) {
    let store = Store::open(&temp.path().join("data")).expect("open store");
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

async fn persist_project(
    workspace: &Arc<Workspace>,
    project: &mut Project,
) {
    let snapshot = project.clone();
    workspace
        .update(|stored| {
            *stored = snapshot;
            Ok(())
        })
        .await
        .expect("persist fixture project");
}

/// Build the T01-C geometry with synthetic media payloads and two revisions:
/// v1 is the standard 75s timeline, v2 is the current cursor with different
/// content so fixed-version export must not follow `current`.
async fn t01_fixture() -> Fixture {
    let temp = delivery_tempdir();
    let (workspace, mut project) = init_project(&temp, "T01-C handoff fixture").await;
    let a_id = Uuid::from_u128(0x1001);
    let b_id = Uuid::from_u128(0x1002);
    let music_id = Uuid::from_u128(0x1004);
    let v1_id = Uuid::from_u128(0x2001);
    let v2_id = Uuid::from_u128(0x2002);

    let v1 = Revision {
        id: v1_id,
        number: 1,
        parent: None,
        actor: "assistant".into(),
        turn_id: Uuid::from_u128(0x3001),
        clips: vec![
            clip(Uuid::from_u128(0x2101), a_id, 50, 550, 0),
            clip(Uuid::from_u128(0x2102), b_id, 100, 475, 500),
            clip(Uuid::from_u128(0x2103), a_id, 650, 1150, 875),
            clip(Uuid::from_u128(0x2104), b_id, 600, 1100, 1375),
        ],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 1875,
        focus_frame: 25,
        mix: Mix {
            source_gain_db: 0.0,
            duck_music: false,
            cues: vec![
                Cue::from_parts(music_id, "music", 10_000, 0, 0, 60_000, -12.0, 0, 0)
                    .expect("music cue"),
            ],
        },
        overlays: vec![overlay(Uuid::from_u128(0x2201), b_id, 1125, 800, 950)],
        captions: vec![
            caption(Uuid::from_u128(0x2301), 100, 175, "今天讲三个问题"),
            caption(Uuid::from_u128(0x2302), 850, 925, "打开设置，选择导出"),
        ],
    };
    let v2 = Revision {
        id: v2_id,
        number: 2,
        parent: Some(v1_id),
        actor: "assistant".into(),
        turn_id: Uuid::from_u128(0x3002),
        clips: vec![
            clip(Uuid::from_u128(0x2401), a_id, 50, 300, 0),
            clip(Uuid::from_u128(0x2402), b_id, 100, 475, 250),
        ],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 625,
        focus_frame: 0,
        mix: Mix { source_gain_db: 0.0, duck_music: false, cues: Vec::new() },
        overlays: Vec::new(),
        captions: vec![caption(
            Uuid::from_u128(0x2303),
            10,
            50,
            "V2当前版本字幕不应出现",
        )],
    };

    project.assets = vec![
        video_asset(a_id, "A.mov", "mov", 1500, None),
        video_asset(b_id, "B.mov", "mov", 1500, None),
    ];
    project.sounds = vec![sound(music_id, "M.wav", 60_000)];
    project.revisions = vec![v1, v2];
    project.current = Some(v2_id);
    project.turns = Vec::new();
    project.covers = Vec::new();
    project.workspace_dir = None;
    project.workspace_files = Vec::new();
    project.workspace_issues = Vec::new();

    fs::create_dir_all(workspace.dir.join("media")).unwrap();
    fs::create_dir_all(workspace.dir.join("sounds")).unwrap();
    fs::write(
        workspace.dir.join("media").join(format!("{a_id}.mov")),
        b"T01-A-media-payload-synthetic",
    )
    .unwrap();
    fs::write(
        workspace.dir.join("media").join(format!("{b_id}.mov")),
        b"T01-B-media-payload-synthetic",
    )
    .unwrap();
    fs::write(workspace.sound_path(music_id), b"T01-M-audio-payload-synthetic").unwrap();
    persist_project(&workspace, &mut project).await;

    Fixture {
        _temp: temp,
        workspace,
        project,
        v1_id,
        v2_id: Some(v2_id),
        a_id,
        b_id,
        music_id,
    }
}

fn snapshot_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, current: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let mut entries: Vec<_> = fs::read_dir(current)
            .expect("read dir")
            .map(|entry| entry.expect("dir entry").path())
            .collect();
        entries.sort();
        for path in entries {
            let rel = path
                .strip_prefix(root)
                .expect("strip root")
                .to_string_lossy()
                .replace('\\', "/");
            let metadata = fs::symlink_metadata(&path).expect("metadata");
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                out.insert(format!("{rel}/"), Vec::new());
                walk(root, &path, out);
            } else if metadata.is_file() {
                out.insert(rel, fs::read(&path).expect("read file"));
            } else {
                out.insert(format!("{rel}@special"), Vec::new());
            }
        }
    }
    let mut out = BTreeMap::new();
    if root.exists() {
        walk(root, root, &mut out);
    }
    out
}

fn transient_entries(directory: &Path) -> Vec<String> {
    fs::read_dir(directory)
        .expect("read directory")
        .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
        .filter(|name| {
            name.starts_with(".staging-delivery-") || name.starts_with(".backup-delivery-")
        })
        .collect()
}

fn read_package_file_map(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, current: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(current).expect("read package dir") {
            let entry = entry.expect("package entry");
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path).expect("package metadata");
            assert!(!metadata.file_type().is_symlink(), "package must not contain symlinks");
            let rel = path
                .strip_prefix(root)
                .expect("strip root")
                .to_string_lossy()
                .replace('\\', "/");
            if metadata.is_dir() {
                walk(root, &path, out);
            } else if metadata.is_file() {
                out.insert(rel, fs::read(&path).expect("read package file"));
            } else {
                panic!("special file in package: {rel}");
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn assert_reports_match_actual_bytes(root: &Path) {
    let actual = read_package_file_map(root);
    let manifest = read_manifest(root);
    let manifest_sha = sha256_hex(&actual[DELIVERY_MANIFEST_FILENAME]);
    for entry in &manifest.entries {
        let bytes = actual
            .get(&entry.relative_path)
            .unwrap_or_else(|| panic!("manifest entry missing: {}", entry.relative_path));
        assert_eq!(bytes.len() as u64, entry.size_bytes);
        assert_eq!(sha256_hex(bytes), entry.sha256);
    }
    let version: DeliveryPackageVersionInfo =
        serde_json::from_slice(actual.get(DELIVERY_VERSION_INFO_RELATIVE_PATH).expect("version.json"))
            .expect("parse version");
    assert_eq!(version.manifest_sha256, manifest_sha);
    assert_eq!(
        version.exports.fcpxml_sha256,
        sha256_hex(&actual[DELIVERY_FCPXML_RELATIVE_PATH])
    );
    assert_eq!(
        version.exports.srt_sha256,
        sha256_hex(&actual[DELIVERY_SRT_RELATIVE_PATH])
    );
    let detail: DeliveryPackageCompatibilityDetail = serde_json::from_slice(
        actual
            .get(DELIVERY_COMPATIBILITY_DETAIL_JSON)
            .expect("compatibility-report.json"),
    )
    .expect("parse compatibility detail");
    assert_eq!(
        actual.get(DELIVERY_COMPATIBILITY_DETAIL_TEXT).unwrap(),
        &detail.to_text().into_bytes()
    );
    let reconnect: DeliveryPackageCompatibilityReport = serde_json::from_slice(
        actual
            .get(DELIVERY_RECONNECT_REPORT_JSON)
            .expect("reconnect-report.json"),
    )
    .expect("parse reconnect report");
    assert_eq!(reconnect.manifest_sha256, manifest_sha);
    assert!(reconnect.reconnect.all_reconnected);
    assert_eq!(
        actual.get(DELIVERY_RECONNECT_REPORT_TEXT).unwrap(),
        &reconnect.to_text().into_bytes()
    );
    for target in &reconnect.targets {
        for check in &target.file_checks {
            let bytes = actual
                .get(&check.relative_path)
                .unwrap_or_else(|| panic!("reconnect target file missing: {}", check.relative_path));
            assert_eq!(check.size_bytes, bytes.len() as u64, "{}", check.relative_path);
            assert_eq!(check.sha256, sha256_hex(bytes), "{}", check.relative_path);
            assert!(check.valid);
        }
    }
    let publish: DeliveryPublishReport = serde_json::from_slice(
        actual.get(DELIVERY_PUBLISH_REPORT_JSON).expect("publish-report.json"),
    )
    .expect("parse publish report");
    assert!(publish.published);
    assert_eq!(publish.manifest_sha256.as_deref(), Some(manifest_sha.as_str()));
    let mut listed = BTreeSet::new();
    for file in &publish.files {
        assert!(listed.insert(file.relative_path.clone()));
        let bytes = actual
            .get(&file.relative_path)
            .unwrap_or_else(|| panic!("publish files entry missing on disk: {}", file.relative_path));
        assert_eq!(file.size_bytes, bytes.len() as u64, "{}", file.relative_path);
        assert_eq!(file.sha256, sha256_hex(bytes), "{}", file.relative_path);
    }
    let report_files: BTreeSet<String> = publish.report_files.iter().cloned().collect();
    for path in &publish.report_files {
        assert!(actual.contains_key(path), "report_files missing on disk: {path}");
    }
    for path in actual.keys() {
        if path.starts_with("compatibility/") {
            assert!(report_files.contains(path), "compatibility report not in report_files: {path}");
        }
        assert!(
            listed.contains(path) || report_files.contains(path),
            "package file not registered in publish report: {path}"
        );
    }
    assert!(
        actual.keys().all(|path| {
            path == DELIVERY_PUBLISH_REPORT_JSON
                || path == DELIVERY_PUBLISH_REPORT_TEXT
                || listed.contains(path)
                || report_files.contains(path)
        }),
        "every package file must be registered in files[] or report_files"
    );
    assert_eq!(
        actual.get(DELIVERY_PUBLISH_REPORT_TEXT).unwrap(),
        &publish.to_text().into_bytes()
    );
    for check in &publish.export_checks {
        let bytes = actual
            .get(&check.relative_path)
            .unwrap_or_else(|| panic!("export check missing: {}", check.relative_path));
        assert_eq!(check.size_bytes, bytes.len() as u64, "{}", check.relative_path);
        assert_eq!(check.sha256, sha256_hex(bytes), "{}", check.relative_path);
        assert!(check.valid);
    }
    for target in &publish.targets {
        for check in &target.file_checks {
            let bytes = actual
                .get(&check.relative_path)
                .unwrap_or_else(|| panic!("publish target check missing: {}", check.relative_path));
            assert_eq!(check.size_bytes, bytes.len() as u64, "{}", check.relative_path);
            assert_eq!(check.sha256, sha256_hex(bytes), "{}", check.relative_path);
            assert!(check.valid);
        }
    }
    if let Some(relink_bytes) = actual.get(DELIVERY_RELINK_REPORT_JSON) {
        let relink: cutline::export::bundle::DeliveryRelinkReport =
            serde_json::from_slice(relink_bytes).expect("parse relink report");
        assert!(relink.succeeded && relink.portable_after_relocation);
        assert_eq!(
            actual.get(DELIVERY_RELINK_REPORT_TEXT).unwrap(),
            &relink.to_text().into_bytes()
        );
    }
}

fn read_manifest(root: &Path) -> DeliveryManifest {
    let bytes = fs::read(root.join(DELIVERY_MANIFEST_FILENAME)).expect("read manifest");
    serde_json::from_slice(&bytes).expect("parse manifest")
}

fn assert_no_local_path(text: &str, temp: &Path, workspace: &Workspace, label: &str) {
    let temp_text = temp.to_string_lossy();
    let workspace_text = workspace.dir.to_string_lossy();
    assert!(
        !text.contains(temp_text.as_ref()),
        "{label} must not contain temp root path: {text}"
    );
    assert!(
        !text.contains(workspace_text.as_ref()),
        "{label} must not contain workspace absolute path: {text}"
    );
}

fn verify_package_media_refs(root: &Path) -> Vec<(String, String)> {
    let manifest = read_manifest(root);
    let xml = fs::read_to_string(root.join(DELIVERY_FCPXML_RELATIVE_PATH)).expect("read fcpxml");
    let refs = extract_fcpxml_media_refs(&xml);
    assert_eq!(
        refs.len(),
        manifest.entries.len(),
        "every manifest entry must be referenced exactly once by the package FCPXML"
    );
    let root_canon = fs::canonicalize(root).expect("canonical package root");
    let mut resolved = Vec::new();
    for media_ref in &refs {
        let decoded = decode_delivery_file_uri(&media_ref.src)
            .unwrap_or_else(|| panic!("invalid file URI in FCPXML: {}", media_ref.src));
        assert!(decoded.host.is_none(), "local file URI expected: {}", media_ref.src);
        let path = PathBuf::from(&decoded.path);
        assert!(path.is_file(), "FCPXML ref must exist: {}", media_ref.src);
        let canonical = fs::canonicalize(&path).expect("canonical media ref");
        assert!(
            canonical.starts_with(&root_canon),
            "FCPXML ref must stay inside package root: {}",
            media_ref.src
        );
        let relative = canonical
            .strip_prefix(&root_canon)
            .expect("strip package root")
            .to_string_lossy()
            .replace('\\', "/");
        let entry = manifest
            .entries
            .iter()
            .find(|entry| entry.relative_path == relative)
            .unwrap_or_else(|| panic!("no manifest entry for {relative}"));
        let bytes = fs::read(&canonical).expect("read package media");
        assert_eq!(sha256_hex(&bytes), entry.sha256, "ref hash mismatch for {relative}");
        assert_eq!(bytes.len() as u64, entry.size_bytes);
        resolved.push((relative, media_ref.src.clone()));
    }
    let unique: BTreeSet<_> = resolved.iter().map(|(relative, _)| relative.clone()).collect();
    assert_eq!(unique.len(), manifest.entries.len(), "distinct package files must not merge");
    resolved
}

fn verify_refs_span(uri: &str) -> bool {
    uri.starts_with("file://") && uri.contains("%")
}

fn run_verify_fcpxml(
    fcpxml: &Path,
    expected: bool,
    report_path: &Path,
) -> (i32, Value, String, String) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("scripts/verify_fcpxml.py");
    let expected_path = root.join("tests/fixtures/handoff/v1/expected.json");
    let mut command = Command::new("python3");
    command.arg(&script).arg(fcpxml);
    if expected {
        command.arg("--expected").arg(&expected_path);
    } else {
        command.arg("--no-expected");
    }
    command.arg("--report").arg(report_path);
    command.current_dir(&root);
    let output = command.output().expect("run verify_fcpxml.py");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let report: Value = serde_json::from_slice(&fs::read(report_path).expect("read verdict report"))
        .expect("parse verify report JSON");
    (code, report, stdout, stderr)
}

struct EnvVarGuard {
    saved: Vec<(String, Option<std::ffi::OsString>)>,
}

impl EnvVarGuard {
    fn set(vars: &[(&str, &str)]) -> Self {
        let mut saved = Vec::new();
        for (key, value) in vars {
            saved.push(((*key).to_string(), std::env::var_os(key)));
            // SAFETY: this test binary's other tests do not read these FFmpeg
            // environment variables while this guard is active.
            unsafe { std::env::set_var(key, value) };
        }
        Self { saved }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        for (key, value) in self.saved.drain(..) {
            match value {
                Some(value) => {
                    // SAFETY: restoring the previous process environment value.
                    unsafe { std::env::set_var(&key, value) };
                }
                None => {
                    // SAFETY: removing the temporary test environment value.
                    unsafe { std::env::remove_var(&key) };
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 1. T01 expected geometry, fixed v1 while current=v2, packaging & verifier
// ---------------------------------------------------------------------------

#[tokio::test]
async fn t01_fixed_v1_package_geometry_media_compat_and_verify_fcpxml() {
    let fx = t01_fixture().await;
    let v1_id = fx.v1_id;
    let current_before = fx.project.current;
    assert_eq!(current_before, fx.v2_id);
    let snapshot =
        build_export_snapshot_for_revision(&fx.workspace, &fx.project, v1_id).expect("snapshot v1");
    let expected: Value =
        serde_json::from_str(include_str!("fixtures/handoff/v1/expected.json")).unwrap();

    // T01 sequence and frame/sample geometry from the independent fixture.
    assert_eq!(snapshot.sequence.width, 1920);
    assert_eq!(snapshot.sequence.height, 1080);
    assert_eq!((snapshot.sequence.fps_num, snapshot.sequence.fps_den), (25, 1));
    assert_eq!(snapshot.sequence.frames, 1875);
    assert_eq!(snapshot.sequence.last_frame, 1874);
    assert_eq!(snapshot.sequence.duration_seconds_num, 75);
    assert_eq!(snapshot.sequence.duration_seconds_den, 1);
    assert_eq!(snapshot.sequence.duration_ticks, Some(75 * TICKS_PER_SECOND));
    assert!(snapshot.sequence.time_representable);
    assert_eq!(expected["sequence"]["width"], 1920);
    assert_eq!(expected["sequence"]["height"], 1080);
    assert_eq!(expected["sequence"]["frames"], 1875);
    assert_eq!(expected["sequence"]["sample_rate"], 48_000);
    assert_eq!(expected["sequence"]["channels"], 2);

    let expected_clips = expected["clips"].as_array().unwrap();
    assert_eq!(snapshot.clips.len(), expected_clips.len());
    let asset_code = |id: Uuid| -> &'static str {
        if id == fx.a_id {
            "A"
        } else if id == fx.b_id {
            "B"
        } else if id == fx.music_id {
            "M"
        } else {
            "?"
        }
    };
    for (actual, expected_clip) in snapshot.clips.iter().zip(expected_clips.iter()) {
        assert_eq!(asset_code(actual.asset_id), expected_clip["asset_id"]);
        assert_eq!(actual.source.in_frame, expected_clip["source"][0]);
        assert_eq!(actual.source.out_frame, expected_clip["source"][1]);
        assert_eq!(actual.timeline.start_frame, expected_clip["timeline"][0]);
        assert_eq!(actual.timeline.end_frame, expected_clip["timeline"][1]);
        assert_eq!(actual.delivery.status, SnapshotDeliveryStatus::Editable);
    }
    let starts: Vec<i64> = snapshot.clips.iter().map(|c| c.timeline.start_frame).collect();
    let ends: Vec<i64> = snapshot.clips.iter().map(|c| c.timeline.end_frame).collect();
    assert_eq!(starts, vec![0, 500, 875, 1375]);
    assert_eq!(ends, vec![500, 875, 1375, 1875]);
    let mut cuts: Vec<i64> = starts.iter().chain(ends.iter()).copied().collect();
    cuts.sort();
    cuts.dedup();
    assert!(cuts.contains(&500) && cuts.contains(&875) && cuts.contains(&1375));

    // Picture-in-picture crosses cut 875 and is muted.
    let sn_ov = &snapshot.overlays[0];
    assert_eq!(sn_ov.timeline, TimelineInterval { start_frame: 800, end_frame: 950 });
    assert_eq!(sn_ov.mode, SnapshotOverlayMode::PictureInPicture);
    assert!(sn_ov.muted);
    assert!(sn_ov.timeline.start_frame < 875 && sn_ov.timeline.end_frame > 875);
    match &sn_ov.source {
        SnapshotOverlaySource::Asset { asset_id, source } => {
            assert_eq!(*asset_id, fx.b_id);
            assert_eq!(*source, SourceInterval { in_frame: 1125, out_frame: 1275 });
        }
        other => panic!("unexpected overlay source {other:?}"),
    }
    assert_eq!(sn_ov.delivery.status, SnapshotDeliveryStatus::Editable);

    // Captions cross cut 875 and remain editable text.
    assert_eq!(snapshot.captions.len(), 2);
    assert_eq!(
        snapshot.captions[0].timeline,
        TimelineInterval { start_frame: 100, end_frame: 175 }
    );
    assert_eq!(snapshot.captions[0].text, "今天讲三个问题");
    assert_eq!(
        snapshot.captions[1].timeline,
        TimelineInterval { start_frame: 850, end_frame: 925 }
    );
    assert_eq!(snapshot.captions[1].text, "打开设置，选择导出");
    assert!(snapshot.captions.iter().all(|caption| caption.delivery.status == SnapshotDeliveryStatus::Editable));

    // Independent music cue.
    assert_eq!(snapshot.mix.cues.len(), 1);
    let cue = &snapshot.mix.cues[0];
    assert_eq!(cue.sound_id, fx.music_id);
    assert_eq!(cue.role, "music");
    assert_eq!(cue.source_frames, Some(SourceInterval { in_frame: 0, out_frame: 1500 }));
    assert_eq!(cue.timeline_frames, Some(TimelineInterval { start_frame: 250, end_frame: 1750 }));
    assert_eq!(cue.gain_db, -12.0);
    assert_eq!(cue.delivery.status, SnapshotDeliveryStatus::Editable);

    // Independent sync markers in expected.json map through the fixed timeline
    // to exact source frames and 48kHz sample offsets (without hardcoding XML
    // marker emission). Missing XML markers remain a metadata gap.
    let expected_markers = expected["markers"].as_array().unwrap();
    assert_eq!(expected_markers.len(), 3);
    for marker in expected_markers {
        let frame = marker["frame"].as_i64().unwrap();
        let parent = snapshot
            .clips
            .iter()
            .find(|clip| clip.timeline.start_frame <= frame && frame < clip.timeline.end_frame)
            .expect("marker timeline parent");
        assert_eq!(asset_code(parent.asset_id), marker["asset_id"]);
        assert_eq!(parent.speed, 1.0);
        let source_frame = parent.source.in_frame + (frame - parent.timeline.start_frame);
        assert_eq!(source_frame, marker["source_frame"].as_i64().unwrap());
        let sample = frame * (expected["sequence"]["sample_rate"].as_i64().unwrap()) / 25;
        assert_eq!(sample, marker["sample"].as_i64().unwrap());
    }

    let project_bytes_before = fs::read(fx.workspace.dir.join("project.json")).expect("project.json");
    let out_root = fx._temp.path().join("输出 根 #1 100%");
    fs::create_dir_all(out_root.join("子 目录 (交付)")).unwrap();
    let target = out_root.join("子 目录 (交付)").join("T01 工程包 #1 100%");

    let result = publish_fixed_delivery_package(
        &fx.workspace,
        &fx.project,
        v1_id,
        &target,
        FixedDeliveryPackageOptions::new(),
    )
    .expect("publish fixed T01 v1 package");

    // Fixed revision content, not current v2; project data and versions unchanged.
    assert_eq!(result.published.report.revision_id, v1_id);
    assert_eq!(result.published.report.revision_number, 1);
    let after = fx.workspace.snapshot().await;
    assert_eq!(after.revisions.len(), 2);
    assert_eq!(after.current, fx.v2_id);
    assert_eq!(fs::read(fx.workspace.dir.join("project.json")).unwrap(), project_bytes_before);
    assert!(after.preview_tasks.is_empty());
    assert!(fs::read_dir(fx.workspace.dir.join("revisions")).unwrap().next().is_none());

    for relative in [
        DELIVERY_MANIFEST_FILENAME,
        DELIVERY_FCPXML_RELATIVE_PATH,
        DELIVERY_SRT_RELATIVE_PATH,
        DELIVERY_VERSION_INFO_RELATIVE_PATH,
        DELIVERY_COMPATIBILITY_DETAIL_JSON,
        DELIVERY_COMPATIBILITY_DETAIL_TEXT,
        DELIVERY_RECONNECT_REPORT_JSON,
        DELIVERY_PUBLISH_REPORT_JSON,
    ] {
        assert!(target.join(relative).is_file(), "missing package file {relative}");
    }

    // FCPXML is valid lightweight XML, references packaged media only, and
    // does not contain current v2 content.
    let fcpxml = fs::read_to_string(target.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap();
    let srt = fs::read_to_string(target.join(DELIVERY_SRT_RELATIVE_PATH)).unwrap();
    assert!(validate_fcpxml_export_text(&fcpxml).is_ok());
    assert!(fcpxml.contains("今天讲三个问题"));
    assert!(fcpxml.contains("打开设置，选择导出"));
    assert!(!fcpxml.contains("V2当前版本字幕不应出现"));
    assert!(fcpxml.contains("project name=\"T01-C handoff fixture v1\""));
    assert!(srt.contains("00:00:04,000 --> 00:00:07,000"));
    assert!(srt.contains("今天讲三个问题"));
    assert!(srt.contains("00:00:34,000 --> 00:00:37,000"));
    assert!(srt.contains("打开设置，选择导出"));
    assert!(!srt.contains("V2当前版本字幕不应出现"));
    let expected_srt = render::export_srt(&fx.project.revisions[0]);
    assert_eq!(srt.as_bytes(), expected_srt.as_bytes());
    assert_eq!(String::from_utf8(srt.as_bytes().to_vec()).unwrap(), srt);

    let resolved_refs = verify_package_media_refs(&target);
    assert_eq!(resolved_refs.len(), 3);
    assert!(resolved_refs.iter().all(|(_, uri)| verify_refs_span(uri)), "special target path must be percent-encoded");

    // Manifest and version info are consistent with package bytes.
    let manifest_bytes = fs::read(target.join(DELIVERY_MANIFEST_FILENAME)).unwrap();
    let manifest = read_manifest(&target);
    assert_eq!(manifest.project_id, fx.project.id);
    assert_eq!(manifest.revision_id, v1_id);
    assert_eq!(manifest.revision_number, 1);
    assert_eq!(manifest.entries.len(), 3);
    assert!(manifest.entries.iter().all(|entry| entry.relative_path.is_ascii()));
    assert_eq!(
        manifest.entries.iter().map(|entry| entry.kind).collect::<Vec<_>>(),
        vec![
            cutline::export::snapshot::SnapshotMaterialKind::Video,
            cutline::export::snapshot::SnapshotMaterialKind::Video,
            cutline::export::snapshot::SnapshotMaterialKind::Audio,
        ]
    );
    let version: DeliveryPackageVersionInfo =
        serde_json::from_slice(&fs::read(target.join(DELIVERY_VERSION_INFO_RELATIVE_PATH)).unwrap())
            .unwrap();
    assert_eq!(version, result.version_info);
    assert_eq!(version.project_id, fx.project.id);
    assert_eq!(version.revision_id, v1_id);
    assert_eq!(version.revision_number, 1);
    assert_eq!(version.sequence.frames, 1875);
    assert_eq!(version.sequence.width, 1920);
    assert_eq!(version.sequence.height, 1080);
    assert_eq!(version.counts.clips, 4);
    assert_eq!(version.counts.overlays, 1);
    assert_eq!(version.counts.captions, 2);
    assert_eq!(version.counts.cues, 1);
    assert_eq!(version.counts.materials, 3);
    assert_eq!(version.counts.media_entries, 3);
    assert_eq!(version.manifest_sha256, sha256_hex(&manifest_bytes));
    assert_eq!(version.exports.fcpxml_sha256, sha256_hex(fcpxml.as_bytes()));
    assert_eq!(version.exports.srt_sha256, sha256_hex(srt.as_bytes()));
    assert!(version.deterministic);

    // Per-object compatibility report: marker meaning, DTD actual state, gaps,
    // unsupported items and file-layer-only honesty.
    let compat: DeliveryPackageCompatibilityDetail =
        serde_json::from_slice(&fs::read(target.join(DELIVERY_COMPATIBILITY_DETAIL_JSON)).unwrap())
            .unwrap();
    assert_eq!(compat, result.compatibility);
    assert!(compat.file_layer_only);
    assert!(!compat.real_final_cut_pro_verified);
    assert_eq!(compat.project_id, fx.project.id);
    assert_eq!(compat.revision_id, v1_id);
    assert!(!compat.dtd.checked);
    assert!(compat.dtd.status.starts_with("unverified"));
    assert!(!compat.dtd.status.contains("passed"));
    assert!(compat.dtd.message.contains("DTD"));
    assert!(compat.dtd.message.contains("未执行") || compat.dtd.message.contains("未校验"));
    assert!(!compat.markers.model_supports_markers);
    assert_eq!(compat.markers.xml_markers_emitted, 0);
    assert!(compat.markers.message.contains("不等同"));
    assert!(compat.markers.message.contains("音画失步"));
    assert!(compat.xml_references.all_resolved);
    assert_eq!(compat.xml_references.total, 3);
    assert_eq!(compat.xml_references.resolved, 3);
    assert!(compat.xml_references.inside_package_root);
    let count_kind = |kind: &str| compat.objects.iter().filter(|o| o.object_kind == kind).count();
    assert_eq!(count_kind("material"), 3);
    assert_eq!(count_kind("clip"), 4);
    assert_eq!(count_kind("overlay"), 1);
    assert_eq!(count_kind("caption"), 2);
    assert_eq!(count_kind("cue"), 1);
    assert!(
        compat
            .objects
            .iter()
            .filter(|o| o.object_kind != "material")
            .all(|o| o.delivery_status == SnapshotDeliveryStatus::Editable && o.emitted_in_fcpxml)
    );
    assert!(compat.gaps.iter().any(|gap| gap.contains("marker")));
    assert!(compat.gaps.iter().any(|gap| gap.contains("48 kHz") || gap.contains("audioRate")));
    assert!(compat.gaps.iter().any(|gap| gap.contains("DTD")));
    assert!(compat.gaps.iter().any(|gap| gap.contains("relink") || gap.contains("搬移")));
    assert!(compat.unsupported.iter().any(|item| item.contains("Final Cut Pro") && item.contains("未")));
    assert!(
        compat
            .unsupported
            .iter()
            .any(|item| item.to_ascii_lowercase().contains("ffmpeg"))
    );
    let compat_text = fs::read_to_string(target.join(DELIVERY_COMPATIBILITY_DETAIL_TEXT)).unwrap();
    assert_eq!(compat_text, compat.to_text());
    assert!(compat_text.contains("逐对象兼容性"));
    assert!(compat_text.contains("DTD 状态"));
    assert!(compat_text.contains("同步 marker"));

    // Package reports remain relative-path-only (FCPXML content is the only
    // documented absolute-URI exception).
    for relative in [
        DELIVERY_MANIFEST_FILENAME,
        DELIVERY_VERSION_INFO_RELATIVE_PATH,
        DELIVERY_COMPATIBILITY_DETAIL_JSON,
        DELIVERY_COMPATIBILITY_DETAIL_TEXT,
        DELIVERY_RECONNECT_REPORT_JSON,
        DELIVERY_PUBLISH_REPORT_JSON,
    ] {
        let text = fs::read_to_string(target.join(relative)).unwrap();
        assert_no_local_path(&text, fx._temp.path(), &fx.workspace, relative);
    }

    // Published report/export checks reflect fixed v1 and extra report files.
    let publish_report: DeliveryPublishReport =
        serde_json::from_slice(&fs::read(target.join(DELIVERY_PUBLISH_REPORT_JSON)).unwrap())
            .unwrap();
    assert!(publish_report.published);
    assert_eq!(publish_report.revision_id, v1_id);
    assert!(publish_report.report_files.contains(&DELIVERY_VERSION_INFO_RELATIVE_PATH.to_string()));
    assert!(publish_report.report_files.contains(&DELIVERY_COMPATIBILITY_DETAIL_JSON.to_string()));
    let fcpxml_check = publish_report
        .export_checks
        .iter()
        .find(|check| check.format == cutline::export::package::DeliveryExportFormat::Fcpxml)
        .unwrap();
    assert_eq!(fcpxml_check.sha256, sha256_hex(fcpxml.as_bytes()));
    assert!(publish_report.files.iter().any(|file| {
        file.relative_path == DELIVERY_VERSION_INFO_RELATIVE_PATH
            && file.role == cutline::export::package::DeliveryPublishedFileRole::CompatibilityReport
    }));

    // Independent verification with scripts/verify_fcpxml.py and T01 expected.
    let report_path = fx._temp.path().join("t01-verify-report.json");
    let (code, verdict, stdout, stderr) = run_verify_fcpxml(
        &target.join(DELIVERY_FCPXML_RELATIVE_PATH),
        true,
        &report_path,
    );
    println!(
        "verify_fcpxml T01 exit={code} dtd={} findings={} stderr={stderr}",
        verdict["dtd"]["status"],
        verdict["summary"]["reference_findings"]
    );
    assert!(verdict["xml_syntax"]["ok"].as_bool().unwrap());
    assert!(verdict["structure"]["version"]["ok"].as_bool().unwrap());
    assert!(verdict["structure"]["format"]["ok"].as_bool().unwrap());
    assert!(verdict["structure"]["hierarchy"]["ok"].as_bool().unwrap());
    assert!(verdict["structure"]["ok"].as_bool().unwrap());
    assert!(verdict["resources"]["ok"].as_bool().unwrap());
    let media_refs = verdict["media_refs"].as_array().unwrap();
    assert_eq!(media_refs.len(), 3);
    for media_ref in media_refs {
        assert_eq!(media_ref["exists"], true, "media ref must exist: {media_ref}");
        assert_eq!(media_ref["is_file"], true);
        assert_eq!(media_ref["ok"], true, "URI issues must be empty: {media_ref}");
    }
    let reference = &verdict["reference"];
    assert_eq!(reference["available"], true);
    let checks = &reference["checks"];
    assert_eq!(checks["main_track"]["matched"], 4);
    assert_eq!(checks["main_track"]["total"], 4);
    assert_eq!(checks["overlay"]["id"], "ov1");
    assert_eq!(checks["overlay"]["ok"], true);
    assert_eq!(checks["overlay"]["unexpected_count"], 0);
    assert_eq!(checks["captions"]["matched"], 2);
    assert_eq!(checks["captions"]["total"], 2);
    for cap in checks["captions"]["items"].as_array().unwrap() {
        assert_eq!(cap["ok"], true, "caption mismatch: {cap}");
    }
    assert_eq!(checks["audio"]["id"], "music1");
    assert_eq!(checks["audio"]["ok"], true);
    assert_eq!(checks["audio"]["unexpected_count"], 0);
    assert_eq!(checks["markers"]["expected"], 3);
    assert_eq!(checks["markers"]["actual"], 0);
    assert_eq!(checks["markers"]["ok"], false);
    assert_eq!(checks["sequence_duration"]["ok"], true);
    let findings = reference["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 3, "expected exactly the three missing-marker findings: {findings:?}");
    let mut finding_ids = BTreeSet::new();
    for finding in findings {
        assert_eq!(finding["kind"], "marker_missing");
        finding_ids.insert(finding["id"].as_str().unwrap().to_string());
    }
    assert_eq!(
        finding_ids.into_iter().collect::<Vec<_>>(),
        vec!["m1".to_string(), "m2".to_string(), "m3".to_string()]
    );
    let dtd_status = verdict["dtd"]["status"].as_str().unwrap();
    match dtd_status {
        "missing" => {
            assert_eq!(code, 1, "DTD missing is a hard error exit 1, stdout={stdout}");
            assert!(verdict["summary"]["hard_errors"].as_u64().unwrap() >= 1);
            assert_eq!(verdict["summary"]["file_level_ok"], false);
        }
        "passed" => {
            assert_eq!(code, 3, "file layer ok but 3 marker findings => exit 3, stdout={stdout}");
            assert_eq!(verdict["summary"]["hard_errors"], 0);
            assert_eq!(verdict["summary"]["file_level_ok"], true);
        }
        other => panic!("unexpected DTD status {other}: {stdout}"),
    }
    assert_eq!(verdict["summary"]["reference_findings"], 3);
    assert_eq!(verdict["summary"]["reference_ok"], false);
    assert_eq!(verdict["summary"]["exit_code"], code);

    if let Some(sample_dir) = std::env::var_os("CUTLINE_D01_SAMPLE_DIR") {
        let sample_dir = PathBuf::from(sample_dir);
        assert!(
            !sample_dir.exists()
                || fs::read_dir(&sample_dir)
                    .expect("read sample dir")
                    .next()
                    .is_none(),
            "CUTLINE_D01_SAMPLE_DIR must be absent or empty"
        );
        fs::create_dir_all(&sample_dir).expect("create sample dir");
        copy_tree(&target, &sample_dir);
        // The copied package must be relinked to its new root before external
        // verification, exercising the same move/relink path as deployment.
        relink_delivery_package_fcpxml(&sample_dir).expect("relink sample copy");
        let sample_report = sample_dir
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!(
                "{}-verify-report.json",
                sample_dir
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "sample".to_string())
            ));
        let (sample_code, _, sample_stdout, sample_stderr) = run_verify_fcpxml(
            &sample_dir.join(DELIVERY_FCPXML_RELATIVE_PATH),
            true,
            &sample_report,
        );
        println!(
            "T01 fixed delivery sample written: {} (verify exit={sample_code} stderr={sample_stderr})",
            sample_dir.display()
        );
        assert_eq!(sample_code, code, "{sample_stdout}");
        let sample_validation = validate_delivery_package_references(&sample_dir);
        assert!(
            sample_validation.portable_after_relocation,
            "relinked sample must pass strict report consistency: {:?}",
            sample_validation.issues
        );
    }
}

fn copy_tree(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).expect("create copy destination");
    for entry in fs::read_dir(source).expect("read source tree") {
        let entry = entry.expect("source entry");
        let target = destination.join(entry.file_name());
        if entry.file_type().expect("entry type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy file");
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Speed, external source link, special/long paths, cross-cut objects
// ---------------------------------------------------------------------------

#[tokio::test]
async fn speed_external_source_long_special_paths_and_cross_cut_objects() {
    let temp = delivery_tempdir();
    let (workspace, mut project) = init_project(&temp, "速度与源链接工程 100% #1").await;
    let a_id = Uuid::from_u128(0x3101);
    let b_id = Uuid::from_u128(0x3102);
    let music_id = Uuid::from_u128(0x3103);
    let rev_id = Uuid::from_u128(0x3201);

    let external_root = temp
        .path()
        .join("外部 素材 #1 100%")
        .join("子 目录 空格")
        .join("层 2 #3");
    fs::create_dir_all(&external_root).unwrap();
    let external_name = format!("{} #1 100%.mov", "长".repeat(24));
    let external_path = external_root.join(external_name);
    fs::write(&external_path, b"EXTERNAL-LINKED-SOURCE-PAYLOAD-01").unwrap();
    let external_bytes = fs::read(&external_path).unwrap();

    let long_logical = format!("{}速度片.mov", "长".repeat(40));
    project.assets = vec![
        video_asset(a_id, &long_logical, "mov", 200, None),
        video_asset(b_id, "外部 链接 #1 100%.mov", "mov", 200, Some(external_path.clone())),
    ];
    project.sounds = vec![sound(music_id, "音乐 M #1 100%.wav", 10_000)];
    let mut speed_clip = clip(Uuid::from_u128(0x3301), a_id, 0, 100, 0);
    speed_clip.speed = 2.0;
    let revision = Revision {
        id: rev_id,
        number: 1,
        parent: None,
        actor: "assistant".into(),
        turn_id: Uuid::from_u128(0x3401),
        clips: vec![
            speed_clip,
            clip(Uuid::from_u128(0x3302), b_id, 0, 50, 50),
        ],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 100,
        focus_frame: 0,
        mix: Mix {
            source_gain_db: 0.0,
            duck_music: false,
            cues: vec![
                Cue::from_parts(music_id, "music", 2_000, 0, 0, 2_000, -6.0, 0, 0).unwrap(),
            ],
        },
        overlays: vec![overlay(Uuid::from_u128(0x3303), b_id, 10, 25, 75)],
        captions: vec![caption(Uuid::from_u128(0x3304), 40, 80, "跨剪点标题字幕")],
    };
    project.revisions = vec![revision];
    project.current = Some(rev_id);
    project.turns = Vec::new();
    project.covers = Vec::new();
    project.workspace_dir = None;
    project.workspace_files = Vec::new();
    project.workspace_issues = Vec::new();

    fs::create_dir_all(workspace.dir.join("media")).unwrap();
    fs::create_dir_all(workspace.dir.join("sounds")).unwrap();
    fs::write(
        workspace.dir.join("media").join(format!("{a_id}.mov")),
        b"SPEED-ASSET-A-PAYLOAD",
    )
    .unwrap();
    fs::write(workspace.sound_path(music_id), b"SPEED-MUSIC-PAYLOAD").unwrap();
    persist_project(&workspace, &mut project).await;

    let output_root = temp.path().join("输出 目录 #1 100%");
    fs::create_dir_all(output_root.join("多 组件")).unwrap();
    let target = output_root.join("多 组件").join("交付 包 中文 #1 100%");
    let result = publish_fixed_delivery_package(
        &workspace,
        &project,
        rev_id,
        &target,
        FixedDeliveryPackageOptions::new(),
    )
    .expect("publish speed/external package");
    assert_eq!(result.published.report.revision_id, rev_id);

    let fcpxml = fs::read_to_string(target.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap();
    assert!(validate_fcpxml_export_text(&fcpxml).is_ok());
    assert!(fcpxml.contains("<timeMap>"), "speed must be represented with timeMap");
    assert!(fcpxml.contains("lane=\"1\""), "overlay lane");
    assert!(fcpxml.contains("lane=\"-1\""), "independent audio lane");
    assert!(fcpxml.contains("跨剪点标题字幕"));
    assert!(fcpxml.contains("adjust-volume amount=\"-6.0dB\""));

    let manifest = read_manifest(&target);
    assert_eq!(manifest.entries.len(), 3);
    for entry in &manifest.entries {
        assert!(entry.relative_path.is_ascii(), "{}", entry.relative_path);
        assert!(entry.relative_path.contains('/'));
        for component in entry.relative_path.split('/') {
            assert!(component.len() <= 120, "{}", component);
        }
        let packaged = fs::read(target.join(&entry.relative_path)).unwrap();
        assert_eq!(sha256_hex(&packaged), entry.sha256);
    }
    let external_entry = manifest
        .entries
        .iter()
        .find(|entry| entry.material_ids.contains(&b_id))
        .expect("external entry");
    assert_eq!(fs::read(target.join(&external_entry.relative_path)).unwrap(), external_bytes);
    assert_eq!(fs::read(&external_path).unwrap(), external_bytes, "external source untouched");
    assert_eq!(
        result
            .compatibility
            .objects
            .iter()
            .find(|object| object.object_kind == "material" && object.object_id == b_id.to_string())
            .unwrap()
            .details
            .iter()
            .any(|detail| detail.contains("源链接")),
        true
    );
    let speed_object = result
        .compatibility
        .objects
        .iter()
        .find(|object| object.object_id == Uuid::from_u128(0x3301).to_string())
        .expect("speed clip object");
    assert_eq!(speed_object.delivery_status, SnapshotDeliveryStatus::PartialRender);
    assert!(speed_object.reason.as_deref().unwrap().contains("变速"));
    assert!(speed_object.details.iter().any(|detail| detail.contains("timeMap")));
    assert!(speed_object.emitted_in_fcpxml);

    let resolved = verify_package_media_refs(&target);
    assert_eq!(resolved.len(), 3);
    assert!(resolved.iter().all(|(_, uri)| verify_refs_span(uri)));
    let validation = validate_delivery_package_references(&target);
    assert!(validation.all_manifest_reconnected);
    assert!(validation.all_xml_references_resolved);
    assert!(validation.portable_after_relocation);
    assert!(validation.issues.is_empty(), "{:?}", validation.issues);
}

// ---------------------------------------------------------------------------
// 3. Pure project export: no FFmpeg / preview worker / revision increase
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pure_project_export_does_not_trigger_preview_worker_ffmpeg_or_new_revision() {
    let fx = t01_fixture().await;
    let v1_id = fx.v1_id;
    let workspace_tree_before = snapshot_tree(&fx.workspace.dir);
    let snapshot_before = fx.workspace.snapshot().await;
    assert!(snapshot_before.preview_tasks.is_empty());
    assert!(snapshot_before.previews.is_empty());
    assert_eq!(snapshot_before.revisions.len(), 2);

    let wrap_dir = fx._temp.path().join("ffmpeg-wrapper");
    fs::create_dir_all(&wrap_dir).unwrap();
    let ffmpeg_log = fx._temp.path().join("ffmpeg-was-called.log");
    let script_body = format!(
        "#!/bin/sh\necho \"$0 $*\" >> '{}'\nexit 1\n",
        ffmpeg_log.display()
    );
    let mut script_paths = Vec::new();
    for name in ["ffmpeg", "ffprobe", "filmcraft-cli"] {
        let path = wrap_dir.join(name);
        fs::write(&path, &script_body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        script_paths.push(path);
    }
    let _guard = EnvVarGuard::set(&[
        ("FFMPEG", script_paths[0].to_str().unwrap()),
        ("FFPROBE", script_paths[1].to_str().unwrap()),
        ("FILMCRAFT_CLI", script_paths[2].to_str().unwrap()),
    ]);

    let target = fx._temp.path().join("纯工程包").join("v1-project-only");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    let result = publish_fixed_delivery_package(
        &fx.workspace,
        &fx.project,
        v1_id,
        &target,
        FixedDeliveryPackageOptions::new(),
    )
    .expect("pure project package publish");
    assert_eq!(result.published.report.revision_id, v1_id);

    assert!(!ffmpeg_log.exists(), "pure project package must not invoke FFmpeg/FFprobe");
    let after = fx.workspace.snapshot().await;
    assert_eq!(after.revisions.len(), 2, "no new revision");
    assert_eq!(after.current, fx.v2_id, "current cursor untouched");
    assert!(after.preview_tasks.is_empty(), "no preview worker task");
    assert!(after.previews.is_empty(), "no preview state mutation");
    assert_eq!(snapshot_tree(&fx.workspace.dir), workspace_tree_before, "project/workspace files unchanged");
    assert!(fs::read_dir(fx.workspace.dir.join("revisions")).unwrap().next().is_none());
    let manifest = read_manifest(&target);
    assert_eq!(manifest.entries.len(), 3);
    assert!(manifest.entries.iter().all(|entry| !entry.relative_path.ends_with(".mp4")));
    assert!(!package_has_preview_mp4(&target));
}

fn package_has_preview_mp4(root: &Path) -> bool {
    fn walk(path: &Path) -> bool {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if walk(&path) {
                        return true;
                    }
                } else if path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().to_lowercase().contains("preview.mp4"))
                {
                    return true;
                }
            }
        }
        false
    }
    walk(root)
}

// ---------------------------------------------------------------------------
// 4. Move directory -> stale XML refs reported -> relink restores portability
// ---------------------------------------------------------------------------

#[tokio::test]
async fn moved_package_reports_stale_xml_refs_then_relink_restores_portable_validation() {
    let fx = t01_fixture().await;
    let v1_id = fx.v1_id;
    let output_root = fx._temp.path().join("搬移测试");
    fs::create_dir_all(&output_root).unwrap();
    let original = output_root.join("原始 包");
    let result = publish_fixed_delivery_package(
        &fx.workspace,
        &fx.project,
        v1_id,
        &original,
        FixedDeliveryPackageOptions::new(),
    )
    .expect("publish original package");

    let initial = validate_delivery_package_references(&original);
    assert!(initial.all_manifest_reconnected);
    assert!(initial.all_xml_references_resolved);
    assert!(initial.portable_after_relocation);
    assert!(initial.issues.is_empty());
    assert_eq!(initial.xml_references_total, 3);

    let old_fcpxml_hash = sha256_hex(&fs::read(original.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap());
    let moved = output_root.join("搬移 后 #2 100% 中文");
    fs::rename(&original, &moved).expect("move package directory");
    assert!(!original.exists());

    let stale = validate_delivery_package_references(&moved);
    println!("stale validation: {:?}", stale.issues);
    assert!(stale.all_manifest_reconnected, "manifest files moved together");
    assert!(!stale.all_xml_references_resolved, "old absolute XML refs must not pass after move");
    assert!(!stale.portable_after_relocation);
    assert!(!stale.issues.is_empty());
    assert!(
        stale
            .xml_references
            .iter()
            .any(|check| check.status == DeliveryXmlReferenceStatus::Missing
                || check.status == DeliveryXmlReferenceStatus::OutsidePackageRoot)
    );
    assert!(
        stale
            .recovery_steps
            .iter()
            .any(|step| step.contains("relink_delivery_package_fcpxml"))
    );

    let relink = relink_delivery_package_fcpxml(&moved).expect("relink moved package");
    assert!(relink.succeeded);
    assert_eq!(relink.relinked_references, 3);
    assert!(relink.all_manifest_reconnected);
    assert!(relink.all_xml_references_resolved);
    assert!(relink.portable_after_relocation);
    assert!(relink.wrote_fcpxml);
    assert!(relink.wrote_reports);
    assert!(relink.issues.is_empty());
    assert!(moved.join(DELIVERY_RELINK_REPORT_JSON).is_file());
    assert!(moved.join(DELIVERY_RELINK_REPORT_TEXT).is_file());
    assert!(!original.exists(), "relink must not recreate old target");

    let moved_fcpxml_bytes = fs::read(moved.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap();
    assert_ne!(sha256_hex(&moved_fcpxml_bytes), old_fcpxml_hash);
    let moved_fcpxml = String::from_utf8(moved_fcpxml_bytes.clone()).unwrap();
    assert!(validate_fcpxml_export_text(&moved_fcpxml).is_ok());
    let moved_root_canon = fs::canonicalize(&moved).unwrap();
    for media_ref in extract_fcpxml_media_refs(&moved_fcpxml) {
        let decoded = decode_delivery_file_uri(&media_ref.src).expect("decoded relinked URI");
        let path = PathBuf::from(decoded.path);
        let canonical = fs::canonicalize(&path).expect("relinked file exists");
        assert!(canonical.starts_with(&moved_root_canon));
    }
    let resolved = verify_package_media_refs(&moved);
    assert_eq!(resolved.len(), 3);
    let validated = validate_delivery_package_references(&moved);
    assert!(validated.portable_after_relocation, "{:?}", validated.issues);
    assert!(validated.all_xml_references_resolved);
    assert!(validated.issues.is_empty());

    let relink_report_json = fs::read_to_string(moved.join(DELIVERY_RELINK_REPORT_JSON)).unwrap();
    assert!(relink_report_json.contains("\"succeeded\": true"));
    let publish_report: DeliveryPublishReport =
        serde_json::from_slice(&fs::read(moved.join(DELIVERY_PUBLISH_REPORT_JSON)).unwrap()).unwrap();
    let fcpxml_check = publish_report
        .export_checks
        .iter()
        .find(|check| check.format == cutline::export::package::DeliveryExportFormat::Fcpxml)
        .unwrap();
    assert_eq!(fcpxml_check.sha256, sha256_hex(&moved_fcpxml_bytes));
    let version: DeliveryPackageVersionInfo =
        serde_json::from_slice(&fs::read(moved.join(DELIVERY_VERSION_INFO_RELATIVE_PATH)).unwrap())
            .unwrap();
    assert_eq!(version.exports.fcpxml_sha256, sha256_hex(&moved_fcpxml_bytes));
    let compat: DeliveryPackageCompatibilityReport =
        serde_json::from_slice(&fs::read(moved.join(DELIVERY_RECONNECT_REPORT_JSON)).unwrap()).unwrap();
    assert!(compat.reconnect.all_reconnected);
    assert!(publish_report.published);
    let _ = result;
}

// ---------------------------------------------------------------------------
// 5. Missing/modified package media blocks relink, old FCPXML untouched
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_or_modified_package_media_blocks_relink_and_preserves_old_result() {
    let fx = t01_fixture().await;
    let v1_id = fx.v1_id;
    let output_root = fx._temp.path().join("缺源测试");
    fs::create_dir_all(&output_root).unwrap();

    // Case A: missing packaged media file (source missing for current package).
    let target_a = output_root.join("missing-package");
    publish_fixed_delivery_package(
        &fx.workspace,
        &fx.project,
        v1_id,
        &target_a,
        FixedDeliveryPackageOptions::new(),
    )
    .expect("publish package for missing case");
    let moved_a = output_root.join("moved-missing");
    fs::rename(&target_a, &moved_a).unwrap();
    let manifest_a = read_manifest(&moved_a);
    let removed_entry = manifest_a
        .entries
        .iter()
        .find(|entry| entry.kind == cutline::export::snapshot::SnapshotMaterialKind::Video)
        .expect("video entry")
        .clone();
    fs::remove_file(moved_a.join(&removed_entry.relative_path)).unwrap();
    let fcpxml_before_a = fs::read(moved_a.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap();
    let validation_a = validate_delivery_package_references(&moved_a);
    assert!(!validation_a.all_manifest_reconnected);
    assert!(!validation_a.all_xml_references_resolved);
    assert!(!validation_a.portable_after_relocation);
    assert!(
        validation_a
            .xml_references
            .iter()
            .any(|check| check.status == DeliveryXmlReferenceStatus::Missing)
    );
    assert!(validation_a.issues.iter().any(|issue| issue.contains("缺失") || issue.contains("missing") || issue.contains(&removed_entry.relative_path)));
    let error_a = relink_delivery_package_fcpxml(&moved_a).expect_err("missing media must block relink");
    assert!(!error_a.report.succeeded);
    assert!(!error_a.report.wrote_fcpxml);
    assert!(!error_a.report.wrote_reports);
    assert!(!error_a.report.issues.is_empty());
    assert_eq!(
        fs::read(moved_a.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap(),
        fcpxml_before_a,
        "failed relink must preserve old FCPXML bytes"
    );
    assert!(!moved_a.join(DELIVERY_RELINK_REPORT_JSON).exists());
    assert_no_transients(&output_root);

    // Case B: same-name package media modified to different content.
    let target_b = output_root.join("modified-package");
    publish_fixed_delivery_package(
        &fx.workspace,
        &fx.project,
        v1_id,
        &target_b,
        FixedDeliveryPackageOptions::new(),
    )
    .expect("publish package for modified case");
    let manifest_b = read_manifest(&target_b);
    let modified_entry = manifest_b.entries[0].clone();
    let modified_path = target_b.join(&modified_entry.relative_path);
    let mut bytes = fs::read(&modified_path).unwrap();
    let first = bytes[0];
    bytes[0] = first.wrapping_add(1);
    fs::write(&modified_path, &bytes).unwrap();
    let fcpxml_before_b = fs::read(target_b.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap();
    let validation_b = validate_delivery_package_references(&target_b);
    assert!(!validation_b.all_manifest_reconnected);
    assert!(!validation_b.all_xml_references_resolved);
    assert!(!validation_b.portable_after_relocation);
    assert!(
        validation_b
            .xml_references
            .iter()
            .any(|check| check.status == DeliveryXmlReferenceStatus::HashMismatch)
    );
    let error_b = relink_delivery_package_fcpxml(&target_b).expect_err("modified media must block relink");
    assert!(!error_b.report.succeeded);
    assert!(!error_b.report.issues.is_empty());
    assert_eq!(
        fs::read(target_b.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap(),
        fcpxml_before_b
    );
    assert!(!target_b.join(DELIVERY_RELINK_REPORT_JSON).exists());

    // Original workspace source files were never modified by failed relinks.
    assert_eq!(
        fs::read(fx.workspace.dir.join("media").join(format!("{}.mov", fx.a_id))).unwrap(),
        b"T01-A-media-payload-synthetic"
    );
}

// ---------------------------------------------------------------------------
// 6. Same-name different-content/source, target conflict, failure cleanup
// ---------------------------------------------------------------------------

#[tokio::test]
async fn same_name_different_content_special_paths_target_conflict_and_failure_cleanup() {
    let temp = delivery_tempdir();
    let (workspace, mut project) = init_project(&temp, "同名不同内容 #1 100%").await;
    let a_id = Uuid::from_u128(0x4101);
    let b_id = Uuid::from_u128(0x4102);
    let c_id = Uuid::from_u128(0x4103);
    let external_dir = temp.path().join("另一 来源 目录 #1 100%");
    fs::create_dir_all(&external_dir).unwrap();
    let external_same_name = external_dir.join("clip.mov");
    let bytes_c = b"THIRD-SAME-NAME-EXTERNAL-SOURCE-CCCC";
    fs::write(&external_same_name, bytes_c).unwrap();
    project.assets = vec![
        video_asset(a_id, "clip.mov", "mov", 100, None),
        video_asset(b_id, "clip.mov", "mov", 100, None),
        video_asset(c_id, "clip.mov", "mov", 100, Some(external_same_name.clone())),
    ];
    project.revisions = vec![Revision {
        id: Uuid::from_u128(0x4201),
        number: 1,
        parent: None,
        actor: "assistant".into(),
        turn_id: Uuid::from_u128(0x4301),
        clips: vec![
            clip(Uuid::from_u128(0x4401), a_id, 0, 50, 0),
            clip(Uuid::from_u128(0x4402), b_id, 0, 50, 50),
            clip(Uuid::from_u128(0x4404), c_id, 0, 50, 100),
        ],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 150,
        focus_frame: 0,
        mix: Mix { source_gain_db: 0.0, duck_music: false, cues: Vec::new() },
        overlays: Vec::new(),
        captions: vec![caption(Uuid::from_u128(0x4403), 0, 50, "同名素材字幕")],
    }];
    project.current = Some(Uuid::from_u128(0x4201));
    project.turns = Vec::new();
    project.covers = Vec::new();
    project.workspace_dir = None;
    project.workspace_files = Vec::new();
    project.workspace_issues = Vec::new();

    fs::create_dir_all(workspace.dir.join("media")).unwrap();
    let bytes_a = b"FIRST-SAME-NAME-CONTENT-AAAA";
    let bytes_b = b"SECOND-SAME-NAME-CONTENT-BBBB";
    fs::write(workspace.dir.join("media").join(format!("{a_id}.mov")), bytes_a).unwrap();
    fs::write(workspace.dir.join("media").join(format!("{b_id}.mov")), bytes_b).unwrap();
    persist_project(&workspace, &mut project).await;
    let source_tree_before = snapshot_tree(&workspace.dir);

    let parent = temp.path().join("输出 根 #1 100%");
    fs::create_dir_all(parent.join("多 层")).unwrap();
    let target = parent.join("多 层").join("同名 素材 包 #1 100%");
    let revision_id = project.revisions[0].id;
    let first = publish_fixed_delivery_package(
        &workspace,
        &project,
        revision_id,
        &target,
        FixedDeliveryPackageOptions::new(),
    )
    .expect("publish same-name package");
    let manifest = read_manifest(&target);
    assert_eq!(manifest.entries.len(), 3);
    let entry_a = manifest.entries.iter().find(|entry| entry.material_ids.contains(&a_id)).unwrap();
    let entry_b = manifest.entries.iter().find(|entry| entry.material_ids.contains(&b_id)).unwrap();
    let entry_c = manifest.entries.iter().find(|entry| entry.material_ids.contains(&c_id)).unwrap();
    assert_ne!(entry_a.relative_path, entry_b.relative_path);
    assert_ne!(entry_a.relative_path, entry_c.relative_path);
    assert_ne!(entry_b.relative_path, entry_c.relative_path);
    assert!(entry_a.relative_path.is_ascii() && entry_b.relative_path.is_ascii() && entry_c.relative_path.is_ascii());
    assert_eq!(fs::read(target.join(&entry_a.relative_path)).unwrap(), bytes_a);
    assert_eq!(fs::read(target.join(&entry_b.relative_path)).unwrap(), bytes_b);
    assert_eq!(fs::read(target.join(&entry_c.relative_path)).unwrap(), bytes_c);
    assert_eq!(fs::read(&external_same_name).unwrap(), bytes_c, "external same-name source untouched");
    assert_eq!(entry_a.logical_name, "clip.mov");
    assert_eq!(entry_b.logical_name, "clip.mov");
    assert_eq!(entry_c.logical_name, "clip.mov");
    let refs = verify_package_media_refs(&target);
    assert_eq!(refs.len(), 3);
    assert!(validate_delivery_package_references(&target).portable_after_relocation);
    for relative in [
        DELIVERY_MANIFEST_FILENAME,
        DELIVERY_VERSION_INFO_RELATIVE_PATH,
        DELIVERY_COMPATIBILITY_DETAIL_JSON,
        DELIVERY_COMPATIBILITY_DETAIL_TEXT,
        DELIVERY_PUBLISH_REPORT_JSON,
    ] {
        let text = fs::read_to_string(target.join(relative)).unwrap();
        assert_no_local_path(&text, temp.path(), &workspace, relative);
    }
    let _ = first;

    // Package target cannot overlap project data/workspace or source ancestry,
    // even with replace_existing enabled.
    let workspace_tree_before_target_guard = snapshot_tree(&workspace.dir);
    let protected_ws = publish_fixed_delivery_package(
        &workspace,
        &project,
        revision_id,
        &workspace.dir,
        FixedDeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect_err("workspace directory must not be used as package target");
    assert_eq!(protected_ws.kind(), DeliveryPublishFailureKind::InvalidTarget);
    assert_eq!(snapshot_tree(&workspace.dir), workspace_tree_before_target_guard);
    let external_guard_dir = temp.path().join("受保护 源目录");
    fs::create_dir_all(&external_guard_dir).unwrap();
    let guarded_source = external_guard_dir.join("guard.mov");
    fs::write(&guarded_source, b"GUARDED-SOURCE").unwrap();
    let mut guarded_project = project.clone();
    guarded_project.assets[0].external_path = Some(guarded_source.clone());
    let protected_source = publish_fixed_delivery_package(
        &workspace,
        &guarded_project,
        revision_id,
        &external_guard_dir,
        FixedDeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect_err("source-containing directory must not be replaced");
    assert_eq!(protected_source.kind(), DeliveryPublishFailureKind::InvalidTarget);
    assert_eq!(fs::read(&guarded_source).unwrap(), b"GUARDED-SOURCE");
    assert!(external_guard_dir.is_dir());

    // Existing target is refused by default and preserved byte-for-byte.
    let tree_before_conflict = snapshot_tree(&target);
    let conflict = publish_fixed_delivery_package(
        &workspace,
        &project,
        revision_id,
        &target,
        FixedDeliveryPackageOptions::new(),
    )
    .expect_err("existing target must conflict");
    assert_eq!(conflict.kind(), DeliveryPublishFailureKind::OutputConflict);
    assert_eq!(snapshot_tree(&target), tree_before_conflict);
    assert!(conflict.report.revision_id == revision_id);
    assert_no_transients(&parent);

    // Explicit replace with injected failure preserves old target and cleans
    // only the task-owned staging directory.
    let fail_hook: Arc<dyn cutline::export::package::DeliveryPublishHook> =
        Arc::new(|event: &PackagePublishEvent<'_>| {
            if event.kind == PackagePublishEventKind::DuringCopyFile {
                Err(InjectedPackageFailure::new(
                    DeliveryPublishFailureKind::DiskFull,
                    "注入磁盘不足（测试）",
                ))
            } else {
                Ok(())
            }
        });
    let failed = publish_fixed_delivery_package(
        &workspace,
        &project,
        revision_id,
        &target,
        FixedDeliveryPackageOptions::new()
            .with_replace_existing(true)
            .with_hook(fail_hook),
    )
    .expect_err("injected copy failure must fail publish");
    assert_eq!(failed.kind(), DeliveryPublishFailureKind::DiskFull);
    assert_eq!(snapshot_tree(&target), tree_before_conflict, "old package preserved");
    assert_no_transients(&parent);
    assert!(!failed.report.failure.as_ref().unwrap().staging_leftover.is_some());

    // Successful explicit replace swaps to a new complete package.
    let replaced = publish_fixed_delivery_package(
        &workspace,
        &project,
        revision_id,
        &target,
        FixedDeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect("explicit replace succeeds");
    assert!(replaced.published.replaced_existing);
    assert!(replaced.published.report.published);
    assert_no_transients(&parent);
    assert_eq!(snapshot_tree(&workspace.dir), source_tree_before, "sources/project unchanged");
}

// ---------------------------------------------------------------------------
// 7. Missing/all-missing media fails consistently, target not created, old kept
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_and_no_usable_media_fail_consistently_without_touching_old_target() {
    let temp = delivery_tempdir();
    let (workspace, mut project) = init_project(&temp, "缺源一致性").await;
    let a_id = Uuid::from_u128(0x5101);
    let missing_external = temp.path().join("不存在 的 素材 #1 100%.mov");
    let missing_normalized_id = Uuid::from_u128(0x5102);
    project.assets = vec![
        video_asset(a_id, "A.mov", "mov", 100, Some(missing_external)),
        video_asset(missing_normalized_id, "B.mov", "mov", 100, None),
    ];
    let revision_id = Uuid::from_u128(0x5201);
    project.revisions = vec![Revision {
        id: revision_id,
        number: 1,
        parent: None,
        actor: "assistant".into(),
        turn_id: Uuid::from_u128(0x5301),
        clips: vec![
            clip(Uuid::from_u128(0x5401), a_id, 0, 50, 0),
            clip(Uuid::from_u128(0x5402), missing_normalized_id, 0, 50, 50),
        ],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 100,
        focus_frame: 0,
        mix: Mix { source_gain_db: 0.0, duck_music: false, cues: Vec::new() },
        overlays: Vec::new(),
        captions: vec![caption(Uuid::from_u128(0x5403), 0, 50, "缺源字幕")],
    }];
    project.current = Some(revision_id);
    project.turns = Vec::new();
    project.covers = Vec::new();
    project.workspace_dir = None;
    project.workspace_files = Vec::new();
    project.workspace_issues = Vec::new();
    fs::create_dir_all(workspace.dir.join("media")).unwrap();
    persist_project(&workspace, &mut project).await;
    let tree_before = snapshot_tree(&workspace.dir);
    let out = temp.path().join("缺源输出");
    fs::create_dir_all(&out).unwrap();

    let target = out.join("new-missing");
    let error = publish_fixed_delivery_package(
        &workspace,
        &project,
        revision_id,
        &target,
        FixedDeliveryPackageOptions::new(),
    )
    .expect_err("missing media must fail");
    assert_eq!(error.kind(), DeliveryPublishFailureKind::SourceMissing);
    assert!(!target.exists());
    assert_no_transients(&out);
    assert_eq!(snapshot_tree(&workspace.dir), tree_before);
    assert!(error.report.failure.as_ref().unwrap().message.contains("素材引用") || error.report.failure.as_ref().unwrap().message.contains("素材"));

    // Existing old package is preserved when a later fixed publish fails for
    // missing media.
    let old_target = out.join("old-valid-package");
    fs::create_dir_all(&old_target).unwrap();
    fs::write(old_target.join("old-sentinel.txt"), b"OLD-DELIVERY-MUST-SURVIVE").unwrap();
    let old_tree = snapshot_tree(&old_target);
    let error_old = publish_fixed_delivery_package(
        &workspace,
        &project,
        revision_id,
        &old_target,
        FixedDeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect_err("missing media must not replace old target");
    assert_eq!(error_old.kind(), DeliveryPublishFailureKind::SourceMissing);
    assert_eq!(snapshot_tree(&old_target), old_tree);
    assert_no_transients(&out);

    // Unknown fixed revision does not fall back to current and touches nothing.
    let missing_revision_error = publish_fixed_delivery_package(
        &workspace,
        &project,
        Uuid::from_u128(0xdead),
        &out.join("missing-revision"),
        FixedDeliveryPackageOptions::new(),
    )
    .expect_err("missing revision must be revision_not_found");
    assert_eq!(
        missing_revision_error.kind(),
        DeliveryPublishFailureKind::RevisionNotFound
    );
    assert!(!out.join("missing-revision").exists());
    assert_eq!(snapshot_tree(&workspace.dir), tree_before);
}

fn assert_no_transients(directory: &Path) {
    assert!(
        transient_entries(directory).is_empty(),
        "unexpected staging/backup leftovers: {:?}",
        transient_entries(directory)
    );
}

// ---------------------------------------------------------------------------
// Rework round 2: target guard, relink report consistency, hard-link aliases
// ---------------------------------------------------------------------------

#[tokio::test]
async fn target_guard_protects_bound_workspace_siblings_ancestors_symlinks_and_owned_exports() {
    let temp = delivery_tempdir();
    let ancestor = temp.path().join("用户 根 祖先目录");
    let user_ws = ancestor.join("绑定 素材目录 #1 100%");
    fs::create_dir_all(user_ws.join("素材子目录")).unwrap();
    fs::write(ancestor.join("ancestor-keep.txt"), b"ANCESTOR-KEEP").unwrap();
    let original_source = user_ws.join("珍贵原始素材.mov");
    let subdir_source = user_ws.join("素材子目录").join("片段.mov");
    fs::write(&original_source, b"USER-ORIGINAL-SOURCE-MUST-SURVIVE").unwrap();
    fs::write(&subdir_source, b"SUBDIR-ORIGINAL-SOURCE").unwrap();

    let data_dir = temp.path().join("data");
    let store = Store::open(&data_dir).expect("open store");
    let created = store.create("current-project".into()).await.unwrap();
    let sibling_created = store.create("sibling-project".into()).await.unwrap();
    let workspace = store.get(created.id).await.unwrap();
    let sibling_workspace = store.get(sibling_created.id).await.unwrap();
    drop(store);
    assert!(sibling_workspace.dir.join("project.json").is_file());
    let sibling_tree = snapshot_tree(&sibling_workspace.dir);

    let a_id = Uuid::from_u128(0x6101);
    let b_id = Uuid::from_u128(0x6102);
    let rev_id = Uuid::from_u128(0x6201);
    let mut project = created;
    project.name = "current-project".into();
    project.rate = Some(Rate { num: 25, den: 1 });
    project.workspace_dir = Some(user_ws.clone());
    project.workspace_files = vec!["珍贵原始素材.mov".into(), "素材子目录/片段.mov".into()];
    let mut asset_a = video_asset(a_id, "珍贵原始素材.mov", "mov", 100, None);
    asset_a.workspace_rel = Some("珍贵原始素材.mov".into());
    let mut asset_b = video_asset(b_id, "片段.mov", "mov", 100, None);
    asset_b.workspace_rel = Some("素材子目录/片段.mov".into());
    project.assets = vec![asset_a, asset_b];
    project.revisions = vec![Revision {
        id: rev_id,
        number: 1,
        parent: None,
        actor: "assistant".into(),
        turn_id: Uuid::from_u128(0x6301),
        clips: vec![
            clip(Uuid::from_u128(0x6401), a_id, 0, 50, 0),
            clip(Uuid::from_u128(0x6402), b_id, 0, 50, 50),
        ],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 100,
        focus_frame: 0,
        mix: Mix { source_gain_db: 0.0, duck_music: false, cues: Vec::new() },
        overlays: Vec::new(),
        captions: vec![caption(Uuid::from_u128(0x6403), 0, 50, "目标保护字幕")],
    }];
    project.current = Some(rev_id);
    project.turns = Vec::new();
    project.covers = Vec::new();
    project.workspace_issues = Vec::new();
    fs::create_dir_all(workspace.dir.join("media")).unwrap();
    fs::write(workspace.dir.join("media").join(format!("{a_id}.mov")), b"NORMALIZED-A").unwrap();
    fs::write(workspace.dir.join("media").join(format!("{b_id}.mov")), b"NORMALIZED-B").unwrap();
    persist_project(&workspace, &mut project).await;
    let workspace_tree_before = snapshot_tree(&workspace.dir);
    let data_tree_before = snapshot_tree(&data_dir);
    let user_tree_before = snapshot_tree(&user_ws);
    let ancestor_tree_before = snapshot_tree(&ancestor);

    let guarded_targets = [
        ("workspace root", user_ws.clone()),
        ("workspace ancestor", ancestor.clone()),
        ("source-containing dir", user_ws.join("素材子目录")),
        ("sibling project data", sibling_workspace.dir.clone()),
        ("projects dir", workspace.dir.parent().unwrap().to_path_buf()),
        ("data dir", data_dir.clone()),
    ];
    for (label, target) in &guarded_targets {
        let error = match publish_fixed_delivery_package(
            &workspace,
            &project,
            rev_id,
            target,
            FixedDeliveryPackageOptions::new().with_replace_existing(true),
        ) {
            Ok(_) => panic!("target guard must reject {label}"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), DeliveryPublishFailureKind::InvalidTarget, "{label}");
    }
    assert_eq!(snapshot_tree(&user_ws), user_tree_before, "user workspace unchanged");
    assert_eq!(snapshot_tree(&ancestor), ancestor_tree_before, "workspace ancestor unchanged");
    assert_eq!(fs::read(&original_source).unwrap(), b"USER-ORIGINAL-SOURCE-MUST-SURVIVE");
    assert_eq!(fs::read(&subdir_source).unwrap(), b"SUBDIR-ORIGINAL-SOURCE");
    assert_eq!(snapshot_tree(&sibling_workspace.dir), sibling_tree, "sibling project untouched");
    assert_eq!(snapshot_tree(&workspace.dir), workspace_tree_before, "current project untouched");
    assert_eq!(snapshot_tree(&data_dir), data_tree_before, "data dir untouched");

    // Arbitrary existing directory with unowned user files must not be
    // replaced even when replace_existing=true.
    let arbitrary = temp.path().join("user-existing-dir");
    fs::create_dir_all(&arbitrary).unwrap();
    fs::write(arbitrary.join("user.txt"), b"USER-FILE-KEEP").unwrap();
    let arbitrary_tree = snapshot_tree(&arbitrary);
    let arbitrary_error = publish_fixed_delivery_package(
        &workspace,
        &project,
        rev_id,
        &arbitrary,
        FixedDeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect_err("unowned existing directory must be rejected");
    assert_eq!(arbitrary_error.kind(), DeliveryPublishFailureKind::InvalidTarget);
    assert_eq!(snapshot_tree(&arbitrary), arbitrary_tree);

    // Existing directory containing a hard-link alias to a bound source file.
    let alias_target = temp.path().join("alias-existing-dir");
    fs::create_dir_all(&alias_target).unwrap();
    fs::write(alias_target.join("keep.txt"), b"KEEP-ALIAS-DIR").unwrap();
    fs::hard_link(&original_source, alias_target.join("source-alias.mov")).unwrap();
    let alias_tree = snapshot_tree(&alias_target);
    let alias_error = publish_fixed_delivery_package(
        &workspace,
        &project,
        rev_id,
        &alias_target,
        FixedDeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect_err("existing dir containing hardlink alias of bound source must be rejected");
    assert_eq!(alias_error.kind(), DeliveryPublishFailureKind::InvalidTarget);
    assert_eq!(snapshot_tree(&alias_target), alias_tree);
    assert_eq!(fs::read(&original_source).unwrap(), b"USER-ORIGINAL-SOURCE-MUST-SURVIVE");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let link_parent = temp.path().join("symlink-parent");
        symlink(&user_ws, &link_parent).unwrap();
        let symlink_parent_error = publish_fixed_delivery_package(
            &workspace,
            &project,
            rev_id,
            &link_parent.join("cutline-exports").join("pkg"),
            FixedDeliveryPackageOptions::new(),
        )
        .expect_err("symlink parent must be rejected");
        assert_eq!(symlink_parent_error.kind(), DeliveryPublishFailureKind::InvalidTarget);
        assert_eq!(snapshot_tree(&user_ws), user_tree_before);

        let owned_for_link = temp.path().join("owned-target-for-symlink");
        fs::create_dir_all(&owned_for_link).unwrap();
        fs::write(owned_for_link.join("sentinel.txt"), b"LINK-TARGET-KEEP").unwrap();
        let link_target = temp.path().join("symlink-target");
        symlink(&owned_for_link, &link_target).unwrap();
        let symlink_target_error = publish_fixed_delivery_package(
            &workspace,
            &project,
            rev_id,
            &link_target,
            FixedDeliveryPackageOptions::new().with_replace_existing(true),
        )
        .expect_err("symlink target must be rejected");
        assert_eq!(symlink_target_error.kind(), DeliveryPublishFailureKind::InvalidTarget);
        assert_eq!(fs::read(owned_for_link.join("sentinel.txt")).unwrap(), b"LINK-TARGET-KEEP");
    }

    // ParentDir component is rejected and writes nothing.
    let dotdot_target = temp.path().join("out").join("..").join("escape-target");
    let dotdot_error = publish_fixed_delivery_package(
        &workspace,
        &project,
        rev_id,
        &dotdot_target,
        FixedDeliveryPackageOptions::new(),
    )
    .expect_err(".. path must be rejected");
    assert_eq!(dotdot_error.kind(), DeliveryPublishFailureKind::InvalidTarget);
    assert!(!temp.path().join("escape-target").exists());

    // Normal export inside an authorized subdirectory of the bound workspace
    // is allowed when it does not contain any protected object.
    let exports_dir = user_ws.join("cutline-exports");
    fs::create_dir_all(&exports_dir).unwrap();
    let allowed_target = exports_dir.join("normal-package");
    let allowed = publish_fixed_delivery_package(
        &workspace,
        &project,
        rev_id,
        &allowed_target,
        FixedDeliveryPackageOptions::new(),
    )
    .expect("authorized workspace subdir must remain allowed");
    assert!(allowed.published.report.published);
    assert!(allowed_target.join(DELIVERY_MANIFEST_FILENAME).is_file());
    assert_eq!(fs::read(&original_source).unwrap(), b"USER-ORIGINAL-SOURCE-MUST-SURVIVE");
    assert_eq!(fs::read(&subdir_source).unwrap(), b"SUBDIR-ORIGINAL-SOURCE");
    assert_eq!(snapshot_tree(&workspace.dir), workspace_tree_before);
    assert_eq!(snapshot_tree(&sibling_workspace.dir), sibling_tree);
    assert!(validate_delivery_package_references(&allowed_target).portable_after_relocation);

    // Replacing a prior owned/recognized delivery package is still allowed.
    let owned_target = temp.path().join("owned-package");
    publish_fixed_delivery_package(
        &workspace,
        &project,
        rev_id,
        &owned_target,
        FixedDeliveryPackageOptions::new(),
    )
    .expect("seed owned package");
    let replaced = publish_fixed_delivery_package(
        &workspace,
        &project,
        rev_id,
        &owned_target,
        FixedDeliveryPackageOptions::new().with_replace_existing(true),
    )
    .expect("replace owned package");
    assert!(replaced.published.replaced_existing);
    assert_reports_match_actual_bytes(&owned_target);
}

fn mutate_publish_report_digest(root: &Path, relative_path: &str) {
    let report_path = root.join(DELIVERY_PUBLISH_REPORT_JSON);
    let mut report: DeliveryPublishReport =
        serde_json::from_slice(&fs::read(&report_path).unwrap()).unwrap();
    let entry = report
        .files
        .iter_mut()
        .find(|file| file.relative_path == relative_path)
        .expect("publish report file entry");
    entry.sha256 = "0".repeat(64);
    fs::write(&report_path, format!("{}\n", report.to_json_pretty())).unwrap();
    fs::write(
        root.join(cutline::export::package::DELIVERY_PUBLISH_REPORT_TEXT),
        report.to_text(),
    )
    .unwrap();
}

#[tokio::test]
async fn relink_recomputes_all_report_hashes_and_validator_recomputes_actual_bytes() {
    let fx = t01_fixture().await;
    let original = fx._temp.path().join("orig-relink-r2");
    publish_fixed_delivery_package(
        &fx.workspace,
        &fx.project,
        fx.v1_id,
        &original,
        FixedDeliveryPackageOptions::new(),
    )
    .expect("publish original");
    let initial = validate_delivery_package_references(&original);
    assert!(initial.portable_after_relocation, "{:?}", initial.issues);
    assert!(initial.report_consistency_ok);
    assert_reports_match_actual_bytes(&original);

    let moved = fx._temp.path().join("moved relink #2 100% 中文");
    fs::rename(&original, &moved).unwrap();
    let stale = validate_delivery_package_references(&moved);
    assert!(!stale.portable_after_relocation);
    assert!(!stale.issues.is_empty());

    let relink = relink_delivery_package_fcpxml(&moved).expect("relink succeeds");
    assert!(relink.succeeded && relink.portable_after_relocation);
    assert_reports_match_actual_bytes(&moved);
    let validated = validate_delivery_package_references(&moved);
    assert!(validated.portable_after_relocation, "{:?}", validated.issues);
    assert!(validated.report_consistency_ok);
    assert!(validated.issues.is_empty(), "{:?}", validated.issues);

    let publish: DeliveryPublishReport =
        serde_json::from_slice(&fs::read(moved.join(DELIVERY_PUBLISH_REPORT_JSON)).unwrap()).unwrap();
    for path in [
        DELIVERY_VERSION_INFO_RELATIVE_PATH,
        DELIVERY_COMPATIBILITY_DETAIL_JSON,
        DELIVERY_COMPATIBILITY_DETAIL_TEXT,
        DELIVERY_RELINK_REPORT_JSON,
        DELIVERY_RELINK_REPORT_TEXT,
        DELIVERY_RECONNECT_REPORT_JSON,
    ] {
        assert!(publish.files.iter().any(|file| file.relative_path == path), "missing publish files entry {path}");
        assert!(publish.report_files.contains(&path.to_string()), "missing publish report_files entry {path}");
    }
    let reconnect: DeliveryPackageCompatibilityReport =
        serde_json::from_slice(&fs::read(moved.join(DELIVERY_RECONNECT_REPORT_JSON)).unwrap()).unwrap();
    for target in &reconnect.targets {
        for check in &target.file_checks {
            if check.relative_path == DELIVERY_FCPXML_RELATIVE_PATH {
                let bytes = fs::read(moved.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap();
                assert_eq!(check.size_bytes, bytes.len() as u64);
                assert_eq!(check.sha256, sha256_hex(&bytes));
            }
        }
    }

    // Second relink on an already relinked package stays consistent/idempotent.
    let relink_again = relink_delivery_package_fcpxml(&moved).expect("second relink");
    assert!(relink_again.succeeded && relink_again.portable_after_relocation);
    assert_reports_match_actual_bytes(&moved);
    assert!(validate_delivery_package_references(&moved).portable_after_relocation);

    // Tamper cases: validator must recompute actual bytes rather than trust
    // reports, and report stale/missing/extra records clearly.
    let version_path = moved.join(DELIVERY_VERSION_INFO_RELATIVE_PATH);
    let old_version = fs::read(&version_path).unwrap();
    let mut version: DeliveryPackageVersionInfo = serde_json::from_slice(&old_version).unwrap();
    let old_fcpxml_sha = version.exports.fcpxml_sha256.clone();
    version.exports.fcpxml_sha256 = "f".repeat(64);
    fs::write(&version_path, format!("{}\n", version.to_json_pretty())).unwrap();
    let tampered_version = validate_delivery_package_references(&moved);
    assert!(!tampered_version.portable_after_relocation);
    assert!(!tampered_version.report_consistency_ok);
    assert!(tampered_version.issues.iter().any(|issue| issue.contains("version.json")));
    fs::write(&version_path, &old_version).unwrap();
    assert!(validate_delivery_package_references(&moved).portable_after_relocation);

    let publish_path = moved.join(DELIVERY_PUBLISH_REPORT_JSON);
    let publish_text_path = moved.join(cutline::export::package::DELIVERY_PUBLISH_REPORT_TEXT);
    let old_publish = fs::read(&publish_path).unwrap();
    let old_publish_text = fs::read(&publish_text_path).unwrap();
    mutate_publish_report_digest(&moved, DELIVERY_VERSION_INFO_RELATIVE_PATH);
    let tampered_report = validate_delivery_package_references(&moved);
    assert!(!tampered_report.portable_after_relocation);
    assert!(!tampered_report.report_consistency_ok);
    assert!(
        tampered_report
            .issues
            .iter()
            .any(|issue| issue.contains("报告记录") && issue.contains("publish-report"))
    );
    fs::write(&publish_path, &old_publish).unwrap();
    fs::write(&publish_text_path, &old_publish_text).unwrap();
    assert!(validate_delivery_package_references(&moved).portable_after_relocation);

    let fcpxml_path = moved.join(DELIVERY_FCPXML_RELATIVE_PATH);
    let old_fcpxml = fs::read(&fcpxml_path).unwrap();
    let mut altered_fcpxml = old_fcpxml.clone();
    altered_fcpxml.push(b' ');
    fs::write(&fcpxml_path, &altered_fcpxml).unwrap();
    let tampered_fcpxml = validate_delivery_package_references(&moved);
    assert!(!tampered_fcpxml.portable_after_relocation);
    assert!(!tampered_fcpxml.report_consistency_ok);
    assert!(tampered_fcpxml.issues.iter().any(|issue| issue.contains("FCPXML")));
    fs::write(&fcpxml_path, &old_fcpxml).unwrap();
    assert!(validate_delivery_package_references(&moved).portable_after_relocation);

    let extra_path = moved.join("exports").join("unowned-extra.txt");
    fs::write(&extra_path, b"EXTRA-USER-FILE").unwrap();
    let extra = validate_delivery_package_references(&moved);
    assert!(!extra.portable_after_relocation);
    assert!(!extra.report_consistency_ok);
    assert!(extra.issues.iter().any(|issue| issue.contains("未登记")));
    fs::remove_file(&extra_path).unwrap();
    assert!(validate_delivery_package_references(&moved).portable_after_relocation);

    let relink_text_path = moved.join(DELIVERY_RELINK_REPORT_TEXT);
    let old_relink_text = fs::read(&relink_text_path).unwrap();
    fs::remove_file(&relink_text_path).unwrap();
    let missing_report = validate_delivery_package_references(&moved);
    assert!(!missing_report.portable_after_relocation);
    assert!(!missing_report.report_consistency_ok);
    assert!(missing_report.issues.iter().any(|issue| issue.contains("relink-report")));
    fs::write(&relink_text_path, &old_relink_text).unwrap();

    let manifest = read_manifest(&moved);
    let media_path = moved.join(&manifest.entries[0].relative_path);
    let old_media = fs::read(&media_path).unwrap();
    let mut changed_media = old_media.clone();
    changed_media[0] = changed_media[0].wrapping_add(1);
    fs::write(&media_path, &changed_media).unwrap();
    let tampered_media = validate_delivery_package_references(&moved);
    assert!(!tampered_media.portable_after_relocation);
    assert!(!tampered_media.all_manifest_reconnected);
    fs::write(&media_path, &old_media).unwrap();
    let final_check = validate_delivery_package_references(&moved);
    assert!(final_check.portable_after_relocation, "{:?}", final_check.issues);
    let _ = old_fcpxml_sha;
}

#[tokio::test]
async fn hardlink_symlink_aliases_dedupe_and_independent_same_content_remains_separate() {
    // 1. Hard-link alias: two logical materials share one inode/path data.
    let temp = delivery_tempdir();
    let (workspace, mut project) = init_project(&temp, "hardlink alias").await;
    let a_id = Uuid::from_u128(0x7101);
    let b_id = Uuid::from_u128(0x7102);
    let rev_id = Uuid::from_u128(0x7201);
    project.assets = vec![
        video_asset(a_id, "硬链接 A.mov", "mov", 100, None),
        video_asset(b_id, "硬链接 B.mov", "mov", 100, None),
    ];
    project.revisions = vec![Revision {
        id: rev_id,
        number: 1,
        parent: None,
        actor: "assistant".into(),
        turn_id: Uuid::from_u128(0x7301),
        clips: vec![
            clip(Uuid::from_u128(0x7401), a_id, 0, 50, 0),
            clip(Uuid::from_u128(0x7402), b_id, 0, 50, 50),
        ],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 100,
        focus_frame: 0,
        mix: Mix { source_gain_db: 0.0, duck_music: false, cues: Vec::new() },
        overlays: Vec::new(),
        captions: vel_spacer_caption(),
    }];
    project.current = Some(rev_id);
    project.turns = Vec::new();
    project.covers = Vec::new();
    project.workspace_dir = None;
    project.workspace_files = Vec::new();
    project.workspace_issues = Vec::new();
    fs::create_dir_all(workspace.dir.join("media")).unwrap();
    let media_a = workspace.dir.join("media").join(format!("{a_id}.mov"));
    let media_b = workspace.dir.join("media").join(format!("{b_id}.mov"));
    fs::write(&media_a, b"HARDLINK-ALIAS-PAYLOAD").unwrap();
    fs::hard_link(&media_a, &media_b).unwrap();
    persist_project(&workspace, &mut project).await;
    let target = temp.path().join("alias-pkg");
    publish_fixed_delivery_package(
        &workspace,
        &project,
        rev_id,
        &target,
        FixedDeliveryPackageOptions::new(),
    )
    .expect("publish hardlink alias package");
    let manifest = read_manifest(&target);
    assert_eq!(manifest.entries.len(), 1, "hardlink aliases merge to one manifest entry");
    assert_eq!(manifest.entries[0].material_ids.len(), 2);
    let xml = fs::read_to_string(target.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap();
    let refs = extract_fcpxml_media_refs(&xml);
    assert_eq!(refs.len(), 1, "FCPXML must have a single media-rep for the alias");
    let aliased_compats = validate_delivery_package_references(&target);
    assert!(aliased_compats.portable_after_relocation, "{:?}", aliased_compats.issues);
    let report_path = temp.path().join("hardlink-verify.json");
    let (code, verdict, stdout, _) =
        run_verify_fcpxml(&target.join(DELIVERY_FCPXML_RELATIVE_PATH), false, &report_path);
    let errors: Vec<String> = verdict["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect();
    let non_dtd_errors: Vec<&String> = errors.iter().filter(|error| !error.contains("DTD missing")).collect();
    assert!(non_dtd_errors.is_empty(), "no duplicate media-rep src hard error allowed: {errors:?} stdout={stdout}");
    assert_eq!(verdict["media_refs"].as_array().unwrap().len(), 1);
    assert_eq!(verdict["resources"]["ok"], true);
    assert_eq!(verdict["structure"]["ok"], true);
    match verdict["dtd"]["status"].as_str().unwrap() {
        "missing" => assert_eq!(code, 1),
        "passed" => assert_eq!(code, 0),
        other => panic!("unexpected DTD status {other}"),
    }
    let detail: DeliveryPackageCompatibilityDetail = serde_json::from_slice(
        &fs::read(target.join(DELIVERY_COMPATIBILITY_DETAIL_JSON)).unwrap(),
    )
    .unwrap();
    let material_objects: Vec<_> = detail
        .objects
        .iter()
        .filter(|object| object.object_kind == "material")
        .collect();
    assert_eq!(material_objects.len(), 2);
    assert!(material_objects.iter().all(|object| object.emitted_in_fcpxml));
    assert!(material_objects.iter().all(|object| {
        object
            .details
            .iter()
            .any(|detail| detail.contains("物理别名合并"))
    }));
    assert_reports_match_actual_bytes(&target);
    assert!(validate_delivery_package_references(&target).portable_after_relocation);

    // 2. Independent separate files with identical bytes must remain separate.
    let temp2 = delivery_tempdir();
    let (workspace2, mut project2) = init_project(&temp2, "independent same content").await;
    let c_id = Uuid::from_u128(0x7501);
    let d_id = Uuid::from_u128(0x7502);
    let rev2 = Uuid::from_u128(0x7601);
    project2.assets = vec![
        video_asset(c_id, "独立 C.mov", "mov", 100, None),
        video_asset(d_id, "独立 D.mov", "mov", 100, None),
    ];
    project2.revisions = vec![Revision {
        id: rev2,
        number: 1,
        parent: None,
        actor: "assistant".into(),
        turn_id: Uuid::from_u128(0x7701),
        clips: vec![
            clip(Uuid::from_u128(0x7801), c_id, 0, 50, 0),
            clip(Uuid::from_u128(0x7802), d_id, 0, 50, 50),
        ],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 100,
        focus_frame: 0,
        mix: Mix { source_gain_db: 0.0, duck_music: false, cues: Vec::new() },
        overlays: Vec::new(),
        captions: vel_spacer_caption(),
    }];
    project2.current = Some(rev2);
    project2.turns = Vec::new();
    project2.covers = Vec::new();
    project2.workspace_dir = None;
    project2.workspace_files = Vec::new();
    project2.workspace_issues = Vec::new();
    fs::create_dir_all(workspace2.dir.join("media")).unwrap();
    fs::write(workspace2.dir.join("media").join(format!("{c_id}.mov")), b"IDENTICAL-BYTES").unwrap();
    fs::write(workspace2.dir.join("media").join(format!("{d_id}.mov")), b"IDENTICAL-BYTES").unwrap();
    persist_project(&workspace2, &mut project2).await;
    let target2 = temp2.path().join("independent-pkg");
    publish_fixed_delivery_package(
        &workspace2,
        &project2,
        rev2,
        &target2,
        FixedDeliveryPackageOptions::new(),
    )
    .expect("publish independent same-content package");
    let manifest2 = read_manifest(&target2);
    assert_eq!(manifest2.entries.len(), 2, "different files with same bytes stay separate");
    let xml2 = fs::read_to_string(target2.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap();
    assert_eq!(extract_fcpxml_media_refs(&xml2).len(), 2);
    assert!(validate_delivery_package_references(&target2).portable_after_relocation);
    let report2 = temp2.path().join("independent-verify.json");
    let (_, verdict2, _, _) =
        run_verify_fcpxml(&target2.join(DELIVERY_FCPXML_RELATIVE_PATH), false, &report2);
    let errors2: Vec<String> = verdict2["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect();
    assert!(
        errors2.iter().all(|error| error.contains("DTD missing")),
        "{errors2:?}"
    );

    // 3. Symlink alias to the same external inode dedupes to one resource.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let temp3 = delivery_tempdir();
        let (workspace3, mut project3) = init_project(&temp3, "symlink alias").await;
        let real_dir = temp3.path().join("外部 源 #1 100%");
        fs::create_dir_all(&real_dir).unwrap();
        let real = real_dir.join("real.mov");
        let link = real_dir.join("link.mov");
        fs::write(&real, b"SYMLINK-ALIAS-PAYLOAD").unwrap();
        symlink(&real, &link).unwrap();
        let e_id = Uuid::from_u128(0x7901);
        let f_id = Uuid::from_u128(0x7902);
        let rev3 = Uuid::from_u128(0x7a01);
        project3.assets = vec![
            video_asset(e_id, "Real.mov", "mov", 100, Some(real.clone())),
            video_asset(f_id, "Link.mov", "mov", 100, Some(link.clone())),
        ];
        project3.revisions = vec![Revision {
            id: rev3,
            number: 1,
            parent: None,
            actor: "assistant".into(),
            turn_id: Uuid::from_u128(0x7b01),
            clips: vec![
                clip(Uuid::from_u128(0x7c01), e_id, 0, 50, 0),
                clip(Uuid::from_u128(0x7c02), f_id, 0, 50, 50),
            ],
            rate: Rate { num: 25, den: 1 },
            width: 1920,
            height: 1080,
            frames: 100,
            focus_frame: 0,
            mix: Mix { source_gain_db: 0.0, duck_music: false, cues: Vec::new() },
            overlays: Vec::new(),
            captions: vel_spacer_caption(),
        }];
        project3.current = Some(rev3);
        project3.turns = Vec::new();
        project3.covers = Vec::new();
        project3.workspace_dir = None;
        project3.workspace_files = Vec::new();
        project3.workspace_issues = Vec::new();
        persist_project(&workspace3, &mut project3).await;
        let target3 = temp3.path().join("symlink-pkg");
        publish_fixed_delivery_package(
            &workspace3,
            &project3,
            rev3,
            &target3,
            FixedDeliveryPackageOptions::new(),
        )
        .expect("publish symlink alias package");
        let manifest3 = read_manifest(&target3);
        assert_eq!(manifest3.entries.len(), 1);
        let xml3 = fs::read_to_string(target3.join(DELIVERY_FCPXML_RELATIVE_PATH)).unwrap();
        assert_eq!(extract_fcpxml_media_refs(&xml3).len(), 1);
        assert!(validate_delivery_package_references(&target3).portable_after_relocation);
        let report3 = temp3.path().join("symlink-verify.json");
        let (_, verdict3, _, _) =
            run_verify_fcpxml(&target3.join(DELIVERY_FCPXML_RELATIVE_PATH), false, &report3);
        let errors3: Vec<String> = verdict3["errors"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect();
        assert!(errors3.iter().all(|error| error.contains("DTD missing")), "{errors3:?}");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&real).unwrap(), b"SYMLINK-ALIAS-PAYLOAD");
    }
}

fn vel_spacer_caption() -> Vec<Caption> {
    vec![caption(Uuid::from_u128(0x74ff), 0, 50, "别名测试字幕")]
}

#[tokio::test]
async fn relink_rejects_unregistered_extra_files_and_tampered_layout_without_mutation() {
    let fx = t01_fixture().await;
    let original = fx._temp.path().join("orig-r3-layout");
    publish_fixed_delivery_package(
        &fx.workspace,
        &fx.project,
        fx.v1_id,
        &original,
        FixedDeliveryPackageOptions::new(),
    )
    .expect("publish original r3");
    let moved = fx._temp.path().join("moved-r3-layout");
    fs::rename(&original, &moved).unwrap();
    let baseline = snapshot_tree(&moved);
    let baseline_validate = validate_delivery_package_references(&moved);
    assert!(!baseline_validate.portable_after_relocation);
    assert!(!baseline_validate.issues.is_empty());

    let assert_relink_rejected_unchanged = |label: &str, root: &Path| {
        let expected_snapshot = snapshot_tree(root);
        let before = validate_delivery_package_references(root);
        assert!(!before.portable_after_relocation, "{label}: validate must reject before relink");
        let before_issues = before.issues.clone();
        let error = relink_delivery_package_fcpxml(root)
            .err()
            .unwrap_or_else(|| panic!("{label}: relink must fail"));
        assert!(!error.report.succeeded, "{label}");
        assert!(!error.report.wrote_fcpxml && !error.report.wrote_reports, "{label}");
        assert!(!error.report.portable_after_relocation, "{label}");
        assert!(!error.report.issues.is_empty(), "{label}");
        assert_eq!(
            snapshot_tree(root),
            expected_snapshot,
            "{label}: failed relink must not modify/add/remove any package byte"
        );
        assert!(!root.join(DELIVERY_RELINK_REPORT_JSON).exists(), "{label}");
        assert!(!root.join(DELIVERY_RELINK_REPORT_TEXT).exists(), "{label}");
        let after = validate_delivery_package_references(root);
        assert!(!after.portable_after_relocation, "{label}");
        assert_eq!(
            after.issues, before_issues,
            "{label}: validate->relink-fail->validate must not change issue set"
        );
    };

    // 1. Unregistered extra file under compatibility/ (review probe 5).
    let extra_compat = moved.join("compatibility").join("unowned-extra.txt");
    fs::write(&extra_compat, b"UNREGISTERED-EXTRA-MUST-NOT-BE-ADOPTED").unwrap();
    let mut extra_tree = baseline.clone();
    extra_tree.insert(
        "compatibility/unowned-extra.txt".to_string(),
        b"UNREGISTERED-EXTRA-MUST-NOT-BE-ADOPTED".to_vec(),
    );
    let before_extra_validate = validate_delivery_package_references(&moved);
    assert!(before_extra_validate
        .issues
        .iter()
        .any(|issue| issue.contains("compatibility/unowned-extra.txt")));
    assert_relink_rejected_unchanged("compat extra", &moved);
    fs::remove_file(&extra_compat).unwrap();
    assert_eq!(snapshot_tree(&moved), baseline);
    assert_eq!(
        validate_delivery_package_references(&moved).issues,
        baseline_validate.issues
    );

    // 2. Extra file at package root.
    let extra_root = moved.join("unowned-root.txt");
    fs::write(&extra_root, b"EXTRA-ROOT-MUST-NOT-BE-ADOPTED").unwrap();
    let mut root_tree = baseline.clone();
    root_tree.insert(
        "unowned-root.txt".to_string(),
        b"EXTRA-ROOT-MUST-NOT-BE-ADOPTED".to_vec(),
    );
    assert_relink_rejected_unchanged("root extra", &moved);
    fs::remove_file(&extra_root).unwrap();
    assert_eq!(snapshot_tree(&moved), baseline);

    // 3. Extra file under exports/.
    let extra_export = moved.join("exports").join("extra.txt");
    fs::write(&extra_export, b"EXTRA-EXPORT").unwrap();
    let mut export_tree = baseline.clone();
    export_tree.insert("exports/extra.txt".to_string(), b"EXTRA-EXPORT".to_vec());
    assert_relink_rejected_unchanged("exports extra", &moved);
    fs::remove_file(&extra_export).unwrap();
    assert_eq!(snapshot_tree(&moved), baseline);

    // 4. Empty directory (allowed category but empty) and unknown empty root dir.
    let empty_dir = moved.join("artwork");
    fs::create_dir_all(&empty_dir).unwrap();
    let mut empty_tree = baseline.clone();
    empty_tree.insert("artwork/".to_string(), Vec::new());
    let empty_validate = validate_delivery_package_references(&moved);
    assert!(!empty_validate.portable_after_relocation);
    assert!(empty_validate.report_consistency_ok == false || !empty_validate.issues.is_empty());
    assert_relink_rejected_unchanged("empty category dir", &moved);
    fs::remove_dir(&empty_dir).unwrap();
    assert_eq!(snapshot_tree(&moved), baseline);

    // 5. Symlink inside compatibility/ (Unix).
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let link = moved.join("compatibility").join("bad-link.txt");
        symlink(moved.join(DELIVERY_RECONNECT_REPORT_JSON), &link).unwrap();
        assert_relink_rejected_unchanged("compat symlink", &moved);
        fs::remove_file(&link).unwrap();
        assert_eq!(snapshot_tree(&moved), baseline);
    }

    // 6. Path-confusing extra name containing backslash (invalid portable path on Unix).
    #[cfg(unix)]
    {
        let confusing = moved.join("compatibility").join("bad\\name.txt");
        fs::write(&confusing, b"BAD-NAME").unwrap();
        assert_relink_rejected_unchanged("path confusing extra", &moved);
        fs::remove_file(&confusing).unwrap();
        assert_eq!(snapshot_tree(&moved), baseline);
    }

    // 7. Missing required report file.
    let version_path = moved.join(DELIVERY_VERSION_INFO_RELATIVE_PATH);
    let old_version = fs::read(&version_path).unwrap();
    fs::remove_file(&version_path).unwrap();
    let mut missing_tree = baseline.clone();
    missing_tree.remove(DELIVERY_VERSION_INFO_RELATIVE_PATH);
    assert_relink_rejected_unchanged("missing version report", &moved);
    fs::write(&version_path, &old_version).unwrap();
    assert_eq!(snapshot_tree(&moved), baseline);

    // 8. Tampered old publish report itself (recorded digest changed + text kept
    // consistent to isolate hash verification).
    let publish_path = moved.join(DELIVERY_PUBLISH_REPORT_JSON);
    let publish_text_path = moved.join(DELIVERY_PUBLISH_REPORT_TEXT);
    let old_publish = fs::read(&publish_path).unwrap();
    let old_publish_text = fs::read(&publish_text_path).unwrap();
    mutate_publish_report_digest(&moved, DELIVERY_VERSION_INFO_RELATIVE_PATH);
    assert_relink_rejected_unchanged("tampered publish report", &moved);
    fs::write(&publish_path, &old_publish).unwrap();
    fs::write(&publish_text_path, &old_publish_text).unwrap();
    assert_eq!(snapshot_tree(&moved), baseline);

    // 9. Tampered publish report tries to whitelist an unknown compatibility
    // file by adding it to files[] and report_files; layout must still reject.
    let whitelist_extra = moved.join("compatibility").join("unowned-extra.txt");
    fs::write(&whitelist_extra, b"WHITELIST-ATTEMPT").unwrap();
    let mut publish_report: DeliveryPublishReport =
        serde_json::from_slice(&old_publish).unwrap();
    publish_report.files.push(DeliveryPublishedFile {
        relative_path: "compatibility/unowned-extra.txt".to_string(),
        role: DeliveryPublishedFileRole::CompatibilityReport,
        size_bytes: b"WHITELIST-ATTEMPT".len() as u64,
        sha256: sha256_hex(b"WHITELIST-ATTEMPT"),
        entry_id: None,
        material_kind: None,
    });
    publish_report.report_files.push("compatibility/unowned-extra.txt".to_string());
    publish_report.report_files.sort();
    publish_report.report_files.dedup();
    fs::write(&publish_path, format!("{}\n", publish_report.to_json_pretty())).unwrap();
    fs::write(&publish_text_path, publish_report.to_text()).unwrap();
    let mut whitelist_tree = baseline.clone();
    whitelist_tree.insert(
        "compatibility/unowned-extra.txt".to_string(),
        b"WHITELIST-ATTEMPT".to_vec(),
    );
    assert_relink_rejected_unchanged("whitelisted extra", &moved);
    fs::remove_file(&whitelist_extra).unwrap();
    fs::write(&publish_path, &old_publish).unwrap();
    fs::write(&publish_text_path, &old_publish_text).unwrap();
    assert_eq!(snapshot_tree(&moved), baseline);

    // After removing all invalid files/tampering, legal relink succeeds and
    // produces fully consistent reports.
    let relink = relink_delivery_package_fcpxml(&moved).expect("legal relink after cleanup");
    assert!(relink.succeeded && relink.portable_after_relocation);
    assert_reports_match_actual_bytes(&moved);
    let final_validate = validate_delivery_package_references(&moved);
    assert!(final_validate.portable_after_relocation, "{:?}", final_validate.issues);
    assert!(final_validate.report_consistency_ok);
    assert!(final_validate.issues.is_empty());
    let report_path = fx._temp.path().join("r3-legal-verify.json");
    let (_, verdict, _, _) =
        run_verify_fcpxml(&moved.join(DELIVERY_FCPXML_RELATIVE_PATH), false, &report_path);
    let errors: Vec<String> = verdict["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect();
    assert!(errors.iter().all(|error| error.contains("DTD missing")), "{errors:?}");

    // A third move + legal relink still passes strict preflight and reports.
    let third = fx._temp.path().join("third-r3-move");
    fs::rename(&moved, &third).unwrap();
    assert!(!validate_delivery_package_references(&third).portable_after_relocation);
    let relink_third = relink_delivery_package_fcpxml(&third).expect("third move relink");
    assert!(relink_third.succeeded && relink_third.portable_after_relocation);
    assert_reports_match_actual_bytes(&third);
    assert!(validate_delivery_package_references(&third).portable_after_relocation);
}

// ---------------------------------------------------------------------------
// 8. verify_fcpxml.py self-test
// ---------------------------------------------------------------------------

#[test]
fn verify_fcpxml_self_test_passes() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let script = root.join("scripts/verify_fcpxml.py");
    let output = Command::new("python3")
        .arg(&script)
        .arg("--self-test")
        .current_dir(&root)
        .output()
        .expect("run verify_fcpxml.py --self-test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("verify_fcpxml self-test exit={:?} stdout={stdout} stderr={stderr}", output.status.code());
    assert_eq!(output.status.code(), Some(0), "self-test failed: {stdout}\n{stderr}");
    assert!(stdout.contains("SELF-TEST SUMMARY"), "{stdout}");
    assert!(stdout.contains("failed=0"), "{stdout}");
    assert!(stdout.contains("passed="), "{stdout}");
}

// Keep unused type imported for compile-time API signature checks.
#[test]
fn dtd_status_type_is_public() {
    let status = DeliveryDtdStatus::unverified_current_host();
    assert!(!status.checked);
    assert!(status.status.starts_with("unverified"));
}
