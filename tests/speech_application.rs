//! T29 应用层/Store 持久化的最小可验证集成测试。
//!
//! 使用隔离 tempdir Store/Workspace/Project 和显式快照/时序/asset 映射，
//! 不读取真实媒体、不调用 FFmpeg/网络，也不接入 HTTP/Pi/MCP/UI。

use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::Arc,
};

use cutline::{
    application::speech::{
        load_revision_speech_records, load_speech_index, register_speech_index,
        speech_index_path, speech_revision_record_path, submit_speech_edit,
        submit_speech_edit_value, SpeechApplicationError, SpeechApplicationErrorCode,
        SpeechIndexRecord, SpeechIndexRegistration, SpeechPlannedOperations,
        SpeechRevisionRecord, SpeechSubmitOutcome, MAX_SPEECH_IDENTIFIER_LEN, SPEECH_INDEX_DIR,
        SPEECH_REVISION_RECORD_DIR, SPEECH_SIDECAR_ROOT,
    },
    audio::{Analysis, Cue, Mix, Sound},
    project::{
        self, Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, Overlay,
        OverlayMode, OverlaySource, Revision,
    },
    session::publish::sha256_hex,
    speech::{
        parse_speech_request_value, CompiledSpeechPlan, SpeechEditErrorCode, SpeechEditRequest,
        SpeechFrameRange, SpeechJoinRecord, SpeechSeamRecord, SpeechSnapshot,
        SpeechTimingSnapshot, SPEECH_EDIT_SCHEMA_V1,
    },
    store::{Store, Workspace},
    time::Rate,
};
use serde::Serialize;
use serde_json::{json, Value};
use uuid::Uuid;

struct Fixture {
    _temp: tempfile::TempDir,
    data_dir: PathBuf,
    store: Store,
    workspace: Arc<Workspace>,
    project_id: Uuid,
    asset_id: Uuid,
    shot_asset_id: Uuid,
    sound_id: Uuid,
    base_revision_id: Uuid,
    c1: Uuid,
    c2: Uuid,
    caption_id: Uuid,
    overlay_id: Uuid,
}

impl Fixture {
    async fn reopen(self) -> Self {
        let Self {
            _temp,
            data_dir,
            store,
            workspace,
            project_id,
            asset_id,
            shot_asset_id,
            sound_id,
            base_revision_id,
            c1,
            c2,
            caption_id,
            overlay_id,
        } = self;
        drop(workspace);
        drop(store);
        let store = Store::open(&data_dir).expect("reopen store");
        let workspace = store.get(project_id).await.expect("workspace after reopen");
        Self {
            _temp,
            data_dir,
            store,
            workspace,
            project_id,
            asset_id,
            shot_asset_id,
            sound_id,
            base_revision_id,
            c1,
            c2,
            caption_id,
            overlay_id,
        }
    }
}

fn rate25() -> Rate {
    Rate { num: 25, den: 1 }
}

fn asset(id: Uuid, frames: i64) -> Asset {
    Asset {
        id,
        name: format!("asset-{id}"),
        extension: "mp4".into(),
        width: 1920,
        height: 1080,
        frames,
        has_audio: true,
        cuts: Vec::new(),
        samples: Vec::new(),
        external_path: None,
        workspace_rel: None,
    }
}

fn sound(id: Uuid) -> Sound {
    Sound {
        id,
        turn_id: None,
        name: "music".into(),
        credit: None,
        synth: None,
        analysis: Analysis {
            duration_ms: 20_000,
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

fn clip(id: Uuid, asset_id: Uuid, start_frame: i64, in_frame: i64, out_frame: i64) -> Clip {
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

fn caption(id: Uuid, start: i64, end: i64, text: &str) -> Caption {
    Caption {
        transcript_asset: None,
        id,
        start_frame: start,
        end_frame: end,
        text: text.into(),
        style: CaptionStyle::Subtitle,
        position: CaptionPosition::Bottom,
        color: CaptionColor::White,
        size: 100,
        highlight: None,
    }
}

fn overlay(id: Uuid, asset_id: Uuid, start: i64, end: i64, in_frame: i64) -> Overlay {
    Overlay {
        id,
        track: 1,
        source: OverlaySource::Asset {
            id: asset_id,
            in_frame,
        },
        start_frame: start,
        end_frame: end,
        mode: OverlayMode::Pip,
        x: 72,
        y: 8,
        width_pct: 24,
        opacity: 100,
        fade_frames: 2,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: -96.0,
    }
}

fn cue(sound_id: Uuid, role: &str, at_ms: u32, in_ms: u32, duration_ms: u32, gain_db: f32) -> Cue {
    Cue::from_parts(
        sound_id,
        role,
        at_ms,
        in_ms,
        0,
        duration_ms,
        gain_db,
        100,
        100,
    )
    .expect("valid cue")
}

async fn open_fixture(name: &str) -> Fixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let store = Store::open(&data_dir).expect("open store");
    let created = store.create(name.into()).await.expect("create project");
    let project_id = created.id;
    let workspace = store.get(project_id).await.expect("workspace");

    let asset_id = Uuid::new_v4();
    let shot_asset_id = Uuid::new_v4();
    let sound_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let caption_id = Uuid::new_v4();
    let overlay_id = Uuid::new_v4();
    let base_revision_id = Uuid::new_v4();
    let revision = Revision {
        id: base_revision_id,
        number: 1,
        parent: None,
        actor: "test".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![
            clip(c1, asset_id, 0, 0, 60),
            clip(c2, asset_id, 60, 72, 120),
        ],
        rate: rate25(),
        width: 1920,
        height: 1080,
        frames: 108,
        focus_frame: 0,
        mix: Mix {
            source_gain_db: 0.0,
            duck_music: false,
            cues: vec![cue(sound_id, "music", 2000, 0, 1000, -12.0)],
        },
        overlays: vec![overlay(overlay_id, asset_id, 50, 58, 10)],
        captions: vec![caption(caption_id, 62, 78, "c2 caption")],
    };
    workspace
        .update(|project| {
            project.rate = Some(rate25());
            project.assets = vec![asset(asset_id, 300), asset(shot_asset_id, 100)];
            project.sounds = vec![sound(sound_id)];
            project.revisions = vec![revision];
            project.current = Some(base_revision_id);
            Ok(())
        })
        .await
        .expect("seed fixture project");

    Fixture {
        _temp: temp,
        data_dir,
        store,
        workspace,
        project_id,
        asset_id,
        shot_asset_id,
        sound_id,
        base_revision_id,
        c1,
        c2,
        caption_id,
        overlay_id,
    }
}

fn word_json(
    id: &str,
    source_start: i64,
    source_end: i64,
    timeline_start: i64,
    timeline_end: i64,
) -> Value {
    json!({
        "id": id,
        "source_start_frame": source_start,
        "source_end_frame": source_end,
        "timeline_start_frame": timeline_start,
        "timeline_end_frame": timeline_end,
    })
}

fn snapshot_value(
    _fx: &Fixture,
    snapshot_id: &str,
    revision_id: &str,
    project_id: &str,
    locked_word: bool,
) -> Value {
    json!({
        "snapshot_id": snapshot_id,
        "project_id": project_id,
        "revision_id": revision_id,
        "clips": [
            {
                "id": "c1",
                "sentences": [{
                    "id": "s1",
                    "words": [{"id": "w1", "locked": locked_word}]
                }]
            },
            {
                "id": "c2",
                "sentences": [{
                    "id": "s21",
                    "words": [{"id": "w21"}]
                }]
            }
        ],
        "joins": [
            {
                "id": "j2",
                "left_source": "assetA",
                "right_source": "assetA",
                "breath_available": true,
                "state": "available"
            }
        ],
        "shots": [{"id": "shot7"}]
    })
}

fn timing_value(
    snapshot_id: &str,
    revision_id: &str,
    project_id: &str,
    current_revision_id: Option<&str>,
) -> Value {
    let mut value = json!({
        "snapshot_id": snapshot_id,
        "project_id": project_id,
        "revision_id": revision_id,
        "rate": {"num": 25, "den": 1},
        "clips": [
            {
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": 60,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": 60,
                "sentences": [{
                    "id": "s1",
                    "words": [word_json("w1", 5, 10, 5, 10)]
                }]
            },
            {
                "id": "c2",
                "source_id": "assetA",
                "source_in_frame": 72,
                "source_out_frame": 120,
                "speed": 1.0,
                "timeline_start_frame": 60,
                "timeline_end_frame": 108,
                "sentences": [{
                    "id": "s21",
                    "words": [word_json("w21", 72, 92, 60, 80)]
                }]
            }
        ],
        "joins": [{
            "id": "j2",
            "timeline_frame": 60,
            "left_source_frame": 60,
            "right_source_frame": 72,
            "recoverable_source_start_frame": 60,
            "recoverable_source_end_frame": 72,
            "restore_speed": 1.0
        }],
        "shots": [{
            "id": "shot7",
            "asset_id": "assetShot",
            "source_in_frame": 0,
            "source_out_frame": 100,
            "speed": 1.0,
            "track": 1
        }]
    });
    if let Some(current) = current_revision_id {
        value["current_revision_id"] = json!(current);
    }
    value
}

fn asset_map(fx: &Fixture) -> BTreeMap<String, Uuid> {
    let mut map = BTreeMap::new();
    map.insert("assetA".into(), fx.asset_id);
    map.insert("assetShot".into(), fx.shot_asset_id);
    map
}

fn registration(
    fx: &Fixture,
    snapshot_id: &str,
    revision_id: &str,
    locked_word: bool,
) -> SpeechIndexRegistration {
    let project_id = fx.project_id.to_string();
    let snapshot: SpeechSnapshot = serde_json::from_value(snapshot_value(
        fx,
        snapshot_id,
        revision_id,
        &project_id,
        locked_word,
    ))
    .expect("snapshot");
    let timing: SpeechTimingSnapshot = serde_json::from_value(timing_value(
        snapshot_id,
        revision_id,
        &project_id,
        Some(revision_id),
    ))
    .expect("timing");
    SpeechIndexRegistration::new(snapshot, timing, asset_map(fx))
}

fn default_registration(fx: &Fixture) -> SpeechIndexRegistration {
    registration(fx, "idxR", "v1", false)
}

fn valid_edits() -> Value {
    json!([
        {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"},
        {"op": "restore_pause", "join": "j2", "amount": "one_breath"},
        {"op": "cover_speech", "clip": "c2", "sentence": "s21", "shot": "shot7"}
    ])
}

fn request_json(
    fx: &Fixture,
    snapshot_id: &str,
    expected_revision: &str,
    request_id: &str,
    edits: Value,
) -> Value {
    json!({
        "schema": SPEECH_EDIT_SCHEMA_V1,
        "project_id": fx.project_id.to_string(),
        "expected_revision": expected_revision,
        "index_snapshot": snapshot_id,
        "request_id": request_id,
        "edits": edits,
    })
}

fn valid_request(fx: &Fixture, request_id: &str) -> Value {
    request_json(fx, "idxR", "v1", request_id, valid_edits())
}

fn error_json(error: &SpeechApplicationError) -> Value {
    assert!(!error.message.trim().is_empty(), "error message must be non-empty");
    assert!(!error.path.trim().is_empty(), "error path must be non-empty");
    assert!(error.context.is_object(), "error context must be an object");
    let value = serde_json::to_value(error).expect("error serializes");
    assert_eq!(value["code"], json!(error.code.as_str()));
    value
}

fn assert_no_workspace_path_in_error(error: &SpeechApplicationError, workspace: &Workspace) {
    let text = serde_json::to_value(error)
        .expect("error serializes")
        .to_string();
    let workspace_text = workspace.dir.to_string_lossy();
    assert!(
        !text.contains(workspace_text.as_ref()),
        "error must not expose absolute workspace path: {text}"
    );
    assert!(
        !text.contains("/data/projects/"),
        "error must not expose project data path: {text}"
    );
}

#[derive(Serialize)]
struct TestIndexChecksumView<'a> {
    schema_version: u32,
    snapshot_id: &'a str,
    project_id: &'a str,
    revision_id: &'a str,
    resolved_revision_id: Uuid,
    stale_at_registration: bool,
    snapshot: &'a SpeechSnapshot,
    timing: &'a SpeechTimingSnapshot,
    asset_map: &'a BTreeMap<String, Uuid>,
    asset_map_digest: &'a str,
}

fn recompute_index_checksum(record: &mut SpeechIndexRecord) {
    let view = TestIndexChecksumView {
        schema_version: record.schema_version,
        snapshot_id: &record.snapshot_id,
        project_id: &record.project_id,
        revision_id: &record.revision_id,
        resolved_revision_id: record.resolved_revision_id,
        stale_at_registration: record.stale_at_registration,
        snapshot: &record.snapshot,
        timing: &record.timing,
        asset_map: &record.asset_map,
        asset_map_digest: &record.asset_map_digest,
    };
    record.checksum = sha256_hex(&serde_json::to_vec(&view).expect("serialize index view"));
}

#[derive(Serialize)]
struct TestRevisionChecksumView<'a> {
    schema_version: u32,
    project_id: Uuid,
    request_id: &'a str,
    snapshot_id: &'a str,
    parent_revision: &'a str,
    parent_revision_id: Uuid,
    revision_id: Uuid,
    revision_number: usize,
    asset_map: &'a BTreeMap<String, Uuid>,
    asset_map_digest: &'a str,
    request: &'a SpeechEditRequest,
    plan: &'a CompiledSpeechPlan,
    operations: &'a SpeechPlannedOperations,
    seam_records: &'a [SpeechSeamRecord],
    join_records: &'a [SpeechJoinRecord],
}

fn recompute_revision_checksum(record: &mut SpeechRevisionRecord) {
    let view = TestRevisionChecksumView {
        schema_version: record.schema_version,
        project_id: record.project_id,
        request_id: &record.request_id,
        snapshot_id: &record.snapshot_id,
        parent_revision: &record.parent_revision,
        parent_revision_id: record.parent_revision_id,
        revision_id: record.revision_id,
        revision_number: record.revision_number,
        asset_map: &record.asset_map,
        asset_map_digest: &record.asset_map_digest,
        request: &record.request,
        plan: &record.plan,
        operations: &record.operations,
        seam_records: &record.seam_records,
        join_records: &record.join_records,
    };
    record.checksum = sha256_hex(&serde_json::to_vec(&view).expect("serialize revision view"));
}

fn assert_error_code(
    error: &SpeechApplicationError,
    expected: SpeechApplicationErrorCode,
) -> Value {
    let value = error_json(error);
    assert_eq!(
        error.code, expected,
        "unexpected error code: {error:?}"
    );
    value
}

async fn project_bytes(workspace: &Workspace) -> Vec<u8> {
    fs::read(workspace.dir.join("project.json")).expect("read project.json")
}

async fn version_count(workspace: &Workspace) -> usize {
    workspace.snapshot().await.revisions.len()
}

fn seam_record_files(workspace: &Workspace) -> Vec<PathBuf> {
    let dir = workspace.dir.join(SPEECH_REVISION_RECORD_DIR);
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
}

fn assert_unix_private_dir(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path).expect("dir metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "expected 0700 on {}", path.display());
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn assert_unix_private_file(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path).expect("file metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "expected 0600 on {}", path.display());
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn normalized_clips(revision: &Revision) -> Vec<(Uuid, i64, i64, i64, i64, f32, f32, u8, u8)> {
    revision
        .clips
        .iter()
        .map(|clip| {
            (
                clip.asset_id,
                clip.in_frame,
                clip.out_frame,
                clip.start_frame,
                clip.duration(),
                clip.speed,
                clip.scale,
                clip.focus_x,
                clip.focus_y,
            )
        })
        .collect()
}

fn normalized_overlays(revision: &Revision) -> Vec<(usize, OverlaySource, i64, i64, OverlayMode, f32)> {
    let mut items: Vec<_> = revision
        .overlays
        .iter()
        .map(|overlay| {
            (
                overlay.track,
                overlay.source.clone(),
                overlay.start_frame,
                overlay.end_frame,
                overlay.mode,
                overlay.speed,
            )
        })
        .collect();
    items.sort_by_key(|(track, _, start, end, _, _)| (*track, *start, *end));
    items
}

fn assert_revision_projection_matches_direct_plan(
    actual: &Revision,
    direct: &Revision,
) {
    assert_eq!(actual.frames, direct.frames);
    assert_eq!(actual.width, direct.width);
    assert_eq!(actual.height, direct.height);
    assert_eq!(actual.rate.num, direct.rate.num);
    assert_eq!(actual.rate.den, direct.rate.den);
    assert_eq!(actual.mix, direct.mix);
    assert_eq!(actual.captions, direct.captions);
    assert_eq!(normalized_clips(actual), normalized_clips(direct));
    assert_eq!(normalized_overlays(actual), normalized_overlays(direct));
}

#[tokio::test]
async fn register_persists_snapshot_timing_and_mapping_idempotently_across_reopen() {
    let fx = open_fixture("注册持久化").await;
    let registration = default_registration(&fx);

    let first = register_speech_index(&fx.workspace, &fx.workspace.snapshot().await, registration.clone())
        .expect("register index");
    assert!(!first.replayed);
    assert!(!first.stale);
    assert_eq!(first.snapshot_id, "idxR");
    assert_eq!(first.project_id, fx.project_id);
    assert_eq!(first.revision_id, "v1");
    assert_eq!(first.resolved_revision_id, fx.base_revision_id);
    assert_eq!(first.asset_map_digest.len(), 64);

    let index_path = speech_index_path(&fx.workspace, "idxR");
    assert_eq!(
        index_path.parent(),
        Some(fx.workspace.dir.join(SPEECH_INDEX_DIR).as_path())
    );
    assert!(index_path.is_file());
    assert_unix_private_dir(&fx.workspace.dir.join(SPEECH_SIDECAR_ROOT));
    assert_unix_private_dir(&fx.workspace.dir.join(SPEECH_INDEX_DIR));
    assert_unix_private_file(&index_path);
    let first_bytes = fs::read(&index_path).expect("index bytes");

    let loaded = load_speech_index(&fx.workspace, "idxR")
        .expect("load index")
        .expect("record present");
    assert_eq!(loaded.schema_version, 1);
    assert_eq!(loaded.snapshot, registration.snapshot);
    assert_eq!(loaded.timing, registration.timing);
    assert_eq!(loaded.asset_map, registration.asset_map);
    assert_eq!(loaded.asset_map_digest, first.asset_map_digest);
    assert!(!loaded.stale_at_registration);
    assert!(!loaded.checksum.is_empty());
    assert_eq!(load_speech_index(&fx.workspace, "missing").expect("missing is none"), None);

    // Identical re-registration is idempotent and must not rewrite the file.
    let second = register_speech_index(&fx.workspace, &fx.workspace.snapshot().await, registration.clone())
        .expect("idempotent re-register");
    assert!(second.replayed);
    assert_eq!(second.asset_map_digest, first.asset_map_digest);
    assert_eq!(fs::read(&index_path).expect("index bytes"), first_bytes);

    // Different content under the same snapshot_id is rejected without overwrite.
    let mut conflicting = registration.clone();
    conflicting.asset_map.insert("assetShot".into(), fx.asset_id);
    let error = register_speech_index(
        &fx.workspace,
        &fx.workspace.snapshot().await,
        conflicting,
    )
    .expect_err("different content must conflict");
    let error_value = assert_error_code(&error, SpeechApplicationErrorCode::SnapshotConflict);
    assert_eq!(error_value["context"]["snapshot_id"], "idxR");
    assert_eq!(fs::read(&index_path).expect("index bytes"), first_bytes);

    // Existing Store lock behavior still rejects a second handle on the same data dir.
    let lock_error = Store::open(&fx.data_dir)
        .err()
        .expect("second Store::open must respect the existing data-dir lock");
    assert!(
        lock_error
            .chain()
            .any(|cause| cause.to_string().contains(cutline::store::STORE_LOCKED_CONTEXT)),
        "unexpected store lock error: {lock_error:#}"
    );

    // Reopen the Store from disk and read back the same persisted sidecar.
    let fx = fx.reopen().await;
    let reopened = load_speech_index(&fx.workspace, "idxR")
        .expect("load after reopen")
        .expect("record after reopen");
    assert_eq!(reopened, loaded);
    assert_eq!(fx.workspace.snapshot().await.current, Some(fx.base_revision_id));
    assert_eq!(version_count(&fx.workspace).await, 1);
}

#[tokio::test]
async fn registration_accepts_uuid_case_insensitive_project_and_revision_ids() {
    let fx = open_fixture("UUID 大小写").await;
    let project_id = fx.project_id.to_string().to_uppercase();
    let revision_id = fx.base_revision_id.to_string().to_uppercase();
    let snapshot: SpeechSnapshot = serde_json::from_value(snapshot_value(
        &fx,
        "idxUpper",
        &revision_id,
        &project_id,
        false,
    ))
    .expect("snapshot");
    let timing: SpeechTimingSnapshot = serde_json::from_value(timing_value(
        "idxUpper",
        &revision_id,
        &project_id,
        Some(&revision_id),
    ))
    .expect("timing");
    let registration =
        SpeechIndexRegistration::new(snapshot, timing, asset_map(&fx));
    let registered =
        register_speech_index(&fx.workspace, &fx.workspace.snapshot().await, registration)
            .expect("uppercase UUID references resolve");
    assert_eq!(registered.resolved_revision_id, fx.base_revision_id);

    let mut request = request_json(&fx, "idxUpper", &revision_id, "req-upper", json!([
        {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}
    ]));
    request["project_id"] = json!(project_id);
    let outcome = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect("uppercase UUID request submits");
    assert_eq!(outcome.parent_revision_id, fx.base_revision_id);
    assert_eq!(outcome.version_count, 2);

    // T29-A still requires the request's project_id string to match the snapshot exactly.
    let mut lowercase_request = request_json(&fx, "idxUpper", &revision_id, "req-upper-mismatch", json!([
        {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}
    ]));
    lowercase_request["project_id"] = json!(fx.project_id.to_string());
    let error = submit_speech_edit_value(&fx.workspace, &lowercase_request)
        .await
        .expect_err("case-mismatched request project_id must not silently match");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::ProjectMismatch);
    assert_eq!(
        value["speech_error"]["code"],
        json!(SpeechEditErrorCode::ProjectMismatch.as_str())
    );
    assert_eq!(version_count(&fx.workspace).await, 2);
}

#[tokio::test]
async fn registration_rejects_invalid_ids_mapping_and_project_revision_mismatch() {
    let fx = open_fixture("注册校验").await;
    let project = fx.workspace.snapshot().await;
    let baseline = project_bytes(&fx.workspace).await;
    let index_dir = fx.workspace.dir.join(SPEECH_INDEX_DIR);

    let assert_no_index_written = || {
        if index_dir.exists() {
            assert!(fs::read_dir(&index_dir).expect("index dir").next().is_none());
        }
    };

    for bad_id in ["", "   ", " padded", "padded ", "bad\nid", "bad\tid"] {
        let reg = registration(&fx, bad_id, "v1", false);
        let error = register_speech_index(&fx.workspace, &project, reg)
            .expect_err("invalid snapshot id must fail");
        assert_error_code(&error, SpeechApplicationErrorCode::InvalidSnapshot);
        assert_eq!(error.speech_error.as_ref().expect("t29 error").code, SpeechEditErrorCode::InvalidSnapshot);
    }
    let long_id = "x".repeat(257);
    let error = register_speech_index(&fx.workspace, &project, registration(&fx, &long_id, "v1", false))
        .expect_err("overlong snapshot id must fail");
    assert_error_code(&error, SpeechApplicationErrorCode::InvalidSnapshot);

    // Invalid object identifier inside snapshot.
    let mut bad_object = snapshot_value(
        &fx,
        "idxBadObject",
        "v1",
        &fx.project_id.to_string(),
        false,
    );
    bad_object["clips"][0]["sentences"][0]["words"][0]["id"] = json!("bad\u{0001}word");
    let mut reg = default_registration(&fx);
    reg.snapshot = serde_json::from_value(bad_object).expect("snapshot parse");
    reg.timing.snapshot_id = "idxBadObject".into();
    reg.snapshot.snapshot_id = "idxBadObject".into();
    let error = register_speech_index(&fx.workspace, &project, reg)
        .expect_err("invalid word id must fail");
    assert_error_code(&error, SpeechApplicationErrorCode::InvalidSnapshot);

    // Wrong project id (UUID mismatch and non-UUID).
    let other_project = Uuid::new_v4().to_string();
    let mut wrong_project = default_registration(&fx);
    let mut snapshot = snapshot_value(&fx, "idxR", "v1", &other_project, false);
    wrong_project.snapshot = serde_json::from_value(snapshot.clone()).expect("snapshot");
    let mut timing = timing_value("idxR", "v1", &other_project, Some("v1"));
    wrong_project.timing = serde_json::from_value(timing.clone()).expect("timing");
    let error = register_speech_index(&fx.workspace, &project, wrong_project)
        .expect_err("wrong project id must fail");
    assert_error_code(&error, SpeechApplicationErrorCode::ProjectMismatch);

    snapshot["project_id"] = json!("p1");
    timing["project_id"] = json!("p1");
    let mut non_uuid_project = default_registration(&fx);
    non_uuid_project.snapshot = serde_json::from_value(snapshot).expect("snapshot");
    non_uuid_project.timing = serde_json::from_value(timing).expect("timing");
    let error = register_speech_index(&fx.workspace, &project, non_uuid_project)
        .expect_err("non-uuid project id must fail");
    assert_error_code(&error, SpeechApplicationErrorCode::ProjectMismatch);

    // Non-existent revision must be rejected; unstable alias also rejected.
    let error = register_speech_index(&fx.workspace, &project, registration(&fx, "idxR", "v99", false))
        .expect_err("unknown revision must fail");
    assert_error_code(&error, SpeechApplicationErrorCode::RevisionNotFound);

    let error = register_speech_index(&fx.workspace, &project, registration(&fx, "idxR", "current", false))
        .expect_err("unstable snapshot revision alias must fail");
    assert_error_code(&error, SpeechApplicationErrorCode::InvalidSnapshot);

    // Missing mapping / extra mapping / non-existent asset / invalid key.
    let mut missing = default_registration(&fx);
    missing.asset_map.remove("assetShot");
    let error = register_speech_index(&fx.workspace, &project, missing)
        .expect_err("missing mapping must fail");
    let error_value = assert_error_code(&error, SpeechApplicationErrorCode::AssetMappingMissing);
    assert_eq!(error_value["context"]["missing_source_ids"], json!(["assetShot"]));

    let mut extra = default_registration(&fx);
    extra.asset_map.insert("ghost".into(), fx.asset_id);
    let error = register_speech_index(&fx.workspace, &project, extra)
        .expect_err("extra mapping key must fail");
    let error_value = assert_error_code(&error, SpeechApplicationErrorCode::AssetMappingInvalid);
    assert_eq!(error_value["context"]["reason"], "unknown_source_id");

    let mut missing_asset = default_registration(&fx);
    missing_asset.asset_map.insert("assetA".into(), Uuid::new_v4());
    let error = register_speech_index(&fx.workspace, &project, missing_asset)
        .expect_err("mapping to unknown asset must fail");
    let error_value = assert_error_code(&error, SpeechApplicationErrorCode::AssetMappingInvalid);
    assert_eq!(error_value["context"]["reason"], "asset_not_found");

    let mut bad_key = default_registration(&fx);
    bad_key.asset_map.remove("assetShot");
    bad_key.asset_map.insert("bad\nkey".into(), fx.shot_asset_id);
    let error = register_speech_index(&fx.workspace, &project, bad_key)
        .expect_err("mapping key with control char must fail");
    assert_error_code(&error, SpeechApplicationErrorCode::AssetMappingInvalid);

    // Timing identity mismatch (snapshot_id) is rejected with preserved T29 error.
    let mut timing_mismatch = default_registration(&fx);
    timing_mismatch.timing.snapshot_id = "idxOther".into();
    let error = register_speech_index(&fx.workspace, &project, timing_mismatch)
        .expect_err("timing snapshot mismatch must fail");
    let error_value = assert_error_code(&error, SpeechApplicationErrorCode::StaleSnapshot);
    assert_eq!(
        error_value["speech_error"]["code"],
        json!(SpeechEditErrorCode::StaleSnapshot.as_str())
    );

    assert_no_index_written();
    assert_eq!(project_bytes(&fx.workspace).await, baseline);
    assert_eq!(version_count(&fx.workspace).await, 1);
}

#[tokio::test]
async fn path_traversal_snapshot_ids_are_hashed_and_storage_write_failures_are_structured() {
    let fx = open_fixture("路径安全").await;
    let project = fx.workspace.snapshot().await;
    let tricky_id = "../.escape/../../speech-outside";
    let reg = registration(&fx, tricky_id, "v1", false);
    let outcome = register_speech_index(&fx.workspace, &project, reg.clone())
        .expect("tricky snapshot id is safely hashed");
    assert_eq!(outcome.snapshot_id, tricky_id);
    let path = speech_index_path(&fx.workspace, tricky_id);
    assert_eq!(
        path.parent(),
        Some(fx.workspace.dir.join(SPEECH_INDEX_DIR).as_path())
    );
    assert!(path.is_file());
    assert!(path.starts_with(fx.workspace.dir.join(SPEECH_SIDECAR_ROOT)));
    assert!(!path.to_string_lossy().contains(".."));
    assert!(!fx._temp.path().join("speech-outside").exists());
    assert!(!fx.workspace.dir.parent().expect("workspace parent").join("speech-outside").exists());
    let file_text = fs::read_to_string(&path).expect("index json text");
    assert!(file_text.contains(tricky_id), "content keeps the exact original snapshot_id");
    let loaded = load_speech_index(&fx.workspace, tricky_id)
        .expect("load tricky id")
        .expect("tricky record");
    assert_eq!(loaded.snapshot_id, tricky_id);
    assert_eq!(loaded.snapshot, reg.snapshot);
    assert_eq!(loaded.timing, reg.timing);

    // Simulate sidecar directory blocked by a regular file: structured storage error, no overwrite.
    let fx = open_fixture("索引写入失败").await;
    let project = fx.workspace.snapshot().await;
    let baseline = project_bytes(&fx.workspace).await;
    let blocker = fx.workspace.dir.join(SPEECH_SIDECAR_ROOT);
    fs::write(&blocker, b"not a directory").expect("write blocker file");
    let error = register_speech_index(&fx.workspace, &project, default_registration(&fx))
        .expect_err("blocked sidecar path must fail structured");
    let error_value = assert_error_code(&error, SpeechApplicationErrorCode::Storage);
    assert!(error_value["context"]["operation"].is_string());
    assert_eq!(fs::read(&blocker).expect("blocker bytes"), b"not a directory");
    assert_eq!(project_bytes(&fx.workspace).await, baseline);
    assert_eq!(version_count(&fx.workspace).await, 1);
    assert!(!speech_index_path(&fx.workspace, "idxR").exists());
    fs::remove_file(&blocker).expect("remove blocker");
    register_speech_index(&fx.workspace, &project, default_registration(&fx))
        .expect("registration works after blocker removed");
}

#[tokio::test]
async fn corrupt_index_json_and_checksum_are_reported_not_overwritten() {
    let fx = open_fixture("损坏索引").await;
    let project = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &project, default_registration(&fx))
        .expect("initial registration");
    let path = speech_index_path(&fx.workspace, "idxR");
    let valid_bytes = fs::read(&path).expect("valid index bytes");

    fs::write(&path, b"{truncated").expect("truncate index");
    let error = load_speech_index(&fx.workspace, "idxR").expect_err("truncated index must fail");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(value["context"]["reason"], "invalid_json");
    assert_eq!(fs::read(&path).expect("corrupt bytes"), b"{truncated");
    let error = register_speech_index(&fx.workspace, &project, default_registration(&fx))
        .expect_err("registration must not overwrite corrupt index");
    assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(fs::read(&path).expect("corrupt bytes"), b"{truncated");

    // Checksum mismatch with valid JSON structure.
    fs::write(&path, &valid_bytes).expect("restore valid bytes");
    let mut value: Value = serde_json::from_slice(&valid_bytes).expect("parse index json");
    value["timing"]["clips"][0]["source_out_frame"] = json!(61);
    let tampered = serde_json::to_vec_pretty(&value).expect("serialize tampered");
    fs::write(&path, &tampered).expect("write tampered index");
    let error = load_speech_index(&fx.workspace, "idxR").expect_err("checksum mismatch must fail");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(value["context"]["reason"], "checksum_mismatch");
    assert_eq!(fs::read(&path).expect("tampered bytes"), tampered);

    // Unsupported schema version is rejected.
    let mut schema_value: Value = serde_json::from_slice(&valid_bytes).expect("parse index json");
    schema_value["schema_version"] = json!(99);
    fs::write(
        &path,
        serde_json::to_vec_pretty(&schema_value).expect("serialize schema tamper"),
    )
    .expect("write schema tamper");
    let error = load_speech_index(&fx.workspace, "idxR").expect_err("bad schema must fail");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(value["context"]["reason"], "unsupported_schema_version");
}

#[tokio::test]
async fn valid_submit_commits_revision_projects_captions_overlays_and_persists_seams() {
    let fx = open_fixture("有效提交").await;
    let project = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &project, default_registration(&fx))
        .expect("register");
    let base_project = fx.workspace.snapshot().await;
    let request = valid_request(&fx, "req-1");

    let outcome: SpeechSubmitOutcome = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect("valid speech submit");
    assert!(!outcome.replayed);
    assert!(!outcome.seams_repaired);
    assert_eq!(outcome.project_id, fx.project_id);
    assert_eq!(outcome.request_id, "req-1");
    assert_eq!(outcome.snapshot_id, "idxR");
    assert_eq!(outcome.parent_revision, "v1");
    assert_eq!(outcome.parent_revision_id, fx.base_revision_id);
    assert_eq!(outcome.revision_number, 2);
    assert_eq!(outcome.current_revision_id, Some(outcome.revision_id));
    assert_eq!(outcome.version_count, 2);
    assert_eq!(outcome.seam_records.len(), 1);
    assert_eq!(outcome.join_records.len(), 1);
    assert_eq!(outcome.plan.seam_records, outcome.seam_records);
    assert_eq!(outcome.plan.join_records, outcome.join_records);
    assert_eq!(
        outcome.operations.remove_ranges,
        outcome.plan.removed_timeline_ranges
    );
    assert_eq!(outcome.operations.restores.len(), 1);
    assert_eq!(outcome.operations.restores[0].asset_id, fx.asset_id);
    assert_eq!(outcome.operations.covers.len(), 1);
    assert_eq!(outcome.operations.covers[0].asset_id, fx.shot_asset_id);
    assert_eq!(outcome.join_records[0].restored_source_range, SpeechFrameRange::new(60, 72));
    assert_eq!(outcome.join_records[0].parent_revision, "v1");
    assert_eq!(outcome.seam_records[0].parent_revision, "v1");
    assert!(!outcome.seam_records[0].left_source.is_empty());
    assert!(!outcome.seam_records[0].right_source.is_empty());

    // Outcome is serializable JSON with plan/operations/seams.
    let outcome_json = serde_json::to_value(&outcome).expect("outcome serializes");
    assert_eq!(outcome_json["replayed"], false);
    assert_eq!(outcome_json["join_records"].as_array().map(Vec::len), Some(1));
    assert_eq!(outcome_json["seam_records"].as_array().map(Vec::len), Some(1));
    assert!(outcome_json["operations"]["restores"].is_array());

    let committed = fx.workspace.snapshot().await;
    assert_eq!(committed.current, Some(outcome.revision_id));
    assert_eq!(committed.revisions.len(), 2);
    let revision = committed
        .revisions
        .iter()
        .find(|revision| revision.id == outcome.revision_id)
        .expect("committed revision");
    assert_eq!(revision.number, 2);
    assert_eq!(revision.parent, Some(fx.base_revision_id));

    // Existing source clips are not re-cut: c2 keeps identity/source span; c1 keeps left identity.
    let new_c2 = revision.clips.iter().find(|clip| clip.id == fx.c2).expect("c2 survives");
    assert_eq!((new_c2.in_frame, new_c2.out_frame), (72, 120));
    let new_c1 = revision.clips.iter().find(|clip| clip.id == fx.c1).expect("c1 survives");
    assert_eq!((new_c1.in_frame, new_c1.out_frame), (0, 5));
    assert!(revision
        .clips
        .iter()
        .any(|clip| clip.asset_id == fx.asset_id && clip.in_frame == 60 && clip.out_frame == 72));

    // Caption/overlay/music follow the compiled timeline projection and match project::plan.
    let expected_caption = outcome
        .plan
        .timeline_projection
        .project_range(SpeechFrameRange::new(62, 78))
        .expect("caption maps");
    let actual_caption = revision
        .captions
        .iter()
        .find(|caption| caption.id == fx.caption_id)
        .expect("caption survives");
    assert_eq!(
        (actual_caption.start_frame, actual_caption.end_frame),
        (expected_caption.start_frame, expected_caption.end_frame)
    );
    let expected_overlay = outcome
        .plan
        .timeline_projection
        .project_range(SpeechFrameRange::new(50, 58))
        .expect("overlay maps");
    let actual_overlay = revision
        .overlays
        .iter()
        .find(|overlay| overlay.id == fx.overlay_id)
        .expect("overlay survives");
    assert_eq!(
        (actual_overlay.start_frame, actual_overlay.end_frame),
        (expected_overlay.start_frame, expected_overlay.end_frame)
    );
    assert_eq!(
        actual_overlay.source,
        OverlaySource::Asset { id: fx.asset_id, in_frame: 10 }
    );
    let expected_cue = outcome
        .plan
        .timeline_projection
        .project_ms(rate25(), 2000)
        .expect("cue maps");
    assert_eq!(revision.mix.cues[0].at_ms, expected_cue);
    let cover = revision
        .overlays
        .iter()
        .find(|overlay| overlay.id != fx.overlay_id)
        .expect("cover overlay created");
    assert_eq!(
        cover.source,
        OverlaySource::Asset { id: fx.shot_asset_id, in_frame: 0 }
    );
    let expected_cover = &outcome.plan.covers[0].result_timeline_range;
    assert_eq!(
        (cover.start_frame, cover.end_frame),
        (expected_cover.start_frame, expected_cover.end_frame)
    );

    // Direct project::plan on the same base project gives identical projection.
    let mut asset_lookup = std::collections::HashMap::new();
    for (source_id, asset_id) in asset_map(&fx) {
        asset_lookup.insert(source_id, asset_id);
    }
    let edit = outcome
        .plan
        .to_project_edit_with_assets(&asset_lookup)
        .expect("edit conversion");
    let direct = project::plan(
        &base_project,
        &cutline::project::Turn::new("direct-plan-compare".into(), None, None),
        edit,
    )
    .expect("direct plan");
    assert_revision_projection_matches_direct_plan(revision, &direct);

    // Seam record persisted atomically with checksum and loadable.
    let record_path = speech_revision_record_path(&fx.workspace, outcome.revision_id);
    assert!(record_path.is_file());
    assert_eq!(
        record_path.parent(),
        Some(fx.workspace.dir.join(SPEECH_REVISION_RECORD_DIR).as_path())
    );
    assert_unix_private_dir(&fx.workspace.dir.join(SPEECH_SIDECAR_ROOT));
    assert_unix_private_dir(&fx.workspace.dir.join(SPEECH_REVISION_RECORD_DIR));
    assert_unix_private_file(&record_path);
    let record_text = fs::read_to_string(&record_path).expect("record text");
    for needle in [
        "\"request_id\": \"req-1\"",
        "\"parent_revision\": \"v1\"",
        "\"seam_records\"",
        "\"join_records\"",
        "\"checksum\"",
    ] {
        assert!(record_text.contains(needle), "record should contain {needle}");
    }
    let record = load_revision_speech_records(&fx.workspace, outcome.revision_id)
        .expect("load seam record")
        .expect("seam record");
    assert_eq!(record.schema_version, 1);
    assert_eq!(record.project_id, fx.project_id);
    assert_eq!(record.request_id, "req-1");
    assert_eq!(record.snapshot_id, "idxR");
    assert_eq!(record.parent_revision, "v1");
    assert_eq!(record.parent_revision_id, fx.base_revision_id);
    assert_eq!(record.revision_id, outcome.revision_id);
    assert_eq!(record.revision_number, 2);
    assert_eq!(record.asset_map, asset_map(&fx));
    assert_eq!(record.request, parse_speech_request_value(&request).expect("typed request"));
    assert_eq!(record.plan, outcome.plan);
    assert_eq!(record.operations, outcome.operations);
    assert_eq!(record.seam_records, outcome.seam_records);
    assert_eq!(record.join_records, outcome.join_records);

    // Delivery policy: speech revisions use a non-human actor marker and keep
    // audit data in the sidecar; T07 commit does not add a Turn to project.turns.
    assert_eq!(revision.actor, "agent");
    assert!(
        committed.turns.iter().all(|turn| turn.id != revision.turn_id),
        "ephemeral planning Turn is not persisted into project.turns"
    );

    // Reopen Store: revision and sidecars remain readable and consistent.
    let fx = fx.reopen().await;
    let reopened_project = fx.workspace.snapshot().await;
    assert_eq!(reopened_project.current, Some(outcome.revision_id));
    assert_eq!(reopened_project.revisions.len(), 2);
    let reopened_record = load_revision_speech_records(&fx.workspace, outcome.revision_id)
        .expect("load record after reopen")
        .expect("record after reopen");
    assert_eq!(reopened_record, record);
    let reopened_index = load_speech_index(&fx.workspace, "idxR")
        .expect("load index after reopen")
        .expect("index after reopen");
    assert_eq!(reopened_index.snapshot, default_registration(&fx).snapshot);
    assert_eq!(reopened_index.timing, default_registration(&fx).timing);
    assert_eq!(reopened_index.asset_map, asset_map(&fx));

    // Typed helper replay uses the same persisted idempotency path.
    let typed = parse_speech_request_value(&request).expect("parse typed request");
    let replay = submit_speech_edit(&fx.workspace, typed)
        .await
        .expect("typed replay");
    assert!(replay.replayed);
    assert!(!replay.seams_repaired);
    assert_eq!(replay.revision_id, outcome.revision_id);
    assert_eq!(replay.revision_number, 2);
    assert_eq!(replay.version_count, 2);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);
}

#[tokio::test]
async fn replay_conflict_manual_fields_locked_stale_and_invalid_batches_are_zero_write() {
    let fx = open_fixture("幂等与零写入").await;
    let project = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &project, default_registration(&fx))
        .expect("register");
    let request = valid_request(&fx, "req-1");
    let first = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect("first submit");
    let committed_bytes = project_bytes(&fx.workspace).await;
    let seam_path = speech_revision_record_path(&fx.workspace, first.revision_id);
    let seam_bytes = fs::read(&seam_path).expect("seam bytes");

    // Same request_id + same content replays without duplicate version or seams.
    let replay = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect("replay");
    assert!(replay.replayed);
    assert!(!replay.seams_repaired);
    assert_eq!(replay.revision_id, first.revision_id);
    assert_eq!(replay.revision_number, 2);
    assert_eq!(replay.version_count, 2);
    assert_eq!(version_count(&fx.workspace).await, 2);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);
    assert_eq!(fs::read(&seam_path).expect("seam bytes"), seam_bytes);

    // Same request_id + different content -> structured conflict, zero writes.
    let conflicting = request_json(
        &fx,
        "idxR",
        "v1",
        "req-1",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let error = submit_speech_edit_value(&fx.workspace, &conflicting)
        .await
        .expect_err("same request id with different content");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::Conflict);
    assert_eq!(value["context"]["request_id"], "req-1");
    assert_eq!(version_count(&fx.workspace).await, 2);
    assert_eq!(project_bytes(&fx.workspace).await, committed_bytes);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);
    assert_eq!(fs::read(&seam_path).expect("seam bytes"), seam_bytes);

    // Different request based on the stale parent -> stale_revision, zero writes.
    let stale_parent = request_json(
        &fx,
        "idxR",
        "v1",
        "req-stale",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let error = submit_speech_edit_value(&fx.workspace, &stale_parent)
        .await
        .expect_err("stale parent must fail");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::StaleRevision);
    assert_eq!(value["context"]["reason"], "parent_conflict");
    assert_eq!(version_count(&fx.workspace).await, 2);
    assert_eq!(project_bytes(&fx.workspace).await, committed_bytes);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);

    // Unknown snapshot -> unknown_snapshot, zero writes.
    let unknown = request_json(&fx, "idxMissing", "v1", "req-unknown", valid_edits());
    let error = submit_speech_edit_value(&fx.workspace, &unknown)
        .await
        .expect_err("unknown snapshot");
    assert_error_code(&error, SpeechApplicationErrorCode::UnknownSnapshot);

    // Hand-calculated field rejected by T29-A strict parse.
    let mut manual = valid_request(&fx, "req-manual");
    manual["edits"][0]["start_frame"] = json!(5);
    let error = submit_speech_edit_value(&fx.workspace, &manual)
        .await
        .expect_err("manual field must be rejected");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(
        value["speech_error"]["code"],
        json!(SpeechEditErrorCode::UnknownField.as_str())
    );
    assert_eq!(value["speech_error"]["context"]["manual_or_low_level"], true);

    // Request expected_revision differs from registered snapshot -> stale_revision preserving T29.
    let revision_mismatch = request_json(&fx, "idxR", "v2", "req-wrong-rev", valid_edits());
    let error = submit_speech_edit_value(&fx.workspace, &revision_mismatch)
        .await
        .expect_err("revision mismatch");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::StaleRevision);
    assert_eq!(
        value["speech_error"]["code"],
        json!(SpeechEditErrorCode::RevisionMismatch.as_str())
    );

    // Invalid overlapping batch -> zero write.
    let overlapping = request_json(
        &fx,
        "idxR",
        "v1",
        "req-overlap",
        json!([
            {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"},
            {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}
        ]),
    );
    let error = submit_speech_edit_value(&fx.workspace, &overlapping)
        .await
        .expect_err("overlap");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(
        value["speech_error"]["code"],
        json!(SpeechEditErrorCode::OverlappingIntent.as_str())
    );

    // Unknown word -> zero write.
    let unknown_word = request_json(
        &fx,
        "idxR",
        "v1",
        "req-unknown-word",
        json!([{"op": "remove_words", "clip": "c1", "first": "nope", "last_inclusive": "w1"}]),
    );
    let error = submit_speech_edit_value(&fx.workspace, &unknown_word)
        .await
        .expect_err("unknown word");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(
        value["speech_error"]["code"],
        json!(SpeechEditErrorCode::UnknownWord.as_str())
    );

    // Locked word snapshot is registered fine but editing it is rejected; zero writes.
    register_speech_index(
        &fx.workspace,
        &fx.workspace.snapshot().await,
        registration(&fx, "idxLocked", "v1", true),
    )
    .expect("register locked snapshot");
    let locked_request = request_json(
        &fx,
        "idxLocked",
        "v1",
        "req-locked",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let error = submit_speech_edit_value(&fx.workspace, &locked_request)
        .await
        .expect_err("locked edit");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::LockedRegion);
    assert_eq!(
        value["speech_error"]["code"],
        json!(SpeechEditErrorCode::LockedRegion.as_str())
    );
    assert_eq!(value["speech_error"]["context"]["reason"], "locked");

    assert_eq!(version_count(&fx.workspace).await, 2);
    assert_eq!(project_bytes(&fx.workspace).await, committed_bytes);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);
    assert_eq!(fs::read(&seam_path).expect("seam bytes"), seam_bytes);
}

#[tokio::test]
async fn historical_stale_registration_allows_stale_but_not_missing_and_replay_survives_new_version() {
    let fx = open_fixture("过期快照").await;
    let project = fx.workspace.snapshot().await;
    let initial = register_speech_index(&fx.workspace, &project, default_registration(&fx))
        .expect("register v1 index");
    assert!(!initial.stale);
    let index_path = speech_index_path(&fx.workspace, "idxR");
    let index_bytes = fs::read(&index_path).expect("index bytes");

    let first_request = valid_request(&fx, "req-1");
    let first = submit_speech_edit_value(&fx.workspace, &first_request)
        .await
        .expect("commit v2");
    assert_eq!(first.version_count, 2);
    let after_v2_bytes = project_bytes(&fx.workspace).await;
    let seam_path = speech_revision_record_path(&fx.workspace, first.revision_id);
    let seam_bytes = fs::read(&seam_path).expect("seam bytes");

    // Re-registering identical v1 index after project moved to v2 reports stale but
    // stays unchanged and does not rewrite the persisted record.
    let re_registered = register_speech_index(
        &fx.workspace,
        &fx.workspace.snapshot().await,
        default_registration(&fx),
    )
    .expect("identical old registration remains idempotent");
    assert!(re_registered.replayed);
    assert!(re_registered.stale);
    assert_eq!(fs::read(&index_path).expect("index bytes"), index_bytes);
    let loaded = load_speech_index(&fx.workspace, "idxR")
        .expect("load")
        .expect("record");
    assert!(!loaded.stale_at_registration);

    // Historical revision can be registered (marked stale) but commit is rejected.
    let old_outcome = register_speech_index(
        &fx.workspace,
        &fx.workspace.snapshot().await,
        registration(&fx, "idxOld", "v1", false),
    )
    .expect("historical revision registration allowed");
    assert!(old_outcome.stale);
    assert!(!old_outcome.replayed);
    let old_record = load_speech_index(&fx.workspace, "idxOld")
        .expect("load old")
        .expect("old record");
    assert!(old_record.stale_at_registration);

    let old_request = request_json(
        &fx,
        "idxOld",
        "v1",
        "req-old",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let error = submit_speech_edit_value(&fx.workspace, &old_request)
        .await
        .expect_err("stale parent commit rejected");
    assert_error_code(&error, SpeechApplicationErrorCode::StaleRevision);

    // Timing current_revision_id != timing.revision_id may be registered (stale)
    // but compile rejects with stale_snapshot and preserves T29 error.
    let mut stale_timing_reg = registration(&fx, "idxStaleTiming", "v1", false);
    let project_id = fx.project_id.to_string();
    stale_timing_reg.timing = serde_json::from_value(timing_value(
        "idxStaleTiming",
        "v1",
        &project_id,
        Some("v2"),
    ))
    .expect("timing with stale current");
    let stale_timing = register_speech_index(
        &fx.workspace,
        &fx.workspace.snapshot().await,
        stale_timing_reg,
    )
    .expect("stale timing registration allowed");
    assert!(stale_timing.stale);
    let stale_request = request_json(
        &fx,
        "idxStaleTiming",
        "v1",
        "req-stale-snapshot",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let error = submit_speech_edit_value(&fx.workspace, &stale_request)
        .await
        .expect_err("stale timing snapshot");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::StaleSnapshot);
    assert_eq!(
        value["speech_error"]["code"],
        json!(SpeechEditErrorCode::StaleSnapshot.as_str())
    );

    // Missing revision is still rejected at registration.
    let error = register_speech_index(
        &fx.workspace,
        &fx.workspace.snapshot().await,
        registration(&fx, "idxMissingRev", "v99", false),
    )
    .expect_err("missing revision registration rejected");
    assert_error_code(&error, SpeechApplicationErrorCode::RevisionNotFound);

    // Original request replay still succeeds even though project advanced beyond v1.
    let replay = submit_speech_edit_value(&fx.workspace, &first_request)
        .await
        .expect("replay survives newer version");
    assert!(replay.replayed);
    assert_eq!(replay.revision_id, first.revision_id);
    assert_eq!(replay.revision_number, 2);
    assert_eq!(replay.current_revision_id, Some(first.revision_id));
    assert_eq!(replay.version_count, 2);
    assert_eq!(version_count(&fx.workspace).await, 2);
    assert_eq!(project_bytes(&fx.workspace).await, after_v2_bytes);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);
    assert_eq!(fs::read(&seam_path).expect("seam bytes"), seam_bytes);
}

#[tokio::test]
async fn seam_write_failure_reports_committed_revision_and_retry_repairs_missing_record() {
    let fx = open_fixture("接缝恢复").await;
    let project = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &project, default_registration(&fx))
        .expect("register");
    let request = valid_request(&fx, "req-recover");

    // Block the revisions sidecar directory with a regular file so commit succeeds
    // but the post-commit seam record write fails.
    let blocker = fx.workspace.dir.join(SPEECH_REVISION_RECORD_DIR);
    fs::create_dir_all(fx.workspace.dir.join(SPEECH_SIDECAR_ROOT)).expect("speech dir");
    fs::write(&blocker, b"not a directory").expect("blocker");
    let error = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect_err("seam write must report failure");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::Storage);
    assert_eq!(value["context"]["committed"], true);
    assert_eq!(value["context"]["retryable"], false);
    assert_eq!(value["context"]["revision_number"], 2);
    assert_eq!(
        value["context"]["state"],
        "revision_committed_seam_record_unavailable"
    );
    assert_no_workspace_path_in_error(&error, &fx.workspace);
    let committed_id: Uuid = value["context"]["revision_id"]
        .as_str()
        .expect("revision id in context")
        .parse()
        .expect("uuid");
    let project_after_commit = fx.workspace.snapshot().await;
    assert_eq!(project_after_commit.current, Some(committed_id));
    assert_eq!(project_after_commit.revisions.len(), 2);
    assert!(!speech_revision_record_path(&fx.workspace, committed_id).exists());

    // Remove blocker and retry the same request_id: T07 replays, seams are recreated.
    fs::remove_file(&blocker).expect("remove blocker");
    let repaired = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect("retry repairs seam record");
    assert!(repaired.replayed);
    assert!(repaired.seams_repaired);
    assert_eq!(repaired.revision_id, committed_id);
    assert_eq!(repaired.revision_number, 2);
    assert_eq!(repaired.version_count, 2);
    assert_eq!(version_count(&fx.workspace).await, 2);
    let record_path = speech_revision_record_path(&fx.workspace, committed_id);
    assert!(record_path.is_file());
    assert_unix_private_file(&record_path);
    let record = load_revision_speech_records(&fx.workspace, committed_id)
        .expect("load repaired record")
        .expect("record present");
    assert_eq!(record.request_id, "req-recover");
    assert_eq!(record.revision_id, committed_id);
    assert_eq!(record.plan, repaired.plan);

    // Delete the seam record and replay again: repaired again, no new revision.
    fs::remove_file(&record_path).expect("delete seam record");
    let repaired_after_delete = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect("retry repairs deleted record");
    assert!(repaired_after_delete.replayed);
    assert!(repaired_after_delete.seams_repaired);
    assert_eq!(repaired_after_delete.revision_id, committed_id);
    assert_eq!(repaired_after_delete.version_count, 2);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);
    let restored = fs::read(&record_path).expect("restored record bytes");

    // Truncated/corrupt seam record is reported explicitly and not overwritten.
    fs::write(&record_path, b"{truncated").expect("truncate seam record");
    let error = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect_err("corrupt seam record must not be overwritten");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(value["context"]["committed"], true);
    assert_eq!(value["context"]["retryable"], false);
    assert_no_workspace_path_in_error(&error, &fx.workspace);
    assert_eq!(fs::read(&record_path).expect("corrupt bytes"), b"{truncated");
    assert_eq!(version_count(&fx.workspace).await, 2);

    // Valid JSON with a mismatched checksum is also rejected.
    let mut tampered: Value = serde_json::from_slice(&restored).expect("parse restored record");
    tampered["checksum"] = json!("0".repeat(64));
    let tampered_bytes = serde_json::to_vec_pretty(&tampered).expect("serialize tamper");
    fs::write(&record_path, &tampered_bytes).expect("write tampered seam");
    let error = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect_err("checksum mismatch must fail");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(value["context"]["reason"], "checksum_mismatch");
    assert_eq!(fs::read(&record_path).expect("tampered bytes"), tampered_bytes);
    let load_error = load_revision_speech_records(&fx.workspace, committed_id)
        .expect_err("load corrupt seam");
    assert_error_code(&load_error, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(version_count(&fx.workspace).await, 2);
}

#[tokio::test]
async fn submit_mapping_asset_and_project_plan_failures_are_structured_zero_write() {
    let fx = open_fixture("提交前置失败").await;
    let project = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &project, default_registration(&fx))
        .expect("register");

    // Removing a mapped asset from the project after registration makes submit
    // fail before commit with zero revision/seam writes.
    fx.workspace
        .update(|project| {
            project.assets.retain(|asset| asset.id != fx.shot_asset_id);
            Ok(())
        })
        .await
        .expect("remove shot asset");
    let baseline = project_bytes(&fx.workspace).await;
    let request = valid_request(&fx, "req-missing-asset");
    let error = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect_err("missing mapped project asset");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::AssetMappingInvalid);
    assert_eq!(value["context"]["reason"], "asset_not_found");
    assert_eq!(value["context"]["source_id"], "assetShot");
    assert_eq!(version_count(&fx.workspace).await, 1);
    assert_eq!(project_bytes(&fx.workspace).await, baseline);
    assert!(seam_record_files(&fx.workspace).is_empty());

    // A project::plan rejection inside the T07 build closure maps to invalid_plan
    // with zero version/journal/seam writes.
    let fx = open_fixture("项目规划失败").await;
    let project = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &project, default_registration(&fx))
        .expect("register");
    fx.workspace
        .update(|project| {
            if let Some(asset) = project.assets.iter_mut().find(|asset| asset.id == fx.shot_asset_id) {
                asset.frames = 5;
            }
            Ok(())
        })
        .await
        .expect("shrink shot asset");
    let baseline = project_bytes(&fx.workspace).await;
    let request = valid_request(&fx, "req-plan-fail");
    let error = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect_err("project plan rejection");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::InvalidPlan);
    assert_eq!(value["context"]["project_unchanged"], true);
    assert!(value["context"]["detail"].as_str().is_some());
    assert_eq!(version_count(&fx.workspace).await, 1);
    assert_eq!(project_bytes(&fx.workspace).await, baseline);
    assert!(seam_record_files(&fx.workspace).is_empty());
}

#[tokio::test]
async fn writer_busy_and_concurrent_same_request_use_t07_commit_semantics() {
    // Writer guard busy -> structured store_locked, zero writes; retry succeeds.
    let fx = open_fixture("写入锁").await;
    let project = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &project, default_registration(&fx))
        .expect("register");
    let baseline = project_bytes(&fx.workspace).await;
    let request = valid_request(&fx, "req-busy");
    let guard = fx.workspace.acquire().expect("hold writer guard");
    let error = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect_err("writer busy");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::StoreLocked);
    assert_eq!(value["context"]["reason"], "writer_busy");
    assert_eq!(version_count(&fx.workspace).await, 1);
    assert_eq!(project_bytes(&fx.workspace).await, baseline);
    assert!(seam_record_files(&fx.workspace).is_empty());
    drop(guard);
    let ok = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect("retry after writer released");
    assert!(!ok.replayed);
    assert_eq!(ok.revision_number, 2);
    let record = load_revision_speech_records(&fx.workspace, ok.revision_id)
        .expect("load record")
        .expect("record");
    assert_eq!(record.request_id, "req-busy");

    // Concurrent identical request_id calls commit once and replay/return the same revision.
    let fx = open_fixture("同号并发").await;
    let project = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &project, default_registration(&fx))
        .expect("register");
    let concurrent_request = valid_request(&fx, "req-same-concurrent");
    let (left, right) = tokio::join!(
        submit_speech_edit_value(&fx.workspace, &concurrent_request),
        submit_speech_edit_value(&fx.workspace, &concurrent_request),
    );
    let left = left.expect("left concurrent submit");
    let right = right.expect("right concurrent submit");
    assert_eq!(left.revision_id, right.revision_id);
    assert_eq!(left.revision_number, 2);
    assert_eq!(right.revision_number, 2);
    assert_ne!(left.replayed, right.replayed, "one commit and one replay expected");
    assert_eq!(left.version_count, 2);
    assert_eq!(right.version_count, 2);
    assert_eq!(version_count(&fx.workspace).await, 2);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);
    let record = load_revision_speech_records(&fx.workspace, left.revision_id)
        .expect("load record")
        .expect("record");
    assert_eq!(record.revision_number, 2);
}

#[tokio::test]
async fn concurrent_different_requests_based_on_same_parent_allow_only_one_commit() {
    let fx = open_fixture("不同请求并发").await;
    let project = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &project, default_registration(&fx))
        .expect("register");
    let request_a = request_json(
        &fx,
        "idxR",
        "v1",
        "req-a",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let request_b = request_json(
        &fx,
        "idxR",
        "v1",
        "req-b",
        json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath"}]),
    );
    let baseline = project_bytes(&fx.workspace).await;
    let (result_a, result_b) = tokio::join!(
        submit_speech_edit_value(&fx.workspace, &request_a),
        submit_speech_edit_value(&fx.workspace, &request_b),
    );
    let successes = usize::from(result_a.is_ok()) + usize::from(result_b.is_ok());
    assert_eq!(successes, 1, "only one same-parent request may commit");
    let (winner, loser) = match (result_a, result_b) {
        (Ok(winner), Err(loser)) => (winner, loser),
        (Err(loser), Ok(winner)) => (winner, loser),
        (Ok(_), Ok(_)) => panic!("only one same-parent request may succeed"),
        (Err(left), Err(right)) => panic!("one request must succeed: {left:?} / {right:?}"),
    };
    assert_eq!(successes, 1, "only one same-parent request may commit");
    assert_error_code(&loser, SpeechApplicationErrorCode::StaleRevision);
    assert_eq!(winner.revision_number, 2);
    assert_eq!(version_count(&fx.workspace).await, 2);
    assert_eq!(seam_record_files(&fx.workspace).len(), 1);
    assert_ne!(project_bytes(&fx.workspace).await, baseline);
    let winning_record = load_revision_speech_records(&fx.workspace, winner.revision_id)
        .expect("load winner record")
        .expect("winner record");
    assert!(winning_record.request_id == "req-a" || winning_record.request_id == "req-b");
    assert_eq!(
        seam_record_files(&fx.workspace),
        vec![speech_revision_record_path(&fx.workspace, winner.revision_id)]
    );
}

fn read_index_record_file(workspace: &Workspace, snapshot_id: &str) -> SpeechIndexRecord {
    let bytes = fs::read(speech_index_path(workspace, snapshot_id)).expect("read index file");
    serde_json::from_slice(&bytes).expect("parse index record")
}

fn write_index_record_file(workspace: &Workspace, snapshot_id: &str, record: &SpeechIndexRecord) {
    fs::write(
        speech_index_path(workspace, snapshot_id),
        serde_json::to_vec_pretty(record).expect("serialize index record"),
    )
    .expect("write index file");
}

fn read_revision_record_file(workspace: &Workspace, revision_id: Uuid) -> SpeechRevisionRecord {
    let bytes =
        fs::read(speech_revision_record_path(workspace, revision_id)).expect("read revision file");
    serde_json::from_slice(&bytes).expect("parse revision record")
}

fn write_revision_record_file(
    workspace: &Workspace,
    revision_id: Uuid,
    record: &SpeechRevisionRecord,
) {
    fs::write(
        speech_revision_record_path(workspace, revision_id),
        serde_json::to_vec_pretty(record).expect("serialize revision record"),
    )
    .expect("write revision file");
}

async fn assert_registration_rejected_without_writes(
    fx: &Fixture,
    registration: SpeechIndexRegistration,
    expected_code: SpeechApplicationErrorCode,
    expected_reason: &str,
) -> Value {
    let baseline = project_bytes(&fx.workspace).await;
    let versions = version_count(&fx.workspace).await;
    let error = register_speech_index(
        &fx.workspace,
        &fx.workspace.snapshot().await,
        registration,
    )
    .expect_err("registration must be rejected");
    let value = assert_error_code(&error, expected_code);
    assert_eq!(value["context"]["reason"], expected_reason, "error: {error:?}");
    assert_no_workspace_path_in_error(&error, &fx.workspace);
    assert_eq!(project_bytes(&fx.workspace).await, baseline);
    assert_eq!(version_count(&fx.workspace).await, versions);
    assert!(seam_record_files(&fx.workspace).is_empty());
    value
}

#[tokio::test]
async fn geometry_asset_rate_clip_order_and_join_binding_reject_bad_registrations() {
    let fx = open_fixture("几何与资产绑定注册").await;
    let baseline_project = fx.workspace.snapshot().await;

    // Wrong asset mapping: assetA mapped to another existing asset (shot asset)
    // must be rejected for main-track clips (remove/restore source binding).
    let mut wrong_asset = default_registration(&fx);
    wrong_asset.asset_map.insert("assetA".into(), fx.shot_asset_id);
    let value = assert_registration_rejected_without_writes(
        &fx,
        wrong_asset,
        SpeechApplicationErrorCode::AssetMappingInvalid,
        "source_asset_mismatch",
    )
    .await;
    assert_eq!(value["context"]["source_id"], "assetA");
    assert_eq!(value["context"]["mapped_asset_id"], fx.shot_asset_id.to_string());
    assert_eq!(value["context"]["actual_clip_asset_id"], fx.asset_id.to_string());

    // Self-consistent but wrong timing geometry for c2 (shifted +12 source frames,
    // words shifted with it): must be bound to revision.clips[1] exactly.
    let mut wrong_geometry = default_registration(&fx);
    let clip2 = &mut wrong_geometry.timing.clips[1];
    clip2.source_in_frame += 12;
    clip2.source_out_frame += 12;
    clip2.sentences[0].words[0].source_start_frame += 12;
    clip2.sentences[0].words[0].source_end_frame += 12;
    let value = assert_registration_rejected_without_writes(
        &fx,
        wrong_geometry,
        SpeechApplicationErrorCode::InvalidTiming,
        "source_in_mismatch",
    )
    .await;
    assert_eq!(value["context"]["provided"], 84);
    assert_eq!(value["context"]["expected"], 72);

    // Wrong timing rate.
    let mut wrong_rate = default_registration(&fx);
    wrong_rate.timing.rate = Some(Rate { num: 30000, den: 1001 });
    assert_registration_rejected_without_writes(
        &fx,
        wrong_rate,
        SpeechApplicationErrorCode::InvalidTiming,
        "timing_rate_mismatch",
    )
    .await;

    // Wrong clip id (unknown alias) and duplicate/order mismatches.
    let mut wrong_id = default_registration(&fx);
    wrong_id.snapshot.clips[0].id = "c9".into();
    wrong_id.timing.clips[0].id = "c9".into();
    assert_registration_rejected_without_writes(
        &fx,
        wrong_id,
        SpeechApplicationErrorCode::InvalidTiming,
        "clip_id_not_in_revision",
    )
    .await;

    let mut swapped_order = default_registration(&fx);
    let old_c1 = swapped_order.timing.clips[0].clone();
    let old_c2 = swapped_order.timing.clips[1].clone();
    let mut new_c2 = old_c2.clone();
    new_c2.timeline_start_frame = 0;
    new_c2.timeline_end_frame = 48;
    new_c2.sentences[0].words[0].timeline_start_frame = 0;
    new_c2.sentences[0].words[0].timeline_end_frame = 20;
    let mut new_c1 = old_c1.clone();
    new_c1.timeline_start_frame = 48;
    new_c1.timeline_end_frame = 108;
    new_c1.sentences[0].words[0].timeline_start_frame = 53;
    new_c1.sentences[0].words[0].timeline_end_frame = 58;
    swapped_order.timing.clips = vec![new_c2, new_c1];
    swapped_order.snapshot.clips.swap(0, 1);
    assert_registration_rejected_without_writes(
        &fx,
        swapped_order,
        SpeechApplicationErrorCode::InvalidTiming,
        "clip_order_or_id_mismatch",
    )
    .await;

    // Total frames mismatch on the actual revision.
    fx.workspace
        .update(|project| {
            project.revisions[0].frames = 109;
            Ok(())
        })
        .await
        .expect("mutate revision frames");
    assert_registration_rejected_without_writes(
        &fx,
        default_registration(&fx),
        SpeechApplicationErrorCode::InvalidTiming,
        "revision_total_mismatch",
    )
    .await;
    fx.workspace
        .update(|project| {
            project.revisions[0].frames = 108;
            Ok(())
        })
        .await
        .expect("restore revision frames");

    // Join boundary and recoverable range binding.
    let mut wrong_join_boundary = default_registration(&fx);
    wrong_join_boundary.timing.joins[0].left_source_frame = 59;
    assert_registration_rejected_without_writes(
        &fx,
        wrong_join_boundary,
        SpeechApplicationErrorCode::InvalidTiming,
        "join_left_source_boundary_mismatch",
    )
    .await;

    let mut wrong_join_timeline = default_registration(&fx);
    wrong_join_timeline.timing.joins[0].timeline_frame = 50;
    assert_registration_rejected_without_writes(
        &fx,
        wrong_join_timeline,
        SpeechApplicationErrorCode::InvalidTiming,
        "join_not_at_clip_boundary",
    )
    .await;

    let mut wrong_join_range = default_registration(&fx);
    wrong_join_range.timing.joins[0].recoverable_source_start_frame = 0;
    wrong_join_range.timing.joins[0].recoverable_source_end_frame = 10;
    assert_registration_rejected_without_writes(
        &fx,
        wrong_join_range,
        SpeechApplicationErrorCode::InvalidTiming,
        "recoverable_range_does_not_cover_gap",
    )
    .await;

    let mut wrong_join_source = default_registration(&fx);
    wrong_join_source.snapshot.joins[0].left_source = "assetB".into();
    wrong_join_source
        .asset_map
        .insert("assetB".into(), fx.asset_id);
    assert_registration_rejected_without_writes(
        &fx,
        wrong_join_source,
        SpeechApplicationErrorCode::InvalidTiming,
        "join_left_source_id_mismatch",
    )
    .await;

    // Shot mapping to non-existent asset is rejected; mapping to another real
    // project asset is explicitly allowed for shots.
    let mut bad_shot = default_registration(&fx);
    bad_shot
        .asset_map
        .insert("assetShot".into(), Uuid::new_v4());
    assert_registration_rejected_without_writes(
        &fx,
        bad_shot,
        SpeechApplicationErrorCode::AssetMappingInvalid,
        "asset_not_found",
    )
    .await;
    let mut shot_cross_asset = default_registration(&fx);
    shot_cross_asset.snapshot.snapshot_id = "idxShotCross".into();
    shot_cross_asset.timing.snapshot_id = "idxShotCross".into();
    shot_cross_asset.asset_map.insert("assetShot".into(), fx.asset_id);
    let outcome = register_speech_index(
        &fx.workspace,
        &baseline_project,
        shot_cross_asset,
    )
    .expect("shot may map to another existing project asset");
    assert_eq!(outcome.snapshot_id, "idxShotCross");
    assert!(!outcome.replayed);

    // timing.rate may be omitted and then binds against project/revision rate;
    // an unreduced but rationally equal rate is also accepted.
    let mut no_rate = default_registration(&fx);
    no_rate.snapshot.snapshot_id = "idxNoRate".into();
    no_rate.timing.snapshot_id = "idxNoRate".into();
    no_rate.timing.rate = None;
    register_speech_index(&fx.workspace, &baseline_project, no_rate)
        .expect("missing timing.rate accepted with project rate binding");
    let mut unreduced_rate = default_registration(&fx);
    unreduced_rate.snapshot.snapshot_id = "idxUnreducedRate".into();
    unreduced_rate.timing.snapshot_id = "idxUnreducedRate".into();
    unreduced_rate.timing.rate = Some(Rate { num: 50, den: 2 });
    register_speech_index(&fx.workspace, &baseline_project, unreduced_rate)
        .expect("unreduced rationally equal rate accepted");
}

#[tokio::test]
async fn fresh_submit_rechecks_binding_in_commit_build_closure_with_zero_writes() {
    // 1. Tampered index asset map (recomputed digest + checksum): load succeeds
    // self-consistently, but fresh submit build-closure binding rejects it.
    let fx = open_fixture("提交绑定资产").await;
    let project = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &project, default_registration(&fx)).expect("register");
    let mut index = read_index_record_file(&fx.workspace, "idxR");
    index.asset_map.insert("assetA".into(), fx.shot_asset_id);
    index.asset_map_digest = sha256_hex(&serde_json::to_vec(&index.asset_map).unwrap());
    recompute_index_checksum(&mut index);
    write_index_record_file(&fx.workspace, "idxR", &index);
    let baseline_bytes = project_bytes(&fx.workspace).await;
    let request = valid_request(&fx, "req-wrong-index-map");
    let error = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect_err("wrong mapped clip asset must be rejected in build closure");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::AssetMappingInvalid);
    assert_eq!(value["context"]["reason"], "source_asset_mismatch");
    assert_no_workspace_path_in_error(&error, &fx.workspace);
    assert_eq!(version_count(&fx.workspace).await, 1);
    assert_eq!(project_bytes(&fx.workspace).await, baseline_bytes);
    assert!(seam_record_files(&fx.workspace).is_empty());

    // 2. Tampered index timing geometry (self-consistent + recomputed checksum):
    // fresh submit build closure rejects with invalid_timing, zero writes.
    let fx = open_fixture("提交绑定时序").await;
    let project = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &project, default_registration(&fx)).expect("register");
    let mut index = read_index_record_file(&fx.workspace, "idxR");
    index.timing.clips[1].source_in_frame += 12;
    index.timing.clips[1].source_out_frame += 12;
    index.timing.clips[1].sentences[0].words[0].source_start_frame += 12;
    index.timing.clips[1].sentences[0].words[0].source_end_frame += 12;
    index.timing.joins[0].right_source_frame += 12;
    index.timing.joins[0].recoverable_source_end_frame += 12;
    recompute_index_checksum(&mut index);
    write_index_record_file(&fx.workspace, "idxR", &index);
    let baseline_bytes = project_bytes(&fx.workspace).await;
    let request = request_json(
        &fx,
        "idxR",
        "v1",
        "req-wrong-index-timing",
        json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath"}]),
    );
    let error = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect_err("wrong timing binding must be rejected in build closure");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::InvalidTiming);
    assert_eq!(value["context"]["reason"], "source_in_mismatch");
    assert_eq!(version_count(&fx.workspace).await, 1);
    assert_eq!(project_bytes(&fx.workspace).await, baseline_bytes);
    assert!(seam_record_files(&fx.workspace).is_empty());

    // 3. Project revision geometry changed after registration: fresh submit
    // rejects inside build closure; no version/journal/seam change.
    let fx = open_fixture("提交绑定项目变更").await;
    let project = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &project, default_registration(&fx)).expect("register");
    fx.workspace
        .update(|project| {
            project.revisions[0].clips[1].in_frame += 12;
            project.revisions[0].clips[1].out_frame += 12;
            Ok(())
        })
        .await
        .expect("mutate revision geometry");
    let baseline_bytes = project_bytes(&fx.workspace).await;
    let request = request_json(
        &fx,
        "idxR",
        "v1",
        "req-revision-mutated",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let error = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect_err("mutated revision geometry must reject fresh submit");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::InvalidTiming);
    assert_eq!(value["context"]["reason"], "source_in_mismatch");
    assert_eq!(version_count(&fx.workspace).await, 1);
    assert_eq!(project_bytes(&fx.workspace).await, baseline_bytes);
    assert!(seam_record_files(&fx.workspace).is_empty());
}

#[tokio::test]
async fn replay_repairs_missing_seam_after_mapped_asset_removed_but_fresh_submit_fails() {
    let fx = open_fixture("重放删除素材").await;
    let project = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &project, default_registration(&fx)).expect("register");
    let request = valid_request(&fx, "req-replay-asset");
    let first = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect("initial submit");
    let seam_path = speech_revision_record_path(&fx.workspace, first.revision_id);
    fs::remove_file(&seam_path).expect("delete seam for replay repair");

    // Remove a mapped asset from the project after commit.
    fx.workspace
        .update(|project| {
            project.assets.retain(|asset| asset.id != fx.shot_asset_id);
            Ok(())
        })
        .await
        .expect("remove mapped shot asset");
    let baseline_after_removal = project_bytes(&fx.workspace).await;

    // Same request_id replay skips build closure/binding and repairs the seam.
    let replay = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect("replay must not be blocked by removed mapped asset");
    assert!(replay.replayed);
    assert!(replay.seams_repaired);
    assert_eq!(replay.revision_id, first.revision_id);
    assert_eq!(replay.version_count, 2);
    assert_eq!(version_count(&fx.workspace).await, 2);
    assert_eq!(project_bytes(&fx.workspace).await, baseline_after_removal);
    let record = load_revision_speech_records(&fx.workspace, first.revision_id)
        .expect("load record after asset removal")
        .expect("record exists");
    assert_eq!(record.request_id, "req-replay-asset");
    assert_eq!(record.revision_id, first.revision_id);

    // A fresh submitted request still validates mapping assets in build closure.
    let fresh_fx = open_fixture("删除素材后全新提交").await;
    let fresh_project = fresh_fx.workspace.snapshot().await;
    register_speech_index(
        &fresh_fx.workspace,
        &fresh_project,
        default_registration(&fresh_fx),
    )
    .expect("register fresh");
    fresh_fx
        .workspace
        .update(|project| {
            project.assets.retain(|asset| asset.id != fresh_fx.shot_asset_id);
            Ok(())
        })
        .await
        .expect("remove mapped shot asset before fresh submit");
    let fresh_baseline = project_bytes(&fresh_fx.workspace).await;
    let fresh = request_json(
        &fresh_fx,
        "idxR",
        "v1",
        "req-fresh-after-removal",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let error = submit_speech_edit_value(&fresh_fx.workspace, &fresh)
        .await
        .expect_err("fresh submit with missing mapped asset must fail");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::AssetMappingInvalid);
    assert_eq!(value["context"]["reason"], "asset_not_found");
    assert_eq!(version_count(&fresh_fx.workspace).await, 1);
    assert_eq!(project_bytes(&fresh_fx.workspace).await, fresh_baseline);
    assert!(seam_record_files(&fresh_fx.workspace).is_empty());
}

#[tokio::test]
async fn sidecar_symlink_does_not_create_outside_and_readonly_directories_are_respected() {
    let fx = open_fixture("侧车目录策略").await;
    let project = fx.workspace.snapshot().await;
    let baseline = project_bytes(&fx.workspace).await;
    let outside = fx._temp.path().join("outside-sidecar-target");
    fs::create_dir_all(&outside).expect("outside dir");

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let link = fx.workspace.dir.join(SPEECH_SIDECAR_ROOT);
        symlink(&outside, &link).expect("create speech symlink");
        let error = register_speech_index(&fx.workspace, &project, default_registration(&fx))
            .expect_err("symlink sidecar root must be rejected");
        let value = assert_error_code(&error, SpeechApplicationErrorCode::Storage);
        assert_eq!(value["context"]["reason"], "symlink_not_allowed");
        assert_eq!(value["context"]["retryable"], false);
        assert_no_workspace_path_in_error(&error, &fx.workspace);
        assert_eq!(
            fs::read_dir(&outside).expect("outside entries").count(),
            0,
            "must not create indexes/revisions through symlink"
        );
        assert_eq!(project_bytes(&fx.workspace).await, baseline);
        fs::remove_file(&link).expect("remove symlink");

        // Existing 0755 directory is accepted but not chmod'ed; existing 0500
        // directory for writes is respected (not chmod'ed) and fails structured.
        let fx0755 = open_fixture("0755目录").await;
        let project0755 = fx0755.workspace.snapshot().await;
        let speech0755 = fx0755.workspace.dir.join(SPEECH_SIDECAR_ROOT);
        let indexes0755 = fx0755.workspace.dir.join(SPEECH_INDEX_DIR);
        fs::create_dir_all(&indexes0755).expect("create dirs");
        fs::set_permissions(&indexes0755, fs::Permissions::from_mode(0o755))
            .expect("set 0755");
        register_speech_index(&fx0755.workspace, &project0755, default_registration(&fx0755))
            .expect("0755 sidecar index dir is safe and writable");
        let mode = fs::metadata(&indexes0755).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "existing directory must not be silently chmod'ed");
        let mode_root = fs::metadata(&speech0755).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_root, 0o755, "existing speech root mode must not be changed");

        let fxro = open_fixture("只读目录").await;
        let projectro = fxro.workspace.snapshot().await;
        // Pre-create speech 0700 and an existing read-only revisions dir 0500.
        let speechro = fxro.workspace.dir.join(SPEECH_SIDECAR_ROOT);
        let revisionsro = fxro.workspace.dir.join(SPEECH_REVISION_RECORD_DIR);
        fs::create_dir_all(&revisionsro).expect("create revisions dir");
        fs::set_permissions(&speechro, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&revisionsro, fs::Permissions::from_mode(0o500)).unwrap();
        register_speech_index(&fxro.workspace, &projectro, default_registration(&fxro))
            .expect("register writes only under indexes");
        let baseline_ro = project_bytes(&fxro.workspace).await;
        let request = valid_request(&fxro, "req-readonly-dir");
        let error = submit_speech_edit_value(&fxro.workspace, &request)
            .await
            .expect_err("read-only existing revisions dir must fail without chmod");
        let value = assert_error_code(&error, SpeechApplicationErrorCode::Storage);
        assert_eq!(value["context"]["reason"], "directory_read_only");
        assert_eq!(value["context"]["committed"], true);
        assert_eq!(value["context"]["retryable"], false);
        assert_no_workspace_path_in_error(&error, &fxro.workspace);
        let mode_ro = fs::metadata(&revisionsro).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_ro, 0o500, "read-only mode must not be changed to 0700");
        assert_eq!(version_count(&fxro.workspace).await, 2);
        assert!(seam_record_files(&fxro.workspace).is_empty());
        assert_ne!(project_bytes(&fxro.workspace).await, baseline_ro);
        // Restore permissions and retry same request_id: replay repairs seam.
        fs::set_permissions(&revisionsro, fs::Permissions::from_mode(0o700)).unwrap();
        let repaired = submit_speech_edit_value(&fxro.workspace, &request)
            .await
            .expect("retry after restoring permissions");
        assert!(repaired.replayed);
        assert!(repaired.seams_repaired);
        assert_eq!(repaired.version_count, 2);
        assert_eq!(repaired.revision_id, fxro.workspace.snapshot().await.current.unwrap());
        assert_eq!(seam_record_files(&fxro.workspace).len(), 1);
        let mode_after = fs::metadata(&revisionsro).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_after, 0o700);
    }
    #[cfg(not(unix))]
    {
        let _ = (outside, baseline);
    }
}

#[tokio::test]
async fn strict_sidecar_parsing_rejects_unknown_fields_duplicate_keys_and_recomputed_tampering() {
    let fx = open_fixture("侧车严格校验").await;
    let project = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &project, default_registration(&fx)).expect("register");
    let request = valid_request(&fx, "req-strict");
    let outcome = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect("submit");
    let index_path = speech_index_path(&fx.workspace, "idxR");
    let revision_path = speech_revision_record_path(&fx.workspace, outcome.revision_id);
    let index_bytes = fs::read(&index_path).expect("index bytes");
    let revision_bytes = fs::read(&revision_path).expect("revision bytes");
    let original_index: SpeechIndexRecord =
        serde_json::from_slice(&index_bytes).expect("parse original index");

    // Nested unknown fields in timing.clips.
    let mut index_value: Value = serde_json::from_slice(&index_bytes).unwrap();
    index_value["timing"]["clips"][0]["unexpected_extra"] = json!(1);
    fs::write(&index_path, serde_json::to_vec_pretty(&index_value).unwrap()).unwrap();
    let error = load_speech_index(&fx.workspace, "idxR").expect_err("nested unknown field");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(value["context"]["reason"], "invalid_structure");
    assert_no_workspace_path_in_error(&error, &fx.workspace);

    // Strict Rate object rejects unknown keys (time::Rate itself ignores them).
    let mut index_value: Value = serde_json::from_slice(&index_bytes).unwrap();
    index_value["timing"]["rate"]["extra"] = json!(1);
    fs::write(&index_path, serde_json::to_vec_pretty(&index_value).unwrap()).unwrap();
    let error = load_speech_index(&fx.workspace, "idxR").expect_err("rate unknown field");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(value["context"]["reason"], "unknown_rate_field");
    assert_eq!(value["context"]["field"], "extra");

    // Duplicate top-level and nested JSON keys are rejected recursively.
    fs::write(&index_path, &index_bytes).unwrap();
    let compact = serde_json::to_string(&original_index).expect("compact index JSON");
    let duplicate_top = compact.replacen(
        r#"{"schema_version":1,"#,
        r#"{"schema_version":1,"schema_version":1,"#,
        1,
    );
    assert_ne!(duplicate_top, compact);
    fs::write(&index_path, duplicate_top).unwrap();
    let error = load_speech_index(&fx.workspace, "idxR").expect_err("duplicate top key");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(value["context"]["reason"], "duplicate_json_key");
    let duplicate_nested = compact.replacen(
        r#""rate":{"num":25,"den":1}"#,
        r#""rate":{"num":25,"num":25,"den":1}"#,
        1,
    );
    assert_ne!(duplicate_nested, compact);
    fs::write(&index_path, duplicate_nested).unwrap();
    let error = load_speech_index(&fx.workspace, "idxR").expect_err("duplicate nested key");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(value["context"]["reason"], "duplicate_json_key");
    fs::write(&index_path, &index_bytes).unwrap();

    // Nested unknown fields in revision plan/seam/operations are rejected.
    for mutate in [
        |v: &mut Value| v["plan"]["unexpected_extra"] = json!(1),
        |v: &mut Value| v["plan"]["join_records"][0]["unexpected_extra"] = json!(1),
        |v: &mut Value| v["operations"]["restores"][0]["unexpected_extra"] = json!(1),
        |v: &mut Value| v["seam_records"][0]["unexpected_extra"] = json!(1),
    ] {
        let mut revision_value: Value = serde_json::from_slice(&revision_bytes).unwrap();
        mutate(&mut revision_value);
        fs::write(&revision_path, serde_json::to_vec_pretty(&revision_value).unwrap()).unwrap();
        let error = load_revision_speech_records(&fx.workspace, outcome.revision_id)
            .expect_err("nested unknown field in revision record");
        let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
        assert_eq!(value["context"]["reason"], "invalid_structure");
    }
    fs::write(&revision_path, &revision_bytes).unwrap();

    // Recomputed checksum tampering with plan / operations / seam is rejected
    // by internal consistency/recompilation.
    let original_record = read_revision_record_file(&fx.workspace, outcome.revision_id);

    let mut tampered_plan = original_record.clone();
    tampered_plan.plan.result_total_frames += 1;
    recompute_revision_checksum(&mut tampered_plan);
    write_revision_record_file(&fx.workspace, outcome.revision_id, &tampered_plan);
    let error = load_revision_speech_records(&fx.workspace, outcome.revision_id)
        .expect_err("tampered plan with recomputed checksum");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert!(
        value["context"]["reason"] == "plan_mismatch_with_request_and_index"
            || value["context"]["reason"] == "record_plan_mismatch",
        "unexpected reason: {value}"
    );

    let mut tampered_operations = original_record.clone();
    tampered_operations.operations.restores[0].timeline_frame += 1;
    recompute_revision_checksum(&mut tampered_operations);
    write_revision_record_file(&fx.workspace, outcome.revision_id, &tampered_operations);
    let error = load_revision_speech_records(&fx.workspace, outcome.revision_id)
        .expect_err("tampered operations with recomputed checksum");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(value["context"]["reason"], "operations_mismatch_with_plan");

    let mut tampered_seam = original_record.clone();
    tampered_seam.seam_records[0].removed_source_range.end_frame += 1;
    recompute_revision_checksum(&mut tampered_seam);
    write_revision_record_file(&fx.workspace, outcome.revision_id, &tampered_seam);
    let error = load_revision_speech_records(&fx.workspace, outcome.revision_id)
        .expect_err("tampered seam with recomputed checksum");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert!(
        value["context"]["reason"] == "record_plan_mismatch"
            || value["context"]["reason"] == "seam_records_mismatch_with_compiled_plan",
        "unexpected reason: {value}"
    );

    // Recomputed-checksum tampering with parent/revision-number bindings is
    // rejected against the index/actual project revision identity.
    let mut tampered_parent = original_record.clone();
    tampered_parent.parent_revision_id = Uuid::new_v4();
    recompute_revision_checksum(&mut tampered_parent);
    write_revision_record_file(&fx.workspace, outcome.revision_id, &tampered_parent);
    let error = load_revision_speech_records(&fx.workspace, outcome.revision_id)
        .expect_err("tampered parent binding");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(value["context"]["reason"], "index_binding_mismatch");

    let mut tampered_number = original_record.clone();
    tampered_number.revision_number += 1;
    recompute_revision_checksum(&mut tampered_number);
    write_revision_record_file(&fx.workspace, outcome.revision_id, &tampered_number);
    let error = load_revision_speech_records(&fx.workspace, outcome.revision_id)
        .expect_err("tampered revision number");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(value["context"]["reason"], "revision_identity_mismatch");

    // Index timing tampered with recomputed checksum: revision load cross-check
    // recompiles and rejects; fresh submit build closure also rejects.
    let mut tampered_index = original_index.clone();
    tampered_index.timing.clips[1].source_in_frame += 12;
    tampered_index.timing.clips[1].source_out_frame += 12;
    tampered_index.timing.clips[1].sentences[0].words[0].source_start_frame += 12;
    tampered_index.timing.clips[1].sentences[0].words[0].source_end_frame += 12;
    recompute_index_checksum(&mut tampered_index);
    write_index_record_file(&fx.workspace, "idxR", &tampered_index);
    write_revision_record_file(&fx.workspace, outcome.revision_id, &original_record);
    let error = load_revision_speech_records(&fx.workspace, outcome.revision_id)
        .expect_err("revision record must reject index mismatch");
    let _ = assert_error_code(&error, SpeechApplicationErrorCode::CorruptRecord);
    // Restore original index/revision for subsequent tests on this fixture.
    fs::write(&index_path, &index_bytes).unwrap();
    fs::write(&revision_path, &revision_bytes).unwrap();
}

#[tokio::test]
async fn workspace_project_identity_utf8_byte_limits_alias_staleness_and_error_paths() {
    let fx = open_fixture("身份与字节限制").await;
    let project = fx.workspace.snapshot().await;
    let other = fx.store.create("另一个项目".into()).await.expect("second project");
    let other_workspace = fx.store.get(other.id).await.expect("second workspace");
    let baseline = project_bytes(&fx.workspace).await;

    let error = register_speech_index(&fx.workspace, &other, default_registration(&fx))
        .expect_err("workspace/project identity mismatch");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::ProjectMismatch);
    assert_eq!(value["context"]["reason"], "workspace_project_mismatch");
    assert_no_workspace_path_in_error(&error, &fx.workspace);
    assert_eq!(project_bytes(&fx.workspace).await, baseline);
    assert!(!speech_index_path(&fx.workspace, "idxR").exists());

    let error = register_speech_index(
        &other_workspace,
        &project,
        default_registration(&fx),
    )
    .expect_err("snapshot project does not match other workspace project");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::ProjectMismatch);
    assert_eq!(value["context"]["reason"], "workspace_project_mismatch");
    assert!(!speech_index_path(&other_workspace, "idxR").exists());

    // Identifier limit is UTF-8 bytes (256), tested with multibyte CJK IDs.
    assert_eq!(MAX_SPEECH_IDENTIFIER_LEN, 256);
    let allowed = "字".repeat(85); // 255 bytes
    assert_eq!(allowed.len(), 255);
    let mut allowed_reg = default_registration(&fx);
    allowed_reg.snapshot.snapshot_id = allowed.clone();
    allowed_reg.timing.snapshot_id = allowed.clone();
    let outcome = register_speech_index(&fx.workspace, &project, allowed_reg)
        .expect("255-byte UTF-8 snapshot id accepted");
    assert_eq!(outcome.snapshot_id, allowed);
    assert!(load_speech_index(&fx.workspace, &allowed).unwrap().is_some());

    let too_long = "字".repeat(86); // 258 bytes
    assert_eq!(too_long.len(), 258);
    let mut too_long_reg = default_registration(&fx);
    too_long_reg.snapshot.snapshot_id = too_long.clone();
    too_long_reg.timing.snapshot_id = too_long.clone();
    let error = register_speech_index(&fx.workspace, &project, too_long_reg)
        .expect_err("258-byte snapshot id rejected");
    let value = assert_error_code(&error, SpeechApplicationErrorCode::InvalidSnapshot);
    assert_eq!(value["context"]["reason"], "too_long");

    for (bad, reason) in [
        ("", "empty_id"),
        (" padded", "padded_id"),
        ("bad\u{0007}id", "control_character"),
    ] {
        let error = load_speech_index(&fx.workspace, bad)
            .expect_err("invalid load_speech_index snapshot_id");
        let value = assert_error_code(&error, SpeechApplicationErrorCode::InvalidRequest);
        assert_eq!(error.path, "snapshot_id");
        assert_eq!(value["context"]["reason"], reason);
    }
    let error = load_speech_index(&fx.workspace, &too_long)
        .expect_err("overlong load_speech_index snapshot_id");
    assert_error_code(&error, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(error.path, "snapshot_id");

    // Staleness uses exact string comparison between timing.current_revision_id
    // and timing.revision_id: same revision under alias vs UUID is stale.
    let mut alias_timing = default_registration(&fx);
    alias_timing.snapshot.snapshot_id = "idxAliasStale".into();
    alias_timing.timing.snapshot_id = "idxAliasStale".into();
    alias_timing.timing.current_revision_id = Some(fx.base_revision_id.to_string());
    let outcome = register_speech_index(&fx.workspace, &project, alias_timing)
        .expect("exact-string stale registration allowed");
    assert!(outcome.stale);

    let error = submit_speech_edit_value(
        &fx.workspace,
        &request_json(
            &fx,
            "idxAliasStale",
            "v1",
            "req-alias-stale",
            json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
        ),
    )
    .await
    .expect_err("exact-string timing alias mismatch is stale at compile");
    assert_error_code(&error, SpeechApplicationErrorCode::StaleSnapshot);

    // No mutation of the base project by rejected paths so far (only sidecar).
    assert_eq!(project_bytes(&fx.workspace).await, baseline);
    assert_eq!(version_count(&fx.workspace).await, 1);
    assert!(seam_record_files(&fx.workspace).is_empty());
}
