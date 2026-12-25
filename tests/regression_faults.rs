//! T26-A：回归检查与故障注入（成功路径 + 故意损坏的临时输入）。
//!
//! 只依赖现有稳定契约与纯 Rust/本机临时目录：
//! - 不调用 FFmpeg/FFprobe、FCP、Premiere、剪映、网络或 OCR；
//! - 不读取真实素材或用户目录；
//! - 每个用例使用独立 tempdir，并在损坏前先证明正确输入通过、损坏后
//!   确实得到结构化错误/拒绝/状态变化，恢复正确输入后仍可通过。

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use cutline::{
    audio::Mix,
    export::{
        SnapshotDeliveryStatus, SnapshotMaterialKind, SnapshotSourceStatus,
        build_export_snapshot, build_export_snapshot_for_revision,
    },
    preview_tasks::{PreviewTaskCoordinator, PreviewTaskOutcome, PreviewTaskState, TaskClock},
    project::{
        Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, PreviewError,
        PreviewState, PreviewStatus, Project, Revision, Status, Turn,
    },
    render,
    session::{COMMIT_JOURNAL_DIR, COMMIT_LEDGER_FILE, CommitRequest, commit_revision},
    speech::{
        SPEECH_EDIT_SCHEMA_V1, SpeechCompileInput, SpeechCompileLedger, SpeechEditError,
        SpeechEditErrorCode, SpeechFrameRange, SpeechSnapshot, SpeechTimingSnapshot,
        compile_speech_request_value,
    },
    store::{Store, Workspace},
    time::Rate,
    visual_index::{
        FrameInterval, OcrKind, OcrObservation, OcrRegion, OcrSource, VisualIndexSnapshot,
        VisualShot, search_visual_index,
    },
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Fixture {
    _temp: tempfile::TempDir,
    data_dir: PathBuf,
    store: Store,
    workspace: Arc<Workspace>,
    project_id: Uuid,
}

impl Fixture {
    async fn new(name: &str) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_dir = temp.path().join("data");
        let store = Store::open(&data_dir).expect("open store");
        let created = store.create(name.into()).await.expect("create project");
        let project_id = created.id;
        let workspace = store.get(project_id).await.expect("workspace");
        Self { _temp: temp, data_dir, store, workspace, project_id }
    }

    async fn reopen(self) -> Self {
        let Self { _temp, data_dir, store, workspace, project_id } = self;
        drop(workspace);
        drop(store);
        let store = Store::open(&data_dir).expect("reopen store");
        let workspace = store.get(project_id).await.expect("reopen workspace");
        Self { _temp, data_dir, store, workspace, project_id }
    }
}

async fn begin_turn(workspace: &Workspace, text: &str) -> Turn {
    let turn = Turn::new(text.into(), None, None);
    workspace
        .begin(turn.clone(), CancellationToken::new())
        .await
        .expect("begin turn");
    turn
}

fn base_revision(
    number: usize,
    parent: Option<Uuid>,
    turn_id: Uuid,
    frames: i64,
    captions: Vec<Caption>,
) -> Revision {
    Revision {
        id: Uuid::new_v4(),
        number,
        parent,
        actor: "regression".into(),
        turn_id,
        clips: vec![],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames,
        focus_frame: 0,
        mix: Mix::default(),
        overlays: vec![],
        captions,
    }
}

fn stage_files(workspace: &Workspace, files: &[(&str, &[u8])]) -> tempfile::TempDir {
    let revisions_dir = workspace.dir.join("revisions");
    fs::create_dir_all(&revisions_dir).expect("revisions dir");
    let staged = tempfile::Builder::new()
        .prefix(".regression-preview-")
        .tempdir_in(&revisions_dir)
        .expect("staged preview dir");
    for (name, bytes) in files {
        fs::write(staged.path().join(name), bytes).expect("write staged file");
    }
    staged
}

#[tokio::test]
async fn regression_t07_duplicate_commit_and_damaged_ledger_or_journal_rejected() {
    let fixture = Fixture::new("回归-T07重复提交").await;
    let workspace = &fixture.workspace;
    let dir = workspace.dir.clone();

    let first = base_revision(1, None, Uuid::new_v4(), 25, vec![]);
    let first_id = first.id;
    let outcome = commit_revision(
        workspace,
        CommitRequest::new("reg-req-1", None, json!({"edit": ["a", "b"], "value": 1})),
        |project| {
            assert_eq!(project.current, None);
            Ok(first.clone())
        },
    )
    .await
    .expect("valid first commit");
    assert_eq!(outcome.revision_id, first_id);
    assert_eq!(outcome.revision_number, 1);
    assert!(!outcome.replayed);
    assert_eq!(workspace.snapshot().await.revisions.len(), 1);

    // Same request_id + semantically equal content (reordered keys) replays without planning.
    let planner_called = Arc::new(AtomicBool::new(false));
    let flag = planner_called.clone();
    let replay = commit_revision(
        workspace,
        CommitRequest::new("reg-req-1", None, json!({"value": 1, "edit": ["a", "b"]})),
        move |_| {
            flag.store(true, Ordering::SeqCst);
            Ok(base_revision(2, Some(first_id), Uuid::new_v4(), 25, vec![]))
        },
    )
    .await
    .expect("identical retry replays");
    assert!(replay.replayed);
    assert_eq!(replay.revision_id, first_id);
    assert_eq!(replay.revision_number, 1);
    assert!(!planner_called.load(Ordering::SeqCst), "replay must not run planner");
    assert_eq!(workspace.snapshot().await.revisions.len(), 1);

    // Same request_id + different content is rejected and creates nothing.
    let conflict = commit_revision(
        workspace,
        CommitRequest::new("reg-req-1", None, json!({"edit": ["a", "c"], "value": 1})),
        |_| panic!("conflicting content must not reach planner"),
    )
    .await
    .expect_err("same request_id with different content must fail");
    assert_eq!(conflict.code(), "request_conflict", "dir={}", dir.display());
    assert_eq!(workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(workspace.snapshot().await.current, Some(first_id));

    let ledger_path = dir.join(COMMIT_LEDGER_FILE);
    let valid_ledger = fs::read(&ledger_path)
        .unwrap_or_else(|error| panic!("read healthy ledger {}: {error}", ledger_path.display()));
    let healthy = commit_revision(
        workspace,
        CommitRequest::new("reg-req-1", None, json!({"edit": ["a", "b"], "value": 1})),
        |_| panic!("healthy ledger must replay"),
    )
    .await
    .expect("healthy replay before corruption");
    assert!(healthy.replayed);

    // Fault injection: truncate the commit index. It must be rejected, not silently reset.
    fs::write(&ledger_path, br#"{"schema_version":1,"requests":"#)
        .expect("write truncated ledger");
    let damaged_planner = Arc::new(AtomicBool::new(false));
    let flag = damaged_planner.clone();
    let error = commit_revision(
        workspace,
        CommitRequest::new("reg-after-damage", Some(first_id), json!({"edit": "new"})),
        move |_| {
            flag.store(true, Ordering::SeqCst);
            Ok(base_revision(2, Some(first_id), Uuid::new_v4(), 25, vec![]))
        },
    )
    .await
    .expect_err("truncated ledger must be rejected");
    assert_eq!(
        error.code(),
        "corrupt_ledger",
        "unexpected error {error:?} at {}",
        ledger_path.display()
    );
    assert!(
        !damaged_planner.load(Ordering::SeqCst),
        "planner must not run for damaged ledger {}",
        ledger_path.display()
    );
    assert_eq!(workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(workspace.snapshot().await.current, Some(first_id));

    // Restoring the correct ledger restores successful replay.
    fs::write(&ledger_path, &valid_ledger).expect("restore healthy ledger");
    let restored = commit_revision(
        workspace,
        CommitRequest::new("reg-req-1", None, json!({"edit": ["a", "b"], "value": 1})),
        |_| panic!("restored healthy ledger must replay"),
    )
    .await
    .expect("replay after restoring correct ledger");
    assert!(restored.replayed);
    assert_eq!(restored.revision_id, first_id);

    // Fault injection: truncate the per-request journal. Correct ledger alone is not enough.
    let journal_dir = dir.join(COMMIT_JOURNAL_DIR);
    let journal_path = fs::read_dir(&journal_dir)
        .unwrap_or_else(|error| panic!("read journal dir {}: {error}", journal_dir.display()))
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .next()
        .unwrap_or_else(|| panic!("missing journal record in {}", journal_dir.display()));
    let valid_journal = fs::read(&journal_path)
        .unwrap_or_else(|error| panic!("read healthy journal {}: {error}", journal_path.display()));
    fs::write(&journal_path, br#"{"schema_version":1,"request_id":"reg-req-1""#)
        .expect("write truncated journal");
    let error = commit_revision(
        workspace,
        CommitRequest::new("reg-req-1", None, json!({"edit": ["a", "b"], "value": 1})),
        |_| panic!("damaged journal must be rejected before planner"),
    )
    .await
    .expect_err("truncated journal must be rejected");
    assert_eq!(
        error.code(),
        "corrupt_ledger",
        "unexpected error {error:?} at {}",
        journal_path.display()
    );

    fs::write(&journal_path, &valid_journal).expect("restore healthy journal");
    let final_replay = commit_revision(
        workspace,
        CommitRequest::new("reg-req-1", None, json!({"edit": ["a", "b"], "value": 1})),
        |_| panic!("restored journal must replay"),
    )
    .await
    .expect("replay after restoring correct journal");
    assert!(final_replay.replayed);
    assert_eq!(final_replay.revision_id, first_id);
    assert_eq!(workspace.snapshot().await.revisions.len(), 1);
}

#[tokio::test]
async fn regression_t08_no_preview_version_and_missing_preview_file_fault() {
    let mut fixture = Fixture::new("回归-T08无预览").await;
    let workspace = fixture.workspace.clone();

    let turn = begin_turn(&workspace, "保存无预览 v1").await;
    let v1 = base_revision(1, None, turn.id, 25, vec![]);
    let v1_id = v1.id;
    workspace
        .save_revision_only(v1)
        .await
        .expect("save v1 without preview");
    workspace.finish(turn.id, Status::Done, None).await;
    assert_eq!(
        workspace.preview_status(v1_id).await.expect("v1 status"),
        PreviewStatus::saved()
    );
    assert!(!workspace.revision_dir(v1_id).join("preview.mp4").exists());
    assert!(!workspace.revision_dir(v1_id).exists());

    // Fault: stale parent save is rejected with zero mutation.
    let stale_turn = begin_turn(&workspace, "过期 v2").await;
    let stale_v2 = base_revision(2, None, stale_turn.id, 25, vec![]);
    let stale_v2_id = stale_v2.id;
    let error = workspace
        .save_revision_only(stale_v2)
        .await
        .expect_err("stale parent must fail");
    assert!(
        format!("{error:#}").contains("版本已变化"),
        "unexpected stale error: {error:#}"
    );
    workspace.finish(stale_turn.id, Status::Stopped, None).await;
    let snapshot = workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v1_id));
    assert_eq!(snapshot.revisions.len(), 1);
    assert!(snapshot.revisions.iter().all(|revision| revision.id != stale_v2_id));
    assert_eq!(snapshot.previews.get(&v1_id), Some(&PreviewStatus::saved()));

    // Fault: unknown revision status/update is structured error, no new revision.
    let unknown = Uuid::new_v4();
    let error = workspace
        .preview_status(unknown)
        .await
        .expect_err("unknown revision status must fail");
    assert!(
        format!("{error:#}").contains("找不到该剪辑版本"),
        "unexpected unknown revision error: {error:#}"
    );
    let error = workspace
        .mark_preview_failed(unknown, PreviewError::new("x", "y"))
        .await
        .expect_err("unknown revision update must fail");
    assert!(format!("{error:#}").contains("找不到该剪辑版本"));

    // Version without preview survives process/store reopen.
    fixture = fixture.reopen().await;
    let workspace = fixture.workspace.clone();
    assert_eq!(workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(workspace.snapshot().await.current, Some(v1_id));
    assert_eq!(
        workspace.preview_status(v1_id).await.expect("v1 after reopen"),
        PreviewStatus::saved()
    );

    // Publish a playable v2, then delete only its preview.mp4 to inject a missing output.
    let t2 = begin_turn(&workspace, "带预览 v2").await;
    let v2 = base_revision(2, Some(v1_id), t2.id, 25, vec![]);
    let v2_id = v2.id;
    let staged = stage_files(
        &workspace,
        &[("preview.mp4", b"v2-movie"), ("poster.jpg", b"v2-poster")],
    );
    workspace.publish(v2, staged).await.expect("publish playable v2");
    workspace.finish(t2.id, Status::Done, None).await;
    assert_eq!(
        workspace.preview_status(v2_id).await.expect("v2 playable"),
        PreviewStatus::playable()
    );

    let preview_path = workspace.revision_dir(v2_id).join("preview.mp4");
    let preview_bytes = fs::read(&preview_path).expect("read playable preview");
    fs::remove_file(&preview_path).expect("inject missing preview.mp4");
    let missing = workspace
        .preview_status(v2_id)
        .await
        .expect("status derives failure for missing file");
    assert_eq!(
        missing.state,
        PreviewState::Failed,
        "dir={} status={missing:?}",
        workspace.dir.display()
    );
    assert_eq!(
        missing.error.as_ref().map(|error| error.code.as_str()),
        Some("preview_missing"),
        "status={missing:?}"
    );
    let snapshot = workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v2_id));
    assert_eq!(snapshot.revisions.len(), 2);

    // Cannot mark Playable while the file is missing; stored state stays derivable as Failed.
    let error = workspace
        .set_preview_state(v2_id, PreviewState::Playable)
        .await
        .expect_err("Playable without preview.mp4 must fail");
    assert!(
        format!("{error:#}").contains("预览文件不存在"),
        "unexpected error: {error:#}"
    );
    assert_eq!(
        workspace.preview_status(v2_id).await.expect("still derived failed").state,
        PreviewState::Failed
    );

    // Restoring the correct file restores Playable without rewriting version identity.
    fs::write(&preview_path, &preview_bytes).expect("restore preview.mp4");
    assert_eq!(
        workspace.preview_status(v2_id).await.expect("restored playable"),
        PreviewStatus::playable()
    );
    assert_eq!(workspace.snapshot().await.revisions.len(), 2);
    assert_eq!(workspace.snapshot().await.current, Some(v2_id));
}

fn speech_snapshot_value() -> Value {
    json!({
        "snapshot_id": "idx-reg-1",
        "project_id": "proj-reg",
        "revision_id": "rev-4",
        "clips": [
            {
                "id": "c1",
                "sentences": [
                    {"id": "s1", "words": [{"id": "w1"}, {"id": "w2"}, {"id": "w3"}, {"id": "w4"}]}
                ]
            },
            {
                "id": "c2",
                "sentences": [
                    {"id": "s2", "words": [{"id": "w5"}, {"id": "w6"}, {"id": "w7"}, {"id": "w8"}]}
                ]
            }
        ],
        "joins": [],
        "shots": [{"id": "shot1"}]
    })
}

fn speech_snapshot() -> SpeechSnapshot {
    serde_json::from_value(speech_snapshot_value()).expect("valid regression speech snapshot")
}

fn speech_timing_value() -> Value {
    let word = |id: &str, source_start: i64, track_start: i64| {
        json!({
            "id": id,
            "source_start_frame": source_start,
            "source_end_frame": source_start + 5,
            "timeline_start_frame": track_start,
            "timeline_end_frame": track_start + 5
        })
    };
    json!({
        "snapshot_id": "idx-reg-1",
        "project_id": "proj-reg",
        "revision_id": "rev-4",
        "current_revision_id": "rev-4",
        "rate": {"num": 25, "den": 1},
        "clips": [
            {
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": 20,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": 20,
                "sentences": [{
                    "id": "s1",
                    "words": [
                        word("w1", 0, 0),
                        word("w2", 5, 5),
                        word("w3", 10, 10),
                        word("w4", 15, 15)
                    ]
                }]
            },
            {
                "id": "c2",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": 20,
                "speed": 1.0,
                "timeline_start_frame": 20,
                "timeline_end_frame": 40,
                "sentences": [{
                    "id": "s2",
                    "words": [
                        word("w5", 0, 20),
                        word("w6", 5, 25),
                        word("w7", 10, 30),
                        word("w8", 15, 35)
                    ]
                }]
            }
        ],
        "joins": [],
        "shots": [
            {
                "id": "shot1",
                "asset_id": "assetShot",
                "source_in_frame": 0,
                "source_out_frame": 100,
                "speed": 1.0,
                "track": 1
            }
        ]
    })
}

fn speech_timing() -> SpeechTimingSnapshot {
    serde_json::from_value(speech_timing_value()).expect("valid regression speech timing")
}

fn speech_request(request_id: &str, edits: Value) -> Value {
    json!({
        "schema": SPEECH_EDIT_SCHEMA_V1,
        "project_id": "proj-reg",
        "expected_revision": "rev-4",
        "index_snapshot": "idx-reg-1",
        "request_id": request_id,
        "edits": edits
    })
}

fn assert_speech_rejected(
    request: &Value,
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
    ledger: &mut SpeechCompileLedger,
    code: SpeechEditErrorCode,
    path: &str,
    label: &str,
) -> SpeechEditError {
    let before_request = request.clone();
    let before_snapshot = snapshot.clone();
    let before_timing = timing.clone();
    let before_submissions = ledger.submission_count();
    let error = match compile_speech_request_value(
        request,
        &SpeechCompileInput::new(snapshot, timing),
        ledger,
    ) {
        Err(error) => error,
        Ok(outcome) => panic!(
            "{label}: damaged input must be rejected with {code:?}, got plan {:?}",
            outcome.plan
        ),
    };
    assert_eq!(error.code, code, "{label}: {error:?}");
    assert_eq!(error.path, path, "{label}: {error:?}");
    assert!(!error.message.trim().is_empty(), "{label}: {error:?}");
    assert!(error.context.is_object(), "{label}: {error:?}");
    assert_eq!(request, &before_request, "{label}: request mutated");
    assert_eq!(snapshot, &before_snapshot, "{label}: snapshot mutated");
    assert_eq!(timing, &before_timing, "{label}: timing mutated");
    assert_eq!(
        ledger.submission_count(),
        before_submissions,
        "{label}: failed compile must not write ledger"
    );
    error
}

#[test]
fn regression_t29_speech_compile_success_and_stale_locked_manual_requests_rejected() {
    let snapshot = speech_snapshot();
    let timing = speech_timing();
    let request = speech_request(
        "speech-reg-1",
        json!([{"op": "remove_words", "clip": "c1", "first": "w2", "last_inclusive": "w3"}]),
    );
    let input = SpeechCompileInput::new(&snapshot, &timing);
    let mut ledger = SpeechCompileLedger::new();
    let before_request = request.clone();
    let before_snapshot = snapshot.clone();
    let before_timing = timing.clone();

    let first = compile_speech_request_value(&request, &input, &mut ledger)
        .expect("valid speech request must compile");
    assert!(!first.replayed);
    assert_eq!(first.plan.result_total_frames, 30);
    assert_eq!(first.plan.removed_timeline_ranges, vec![SpeechFrameRange::new(5, 15)]);
    assert_eq!(request, before_request, "compile must not mutate request");
    assert_eq!(snapshot, before_snapshot, "compile must not mutate snapshot");
    assert_eq!(timing, before_timing, "compile must not mutate timing");
    assert_eq!(ledger.submission_count(), 1);

    let replay = compile_speech_request_value(&request, &input, &mut ledger)
        .expect("same request id/content replays");
    assert!(replay.replayed);
    assert_eq!(replay.plan, first.plan);
    assert_eq!(ledger.submission_count(), 1);

    let conflict = compile_speech_request_value(
        &speech_request(
            "speech-reg-1",
            json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
        ),
        &input,
        &mut ledger,
    )
    .expect_err("same request id with different content must conflict");
    assert_eq!(conflict.code, SpeechEditErrorCode::RequestIdConflict);
    assert_eq!(ledger.submission_count(), 1);
    assert_eq!(ledger.plan_for("speech-reg-1"), Some(&first.plan));

    // Fault 1: stale expected_revision in the request itself.
    let mut stale_request = speech_request(
        "speech-reg-stale-rev",
        json!([{"op": "remove_words", "clip": "c1", "first": "w2", "last_inclusive": "w3"}]),
    );
    stale_request["expected_revision"] = json!("rev-3");
    assert_speech_rejected(
        &stale_request,
        &snapshot,
        &timing,
        &mut ledger,
        SpeechEditErrorCode::RevisionMismatch,
        "$.expected_revision",
        "stale expected_revision",
    );

    // Fault 2: old/replaced index snapshot id.
    let mut old_index = speech_request(
        "speech-reg-old-index",
        json!([{"op": "remove_words", "clip": "c1", "first": "w2", "last_inclusive": "w3"}]),
    );
    old_index["index_snapshot"] = json!("idx-old");
    assert_speech_rejected(
        &old_index,
        &snapshot,
        &timing,
        &mut ledger,
        SpeechEditErrorCode::UnknownSnapshot,
        "$.index_snapshot",
        "old index snapshot",
    );

    // Fault 3: project advanced to a newer current revision (stale timing snapshot).
    let stale_timing_request = speech_request(
        "speech-reg-stale-time",
        json!([{"op": "remove_words", "clip": "c1", "first": "w2", "last_inclusive": "w3"}]),
    );
    let mut stale_timing_value = speech_timing_value();
    stale_timing_value["current_revision_id"] = json!("rev-5");
    let stale_timing: SpeechTimingSnapshot =
        serde_json::from_value(stale_timing_value).expect("valid stale timing");
    assert_speech_rejected(
        &stale_timing_request,
        &snapshot,
        &stale_timing,
        &mut ledger,
        SpeechEditErrorCode::StaleSnapshot,
        "timing.current_revision_id",
        "newer current revision",
    );

    // Fault 4: timing snapshot built from an older revision than the index/request.
    let old_timing_request = speech_request(
        "speech-reg-old-time",
        json!([{"op": "remove_words", "clip": "c1", "first": "w2", "last_inclusive": "w3"}]),
    );
    let mut old_timing_value = speech_timing_value();
    old_timing_value["revision_id"] = json!("rev-3");
    let old_timing: SpeechTimingSnapshot =
        serde_json::from_value(old_timing_value).expect("valid old timing");
    assert_speech_rejected(
        &old_timing_request,
        &snapshot,
        &old_timing,
        &mut ledger,
        SpeechEditErrorCode::StaleSnapshot,
        "timing.revision_id",
        "old timing revision",
    );

    // Fault 5: locked/protected word in the snapshot rejects the whole batch.
    let locked_request = speech_request(
        "speech-reg-locked",
        json!([{"op": "remove_words", "clip": "c1", "first": "w2", "last_inclusive": "w3"}]),
    );
    let mut locked_value = speech_snapshot_value();
    locked_value["clips"][0]["sentences"][0]["words"][1]["locked"] = json!(true);
    let locked_snapshot: SpeechSnapshot =
        serde_json::from_value(locked_value).expect("valid locked snapshot");
    assert_speech_rejected(
        &locked_request,
        &locked_snapshot,
        &timing,
        &mut ledger,
        SpeechEditErrorCode::LockedRegion,
        "$.edits[0].first",
        "locked word",
    );

    // Fault 6: overlapping/duplicate intent covering the same selected occurrence.
    let overlapping = speech_request(
        "speech-reg-overlap",
        json!([
            {"op": "remove_words", "clip": "c1", "first": "w2", "last_inclusive": "w3"},
            {"op": "remove_words", "clip": "c1", "first": "w3", "last_inclusive": "w4"}
        ]),
    );
    assert_speech_rejected(
        &overlapping,
        &snapshot,
        &timing,
        &mut ledger,
        SpeechEditErrorCode::OverlappingIntent,
        "$.edits[1]",
        "overlapping intents",
    );

    // Fault 7: manually calculated frame field smuggled into the request JSON.
    let mut manual = speech_request(
        "speech-reg-manual",
        json!([{"op": "remove_words", "clip": "c1", "first": "w2", "last_inclusive": "w3"}]),
    );
    manual["edits"][0]["start_frame"] = json!(5);
    let error = assert_speech_rejected(
        &manual,
        &snapshot,
        &timing,
        &mut ledger,
        SpeechEditErrorCode::UnknownField,
        "$.edits[0].start_frame",
        "manual frame field",
    );
    assert_eq!(error.context["manual_or_low_level"], json!(true));

    // Fault 8: empty edits batch is rejected before ledger write.
    let empty = speech_request("speech-reg-empty", json!([]));
    assert_speech_rejected(
        &empty,
        &snapshot,
        &timing,
        &mut ledger,
        SpeechEditErrorCode::EmptyEdits,
        "$.edits",
        "empty edits",
    );

    // All injected failures left the original ledger entry intact and did not burn new IDs.
    assert_eq!(ledger.submission_count(), 1);
    assert_eq!(ledger.plan_for("speech-reg-1"), Some(&first.plan));

    let fresh = speech_request(
        "speech-reg-2",
        json!([{"op": "remove_words", "clip": "c2", "first": "w6", "last_inclusive": "w7"}]),
    );
    let fresh_outcome = compile_speech_request_value(&fresh, &input, &mut ledger)
        .expect("fresh valid request still compiles on healthy ledger");
    assert!(!fresh_outcome.replayed);
    assert_eq!(fresh_outcome.plan.result_total_frames, 30);
    assert_eq!(ledger.submission_count(), 2);
    let replay_again = compile_speech_request_value(&request, &input, &mut ledger)
        .expect("original request replay unaffected");
    assert!(replay_again.replayed);
    assert_eq!(replay_again.plan, first.plan);
    assert_eq!(ledger.submission_count(), 2);
}

struct StepClock {
    next: AtomicU64,
    step: u64,
}

impl StepClock {
    fn new(start: u64, step: u64) -> Self {
        Self { next: AtomicU64::new(start), step }
    }
}

impl TaskClock for StepClock {
    fn now_ms(&self) -> u64 {
        self.next.fetch_add(self.step, Ordering::SeqCst)
    }
}

#[tokio::test]
async fn regression_t08b_preview_task_success_and_missing_output_or_late_generation_fault() {
    let fixture = Fixture::new("回归-T08B预览任务").await;
    let workspace = fixture.workspace.clone();
    let clock = Arc::new(StepClock::new(10_000, 25));
    let coordinator = PreviewTaskCoordinator::with_clock(workspace.clone(), clock);

    let turn = begin_turn(&workspace, "保存 v1").await;
    let v1 = base_revision(1, None, turn.id, 75, vec![]);
    let v1_id = v1.id;
    let commit_ms = coordinator
        .commit_revision_only(v1)
        .await
        .expect("commit v1 without preview");
    workspace.finish(turn.id, Status::Done, None).await;
    assert_eq!(commit_ms, 25);
    assert!(!workspace.revision_dir(v1_id).exists());

    // Unknown revision cannot create a task.
    assert!(coordinator.submit(Uuid::new_v4()).await.is_err());

    let task_v1 = coordinator.submit(v1_id).await.expect("submit v1 preview");
    assert_eq!(task_v1.generation, 1);
    assert_eq!(task_v1.state, PreviewTaskState::Pending);
    assert_eq!(
        coordinator.start(task_v1.handle()).await.expect("start v1"),
        PreviewTaskOutcome::Applied
    );
    let staged = stage_files(
        &workspace,
        &[("preview.mp4", b"v1-good-movie"), ("poster.jpg", b"v1-good-poster")],
    );
    assert_eq!(
        coordinator.complete(task_v1.handle(), staged).await.expect("complete v1"),
        PreviewTaskOutcome::Applied
    );
    assert_eq!(coordinator.task(v1_id).await.expect("v1 task").state, PreviewTaskState::Playable);
    assert_eq!(
        workspace.preview_status(v1_id).await.expect("v1 status"),
        PreviewStatus::playable()
    );
    assert_eq!(
        fs::read(workspace.revision_dir(v1_id).join("preview.mp4")).expect("v1 movie"),
        b"v1-good-movie"
    );

    // Late duplicate completion for an already Playable task is Stale and cannot overwrite.
    let late = stage_files(
        &workspace,
        &[("preview.mp4", b"late-overwrite"), ("poster.jpg", b"late-poster")],
    );
    assert_eq!(
        coordinator.complete(task_v1.handle(), late).await.expect("late duplicate"),
        PreviewTaskOutcome::Stale
    );
    assert_eq!(
        fs::read(workspace.revision_dir(v1_id).join("preview.mp4")).expect("v1 movie unchanged"),
        b"v1-good-movie"
    );

    // Inject a completion whose staged directory lacks preview.mp4.
    let t2 = begin_turn(&workspace, "保存 v2").await;
    let v2 = base_revision(2, Some(v1_id), t2.id, 50, vec![]);
    let v2_id = v2.id;
    coordinator
        .commit_revision_only(v2)
        .await
        .expect("commit v2 without preview");
    workspace.finish(t2.id, Status::Done, None).await;
    assert_eq!(workspace.snapshot().await.current, Some(v2_id));
    let task_v2 = coordinator.submit(v2_id).await.expect("submit v2");
    assert_eq!(
        coordinator.start(task_v2.handle()).await.expect("start v2"),
        PreviewTaskOutcome::Applied
    );
    let missing_output = stage_files(&workspace, &[("poster.jpg", b"only-poster")]);
    let result = coordinator.complete(task_v2.handle(), missing_output).await;
    assert!(result.is_err(), "missing staged preview.mp4 must fail the task");
    let failed = coordinator.task(v2_id).await.expect("failed v2 task");
    assert_eq!(failed.state, PreviewTaskState::Failed);
    let error = failed.error.clone().expect("structured failure");
    assert_eq!(error.code, "preview_output_missing");
    assert!(error.message.contains("preview.mp4"), "{}", error.message);
    assert_eq!(
        workspace.preview_status(v2_id).await.expect("v2 failed status"),
        PreviewStatus::failed(error.clone())
    );
    let snapshot = workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v2_id));
    assert_eq!(snapshot.revisions.len(), 2, "failure must not add or remove revisions");
    assert!(!workspace.revision_dir(v2_id).exists(), "failed output must not be installed");

    // Retry creates generation 2; late generation-1 results are Stale and redeliver nothing.
    let retry = coordinator.retry(v2_id).await.expect("retry v2 preview");
    assert_eq!(retry.generation, 2);
    assert_eq!(retry.state, PreviewTaskState::Pending);
    assert_eq!(workspace.snapshot().await.revisions.len(), 2);
    let old_stage = stage_files(
        &workspace,
        &[("preview.mp4", b"old-generation-movie"), ("poster.jpg", b"old-poster")],
    );
    assert_eq!(
        coordinator.complete(task_v2.handle(), old_stage).await.expect("old late result"),
        PreviewTaskOutcome::Stale
    );
    assert!(!workspace.revision_dir(v2_id).exists());
    assert_eq!(coordinator.task(v2_id).await.expect("still pending").state, PreviewTaskState::Pending);

    assert_eq!(
        coordinator.start(retry.handle()).await.expect("start retry"),
        PreviewTaskOutcome::Applied
    );
    let retry_stage = stage_files(
        &workspace,
        &[("preview.mp4", b"retry-good-movie"), ("poster.jpg", b"retry-good-poster")],
    );
    assert_eq!(
        coordinator.complete(retry.handle(), retry_stage).await.expect("complete retry"),
        PreviewTaskOutcome::Applied
    );
    let playable = coordinator.task(v2_id).await.expect("retry playable task");
    assert_eq!(playable.state, PreviewTaskState::Playable);
    assert_eq!(playable.generation, 2);
    assert_eq!(
        fs::read(workspace.revision_dir(v2_id).join("preview.mp4")).expect("retry movie"),
        b"retry-good-movie"
    );
    assert_eq!(
        workspace.preview_status(v2_id).await.expect("v2 playable"),
        PreviewStatus::playable()
    );
    assert_eq!(
        workspace.preview_status(v1_id).await.expect("v1 still playable"),
        PreviewStatus::playable()
    );
    assert_eq!(workspace.snapshot().await.current, Some(v2_id));
}

struct MediaFixture {
    temp: tempfile::TempDir,
    _store: Store,
    workspace: Arc<Workspace>,
    project: Project,
    revision: Revision,
    asset_id: Uuid,
    media_path: PathBuf,
}

fn minimal_clip(asset_id: Uuid) -> Clip {
    Clip {
        id: Uuid::new_v4(),
        asset_id,
        in_frame: 0,
        out_frame: 50,
        start_frame: 0,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: 0.0,
        transition_in: None,
    }
}

fn minimal_caption(start_frame: i64, end_frame: i64, text: &str) -> Caption {
    Caption {
        transcript_asset: None,
        id: Uuid::new_v4(),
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

async fn media_fixture(name: &str, caption_text: &str) -> MediaFixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = Store::open(&temp.path().join("data")).expect("open store");
    let created = store.create(name.into()).await.expect("create project");
    let workspace = store.get(created.id).await.expect("workspace");
    let asset_id = Uuid::from_u128(0x2600_0001);
    let revision = Revision {
        id: Uuid::from_u128(0x2600_0002),
        number: 1,
        parent: None,
        actor: "regression".into(),
        turn_id: Uuid::from_u128(0x2600_0003),
        clips: vec![minimal_clip(asset_id)],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 100,
        focus_frame: 0,
        mix: Mix::default(),
        overlays: vec![],
        captions: vec![minimal_caption(5, 25, caption_text)],
    };
    let mut project = workspace.snapshot().await;
    project.name = name.into();
    project.rate = Some(Rate { num: 25, den: 1 });
    project.assets = vec![Asset {
        id: asset_id,
        name: "A.mov".into(),
        extension: "mov".into(),
        width: 1920,
        height: 1080,
        frames: 100,
        has_audio: true,
        cuts: vec![],
        samples: vec![],
        external_path: None,
        workspace_rel: None,
    }];
    project.revisions = vec![revision.clone()];
    project.current = Some(revision.id);
    workspace
        .update(|stored| {
            *stored = project.clone();
            Ok(())
        })
        .await
        .expect("persist media fixture project");
    let media_path = workspace.dir.join("media").join(format!("{asset_id}.mov"));
    fs::create_dir_all(media_path.parent().expect("media parent"))
        .expect("create media dir");
    fs::write(&media_path, b"fixture-source").expect("write normalized media source");
    MediaFixture { temp, _store: store, workspace, project, revision, asset_id, media_path }
}

#[tokio::test]
async fn regression_t15_snapshot_success_and_missing_source_invalid_rate_or_speed_faults() {
    let fx = media_fixture("回归-T15快照", "第一版中文字幕").await;

    let snapshot = build_export_snapshot(&fx.workspace, &fx.project, &fx.revision);
    assert!(
        snapshot.sequence.time_representable,
        "valid fixture must be time-representable"
    );
    assert_eq!(snapshot.clips.len(), 1);
    assert_eq!(snapshot.clips[0].delivery.status, SnapshotDeliveryStatus::Editable);
    let material = &snapshot.materials[0];
    assert_eq!(material.id, fx.asset_id);
    assert_eq!(material.kind, SnapshotMaterialKind::Video);
    assert_eq!(material.source_status, SnapshotSourceStatus::Available);
    assert!(!material.missing);
    assert_eq!(material.resolved_path.as_deref(), Some(fx.media_path.as_path()));
    let collection = snapshot.path_collection();
    assert_eq!(collection.paths, vec![fx.media_path.clone()]);
    assert!(collection.missing.is_empty());

    // Explicit missing revision is an error and never falls back to project.current.
    let error = build_export_snapshot_for_revision(&fx.workspace, &fx.project, Uuid::new_v4())
        .expect_err("unknown revision id must not fall back to current");
    assert!(
        format!("{error:#}").contains("找不到要导出的剪辑版本"),
        "unexpected error: {error:#}"
    );

    // Fault: relative external_path must not be resolved from cwd/workspace or proxy fallback.
    let mut relative_project = fx.project.clone();
    relative_project.assets[0].external_path = Some(PathBuf::from("relative/A.mov"));
    let relative = build_export_snapshot(&fx.workspace, &relative_project, &fx.revision);
    let relative_material = &relative.materials[0];
    assert_eq!(
        relative_material.source_status,
        SnapshotSourceStatus::MissingExternal,
        "relative external path must be explicitly invalid"
    );
    assert!(relative_material.missing);
    assert_eq!(relative_material.resolved_path, None);
    let relative_reason = relative_material.missing_reason.as_deref().unwrap_or("");
    assert!(
        relative_reason.contains("relative_path") && relative_reason.contains("相对路径"),
        "missing_reason={relative_reason}"
    );
    assert_eq!(
        relative.clips[0].delivery.status,
        SnapshotDeliveryStatus::Undelivered
    );
    assert!(relative.clips[0].delivery.reason.as_deref().unwrap_or("").contains("relative_path"));
    assert!(relative.path_collection().paths.is_empty());
    assert_eq!(relative.path_collection().missing.len(), 1);
    assert!(
        relative
            .snapshot_warnings
            .iter()
            .any(|warning| warning.contains(&fx.asset_id.to_string())),
        "warnings={:?}",
        relative.snapshot_warnings
    );

    // Fault: missing absolute external source must not fall back to the existing normalized file.
    let missing_external = fx.temp.path().join("missing-source.mov");
    assert!(!missing_external.exists());
    let mut missing_project = fx.project.clone();
    missing_project.assets[0].external_path = Some(missing_external.clone());
    let missing = build_export_snapshot(&fx.workspace, &missing_project, &fx.revision);
    let missing_material = &missing.materials[0];
    assert_eq!(missing_material.source_status, SnapshotSourceStatus::MissingExternal);
    assert!(missing_material.missing);
    assert_eq!(missing_material.resolved_path, None, "proxy/normalized file must not be substituted");
    assert_eq!(missing_material.path, missing_external);
    assert_eq!(missing.clips[0].delivery.status, SnapshotDeliveryStatus::Undelivered);
    let missing_collection = missing.path_collection();
    assert!(missing_collection.paths.is_empty());
    assert_eq!(missing_collection.missing.len(), 1);
    assert_eq!(missing_collection.missing[0].path, missing_external);

    // Fault: normalized source removed; restoring it restores Editable.
    let hidden = fx.media_path.with_extension("hidden-sentinel");
    fs::rename(&fx.media_path, &hidden).expect("hide normalized media");
    let missing_normalized = build_export_snapshot(&fx.workspace, &fx.project, &fx.revision);
    assert_eq!(
        missing_normalized.materials[0].source_status,
        SnapshotSourceStatus::MissingNormalized
    );
    assert!(missing_normalized.materials[0].missing);
    assert_eq!(
        missing_normalized.clips[0].delivery.status,
        SnapshotDeliveryStatus::Undelivered
    );
    assert!(missing_normalized.path_collection().paths.is_empty());
    fs::rename(&hidden, &fx.media_path).expect("restore normalized media");
    let restored = build_export_snapshot(&fx.workspace, &fx.project, &fx.revision);
    assert_eq!(restored.clips[0].delivery.status, SnapshotDeliveryStatus::Editable);

    // Fault: invalid (zero) frame rate makes time-dependent objects undelivered.
    let mut bad_rate_revision = fx.revision.clone();
    bad_rate_revision.rate = Rate { num: 0, den: 1 };
    let bad_rate = build_export_snapshot(&fx.workspace, &fx.project, &bad_rate_revision);
    assert!(!bad_rate.sequence.time_representable);
    assert_eq!(
        bad_rate.clips[0].delivery.status,
        SnapshotDeliveryStatus::Undelivered,
        "warnings={:?}",
        bad_rate.snapshot_warnings
    );
    assert!(
        bad_rate.snapshot_warnings.iter().any(|warning| warning.contains("帧率无效")),
        "warnings={:?}",
        bad_rate.snapshot_warnings
    );

    // Fault: zero/negative/NaN speed marks the clip undelivered instead of panicking or clamping.
    for (label, speed) in [("zero", 0.0_f32), ("negative", -2.0_f32), ("nan", f32::NAN)] {
        let mut damaged = fx.revision.clone();
        damaged.clips[0].speed = speed;
        let damaged_snapshot = build_export_snapshot(&fx.workspace, &fx.project, &damaged);
        assert_eq!(
            damaged_snapshot.clips[0].delivery.status,
            SnapshotDeliveryStatus::Undelivered,
            "speed={label}"
        );
        assert_eq!(damaged_snapshot.clips[0].duration_frames, 0, "speed={label}");
        assert!(
            damaged_snapshot
                .snapshot_warnings
                .iter()
                .any(|warning| warning.contains("速度无效")),
            "speed={label} warnings={:?}",
            damaged_snapshot.snapshot_warnings
        );
    }

    // Correct inputs remain intact and deterministic after all fault injections.
    let again = build_export_snapshot(&fx.workspace, &fx.project, &fx.revision);
    assert_eq!(again.clips[0].delivery.status, SnapshotDeliveryStatus::Editable);
    assert_eq!(again.path_collection().paths, vec![fx.media_path.clone()]);
}

#[tokio::test]
async fn regression_t16_fcpxml_export_success_and_malformed_clips_skip_without_dangling_resources() {
    let mut fx = media_fixture("中文项目 & <标题>", "打开设置，选择导出").await;

    // Use a real temporary path with Chinese, spaces and URI-reserved characters.
    let special_dir = fx.temp.path().join("素材 目录");
    fs::create_dir_all(&special_dir).expect("special media dir");
    let special_path = special_dir.join("主讲 A 50% #2 & 中文.mov");
    fs::write(&special_path, b"fixture-special").expect("write special media");
    fx.project.assets[0].external_path = Some(special_path);
    fx.project.assets[0].name = "主讲 A 50% #2 & 中文.mov".into();

    let xml = render::export_fcpxml(&fx.workspace, &fx.project, &fx.revision);
    assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
    assert!(xml.contains("<fcpxml version=\"1.10\">"));
    assert!(xml.contains("中文项目 &amp; &lt;标题&gt;"));
    assert!(xml.contains("打开设置，选择导出"));
    assert!(xml.contains("file:///"));
    let src_attr = xml
        .split("src=\"")
        .skip(1)
        .filter_map(|part| part.split('"').next())
        .find(|value| value.starts_with("file:///"))
        .expect("export must contain an absolute file URI");
    assert!(src_attr.is_ascii(), "URI must be ASCII percent-encoded: {src_attr}");
    for raw in [" ", "#", "&", "中文"] {
        assert!(!src_attr.contains(raw), "raw {raw:?} leaked into URI: {src_attr}");
    }
    assert!(src_attr.contains("%20"), "space must be %20: {src_attr}");
    assert!(
        src_attr.contains("%E4%B8%AD%E6%96%87"),
        "Chinese bytes must be UTF-8 percent-encoded: {src_attr}"
    );

    let srt = render::export_srt(&fx.revision);
    assert!(srt.contains("打开设置，选择导出"));
    assert!(srt.contains("00:00:00,200 --> 00:00:01,000"), "srt={srt}");

    // Fault injection: invalid speeds/ranges and a missing project asset.
    let mut damaged = fx.revision.clone();
    damaged.frames = 300;
    let base_clip = damaged.clips[0].clone();

    let mut speed_zero = base_clip.clone();
    speed_zero.id = Uuid::new_v4();
    speed_zero.start_frame = 60;
    speed_zero.in_frame = 0;
    speed_zero.out_frame = 20;
    speed_zero.speed = 0.0;

    let mut speed_nan = base_clip.clone();
    speed_nan.id = Uuid::new_v4();
    speed_nan.start_frame = 80;
    speed_nan.in_frame = 0;
    speed_nan.out_frame = 20;
    speed_nan.speed = f32::NAN;

    let mut bad_range = base_clip.clone();
    bad_range.id = Uuid::new_v4();
    bad_range.start_frame = 100;
    bad_range.in_frame = 50;
    bad_range.out_frame = 50;

    let missing_asset_id = Uuid::from_u128(0xdead_beef);
    let mut missing_asset = base_clip.clone();
    missing_asset.id = Uuid::new_v4();
    missing_asset.asset_id = missing_asset_id;
    missing_asset.start_frame = 250;
    missing_asset.in_frame = 0;
    missing_asset.out_frame = 25;

    damaged.clips.extend([speed_zero, speed_nan, bad_range, missing_asset]);
    let damaged_xml = render::export_fcpxml(&fx.workspace, &fx.project, &damaged);
    assert!(damaged_xml.contains("<fcpxml version=\"1.10\">"));
    assert!(
        damaged_xml.contains("<gap"),
        "missing asset interval must be represented by a gap, not a dangling clip"
    );
    assert!(!damaged_xml.contains("NaN"), "damaged XML must not contain NaN");
    assert!(!damaged_xml.contains("inf"), "damaged XML must not contain inf");
    assert!(
        !damaged_xml.contains(&missing_asset_id.to_string()),
        "missing asset id must not leak into XML resources"
    );
    assert!(!damaged_xml.contains("duration=\"-"));
    assert!(!damaged_xml.contains("offset=\"-"));
    assert!(!damaged_xml.contains("start=\"-"));
    assert!(
        damaged_xml.contains("主讲 A 50% #2 &amp; 中文.mov"),
        "the valid asset resource must still be emitted"
    );
    assert!(render::export_srt(&damaged).contains("打开设置，选择导出"));

    // Correct input still produces the identical healthy XML after fault injections.
    let healthy_again = render::export_fcpxml(&fx.workspace, &fx.project, &fx.revision);
    assert_eq!(healthy_again, xml);
}

fn visual_observation(
    text: &str,
    frame: i64,
    start: i64,
    end: i64,
    kind: OcrKind,
) -> OcrObservation {
    OcrObservation {
        text: text.to_owned(),
        region: OcrRegion { x: 10, y: 20, width: 30, height: 8 },
        frame,
        interval: FrameInterval::new(start, end),
        confidence: 95,
        keyframe: true,
        kind,
        repeated: false,
        source: OcrSource::Fixture,
    }
}

fn visual_fixture_snapshot() -> VisualIndexSnapshot {
    let mut snapshot = VisualIndexSnapshot::new("snap-reg-visual").with_rate(25, 1);
    snapshot.shots = vec![
        VisualShot {
            shot_id: "shot-good".into(),
            interval: FrameInterval::new(100, 300),
            stable: true,
            ocr: vec![
                visual_observation("打开设置", 150, 120, 180, OcrKind::ActionText),
                visual_observation("选择导出", 210, 180, 240, OcrKind::Button),
            ],
        },
        VisualShot {
            shot_id: "shot-reversed".into(),
            interval: FrameInterval::new(400, 600),
            stable: true,
            ocr: vec![
                visual_observation("选择导出", 430, 420, 470, OcrKind::Button),
                visual_observation("打开设置", 510, 480, 540, OcrKind::ActionText),
            ],
        },
        VisualShot {
            shot_id: "shot-titles".into(),
            interval: FrameInterval::new(700, 800),
            stable: false,
            ocr: vec![
                visual_observation("打开设置", 750, 750, 751, OcrKind::SingleFrameTitle),
                visual_observation("选择导出", 780, 780, 781, OcrKind::SingleFrameTitle),
            ],
        },
    ];
    snapshot
}

#[test]
fn regression_t30_visual_index_success_and_repeated_single_frame_reversed_faults() {
    let snapshot = visual_fixture_snapshot();
    let query = "打开设置，选择导出";
    let result = search_visual_index(&snapshot, query);
    assert_eq!(result.total_matches, 1, "only the complete ordered shot matches");
    assert_eq!(result.candidates.len(), 1);
    assert_eq!(result.candidates[0].shot_id, "shot-good");
    assert_eq!(result.candidates[0].matched_steps, 2);
    assert_eq!(result.candidates[0].total_steps, 2);

    // Fault: explicit repeated-button metadata invalidates the action evidence.
    let mut repeated = snapshot.clone();
    repeated.shots[0].ocr[1].repeated = true;
    let repeated_result = search_visual_index(&repeated, query);
    assert!(repeated_result.is_empty(), "repeated button must not match: {repeated_result:?}");
    assert_eq!(repeated_result.total_matches, 0);

    // Fault: duplicate button label in different regions of the same shot is treated as repeated.
    let mut duplicate = snapshot.clone();
    let mut duplicate_button =
        visual_observation("选择导出", 220, 200, 260, OcrKind::Button);
    duplicate_button.region = OcrRegion { x: 60, y: 70, width: 20, height: 10 };
    duplicate.shots[0].ocr.push(duplicate_button);
    let duplicate_result = search_visual_index(&duplicate, query);
    assert!(duplicate_result.is_empty(), "duplicate button must not match: {duplicate_result:?}");
    assert_eq!(duplicate_result.total_matches, 0);

    // Fault: single-frame title fragments are never action evidence.
    let mut titles = snapshot.clone();
    titles.shots[0].ocr[1].kind = OcrKind::SingleFrameTitle;
    titles.shots[0].ocr[1].interval = FrameInterval::new(210, 211);
    titles.shots[0].ocr[1].frame = 210;
    let title_result = search_visual_index(&titles, query);
    assert!(title_result.is_empty(), "single-frame title must not match: {title_result:?}");
    assert_eq!(title_result.total_matches, 0);

    // Fault: reversed temporal order is rejected even with both texts present.
    let mut reversed = snapshot.clone();
    reversed.shots[0].ocr[0].interval = FrameInterval::new(180, 240);
    reversed.shots[0].ocr[0].frame = 210;
    reversed.shots[0].ocr[1].interval = FrameInterval::new(120, 180);
    reversed.shots[0].ocr[1].frame = 150;
    let reversed_result = search_visual_index(&reversed, query);
    assert!(reversed_result.is_empty(), "reversed action must not match: {reversed_result:?}");

    // Fault: unrelated/blank queries return empty results.
    for bad_query in ["关闭设置，选择导出", "打开设置，删除项目", "", "   \n\t"] {
        let bad = search_visual_index(&snapshot, bad_query);
        assert!(bad.is_empty(), "query {bad_query:?} returned {bad:?}");
        assert_eq!(bad.total_matches, 0, "query {bad_query:?}");
    }

    // Correct snapshot still yields the same deterministic result after all clone mutations.
    assert_eq!(search_visual_index(&snapshot, query), result);
}

#[tokio::test]
async fn regression_persistence_corrupt_project_manifest_skips_without_overwrite_and_recovers() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let project_id = {
        let store = Store::open(&data_dir).expect("open store");
        let created = store.create("回归-持久化".into()).await.expect("create project");
        let project_id = created.id;
        let workspace = store.get(project_id).await.expect("workspace");
        let turn = begin_turn(&workspace, "保存 v1").await;
        let v1 = base_revision(1, None, turn.id, 25, vec![]);
        workspace.save_revision_only(v1).await.expect("save v1");
        workspace.finish(turn.id, Status::Done, None).await;
        project_id
    };

    let manifest = data_dir
        .join("projects")
        .join(project_id.to_string())
        .join("project.json");
    let valid_bytes = fs::read(&manifest)
        .unwrap_or_else(|error| panic!("read healthy manifest {}: {error}", manifest.display()));

    // Healthy reopen reads one revision.
    {
        let store = Store::open_quiet(&data_dir).expect("reopen healthy store");
        let workspace = store.get(project_id).await.expect("healthy workspace");
        assert_eq!(workspace.snapshot().await.revisions.len(), 1);
    }

    // Fault injection: truncate project.json. Store must skip it without overwriting the file or panicking.
    let damaged_bytes = br#"{"id":"#;
    fs::write(&manifest, damaged_bytes).expect("truncate manifest");
    {
        let store = Store::open_quiet(&data_dir).expect("open store with damaged project");
        assert!(
            store.get(project_id).await.is_none(),
            "damaged manifest must be skipped: {}",
            manifest.display()
        );
        assert!(
            store.list().await.is_empty(),
            "damaged project must not appear in list: {}",
            manifest.display()
        );
    }
    assert_eq!(
        fs::read(&manifest).expect("damaged manifest remains readable"),
        damaged_bytes,
        "opening store must not overwrite/repair corrupt manifest at {}",
        manifest.display()
    );

    // Restore the correct original manifest; project and its revision are intact.
    fs::write(&manifest, &valid_bytes).expect("restore healthy manifest");
    let store = Store::open_quiet(&data_dir).expect("reopen restored store");
    let workspace = store.get(project_id).await.expect("restored workspace");
    let snapshot = workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 1);
    assert_eq!(snapshot.current, Some(snapshot.revisions[0].id));
    assert_eq!(snapshot.turns.len(), 1);
}
