//! C03：跨版本、跨入口的保护记录与人工改字持久化。
//!
//! 全部使用隔离 tempdir Store/Workspace、合成项目与合成转写缓存；不调用真实
//! 模型/网络/FFmpeg。HTTP 只走本机回环 Router 的 in-process oneshot。

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use cutline::{
    agent::Provider,
    api,
    application::{
        edit::{EditExecutionOptions, EditApplicationError, submit_edit_with_options},
        speech::{
            SpeechApplicationError, SpeechApplicationErrorCode,
            index::{
                build_speech_index_from_revision, register_built_speech_index, SpeechIndexBuildRequest,
            },
            protection::{
                self, ProtectionErrorCode, ProtectionLockRequest, ProtectionObjectInput,
                ProtectionTargetKind,
            },
            submit_speech_edit_value, SpeechSubmitOutcome,
        },
    },
    audio::Mix,
    media::{EngineStatus, Engines},
    project::{
        self, Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, Edit, Revision,
        Turn,
    },
    speech::SPEECH_EDIT_SCHEMA_V1,
    store::{Store, Workspace},
    time::Rate,
    transcribe::{
        write_verified_transcript, LocalBackendConfig, SourceBindingInput, TranscribePolicy,
        Transcript, TranscriptIdentity, TranscriptSegment, TranscriptWord,
    },
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

fn rate25() -> Rate {
    Rate { num: 25, den: 1 }
}

fn asset(id: Uuid, frames: i64) -> Asset {
    Asset {
        id,
        name: format!("asset-{id}"),
        extension: "mp4".into(),
        width: 1280,
        height: 720,
        frames,
        has_audio: true,
        cuts: Vec::new(),
        samples: Vec::new(),
        external_path: None,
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

async fn open_store_retry(data_dir: &Path) -> Store {
    let mut last = None;
    for _ in 0..200 {
        match Store::open(data_dir) {
            Ok(store) => return store,
            Err(error) => {
                let text = format!("{error:#}");
                if text.contains("另一个 Cutline") || text.contains("lock") {
                    last = Some(text);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
                panic!("open store failed: {error:#}");
            }
        }
    }
    panic!("store stayed locked: {}", last.unwrap_or_else(|| "unknown".into()));
}

struct Fx {
    _temp: TempDir,
    data_dir: PathBuf,
    store: Option<Store>,
    workspace: Arc<Workspace>,
    project_id: Uuid,
    asset_id: Uuid,
    c1: Uuid,
    c2: Uuid,
    cap1: Uuid,
    v1: Uuid,
    model_path: PathBuf,
}

impl Fx {
    async fn new(name: &str, with_caption: bool) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_dir = temp.path().join("data");
        let store = open_store_retry(&data_dir).await;
        let created = store.create(name.into()).await.expect("create project");
        let workspace = store.get(created.id).await.expect("workspace");
        let project_id = created.id;
        let asset_id = Uuid::new_v4();
        let c1 = Uuid::new_v4();
        let c2 = Uuid::new_v4();
        let cap1 = Uuid::new_v4();
        let v1 = Uuid::new_v4();
        // clip c1 timeline [0,40) from source [10,50); clip c2 [40,100) from [60,120)
        let revision = Revision {
            id: v1,
            number: 1,
            parent: None,
            actor: "test".into(),
            turn_id: Uuid::new_v4(),
            clips: vec![
                clip(c1, asset_id, 0, 10, 50),
                clip(c2, asset_id, 40, 60, 120),
            ],
            rate: rate25(),
            width: 1280,
            height: 720,
            frames: 100,
            focus_frame: 0,
            mix: Mix::default(),
            overlays: Vec::new(),
            captions: if with_caption {
                vec![caption(cap1, 12, 22, "原字幕")]
            } else {
                Vec::new()
            },
        };
        workspace
            .update(|project| {
                project.rate = Some(rate25());
                project.assets = vec![asset(asset_id, 200)];
                project.revisions = vec![revision];
                project.current = Some(v1);
                Ok(())
            })
            .await
            .expect("seed project");
        // Synthetic source bytes for C01/C02 cache identity (never a real media file).
        fs::create_dir_all(workspace.dir.join("media")).expect("media dir");
        fs::write(
            workspace.dir.join("media").join(format!("{asset_id}.mp4")),
            b"synthetic-protection-source-v1",
        )
        .expect("write synthetic source");
        let model_path = temp.path().join("fake-model.bin");
        fs::write(&model_path, b"fake-model-v1").expect("write model placeholder");
        Self {
            _temp: temp,
            data_dir,
            store: Some(store),
            workspace,
            project_id,
            asset_id,
            c1,
            c2,
            cap1,
            v1,
            model_path,
        }
    }

    async fn reopen(mut self) -> Self {
        self.workspace = self
            .store
            .take()
            .expect("store")
            .get(self.project_id)
            .await
            .expect("workspace handle");
        drop(self.store.take());
        let store = open_store_retry(&self.data_dir).await;
        let workspace = store.get(self.project_id).await.expect("workspace after reopen");
        self.workspace = workspace;
        self.store = Some(store);
        self
    }

    async fn project_bytes(&self) -> Vec<u8> {
        fs::read(self.workspace.dir.join("project.json")).expect("project.json")
    }

    async fn version_count(&self) -> usize {
        self.workspace.snapshot().await.revisions.len()
    }

    fn protection_path(&self) -> PathBuf {
        self.workspace.dir.join(protection::PROTECTION_FILE)
    }

    fn protection_backup_path(&self) -> PathBuf {
        self.workspace.dir.join(protection::PROTECTION_BACKUP_FILE)
    }

    async fn protection_bytes(&self) -> Option<Vec<u8>> {
        fs::read(self.protection_path()).ok()
    }

    async fn state(&self, revision_id: Uuid) -> Option<protection::RevisionProtectionState> {
        protection::protection_state_for_revision(&self.workspace, revision_id).expect("state")
    }
}

fn engines() -> Engines {
    Engines::from_env()
}

fn provider() -> Provider {
    Provider::from_env().expect("default provider")
}

async fn apply(fx: &Fx, input: Value) -> Result<cutline::application::edit::EditApplicationOutcome, EditApplicationError> {
    let engines = engines();
    let provider = provider();
    submit_edit_with_options(
        &fx.workspace,
        &engines,
        &provider,
        &input,
        EditExecutionOptions { render_preview: false },
    )
    .await
}

fn edit_input(project_id: Uuid, request_id: &str, expected: &str, extra: Value) -> Value {
    let mut map = extra.as_object().cloned().unwrap_or_default();
    map.insert("project_id".into(), json!(project_id.to_string()));
    map.insert("request_id".into(), json!(request_id));
    map.insert("expected_revision".into(), json!(expected));
    map.insert("proof".into(), json!("none"));
    map.insert("compact".into(), json!(true));
    Value::Object(map)
}

fn lock_request(
    project_id: Uuid,
    expected_revision: &str,
    request_id: &str,
    object: ProtectionObjectInput,
) -> ProtectionLockRequest {
    ProtectionLockRequest {
        project_id,
        expected_revision: expected_revision.into(),
        request_id: request_id.into(),
        object,
    }
}

fn range_object(clip: Uuid, start_frame: i64, end_frame: i64) -> ProtectionObjectInput {
    ProtectionObjectInput::Range {
        clip: clip.to_string(),
        start_frame,
        end_frame,
    }
}

async fn lock_range(
    fx: &Fx,
    expected: &str,
    request_id: &str,
    clip: Uuid,
    start: i64,
    end: i64,
) -> protection::ProtectionLockOutcome {
    protection::lock_protection(
        &fx.workspace,
        lock_request(
            fx.project_id,
            expected,
            request_id,
            range_object(clip, start, end),
        ),
    )
    .await
    .expect("lock range")
}

fn assert_locked(error: &EditApplicationError, reason: &str) -> Value {
    assert_eq!(error.code, "invalid_edit", "unexpected edit error: {error:?}");
    assert_eq!(error.details["protection_code"], json!("locked_region"), "{error:?}");
    assert_eq!(error.details["reason"], json!(reason), "{error:?}");
    error.details.clone()
}

fn assert_speech_locked(error: &SpeechApplicationError, expected_reason: Option<&str>) {
    assert_eq!(error.code, SpeechApplicationErrorCode::LockedRegion, "{error:?}");
    if let Some(reason) = expected_reason {
        assert_eq!(error.context["reason"], json!(reason), "{error:?}");
    }
    assert_eq!(error.context["retryable"], json!(false), "{error:?}");
}

// ---------------------------------------------------------------------------
// Legacy no-protection project + lock projections / zero-write rejections
// ---------------------------------------------------------------------------

#[tokio::test]
async fn legacy_no_protection_reads_and_writes_and_lock_allows_unrelated_later_edits() {
    let fx = Fx::new("旧项目无保护", false).await;
    let project_bytes_before = fx.project_bytes().await;
    let later = edit_input(
        fx.project_id,
        "legacy-later",
        "v1",
        json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
    );
    let out = apply(&fx, later.clone()).await.expect("legacy no-lock edit");
    assert_eq!(out.commit.revision_number, 2);
    assert_eq!(out.revision.frames, 90);
    assert!(!fx.protection_path().exists(), "no protection sidecar created for ordinary legacy edit");
    assert_ne!(fx.project_bytes().await, project_bytes_before);
    // Exact B01 same-ID replay still works with no protection file.
    let replay = apply(&fx, later).await.expect("B01 replay");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, out.commit.revision_id);
    assert_eq!(fx.version_count().await, 2);

    // Lock the opening range on current v2.
    let locked = lock_range(&fx, "v2", "lock-opening", fx.c1, 0, 10).await;
    assert!(!locked.replayed);
    let lock_id = locked.lock_id;
    assert!(fx.protection_path().exists());
    let state_v2 = fx.state(out.commit.revision_id).await.expect("v2 state");
    assert_eq!(state_v2.locks.len(), 1);
    assert_eq!(state_v2.locks[0].targets[0].kind, ProtectionTargetKind::Range);
    assert_eq!(state_v2.locks[0].targets[0].source_range, protection::ProtectionRange::new(10, 20));

    // Unrelated later edit on c2 is allowed; lock projects to v3 and survives replay.
    let unrelated = edit_input(
        fx.project_id,
        "after-lock-later",
        "v2",
        json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
    );
    let v3 = apply(&fx, unrelated.clone()).await.expect("unrelated later edit after lock");
    assert_eq!(v3.commit.revision_number, 3);
    assert_eq!(fx.state(v3.commit.revision_id).await.expect("v3 state").locks.len(), 1);
    let replay_v3 = apply(&fx, unrelated).await.expect("replay with protection sidecar");
    assert!(replay_v3.commit.replayed);
    assert_eq!(replay_v3.commit.revision_id, v3.commit.revision_id);
    // Historical replay of the pre-lock request still returns v2 without revalidation.
    let historical_input = edit_input(
        fx.project_id,
        "legacy-later",
        "v1",
        json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
    );
    let historical = apply(&fx, historical_input).await.expect("historical replay skips lock build");
    assert!(historical.commit.replayed);
    assert_eq!(historical.commit.revision_id, out.commit.revision_id);
    assert_eq!(fx.version_count().await, 3);
    assert_eq!(fx.workspace.snapshot().await.current, Some(v3.commit.revision_id));

    // Now all risky batches against v3 are rejected atomically, zero version/bytes.
    let baseline_project = fx.project_bytes().await;
    let baseline_protection = fx.protection_bytes().await.expect("protection bytes");
    let baseline_count = fx.version_count().await;

    // 1. direct delete inside locked source range (timeline 0..10 maps source 10..20)
    let inside = edit_input(
        fx.project_id,
        "reject-inside",
        "v3",
        json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 8}]}),
    );
    let error = apply(&fx, inside).await.expect_err("locked delete");
    assert_locked(&error, "locked_source_range_removed");

    // 2. cross-lock deletion spanning locked and later source
    let cross = edit_input(
        fx.project_id,
        "reject-cross",
        "v3",
        json!({"operations": [{"op": "remove_range", "start_frame": 5, "end_frame": 45}]}),
    );
    let error = apply(&fx, cross).await.expect_err("cross-lock delete");
    assert_locked(&error, "locked_source_range_removed");

    // 3. indirect trim from front and back of locked clip
    let trim_front = edit_input(
        fx.project_id,
        "reject-trim-front",
        "v3",
        json!({"operations": [{"op": "trim_start", "clip_id": fx.c1.to_string(), "frames": 5}]}),
    );
    let error = apply(&fx, trim_front).await.expect_err("indirect trim front");
    assert_locked(&error, "locked_source_range_removed");

    // 4. removing locked clip entirely
    let remove_clip = edit_input(
        fx.project_id,
        "reject-remove-clip",
        "v3",
        json!({"operations": [{"op": "remove", "clip_id": fx.c1.to_string()}]}),
    );
    let error = apply(&fx, remove_clip).await.expect_err("remove locked clip");
    assert_locked(&error, "locked_clip_instance_missing");

    // 5. mixed batch containing an allowed later edit and a locked edit -> whole batch rejected
    let mixed = edit_input(
        fx.project_id,
        "reject-mixed",
        "v3",
        json!({"operations": [
            {"op": "remove_range", "start_frame": 70, "end_frame": 75},
            {"op": "remove_range", "start_frame": 1, "end_frame": 3}
        ]}),
    );
    let error = apply(&fx, mixed).await.expect_err("mixed batch");
    assert_locked(&error, "locked_source_range_removed");

    // 6. local insertion at the protected opening start frame is unprovable/rejected
    let insert_start = edit_input(
        fx.project_id,
        "reject-insert-start",
        "v3",
        json!({"operations": [{
            "op": "insert_source",
            "asset_id": fx.asset_id.to_string(),
            "in_frame": 140,
            "out_frame": 150,
            "timeline_frame": 0
        }]}),
    );
    let error = apply(&fx, insert_start).await.expect_err("insert at lock start");
    assert_locked(&error, "locked_range_inserted");

    // 7. speed change on protected clip is unprovable and rejected
    let speed_change = edit_input(
        fx.project_id,
        "reject-speed",
        "v3",
        json!({"operations": [{"op": "set_clip", "clip_id": fx.c1.to_string(), "speed": 1.5}]}),
    );
    let error = apply(&fx, speed_change).await.expect_err("speed change lock");
    assert_locked(&error, "locked_clip_speed_changed");

    assert_eq!(fx.version_count().await, baseline_count);
    assert_eq!(fx.project_bytes().await, baseline_project);
    assert_eq!(fx.protection_bytes().await.expect("protection bytes"), baseline_protection);
    let locked_state = fx.state(v3.commit.revision_id).await.expect("state");
    assert_eq!(locked_state.locks.len(), 1);
    assert_eq!(locked_state.locks[0].lock_id, lock_id);

    // Unrelated later edit still allowed on top of all rejected attempts.
    let later2 = edit_input(
        fx.project_id,
        "allowed-later-2",
        "v3",
        json!({"operations": [{"op": "remove_range", "start_frame": 60, "end_frame": 65}]}),
    );
    let v4 = apply(&fx, later2).await.expect("unrelated later edit remains allowed");
    assert_eq!(v4.commit.revision_number, 4);
    assert_eq!(fx.state(v4.commit.revision_id).await.expect("v4").locks.len(), 1);

    // Insert after the lock (clip boundary at timeline 40) is allowed.
    let insert_after = edit_input(
        fx.project_id,
        "allowed-insert-after",
        "v4",
        json!({"operations": [{
            "op": "insert_source",
            "asset_id": fx.asset_id.to_string(),
            "in_frame": 140,
            "out_frame": 145,
            "timeline_frame": 40
        }]}),
    );
    let v5 = apply(&fx, insert_after).await.expect("insert after lock boundary");
    assert_eq!(v5.commit.revision_number, 5);
    assert_eq!(fx.state(v5.commit.revision_id).await.expect("v5").locks.len(), 1);

    // Reopen keeps the lock and still rejects locked edits with zero version.
    let fx = fx.reopen().await;
    let after_reopen = fx.state(v5.commit.revision_id).await.expect("state after reopen");
    assert_eq!(after_reopen.locks.len(), 1);
    assert_eq!(after_reopen.locks[0].lock_id, lock_id);
    let count_after_reopen = fx.version_count().await;
    let bytes_after_reopen = fx.project_bytes().await;
    let error = apply(
        &fx,
        edit_input(
            fx.project_id,
            "reject-after-reopen",
            "v5",
            json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 8}]}),
        ),
    )
    .await
    .expect_err("lock persists across reopen");
    assert_locked(&error, "locked_source_range_removed");
    assert_eq!(fx.version_count().await, count_after_reopen);
    assert_eq!(fx.project_bytes().await, bytes_after_reopen);
}

#[tokio::test]
async fn lock_timeline_range_rejects_seam_insertion_and_allows_unrelated_later_edit() {
    let fx = Fx::new("跨片段锁与局部插入", false).await;
    protection::lock_protection(
        &fx.workspace,
        lock_request(
            fx.project_id,
            "v1",
            "lock-cross-clip",
            ProtectionObjectInput::TimelineRange {
                start_frame: 0,
                end_frame: 50,
            },
        ),
    )
    .await
    .expect("lock cross-clip timeline range");
    let state = fx.state(fx.v1).await.expect("state");
    assert_eq!(state.locks.len(), 1);
    assert_eq!(state.locks[0].targets.len(), 2);
    let baseline = fx.project_bytes().await;
    // Inserting at the seam inside the locked range [0,50) is rejected.
    let insert_seam = edit_input(
        fx.project_id,
        "reject-seam-insert",
        "v1",
        json!({"operations": [{
            "op": "insert_source",
            "asset_id": fx.asset_id.to_string(),
            "in_frame": 150,
            "out_frame": 160,
            "timeline_frame": 40
        }]}),
    );
    let error = apply(&fx, insert_seam).await.expect_err("insertion inside cross-clip lock");
    assert_locked(&error, "locked_range_inserted");
    assert_eq!(fx.version_count().await, 1);
    assert_eq!(fx.project_bytes().await, baseline);
    // Unrelated later edit after the locked range is allowed.
    let later = edit_input(
        fx.project_id,
        "later-outside-cross-lock",
        "v1",
        json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
    );
    let out = apply(&fx, later).await.expect("later edit outside lock range");
    assert_eq!(out.commit.revision_number, 2);
    assert_eq!(fx.state(out.commit.revision_id).await.expect("v2").locks.len(), 1);
    // Inserting after the locked range (new clip boundary at 70) is allowed.
    let append_after = edit_input(
        fx.project_id,
        "append-after-cross-lock",
        "v2",
        json!({"operations": [{
            "op": "insert_source",
            "asset_id": fx.asset_id.to_string(),
            "in_frame": 150,
            "out_frame": 155,
            "timeline_frame": 70
        }]}),
    );
    apply(&fx, append_after).await.expect("insert strictly after locked range");
}

#[tokio::test]
async fn manual_caption_projection_across_unrelated_cut_and_rejections() {
    let fx = Fx::new("人工改字投影", true).await;
    let v2 = apply(
        &fx,
        caption_ops_edit(fx.project_id, "manual-proj-1", "v1", fx.cap1, "投影人工改字"),
    )
    .await
    .expect("manual edit")
    .commit
    .revision_id;
    // Unrelated cut before the caption moves its timeline range but preserves content.
    let v3 = apply(
        &fx,
        edit_input(
            fx.project_id,
            "manual-proj-cut-before",
            &v2.to_string(),
            json!({"operations": [{"op": "remove_range", "start_frame": 0, "end_frame": 2}]}),
        ),
    )
    .await
    .expect("unrelated cut before caption projects manual edit")
    .commit
    .revision_id;
    let project = fx.workspace.snapshot().await;
    let rev = project.revisions.iter().find(|r| r.id == v3).expect("v3");
    let cap = rev.captions.iter().find(|c| c.id == fx.cap1).expect("manual caption kept");
    assert_eq!(cap.text, "投影人工改字");
    assert_eq!((cap.start_frame, cap.end_frame), (10, 20));
    let state = fx.state(v3).await.expect("v3 state");
    assert_eq!(state.manual_caption_edits.len(), 1);
    assert_eq!(state.manual_caption_edits[0].timeline_range, protection::ProtectionRange::new(10, 20));

    // Cut through the manual caption is rejected.
    let baseline_project = fx.project_bytes().await;
    let error = apply(
        &fx,
        edit_input(
            fx.project_id,
            "manual-proj-cut-through",
            &v3.to_string(),
            json!({"operations": [{"op": "remove_range", "start_frame": 5, "end_frame": 15}]}),
        ),
    )
    .await
    .expect_err("cut through manual caption");
    assert_locked(&error, "manual_caption_projection_unprovable");
    assert_eq!(fx.version_count().await, 3);
    assert_eq!(fx.project_bytes().await, baseline_project);
}

// ---------------------------------------------------------------------------
// Mixed entry validation: manual /edits, legacy publish, overlays/audio/captions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mixed_entry_rejections_include_manual_edits_and_legacy_publish_zero_version() {
    let fx = Fx::new("跨入口统一校验", false).await;
    lock_range(&fx, "v1", "lock-mixed", fx.c1, 0, 10).await;
    let baseline_project = fx.project_bytes().await;
    let baseline_protection = fx.protection_bytes().await.expect("protection");
    let baseline_count = fx.version_count().await;

    // Legacy plan + Workspace::publish path (Pi/old write entry) rejects a locked cut.
    let project = fx.workspace.snapshot().await;
    let turn = Turn::new("旧入口删除锁区".into(), None, None);
    let planned = project::plan(
        &project,
        &turn,
        Edit {
            expected_revision: Some("v1".into()),
            operations: vec![project::Operation::RemoveRange {
                start_frame: 4,
                end_frame: 12,
            }],
            mix: None,
            cue_ops: Vec::new(),
            source_gain_db: None,
            duck_music: None,
            canvas: None,
            overlays: None,
            overlay_ops: Vec::new(),
            captions: None,
            caption_ops: Vec::new(),
        },
    )
    .expect("legacy plan does not know sidecar");
    fx.workspace
        .begin(turn.clone(), CancellationToken::new())
        .await
        .expect("begin legacy turn");
    let staged = tempfile::Builder::new()
        .prefix(".stage-legacy-")
        .tempdir_in(&fx.workspace.dir)
        .expect("stage dir");
    // Legacy publish must reject inside its single write point and write no revision.
    let error = fx
        .workspace
        .publish(planned.clone(), staged)
        .await
        .expect_err("legacy publish must reject locked cut");
    assert!(error.to_string().contains("locked_source_range_removed"), "{error:#}");
    assert_eq!(fx.version_count().await, 1);
    // Also save_revision_only path rejects.
    let error = fx
        .workspace
        .save_revision_only(planned.clone())
        .await
        .expect_err("save_revision_only must reject locked cut");
    assert!(error.to_string().contains("locked_source_range_removed"), "{error:#}");
    assert_eq!(fx.version_count().await, 1);

    // Mixed overlay/caption/audio batch with a locked clip deletion rejects whole batch.
    for (label, extra) in [
        (
            "overlay",
            json!({
                "operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 6}],
                "overlay_ops": [{"op": "clear"}]
            }),
        ),
        (
            "caption",
            json!({
                "operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 6}],
                "caption_ops": [{"op": "add", "start_frame": 1, "end_frame": 5, "text": "新字幕"}]
            }),
        ),
        (
            "audio",
            json!({
                "operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 6}],
                "mix": {"source_gain_db": -3.0}
            }),
        ),
    ] {
        let input = edit_input(fx.project_id, &format!("reject-{label}"), "v1", extra);
        let error = apply(&fx, input).await.expect_err("mixed op must reject");
        assert_locked(&error, "locked_source_range_removed");
    }

    assert_eq!(fx.version_count().await, baseline_count);
    assert_eq!(
        fx.protection_bytes().await.expect("protection"),
        baseline_protection
    );
    // Only the legacy begin added a turn; the revision/protection content is unchanged.
    let project_now = fx.workspace.snapshot().await;
    assert_eq!(project_now.revisions.len(), 1);
    assert_eq!(project_now.revisions[0].clips, project.revisions[0].clips);
    assert_ne!(fx.project_bytes().await, baseline_project);
}

// ---------------------------------------------------------------------------
// Manual caption edit persistence / reopen / retranscribe / reindex
// ---------------------------------------------------------------------------

fn caption_ops_edit(project_id: Uuid, request_id: &str, expected: &str, caption_id: Uuid, text: &str) -> Value {
    edit_input(
        project_id,
        request_id,
        expected,
        json!({"caption_ops": [{"op": "patch", "id": caption_id.to_string(), "text": text}]}),
    )
}

#[tokio::test]
async fn manual_caption_edit_persists_across_reopen_reindex_and_blocks_overwrites() {
    let fx = Fx::new("人工改字持久", true).await;
    let first = apply(
        &fx,
        caption_ops_edit(fx.project_id, "manual-edit-1", "v1", fx.cap1, "人工改字内容"),
    )
    .await
    .expect("manual caption edit");
    assert_eq!(first.commit.revision_number, 2);
    assert_eq!(first.revision.captions[0].text, "人工改字内容");
    assert!(fx.protection_path().exists());
    let v2 = first.commit.revision_id;
    let state_v2 = fx.state(v2).await.expect("v2 state");
    assert_eq!(state_v2.manual_caption_edits.len(), 1);
    assert_eq!(state_v2.manual_caption_edits[0].caption_id, fx.cap1);
    assert_eq!(state_v2.manual_caption_edits[0].text, "人工改字内容");
    let edit_id = state_v2.manual_caption_edits[0].edit_id;

    // Reopen keeps caption text, sidecar record and manual protection.
    let fx = fx.reopen().await;
    let project = fx.workspace.snapshot().await;
    assert_eq!(
        project.revisions.iter().find(|r| r.id == v2).unwrap().captions[0].text,
        "人工改字内容"
    );
    let reopened_state = fx.state(v2).await.expect("state after reopen");
    assert_eq!(reopened_state.manual_caption_edits.len(), 1);
    assert_eq!(reopened_state.manual_caption_edits[0].edit_id, edit_id);

    // Overwriting manual caption text or deleting the caption is rejected atomically.
    let baseline_project = fx.project_bytes().await;
    let baseline_protection = fx.protection_bytes().await.expect("protection");
    for (request_id, extra, expected_reason) in [
        (
            "overwrite-manual",
            json!({"caption_ops": [{"op": "patch", "id": fx.cap1.to_string(), "text": "覆盖人工"}]}),
            "manual_caption_overwritten",
        ),
        (
            "delete-manual",
            json!({"caption_ops": [{"op": "remove", "id": fx.cap1.to_string()}]}),
            "manual_caption_removed",
        ),
        (
            "clear-manual",
            json!({"captions": []}),
            "manual_caption_removed",
        ),
        (
            "move-manual",
            json!({"caption_ops": [{"op": "patch", "id": fx.cap1.to_string(), "start_frame": 2}]}),
            "manual_caption_moved_or_trimmed",
        ),
        (
            "speed-manual",
            json!({"operations": [{"op": "set_clip", "clip_id": fx.c1.to_string(), "speed": 1.5}]}),
            "manual_caption_projection_unprovable",
        ),
    ] {
        let input = edit_input(fx.project_id, request_id, "v2", extra);
        let error = apply(&fx, input).await.expect_err("manual overwrite/delete must reject");
        let details = assert_locked(&error, expected_reason);
        assert_eq!(details["protection_code"], json!("locked_region"));
        assert_eq!(details["object"]["caption_id"], json!(fx.cap1.to_string()));
        assert_eq!(details["object"]["edit_id"], json!(edit_id.to_string()));
    }
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.project_bytes().await, baseline_project);
    assert_eq!(fx.protection_bytes().await.expect("protection"), baseline_protection);

    // Retranscribe cache + reindex from v2; protection remains.
    let config = LocalBackendConfig {
        python: None,
        whisper_cpp: Some(PathBuf::from("/nonexistent/fake-whisper-cli")),
        openai_whisper: None,
        whisper_model: Some(fx.model_path.to_string_lossy().into_owned()),
        model_version_override: Some("fake-model-v1".into()),
        params: BTreeMap::new(),
    };
    let transcript = build_transcript(&fx, "第一版正文").await;
    write_cache(&fx, &config, Some("zh"), &transcript).await;
    let built_v2 = build_index(&fx, "idx-manual-v2", "v2", Some("zh"), &config).await;
    register_built_speech_index(&fx.workspace, built_v2.clone()).expect("register index v2");
    assert_eq!(fx.state(v2).await.expect("state after index").manual_caption_edits.len(), 1);

    // Speech edit on later clip (unrelated to caption) succeeds; manual caption survives.
    let speech_later = speech_request(&fx, "idx-manual-v2", &v2.to_string(), "speech-later-clip", json!([
        {"op": "remove_words", "clip": "c2", "first": "w7", "last_inclusive": "w8"}
    ]));
    let outcome = submit_speech_edit_value(&fx.workspace, &speech_later)
        .await
        .expect("speech edit later clip preserves manual caption");
    assert!(!outcome.replayed);
    let v3 = outcome.revision_id;
    let state_v3 = fx.state(v3).await.expect("v3 state");
    assert_eq!(state_v3.manual_caption_edits.len(), 1);
    assert_eq!(state_v3.manual_caption_edits[0].text, "人工改字内容");
    let project_v3 = fx.workspace.snapshot().await;
    assert_eq!(
        project_v3.revisions.iter().find(|r| r.id == v3).unwrap().captions[0].text,
        "人工改字内容"
    );

    // Retranscribe again and build a new index from v3; old snapshot/history unaffected.
    let transcript2 = build_transcript(&fx, "重转录正文").await;
    write_cache(&fx, &config, Some("zh"), &transcript2).await;
    let built_v3 = build_index(&fx, "idx-manual-v3", "v3", Some("zh"), &config).await;
    register_built_speech_index(&fx.workspace, built_v3).expect("register new index v3");
    assert_eq!(fx.state(v3).await.expect("state after reindex").manual_caption_edits[0].text, "人工改字内容");

    // Speech edit cutting through the manual caption is rejected zero-write.
    let baseline_project = fx.project_bytes().await;
    let baseline_protection = fx.protection_bytes().await.expect("protection");
    let speech_cut_caption = speech_request(&fx, "idx-manual-v3", &v3.to_string(), "speech-cut-manual", json!([
        {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w2"}
    ]));
    let error = submit_speech_edit_value(&fx.workspace, &speech_cut_caption)
        .await
        .expect_err("cut through manual caption must reject");
    assert_speech_locked(&error, None);
    assert_eq!(fx.version_count().await, 3);
    assert_eq!(fx.project_bytes().await, baseline_project);
    assert_eq!(fx.protection_bytes().await.expect("protection"), baseline_protection);
}

// ---------------------------------------------------------------------------
// C02 index / T29 speech cross-entry lock and reindex
// ---------------------------------------------------------------------------

async fn build_transcript(_fx: &Fx, source_delta: &str) -> Transcript {
    let rate = rate25();
    let total_frames = 200;
    let mut segment_text = format!("开头保护词后续{}", source_delta);
    // Keep transcript model text distinctive while preserving frame-aligned words.
    if source_delta.len() > 6 {
        segment_text = "开头保护词后续".into();
    }
    let _ = &mut segment_text;
    Transcript {
        engine: "whisper-cli".into(),
        language: Some("zh".into()),
        duration_ms: duration_ms_for(rate, total_frames),
        segments: vec![
            segment_spec(
                rate,
                total_frames,
                1,
                10,
                50,
                "开头保护词后续",
                &[
                    (14, 22, "开头"),
                    (22, 30, "保护"),
                    (30, 38, "词后"),
                    (38, 46, "续"),
                ],
            ),
            segment_spec(
                rate,
                total_frames,
                2,
                60,
                120,
                "第二段后续内容",
                &[
                    (64, 76, "第二"),
                    (76, 88, "段后"),
                    (88, 100, "续内"),
                    (100, 112, "容"),
                ],
            ),
        ],
    }
}

fn duration_ms_for(rate: Rate, total_frames: i64) -> u32 {
    ((total_frames as f64 / rate.native_fps()) * 1000.0).round() as u32
}

fn ms_to_frame_local(ms: u32, rate: Rate, total_frames: i64) -> i64 {
    let f = ((f64::from(ms) / 1000.0) * rate.native_fps()).round() as i64;
    f.clamp(0, total_frames)
}

fn boundary_ms(target_frame: i64, rate: Rate, total_frames: i64) -> u32 {
    if target_frame <= 0 {
        return 0;
    }
    if target_frame >= total_frames {
        return duration_ms_for(rate, total_frames);
    }
    let center = ((target_frame as f64) * 1000.0 * f64::from(rate.den)
        / f64::from(rate.num))
        .round() as i64;
    for delta in -4..=4 {
        let candidate = center + delta;
        if candidate <= 0 {
            continue;
        }
        let ms = candidate as u32;
        if ms_to_frame_local(ms, rate, total_frames) == target_frame {
            return ms;
        }
    }
    panic!("no ms boundary maps to frame {target_frame}");
}

fn segment_spec(
    rate: Rate,
    total_frames: i64,
    id: usize,
    start_frame: i64,
    end_frame: i64,
    text: &str,
    words: &[(i64, i64, &str)],
) -> TranscriptSegment {
    let start_ms = boundary_ms(start_frame, rate, total_frames);
    let end_ms = boundary_ms(end_frame, rate, total_frames).max(start_ms + 1);
    let words = words
        .iter()
        .map(|(ws, we, word)| {
            let w_start = boundary_ms(*ws, rate, total_frames);
            let w_end = boundary_ms(*we, rate, total_frames).max(w_start + 1);
            TranscriptWord {
                word: (*word).to_owned(),
                start_ms: w_start,
                end_ms: w_end,
                start_frame: *ws,
                end_frame: *we,
            }
        })
        .collect();
    TranscriptSegment {
        id,
        start_ms,
        end_ms,
        start_frame,
        end_frame,
        text: text.to_owned(),
        words,
    }
}

async fn write_cache(fx: &Fx, config: &LocalBackendConfig, language: Option<&str>, transcript: &Transcript) {
    let project = fx.workspace.snapshot().await;
    let asset = project.asset(fx.asset_id).expect("asset");
    let binding = SourceBindingInput::for_asset(asset.id);
    let identity = TranscriptIdentity::resolve(
        &fx.workspace.source_path(asset),
        rate25(),
        asset.frames,
        language,
        &binding,
        &TranscribePolicy::local_only(),
        config,
        None,
        &CancellationToken::new(),
    )
    .await
    .expect("resolve transcript identity");
    write_verified_transcript(
        &fx.workspace.asset_transcript_path(asset.id),
        identity.key(),
        transcript,
    )
    .await
    .expect("write verified transcript");
}

async fn build_index(
    fx: &Fx,
    snapshot_id: &str,
    revision: &str,
    language: Option<&str>,
    config: &LocalBackendConfig,
) -> cutline::application::speech::index::BuiltSpeechIndex {
    let request = SpeechIndexBuildRequest {
        snapshot_id: snapshot_id.into(),
        project_id: fx.project_id,
        revision: revision.into(),
        language: language.map(str::to_owned),
        policy: TranscribePolicy::local_only(),
        backend: config.clone(),
    };
    build_speech_index_from_revision(&fx.workspace, &request, None, &CancellationToken::new())
        .await
        .expect("build speech index")
}

fn speech_request(
    fx: &Fx,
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

#[tokio::test]
async fn speech_old_snapshot_and_reindex_use_current_protection_and_reject_zero_write() {
    let fx = Fx::new("口播跨索引保护", false).await;
    let config = LocalBackendConfig {
        python: None,
        whisper_cpp: Some(PathBuf::from("/nonexistent/fake-whisper-cli")),
        openai_whisper: None,
        whisper_model: Some(fx.model_path.to_string_lossy().into_owned()),
        model_version_override: Some("fake-model-v1".into()),
        params: BTreeMap::new(),
    };
    let transcript = build_transcript(&fx, "v1").await;
    write_cache(&fx, &config, Some("zh"), &transcript).await;
    let built = build_index(&fx, "idx-speech-v1", "v1", Some("zh"), &config).await;
    register_built_speech_index(&fx.workspace, built).expect("register speech index");

    // Lock source words w1..w2 through the speech index document.
    let locked = protection::lock_protection(
        &fx.workspace,
        lock_request(
            fx.project_id,
            "v1",
            "lock-words",
            ProtectionObjectInput::WordRange {
                snapshot_id: "idx-speech-v1".into(),
                clip: "c1".into(),
                sentence: "s1".into(),
                first: "w1".into(),
                last_inclusive: "w2".into(),
            },
        ),
    )
    .await
    .expect("lock speech word range");
    let target = &locked.targets[0];
    assert_eq!(target.kind, ProtectionTargetKind::Word);
    assert_eq!(target.sentence_id.as_deref(), Some("s1"));
    assert_eq!(target.word_ids, vec!["w1".to_string(), "w2".to_string()]);
    assert_eq!(target.snapshot_id.as_deref(), Some("idx-speech-v1"));
    assert_eq!(target.source_range, protection::ProtectionRange::new(14, 30));
    assert_eq!(target.timeline_range, protection::ProtectionRange::new(4, 20));

    let baseline_project = fx.project_bytes().await;
    let baseline_protection = fx.protection_bytes().await.expect("protection");
    let baseline_count = fx.version_count().await;

    // Old snapshot (registered before lock) submitting a locked deletion is rejected.
    let locked_edit = speech_request(&fx, "idx-speech-v1", &fx.v1.to_string(), "speech-old-snapshot", json!([
        {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w2"}
    ]));
    let error = submit_speech_edit_value(&fx.workspace, &locked_edit)
        .await
        .expect_err("old snapshot must be revalidated");
    assert_speech_locked(&error, Some("locked_source_range_removed"));
    assert_eq!(error.context["object"]["clip_id"], json!(fx.c1.to_string()));
    assert_eq!(error.context["object"]["source_range"]["start_frame"], json!(14));
    assert_eq!(error.context["object"]["source_range"]["end_frame"], json!(30));
    assert_eq!(fx.version_count().await, baseline_count);
    assert_eq!(fx.project_bytes().await, baseline_project);
    assert_eq!(fx.protection_bytes().await.expect("protection"), baseline_protection);

    // Later unrelated word deletion on c2 succeeds and projects the lock.
    let later = speech_request(&fx, "idx-speech-v1", &fx.v1.to_string(), "speech-later", json!([
        {"op": "remove_words", "clip": "c2", "first": "w7", "last_inclusive": "w8"}
    ]));
    let outcome: SpeechSubmitOutcome = submit_speech_edit_value(&fx.workspace, &later)
        .await
        .expect("later speech edit allowed");
    assert!(!outcome.replayed);
    let v2 = outcome.revision_id;
    let state_v2 = fx.state(v2).await.expect("v2 state");
    assert_eq!(state_v2.locks.len(), 1);
    assert_eq!(state_v2.locks[0].targets[0].source_range, protection::ProtectionRange::new(14, 30));

    // Build and register a brand-new index for v2; changing the index must not remove protection.
    let built_v2 = build_index(&fx, "idx-speech-v2", "v2", Some("zh"), &config).await;
    register_built_speech_index(&fx.workspace, built_v2).expect("register v2 index");
    let baseline_project = fx.project_bytes().await;
    let baseline_protection = fx.protection_bytes().await.expect("protection");
    let reindexed_locked = speech_request(&fx, "idx-speech-v2", &v2.to_string(), "speech-reindexed-locked", json!([
        {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w2"}
    ]));
    let error = submit_speech_edit_value(&fx.workspace, &reindexed_locked)
        .await
        .expect_err("new index cannot bypass persisted lock");
    assert_speech_locked(&error, Some("locked_source_range_removed"));
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.project_bytes().await, baseline_project);
    assert_eq!(fx.protection_bytes().await.expect("protection"), baseline_protection);

    // Committed request replay after lock/reindex still returns original revision.
    let replay = submit_speech_edit_value(&fx.workspace, &later)
        .await
        .expect("speech replay");
    assert!(replay.replayed);
    assert_eq!(replay.revision_id, v2);
    assert_eq!(fx.version_count().await, 2);

    // Unlock the projected lock on v2 via the original word object; then the same
    // newly indexed edit succeeds.
    let unlocked = protection::unlock_protection(
        &fx.workspace,
        lock_request(
            fx.project_id,
            "v2",
            "unlock-words-v2",
            ProtectionObjectInput::WordRange {
                snapshot_id: "idx-speech-v2".into(),
                clip: "c1".into(),
                sentence: "s1".into(),
                first: "w1".into(),
                last_inclusive: "w2".into(),
            },
        ),
    )
    .await
    .expect("unlock word range at v2");
    assert_eq!(unlocked.unlocked_lock_id, locked.lock_id);
    assert_eq!(fx.state(v2).await.expect("v2").locks.len(), 0);
    let unlocked_edit = speech_request(&fx, "idx-speech-v2", &v2.to_string(), "speech-after-unlock", json!([
        {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w2"}
    ]));
    let after = submit_speech_edit_value(&fx.workspace, &unlocked_edit)
        .await
        .expect("edit after unlock");
    assert!(!after.replayed);
    assert_eq!(fx.version_count().await, 3);
    assert_eq!(fx.state(after.revision_id).await.expect("v3").locks.len(), 0);
}

// ---------------------------------------------------------------------------
// Request identity, replay, concurrency, branch/unlock projection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lock_request_replay_conflict_concurrent_unlock_and_linearizable_commit() {
    let fx = Fx::new("并发锁与重放", false).await;
    let request = lock_request(fx.project_id, "v1", "lock-replay", range_object(fx.c1, 0, 10));
    let first = protection::lock_protection(&fx.workspace, request.clone())
        .await
        .expect("first lock");
    let replay = protection::lock_protection(&fx.workspace, request.clone())
        .await
        .expect("lock replay");
    assert!(replay.replayed);
    assert_eq!(replay.lock_id, first.lock_id);
    assert_eq!(fx.state(fx.v1).await.expect("state").locks.len(), 1);

    // Same request_id, different object -> request_conflict zero write.
    let conflict = lock_request(
        fx.project_id,
        "v1",
        "lock-replay",
        range_object(fx.c1, 20, 30),
    );
    let error = protection::lock_protection(&fx.workspace, conflict)
        .await
        .expect_err("same id different lock object");
    assert_eq!(error.code, ProtectionErrorCode::RequestConflict);
    assert_eq!(error.context["reason"], "request_id_reused_with_different_content");
    assert_eq!(fx.state(fx.v1).await.expect("state").locks.len(), 1);

    // Two different unlock request_ids race; exactly one succeeds under the lock.
    let unlock_a = protection::unlock_protection(
        &fx.workspace,
        lock_request(fx.project_id, "v1", "unlock-a", range_object(fx.c1, 0, 10)),
    );
    let unlock_b = protection::unlock_protection(
        &fx.workspace,
        lock_request(fx.project_id, "v1", "unlock-b", range_object(fx.c1, 0, 10)),
    );
    let (result_a, result_b) = tokio::join!(unlock_a, unlock_b);
    let successes = [result_a.is_ok(), result_b.is_ok()].into_iter().filter(|ok| *ok).count();
    assert_eq!(successes, 1, "one unlock wins: {result_a:?} / {result_b:?}");
    let loser = if let Err(error) = result_a {
        error
    } else {
        result_b.expect_err("other unlock")
    };
    assert_eq!(loser.code, ProtectionErrorCode::NotLocked);
    assert_eq!(fx.state(fx.v1).await.expect("state").locks.len(), 0);

    // Replaying original lock request returns original lock id without re-locking.
    let replay_after_unlock = protection::lock_protection(&fx.workspace, request)
        .await
        .expect("replay after unlock");
    assert!(replay_after_unlock.replayed);
    assert_eq!(replay_after_unlock.lock_id, first.lock_id);
    assert_eq!(fx.state(fx.v1).await.expect("state").locks.len(), 0);

    // Concurrent unlock and locked edit are linearizable: either edit commits
    // only after unlock (v2 no lock), or edit is rejected and unlock leaves v1.
    lock_range(&fx, "v1", "lock-race-2", fx.c1, 0, 10).await;
    let edit = edit_input(
        fx.project_id,
        "race-edit",
        "v1",
        json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 6}]}),
    );
    let unlock_fut = protection::unlock_protection(
        &fx.workspace,
        lock_request(fx.project_id, "v1", "unlock-race", range_object(fx.c1, 0, 10)),
    );
    let edit_fut = apply(&fx, edit);
    let (unlock_result, edit_result) = tokio::join!(unlock_fut, edit_fut);
    assert!(unlock_result.is_ok(), "unlock should succeed once: {unlock_result:?}");
    let project = fx.workspace.snapshot().await;
    if edit_result.is_ok() {
        assert_eq!(project.revisions.len(), 2);
        assert_eq!(project.current, Some(edit_result.unwrap().commit.revision_id));
        assert_eq!(fx.state(project.current.unwrap()).await.expect("v2").locks.len(), 0);
    } else {
        assert_eq!(project.revisions.len(), 1);
        assert_eq!(project.current, Some(fx.v1));
        assert_eq!(fx.state(fx.v1).await.expect("v1").locks.len(), 0);
    }
}

#[tokio::test]
async fn version_branch_activate_and_unlock_projection_semantics() {
    let fx = Fx::new("版本分支解锁投影", false).await;
    let locked = lock_range(&fx, "v1", "branch-lock", fx.c1, 0, 10).await;

    // v2 from v1 with unrelated later edit inherits the lock.
    let v2 = apply(
        &fx,
        edit_input(
            fx.project_id,
            "branch-v2",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 75}]}),
        ),
    )
    .await
    .expect("v2")
    .commit
    .revision_id;
    // Activate v1 and create a second branch v3; both children inherit lock.
    fx.workspace
        .update(|project| {
            project.current = Some(fx.v1);
            Ok(())
        })
        .await
        .expect("activate v1");
    let v3 = apply(
        &fx,
        edit_input(
            fx.project_id,
            "branch-v3",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 60, "end_frame": 65}]}),
        ),
    )
    .await
    .expect("v3")
    .commit
    .revision_id;
    assert_eq!(fx.state(v2).await.expect("v2").locks.len(), 1);
    assert_eq!(fx.state(v3).await.expect("v3").locks.len(), 1);

    // Unlock on v2 only affects v2 and its future descendants; v3 remains locked.
    let unlocked = protection::unlock_protection(
        &fx.workspace,
        lock_request(fx.project_id, "v2", "unlock-v2", range_object(fx.c1, 0, 10)),
    )
    .await
    .expect("unlock v2 only");
    assert_eq!(unlocked.unlocked_lock_id, locked.lock_id);
    assert_eq!(fx.state(fx.v1).await.expect("v1").locks.len(), 1);
    assert_eq!(fx.state(v2).await.expect("v2").locks.len(), 0);
    assert_eq!(fx.state(v3).await.expect("v3").locks.len(), 1);

    // v3 still rejects locked deletion; activate v2 allows it.
    fx.workspace
        .update(|project| {
            project.current = Some(v3);
            Ok(())
        })
        .await
        .expect("activate v3");
    let error = apply(
        &fx,
        edit_input(
            fx.project_id,
            "branch-v3-locked",
            "v3",
            json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 5}]}),
        ),
    )
    .await
    .expect_err("v3 branch remains locked");
    assert_locked(&error, "locked_source_range_removed");
    fx.workspace
        .update(|project| {
            project.current = Some(v2);
            Ok(())
        })
        .await
        .expect("activate v2");
    apply(
        &fx,
        edit_input(
            fx.project_id,
            "branch-v2-unlocked",
            "v2",
            json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 5}]}),
        ),
    )
    .await
    .expect("v2 unlocked edit commits");
    // v1 remains read-only locked if activated again.
    fx.workspace
        .update(|project| {
            project.current = Some(fx.v1);
            Ok(())
        })
        .await
        .expect("activate v1 again");
    let error = apply(
        &fx,
        edit_input(
            fx.project_id,
            "branch-v1-locked",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 5}]}),
        ),
    )
    .await
    .expect_err("v1 lock intact");
    assert_locked(&error, "locked_source_range_removed");
}

// ---------------------------------------------------------------------------
// Corruption / inconsistency detection, repair, unrepairable projection
// ---------------------------------------------------------------------------

fn write_valid_file_both(fx: &Fx, file: &protection::ProtectionFile) {
    let mut file = file.clone();
    file.checksum = protection::protection_checksum(&file).expect("checksum");
    let mut bytes = serde_json::to_vec_pretty(&file).expect("serialize protection");
    bytes.push(b'\n');
    fs::write(fx.protection_path(), &bytes).expect("write main file");
    fs::write(fx.protection_backup_path(), &bytes).expect("write backup file");
}

#[tokio::test]
async fn corrupt_and_inconsistent_protection_detected_repaired_and_unprojectable_preserved() {
    let fx = Fx::new("保护记录修复", false).await;
    lock_range(&fx, "v1", "repair-lock", fx.c1, 0, 10).await;
    let _v2 = apply(
        &fx,
        edit_input(
            fx.project_id,
            "repair-v2",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 75}]}),
        ),
    )
    .await
    .expect("v2")
    .commit
    .revision_id;
    let _v3 = apply(
        &fx,
        edit_input(
            fx.project_id,
            "repair-v3",
            "v2",
            json!({"operations": [{"op": "remove_range", "start_frame": 75, "end_frame": 80}]}),
        ),
    )
    .await
    .expect("v3")
    .commit
    .revision_id;

    // 1a. Main file deleted while backup survives: not a legacy project;
    // risky write refused until repair restores main from backup.
    fs::remove_file(fx.protection_path()).expect("remove main only");
    let baseline_project = fx.project_bytes().await;
    let baseline_count = fx.version_count().await;
    let error = apply(
        &fx,
        edit_input(
            fx.project_id,
            "missing-main-blocked",
            "v3",
            json!({"operations": [{"op": "remove_range", "start_frame": 60, "end_frame": 65}]}),
        ),
    )
    .await
    .expect_err("missing main with backup must block risky write");
    assert_eq!(error.details["protection_code"], json!("corrupt_protection"));
    assert_eq!(fx.version_count().await, baseline_count);
    assert_eq!(fx.project_bytes().await, baseline_project);
    let repaired = protection::repair_protection(&fx.workspace)
        .await
        .expect("repair missing main from backup");
    assert!(repaired.repaired);
    assert!(repaired.restored_from_backup);
    assert!(fx.protection_path().exists());

    // 1. Corrupt main protection file: detected, risky write refused, backup repairs.
    fs::write(fx.protection_path(), b"{not-json").expect("corrupt main");
    let error = protection::load_protection_file(&fx.workspace).expect_err("corrupt detected");
    assert_eq!(error.code, ProtectionErrorCode::CorruptProtection);
    let baseline_project = fx.project_bytes().await;
    let baseline_count = fx.version_count().await;
    let error = apply(
        &fx,
        edit_input(
            fx.project_id,
            "corrupt-blocked",
            "v3",
            json!({"operations": [{"op": "remove_range", "start_frame": 80, "end_frame": 85}]}),
        ),
    )
    .await
    .expect_err("corrupt protection blocks risky write");
    assert_eq!(error.details["protection_code"], json!("corrupt_protection"));
    assert_eq!(fx.version_count().await, baseline_count);
    assert_eq!(fx.project_bytes().await, baseline_project);
    let repaired = protection::repair_protection(&fx.workspace)
        .await
        .expect("repair from backup");
    assert!(repaired.had_protection);
    assert!(repaired.repaired);
    assert!(repaired.restored_from_backup);
    let v4 = apply(
        &fx,
        edit_input(
            fx.project_id,
            "after-corrupt-repair",
            "v3",
            json!({"operations": [{"op": "remove_range", "start_frame": 80, "end_frame": 85}]}),
        ),
    )
    .await
    .expect("edit after repair")
    .commit
    .revision_id;
    assert_eq!(fx.state(v4).await.expect("v4").locks.len(), 1);

    // 2. Valid-checksum but inconsistent file (missing v4 state): detected and repaired.
    let mut file = protection::load_protection_file(&fx.workspace)
        .expect("load")
        .expect("file");
    assert!(file.revisions.remove(&v4).is_some());
    write_valid_file_both(&fx, &file);
    let project = fx.workspace.snapshot().await;
    let error = protection::validate_protection_consistency(&fx.workspace, &project)
        .expect_err("missing revision state detected");
    assert_eq!(error.code, ProtectionErrorCode::ProtectionInconsistent);
    assert_eq!(error.context["repairable"], json!(true));
    assert_eq!(error.context["missing_revisions"], json!([v4]));
    let baseline_project = fx.project_bytes().await;
    let error = apply(
        &fx,
        edit_input(
            fx.project_id,
            "inconsistent-blocked",
            "v4",
            json!({"operations": [{"op": "remove_range", "start_frame": 55, "end_frame": 60}]}),
        ),
    )
    .await
    .expect_err("inconsistent protection blocks risky write");
    assert_eq!(error.details["protection_code"], json!("protection_inconsistent"));
    assert_eq!(fx.version_count().await, 4);
    assert_eq!(fx.project_bytes().await, baseline_project);
    let repaired = protection::repair_protection(&fx.workspace)
        .await
        .expect("repair missing state");
    assert!(repaired.repaired);
    assert!(repaired.repaired_revisions.contains(&v4));
    assert!(!repaired.restored_from_backup);
    let v5 = apply(
        &fx,
        edit_input(
            fx.project_id,
            "after-inconsistent-repair",
            "v4",
            json!({"operations": [{"op": "remove_range", "start_frame": 55, "end_frame": 60}]}),
        ),
    )
    .await
    .expect("edit after state repair")
    .commit
    .revision_id;
    assert_eq!(fx.state(v5).await.expect("v5").locks.len(), 1);

    // 3. Simulate a commit that bypassed protection and removed the locked clip:
    // repair must refuse to silently drop the lock and preserve original files.
    let project = fx.workspace.snapshot().await;
    let baseline = project.revisions.iter().find(|r| r.id == v5).expect("v5").clone();
    let bad_id = Uuid::new_v4();
    let bad = Revision {
        id: bad_id,
        number: project.revisions.len() + 1,
        parent: Some(v5),
        actor: "external".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![clip(fx.c2, fx.asset_id, 0, 60, 120)],
        frames: 60,
        ..baseline.clone()
    };
    fx.workspace
        .update(|project| {
            project.revisions.push(bad);
            project.current = Some(bad_id);
            Ok(())
        })
        .await
        .expect("inject bypass revision");
    let project_bytes = fx.project_bytes().await;
    let protection_bytes = fs::read(fx.protection_path()).expect("protection bytes");
    let error = protection::repair_protection(&fx.workspace)
        .await
        .expect_err("unprojectable bypass must not repair by dropping lock");
    assert_eq!(error.code, ProtectionErrorCode::UnrepairableProtection);
    assert_eq!(error.context["reason"], json!("locked_clip_instance_missing"));
    assert_eq!(error.context["repairable"], json!(false));
    assert_eq!(fx.project_bytes().await, project_bytes);
    assert_eq!(fs::read(fx.protection_path()).expect("bytes"), protection_bytes);
    // Risky write remains refused before repair.
    let error = apply(
        &fx,
        edit_input(
            fx.project_id,
            "unrepairable-blocked",
            "v6",
            json!({"operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}]}),
        ),
    )
    .await
    .expect_err("risky write blocked while unrepairable");
    assert!(matches!(
        error.details["protection_code"].as_str(),
        Some("unrepairable_protection") | Some("protection_inconsistent")
    ));
    assert_eq!(fx.project_bytes().await, project_bytes);
}

// ---------------------------------------------------------------------------
// HTTP routes: lock/unlock/get/repair/activate/manual /edits structured errors
// ---------------------------------------------------------------------------

struct HttpFx {
    _temp: TempDir,
    port: u16,
    router: Router,
    workspace: Arc<Workspace>,
    project_id: Uuid,
    c1: Uuid,
    c2: Uuid,
    data_dir: PathBuf,
}

async fn http_fixture(name: &str) -> HttpFx {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let store = open_store_retry(&data_dir).await;
    let created = store.create(name.into()).await.expect("create");
    let workspace = store.get(created.id).await.expect("workspace");
    let project_id = created.id;
    let asset_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let v1 = Uuid::new_v4();
    let revision = Revision {
        id: v1,
        number: 1,
        parent: None,
        actor: "test".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![
            clip(c1, asset_id, 0, 10, 50),
            clip(c2, asset_id, 40, 60, 120),
        ],
        rate: rate25(),
        width: 1280,
        height: 720,
        frames: 100,
        focus_frame: 0,
        mix: Mix::default(),
        overlays: Vec::new(),
        captions: vec![caption(Uuid::new_v4(), 12, 22, "HTTP字幕")],
    };
    workspace
        .update(|project| {
            project.rate = Some(rate25());
            project.assets = vec![asset(asset_id, 200)];
            project.revisions = vec![revision];
            project.current = Some(v1);
            Ok(())
        })
        .await
        .expect("seed http project");
    let port = 41_951;
    let app = Arc::new(api::App {
        store,
        engines: engines(),
        health: EngineStatus { filmcraft: false, ffmpeg: true, ffprobe: true },
        provider: tokio::sync::RwLock::new(provider()),
        pi: None,
    });
    let router = api::routes(app, port);
    HttpFx {
        _temp: temp,
        port,
        router,
        workspace,
        project_id,
        c1,
        c2,
        data_dir,
    }
}

async fn send_json(router: &Router, port: u16, method: &str, path: &str, body: Option<&Value>) -> (StatusCode, Value, String) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, format!("127.0.0.1:{port}"))
        .header("x-cutline-client", "local");
    if method != "GET" {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let request = builder
        .body(match body {
            Some(value) => Body::from(serde_json::to_vec(value).expect("json")),
            None => Body::empty(),
        })
        .expect("request");
    let response = router.clone().oneshot(request).await.expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body")
        .to_vec();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value, text)
}

#[tokio::test]
async fn http_lock_unlock_activate_manual_edit_and_structured_errors() {
    let fx = http_fixture("HTTP保护入口").await;
    let v1 = fx.workspace.snapshot().await.current.expect("v1");
    let lock_body = json!({
        "project_id": fx.project_id.to_string(),
        "expected_revision": "v1",
        "request_id": "http-lock-1",
        "object": {"kind": "range", "clip": fx.c1.to_string(), "start_frame": 0, "end_frame": 10}
    });
    let path = format!("/api/projects/{}/protections/locks", fx.project_id);
    let (status, outcome, text) = send_json(&fx.router, fx.port, "POST", &path, Some(&lock_body)).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert!(!text.contains(fx.workspace.dir.to_string_lossy().as_ref()), "path leak: {text}");
    let lock_id = outcome["lock_id"].as_str().expect("lock id");
    // Replay same request_id returns same lock and 200.
    let (status, replay, _) = send_json(&fx.router, fx.port, "POST", &path, Some(&lock_body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay["replayed"], json!(true));
    assert_eq!(replay["lock_id"], json!(lock_id));
    // Same request_id different object -> 409 request_conflict structured.
    let mut conflict_body = lock_body.clone();
    conflict_body["object"]["start_frame"] = json!(20);
    conflict_body["object"]["end_frame"] = json!(30);
    let (status, conflict, text) = send_json(&fx.router, fx.port, "POST", &path, Some(&conflict_body)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    assert_eq!(conflict["ok"], json!(false));
    assert_eq!(conflict["error"]["code"], json!("request_conflict"));
    assert!(!text.contains(fx.workspace.dir.to_string_lossy().as_ref()), "path leak: {text}");

    // GET protections returns persisted record.
    let get_path = format!("/api/projects/{}/protections", fx.project_id);
    let (status, listed, text) = send_json(&fx.router, fx.port, "GET", &get_path, None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(listed["project_id"], json!(fx.project_id.to_string()));
    assert_eq!(listed["protection"]["revisions"][v1.to_string()]["locks"].as_array().unwrap().len(), 1);

    // Manual /edits against locked range rejects before begin: zero version/project bytes.
    let baseline_project = fs::read(fx.workspace.dir.join("project.json")).expect("project bytes");
    let edit_path = format!("/api/projects/{}/edits", fx.project_id);
    let manual_edit = json!({
        "expected_revision": v1.to_string(),
        "action": "remove_range",
        "selection": {
            "revision_id": v1.to_string(),
            "start_frame": 2,
            "end_frame": 8,
            "clip_id": fx.c1.to_string()
        }
    });
    let (status, _error, text) = send_json(&fx.router, fx.port, "POST", &edit_path, Some(&manual_edit)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    assert!(text.contains("locked_source_range_removed"), "{text}");
    assert!(text.contains(&fx.c1.to_string()), "{text}");
    assert_eq!(fx.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fs::read(fx.workspace.dir.join("project.json")).expect("bytes"), baseline_project);
    assert!(!text.contains(fx.workspace.dir.to_string_lossy().as_ref()), "path leak: {text}");

    // Activate succeeds with consistent protections and preserves lock.
    let activate_path = format!("/api/projects/{}/current", fx.project_id);
    let activate_body = json!({"expected_revision": v1.to_string(), "revision": v1.to_string()});
    let (status, activated, text) = send_json(&fx.router, fx.port, "POST", &activate_path, Some(&activate_body)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(activated["current"], json!(v1.to_string()));
    assert_eq!(
        fx.workspace.dir.join(protection::PROTECTION_FILE).is_file(),
        true
    );

    // Unlock via HTTP; replay idempotent; second unlock id not_locked.
    let unlock_path = format!("/api/projects/{}/protections/unlocks", fx.project_id);
    let unlock_body = json!({
        "project_id": fx.project_id.to_string(),
        "expected_revision": "v1",
        "request_id": "http-unlock-1",
        "object": {"kind": "range", "clip": fx.c1.to_string(), "start_frame": 0, "end_frame": 10}
    });
    let (status, unlocked, text) = send_json(&fx.router, fx.port, "POST", &unlock_path, Some(&unlock_body)).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert_eq!(unlocked["unlocked_lock_id"], json!(lock_id));
    let (status, replay, _) = send_json(&fx.router, fx.port, "POST", &unlock_path, Some(&unlock_body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay["replayed"], json!(true));
    let mut second = unlock_body.clone();
    second["request_id"] = json!("http-unlock-2");
    let (status, err, _) = send_json(&fx.router, fx.port, "POST", &unlock_path, Some(&second)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(err["error"]["code"], json!("not_locked"));

    // After unlock the same manual edit through direct plan/publish succeeds.
    let unlocked_project = fx.workspace.snapshot().await;
    let turn = Turn::new("解锁后手动编辑".into(), None, None);
    let planned = project::plan(
        &unlocked_project,
        &turn,
        Edit {
            expected_revision: Some("v1".into()),
            operations: vec![project::Operation::RemoveRange {
                start_frame: 2,
                end_frame: 8,
            }],
            mix: None,
            cue_ops: Vec::new(),
            source_gain_db: None,
            duck_music: None,
            canvas: None,
            overlays: None,
            overlay_ops: Vec::new(),
            captions: None,
            caption_ops: Vec::new(),
        },
    )
    .expect("plan after unlock");
    fx.workspace
        .begin(turn.clone(), CancellationToken::new())
        .await
        .expect("begin");
    let staged = tempfile::Builder::new()
        .prefix(".stage-http-")
        .tempdir_in(&fx.workspace.dir)
        .expect("stage");
    fx.workspace
        .publish(planned, staged)
        .await
        .expect("publish after unlock");
    let after_unlock = fx.workspace.snapshot().await;
    assert_eq!(after_unlock.revisions.len(), 2);
    let current_after = after_unlock.current.expect("current after publish");

    // Corrupt protection file blocks activate and repair endpoint restores it.
    fs::write(fx.workspace.dir.join(protection::PROTECTION_FILE), b"broken").expect("corrupt");
    let (status, err, text) = send_json(
        &fx.router,
        fx.port,
        "POST",
        &format!("/api/projects/{}/current", fx.project_id),
        Some(&json!({"expected_revision": current_after.to_string(), "revision": v1.to_string()})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    assert!(text.contains("corrupt_protection"), "{text}");
    let _ = err;
    let repair_path = format!("/api/projects/{}/protections/repair", fx.project_id);
    let (status, repaired, text) = send_json(&fx.router, fx.port, "POST", &repair_path, Some(&json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(repaired["repaired"], json!(true));
    assert_eq!(repaired["restored_from_backup"], json!(true));
    let _ = &fx.data_dir;
}

#[tokio::test]
async fn suppression_of_no_protection_http_and_concurrent_http_same_parent_still_work() {
    // Regression: HTTP lock endpoint on legacy project creates sidecar without
    // changing project.json bytes, and existing read routes keep working.
    let fx = http_fixture("HTTP无保护读取").await;
    let baseline = fs::read(fx.workspace.dir.join("project.json")).expect("project bytes");
    let source_before = fs::read(
        fx.workspace
            .dir
            .join("media")
            .join(format!("{}.mp4", fx.workspace.snapshot().await.assets[0].id)),
    )
    .unwrap_or_default();
    let lock_body = json!({
        "project_id": fx.project_id.to_string(),
        "expected_revision": "v1",
        "request_id": "http-lock-no-project-change",
        "object": {"kind": "clip", "clip": fx.c2.to_string()}
    });
    let path = format!("/api/projects/{}/protections/locks", fx.project_id);
    let (status, outcome, text) = send_json(&fx.router, fx.port, "POST", &path, Some(&lock_body)).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert_eq!(outcome["targets"][0]["kind"], json!("clip"));
    assert_eq!(fs::read(fx.workspace.dir.join("project.json")).expect("bytes"), baseline);
    // Locking a whole clip rejects even changing its speed; lock sidecar doesn't touch source.
    let error = protection::lock_protection(
        &fx.workspace,
        lock_request(fx.project_id, "v1", "dup-clip", ProtectionObjectInput::Clip {
            clip: fx.c2.to_string(),
        }),
    )
    .await
    .expect_err("duplicate clip lock rejected");
    assert_eq!(error.code, ProtectionErrorCode::AlreadyLocked);
    let source_after = fs::read(
        fx.workspace
            .dir
            .join("media")
            .join(format!("{}.mp4", fx.workspace.snapshot().await.assets[0].id)),
    )
    .unwrap_or_default();
    assert_eq!(source_before, source_after);
}

// ---------------------------------------------------------------------------
// Round 2: fail-closed protection repair and non-regular sidecar loading
// ---------------------------------------------------------------------------

async fn locked_fx(name: &str) -> Fx {
    let fx = Fx::new(name, false).await;
    lock_range(&fx, "v1", "lock-base", fx.c1, 0, 10).await;
    fx
}

fn backend_config(fx: &Fx) -> LocalBackendConfig {
    LocalBackendConfig {
        python: None,
        whisper_cpp: Some(PathBuf::from("/nonexistent/fake-whisper-cli")),
        openai_whisper: None,
        whisper_model: Some(fx.model_path.to_string_lossy().into_owned()),
        model_version_override: Some("fake-model-v1".into()),
        params: BTreeMap::new(),
    }
}

async fn assert_blocked_delete(fx: &Fx, label: &str) -> Value {
    let project_before = fx.project_bytes().await;
    let count_before = fx.version_count().await;
    let protection_before = fx.protection_bytes().await;
    let current = fx
        .workspace
        .snapshot()
        .await
        .current
        .expect("current revision");
    let error = apply(
        fx,
        edit_input(
            fx.project_id,
            &format!("blocked-{label}"),
            &current.to_string(),
            json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 8}]}),
        ),
    )
    .await
    .expect_err(label);
    assert_eq!(fx.version_count().await, count_before, "{label}: version changed");
    assert_eq!(fx.project_bytes().await, project_before, "{label}: project bytes changed");
    assert_eq!(fx.protection_bytes().await, protection_before, "{label}: protection bytes changed");
    let details = &error.details;
    assert!(
        details["protection_code"].as_str().is_some(),
        "{label}: missing protection_code: {error:?}"
    );
    details.clone()
}

#[tokio::test]
async fn repair_fail_closed_missing_ancestor_and_leaf_lock_and_normal_gc() {
    // Case 1 (reviewer counterexample 1): lock created on v2, v3 inherited it,
    // then v2 state is removed while v3 state still saves the active lock.
    let fx = Fx::new("修复缺祖先 fail closed", false).await;
    let v2 = apply(
        &fx,
        edit_input(
            fx.project_id,
            "r2-v2",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 75}]}),
        ),
    )
    .await
    .expect("v2")
    .commit
    .revision_id;
    let lock = lock_range(&fx, "v2", "r2-lock-v2", fx.c1, 0, 10).await;
    let v3 = apply(
        &fx,
        edit_input(
            fx.project_id,
            "r2-v3",
            "v2",
            json!({"operations": [{"op": "remove_range", "start_frame": 75, "end_frame": 80}]}),
        ),
    )
    .await
    .expect("v3")
    .commit
    .revision_id;
    let original_file = protection::load_protection_file(&fx.workspace)
        .expect("load")
        .expect("file");
    assert_eq!(original_file.revisions[&v3].locks.len(), 1);
    assert_eq!(original_file.revisions[&v3].locks[0].lock_id, lock.lock_id);

    let mut missing_ancestor = original_file.clone();
    missing_ancestor.revisions.remove(&v2);
    write_valid_file_both(&fx, &missing_ancestor);
    let project = fx.workspace.snapshot().await;
    let consistency_error =
        protection::validate_protection_consistency(&fx.workspace, &project)
            .expect_err("missing ancestor state detected");
    assert_eq!(consistency_error.code, ProtectionErrorCode::ProtectionInconsistent);
    assert_eq!(consistency_error.context["missing_revisions"], json!([v2]));

    let main_before = fs::read(fx.protection_path()).expect("main bytes");
    let backup_before = fs::read(fx.protection_backup_path()).expect("backup bytes");
    let project_before = fx.project_bytes().await;
    let details = assert_blocked_delete(&fx, "missing-ancestor-delete").await;
    assert_eq!(details["protection_code"], json!("protection_inconsistent"));
    let repair_error = protection::repair_protection(&fx.workspace)
        .await
        .expect_err("repair must not drop saved child lock");
    assert_eq!(
        repair_error.code,
        ProtectionErrorCode::UnrepairableProtection,
        "{repair_error:?}"
    );
    assert_eq!(repair_error.context["repairable"], json!(false));
    assert_eq!(
        repair_error.context["reason"],
        json!("missing_revision_has_protection_requests")
    );
    assert_eq!(fs::read(fx.protection_path()).expect("main bytes"), main_before);
    assert_eq!(fs::read(fx.protection_backup_path()).expect("backup bytes"), backup_before);
    assert_eq!(fx.project_bytes().await, project_before);
    let surviving = fx.state(v3).await.expect("v3 state still readable");
    assert_eq!(surviving.locks.len(), 1);
    assert_eq!(surviving.locks[0].lock_id, lock.lock_id);

    // Restart and a second repair still fail closed with the same protection.
    let fx = fx.reopen().await;
    let details = assert_blocked_delete(&fx, "after-reopen-delete").await;
    assert_eq!(details["protection_code"], json!("protection_inconsistent"));
    let repair_error = protection::repair_protection(&fx.workspace)
        .await
        .expect_err("second repair remains fail-closed");
    assert_eq!(repair_error.code, ProtectionErrorCode::UnrepairableProtection);
    assert_eq!(fs::read(fx.protection_path()).expect("main bytes"), main_before);
    assert_eq!(fs::read(fx.protection_backup_path()).expect("backup bytes"), backup_before);
    assert_eq!(fx.state(v3).await.expect("v3").locks.len(), 1);

    // Even without request ledger evidence, an existing child state with an
    // unexplained saved lock blocks repair rather than dropping it.
    let mut no_request_evidence = original_file.clone();
    no_request_evidence.revisions.remove(&v2);
    no_request_evidence
        .requests
        .retain(|_, record| record.revision_id != v2);
    write_valid_file_both(&fx, &no_request_evidence);
    let repair_error = protection::repair_protection(&fx.workspace)
        .await
        .expect_err("child saved lock evidence blocks repair");
    assert_eq!(repair_error.code, ProtectionErrorCode::UnrepairableProtection);
    assert_eq!(
        repair_error.context["reason"],
        json!("missing_ancestor_state_would_drop_saved_protection")
    );
    assert_eq!(fx.state(v3).await.expect("v3").locks.len(), 1);
    assert!(apply(
        &fx,
        edit_input(
            fx.project_id,
            "missing-ancestor-child-evidence-delete",
            "v3",
            json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 8}]}),
        ),
    )
    .await
    .is_err());
    assert_eq!(fx.version_count().await, 3);

    // Case 2: missing leaf state where the revision itself had a lock request.
    let fx_leaf = locked_fx("修复缺叶锁请求").await;
    let leaf_file = protection::load_protection_file(&fx_leaf.workspace)
        .expect("load")
        .expect("file");
    let mut missing_leaf = leaf_file.clone();
    missing_leaf.revisions.remove(&fx_leaf.v1);
    write_valid_file_both(&fx_leaf, &missing_leaf);
    let main_before = fs::read(fx_leaf.protection_path()).expect("main");
    let backup_before = fs::read(fx_leaf.protection_backup_path()).expect("backup");
    let repair_error = protection::repair_protection(&fx_leaf.workspace)
        .await
        .expect_err("missing leaf lock request blocks repair");
    assert_eq!(repair_error.code, ProtectionErrorCode::UnrepairableProtection);
    assert_eq!(
        repair_error.context["reason"],
        json!("missing_revision_has_protection_requests")
    );
    assert_eq!(fs::read(fx_leaf.protection_path()).expect("main"), main_before);
    assert_eq!(fs::read(fx_leaf.protection_backup_path()).expect("backup"), backup_before);
    assert_blocked_delete(&fx_leaf, "missing-leaf-delete").await;

    // Case 3: normal orphan GC still works and preserves active locks.
    let fx_gc = locked_fx("修复孤儿正常清理").await;
    let gc_file = protection::load_protection_file(&fx_gc.workspace)
        .expect("load")
        .expect("file");
    let orphan = Uuid::new_v4();
    let mut with_orphan = gc_file.clone();
    with_orphan.revisions.insert(
        orphan,
        protection::RevisionProtectionState {
            revision_id: orphan,
            parent: None,
            manual_capture_enabled: false,
            locks: Vec::new(),
            manual_caption_edits: Vec::new(),
            local_locks: Vec::new(),
            local_unlocks: Vec::new(),
        },
    );
    write_valid_file_both(&fx_gc, &with_orphan);
    let project = fx_gc.workspace.snapshot().await;
    let error = protection::validate_protection_consistency(&fx_gc.workspace, &project)
        .expect_err("orphan detected");
    assert_eq!(error.code, ProtectionErrorCode::ProtectionInconsistent);
    assert_eq!(error.context["orphan_revisions"], json!([orphan]));
    let repaired = protection::repair_protection(&fx_gc.workspace)
        .await
        .expect("orphan cleanup");
    assert!(repaired.repaired);
    assert!(!repaired.restored_from_backup);
    assert_eq!(repaired.pruned_orphan_revisions, vec![orphan]);
    assert!(protection::validate_protection_consistency(
        &fx_gc.workspace,
        &fx_gc.workspace.snapshot().await
    )
    .expect("consistent after GC")
    .is_some());
    assert_eq!(fx_gc.state(fx_gc.v1).await.expect("v1").locks.len(), 1);
    assert_blocked_delete(&fx_gc, "after-orphan-gc").await;

    // Case 4: stale valid backup missing a current revision is not trusted.
    let fx_stale = Fx::new("修复陈旧备份", false).await;
    let stale_v2 = apply(
        &fx_stale,
        edit_input(
            fx_stale.project_id,
            "stale-v2",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 75}]}),
        ),
    )
    .await
    .expect("v2")
    .commit
    .revision_id;
    lock_range(&fx_stale, "v2", "stale-lock", fx_stale.c1, 0, 10).await;
    let mut stale_backup = protection::load_protection_file(&fx_stale.workspace)
        .expect("load")
        .expect("file");
    stale_backup.revisions.remove(&stale_v2);
    stale_backup.checksum =
        protection::protection_checksum(&stale_backup).expect("stale checksum");
    let mut stale_bytes = serde_json::to_vec_pretty(&stale_backup).expect("serialize");
    stale_bytes.push(b'\n');
    fs::write(fx_stale.protection_backup_path(), &stale_bytes).expect("write stale backup");
    fs::write(fx_stale.protection_path(), b"{corrupt-main").expect("corrupt main");
    let repair_error = protection::repair_protection(&fx_stale.workspace)
        .await
        .expect_err("stale backup must not restore");
    assert_eq!(repair_error.code, ProtectionErrorCode::UnrepairableProtection);
    assert_eq!(
        repair_error.context["reason"],
        json!("stale_backup_missing_revision")
    );
    assert_eq!(
        repair_error.context["missing_revisions"],
        json!([stale_v2])
    );
    assert_eq!(
        fs::read(fx_stale.protection_path()).expect("main preserved"),
        b"{corrupt-main"
    );
    assert_eq!(
        fs::read(fx_stale.protection_backup_path()).expect("backup preserved"),
        stale_bytes
    );
}

#[cfg(unix)]
#[tokio::test]
async fn protection_file_loading_fails_closed_for_symlink_directory_unreadable_and_corrupt() {
    // 1. Main missing + backup symlink to valid bytes.
    {
        let fx = locked_fx("备份符号链接").await;
        let backup_bytes = fs::read(fx.protection_backup_path()).expect("backup bytes");
        let target = fx._temp.path().join("valid-backup-target.json");
        fs::write(&target, &backup_bytes).expect("write symlink target");
        fs::remove_file(fx.protection_path()).expect("remove main");
        fs::remove_file(fx.protection_backup_path()).expect("remove backup");
        symlink(&target, fx.protection_backup_path()).expect("symlink backup");
        let error = protection::load_protection_file(&fx.workspace)
            .expect_err("symlink backup must fail closed");
        assert_eq!(error.code, ProtectionErrorCode::CorruptProtection, "{error:?}");
        assert_eq!(error.context["reason"], json!("invalid_file_type"));
        let details = assert_blocked_delete(&fx, "symlink-backup").await;
        assert_eq!(details["protection_code"], json!("corrupt_protection"));
        let repair_error = protection::repair_protection(&fx.workspace)
            .await
            .expect_err("repair must preserve symlink backup");
        assert_eq!(repair_error.code, ProtectionErrorCode::CorruptProtection);
        assert!(!fx.protection_path().exists(), "main must not be created");
        assert!(
            fs::symlink_metadata(fx.protection_backup_path())
                .expect("backup metadata")
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&target).expect("target preserved"), backup_bytes);
    }
    // 2. Main missing + dangling symlink backup.
    {
        let fx = locked_fx("悬空符号链接").await;
        fs::remove_file(fx.protection_path()).expect("remove main");
        fs::remove_file(fx.protection_backup_path()).expect("remove backup");
        let dangling = fx._temp.path().join("does-not-exist.json");
        symlink(&dangling, fx.protection_backup_path()).expect("dangling symlink");
        let error = protection::load_protection_file(&fx.workspace)
            .expect_err("dangling symlink backup must fail closed");
        assert_eq!(error.code, ProtectionErrorCode::CorruptProtection);
        assert_eq!(error.context["reason"], json!("invalid_file_type"));
        assert_blocked_delete(&fx, "dangling-symlink").await;
        let _ = protection::repair_protection(&fx.workspace)
            .await
            .expect_err("repair must preserve dangling symlink");
        assert!(!fx.protection_path().exists());
        assert!(!dangling.exists());
        assert!(
            fs::symlink_metadata(fx.protection_backup_path())
                .expect("backup metadata")
                .file_type()
                .is_symlink()
        );
    }
    // 3. Main missing + backup is a directory.
    {
        let fx = locked_fx("备份目录").await;
        fs::remove_file(fx.protection_path()).expect("remove main");
        fs::remove_file(fx.protection_backup_path()).expect("remove backup");
        fs::create_dir(fx.protection_backup_path()).expect("backup dir");
        let sentinel = fx.protection_backup_path().join("keep.txt");
        fs::write(&sentinel, b"keep-sentinel").expect("sentinel");
        let error = protection::load_protection_file(&fx.workspace)
            .expect_err("directory backup must fail closed");
        assert_eq!(error.code, ProtectionErrorCode::CorruptProtection);
        assert_eq!(error.context["reason"], json!("invalid_file_type"));
        assert_blocked_delete(&fx, "directory-backup").await;
        let _ = protection::repair_protection(&fx.workspace)
            .await
            .expect_err("repair must preserve directory backup");
        assert!(!fx.protection_path().exists());
        assert!(fx.protection_backup_path().is_dir());
        assert_eq!(fs::read(&sentinel).expect("sentinel preserved"), b"keep-sentinel");
    }
    // 4. Main missing + unreadable regular backup.
    {
        let fx = locked_fx("备份不可读").await;
        let backup_bytes = fs::read(fx.protection_backup_path()).expect("backup bytes");
        fs::remove_file(fx.protection_path()).expect("remove main");
        fs::set_permissions(
            fx.protection_backup_path(),
            fs::Permissions::from_mode(0o000),
        )
        .expect("chmod backup 000");
        let readable = fs::read(fx.protection_backup_path()).is_ok();
        if !readable {
            let error = protection::load_protection_file(&fx.workspace)
                .expect_err("unreadable backup must fail closed");
            assert_eq!(error.code, ProtectionErrorCode::CorruptProtection);
            assert_eq!(error.context["reason"], json!("unreadable_file"));
            assert_blocked_delete(&fx, "unreadable-backup").await;
            let _ = protection::repair_protection(&fx.workspace)
                .await
                .expect_err("repair must preserve unreadable backup");
            assert!(!fx.protection_path().exists());
        }
        fs::set_permissions(
            fx.protection_backup_path(),
            fs::Permissions::from_mode(0o644),
        )
        .expect("restore perms");
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup bytes"), backup_bytes);
    }
    // 5. Main missing + corrupt/malformed regular backup.
    {
        let fx = locked_fx("备份损坏").await;
        fs::remove_file(fx.protection_path()).expect("remove main");
        fs::write(fx.protection_backup_path(), b"{}").expect("malformed backup");
        let error = protection::load_protection_file(&fx.workspace)
            .expect_err("corrupt backup must fail closed");
        assert_eq!(error.code, ProtectionErrorCode::CorruptProtection);
        assert_eq!(error.context["reason"], json!("main_and_backup_corrupt"));
        assert_eq!(error.context["repairable"], json!(false));
        let details = assert_blocked_delete(&fx, "corrupt-backup").await;
        assert_eq!(details["repairable"], json!(false));
        assert_eq!(details["repair_action"], json!("manual_repair_required"));
        let _ = protection::repair_protection(&fx.workspace)
            .await
            .expect_err("repair cannot recover from corrupt backup");
        assert!(!fx.protection_path().exists());
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup preserved"), b"{}");
    }
    // 6. Main corrupt regular + valid backup recovers by repair.
    {
        let fx = locked_fx("主损坏备份有效").await;
        let backup_before = fs::read(fx.protection_backup_path()).expect("backup");
        fs::write(fx.protection_path(), b"{corrupt-main").expect("corrupt main");
        let error = protection::load_protection_file(&fx.workspace)
            .expect_err("corrupt main detected");
        assert_eq!(error.code, ProtectionErrorCode::CorruptProtection);
        assert_eq!(error.context["repairable"], json!(true));
        let details = assert_blocked_delete(&fx, "corrupt-main-with-valid-backup").await;
        assert_eq!(details["protection_code"], json!("corrupt_protection"));
        assert_eq!(details["repairable"], json!(true));
        assert_eq!(details["repair_action"], json!("post_protections_repair"));
        let repaired = protection::repair_protection(&fx.workspace)
            .await
            .expect("repair from valid backup");
        assert!(repaired.repaired);
        assert!(repaired.restored_from_backup);
        assert_ne!(fs::read(fx.protection_path()).expect("restored main"), b"{corrupt-main");
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);
        let details = assert_blocked_delete(&fx, "after-main-restore").await;
        assert_eq!(details["protection_code"], json!("locked_region"));
    }
    // 7. Main valid + corrupt ordinary backup: main is authoritative, normal
    // edits continue, atomic commit/repair rebuilds backup, restart works.
    {
        let fx = locked_fx("主有效备份损坏").await;
        let main_before = fs::read(fx.protection_path()).expect("main bytes");
        fs::write(fx.protection_backup_path(), b"broken-backup").expect("corrupt backup");
        let loaded = protection::load_protection_file(&fx.workspace)
            .expect("valid main with corrupt backup must load")
            .expect("file");
        assert_eq!(loaded.project_id, fx.project_id);
        let v2 = apply(
            &fx,
            edit_input(
                fx.project_id,
                "edit-with-corrupt-backup",
                "v1",
                json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
            ),
        )
        .await
        .expect("valid main must allow unrelated edit with corrupt backup")
        .commit
        .revision_id;
        assert_eq!(fx.version_count().await, 2);
        let main_after_edit = fs::read(fx.protection_path()).expect("main after edit");
        let backup_after_edit = fs::read(fx.protection_backup_path()).expect("backup after edit");
        assert_eq!(main_after_edit, backup_after_edit, "atomic commit rebuilds backup");
        assert!(protection::load_protection_file(&fx.workspace)
            .expect("load after edit")
            .is_some());
        let error = apply(
            &fx,
            edit_input(
                fx.project_id,
                "locked-delete-with-rebuilt-backup",
                &v2.to_string(),
                json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 8}]}),
            ),
        )
        .await
        .expect_err("lock remains enforced after backup rebuild");
        assert_eq!(error.details["protection_code"], json!("locked_region"));
        // Corrupt backup again and test explicit repair + restart.
        fs::write(fx.protection_backup_path(), b"broken-backup-again").expect("corrupt backup 2");
        let main_before_repair = fs::read(fx.protection_path()).expect("main before repair");
        let repaired = protection::repair_protection(&fx.workspace)
            .await
            .expect("repair rebuilds corrupt backup from valid main");
        assert!(repaired.repaired);
        assert!(!repaired.restored_from_backup);
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before_repair);
        assert_eq!(
            fs::read(fx.protection_backup_path()).expect("backup"),
            main_before_repair
        );
        let fx = fx.reopen().await;
        assert!(protection::load_protection_file(&fx.workspace)
            .expect("load after restart")
            .is_some());
        assert_eq!(
            fs::read(fx.protection_path()).expect("main"),
            fs::read(fx.protection_backup_path()).expect("backup")
        );
        let error = apply(
            &fx,
            edit_input(
                fx.project_id,
                "locked-delete-after-repair-restart",
                &v2.to_string(),
                json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 8}]}),
            ),
        )
        .await
        .expect_err("lock still enforced after repair/restart");
        assert_eq!(error.details["protection_code"], json!("locked_region"));
        let _ = main_before;
    }
    // 7b. Main valid + backup symlink/directory/unreadable remains fail-closed
    // and preserves both files (no overwrite through bad slots).
    {
        let fx = locked_fx("主有效备份符号链接").await;
        let main_bytes = fs::read(fx.protection_path()).expect("main");
        let backup_bytes = fs::read(fx.protection_backup_path()).expect("backup");
        let target = fx._temp.path().join("backup-target.json");
        fs::write(&target, &backup_bytes).expect("target");
        fs::remove_file(fx.protection_backup_path()).expect("remove backup");
        symlink(&target, fx.protection_backup_path()).expect("symlink backup");
        let error = protection::load_protection_file(&fx.workspace)
            .expect_err("symlink backup with valid main fails closed");
        assert_eq!(error.code, ProtectionErrorCode::CorruptProtection);
        assert_eq!(error.context["reason"], json!("invalid_file_type"));
        let details = assert_blocked_delete(&fx, "valid-main-symlink-backup").await;
        assert_eq!(details["protection_code"], json!("corrupt_protection"));
        assert_eq!(details["repairable"], json!(false));
        let _ = protection::repair_protection(&fx.workspace)
            .await
            .expect_err("repair preserves symlink backup");
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_bytes);
        assert_eq!(fs::read(&target).expect("target"), backup_bytes);
        assert!(fs::symlink_metadata(fx.protection_backup_path())
            .expect("backup metadata")
            .file_type()
            .is_symlink());
    }
    {
        let fx = locked_fx("主有效备份目录").await;
        let main_bytes = fs::read(fx.protection_path()).expect("main");
        fs::remove_file(fx.protection_backup_path()).expect("remove backup");
        fs::create_dir(fx.protection_backup_path()).expect("backup dir");
        let sentinel = fx.protection_backup_path().join("keep.txt");
        fs::write(&sentinel, b"keep-dir").expect("sentinel");
        let error = protection::load_protection_file(&fx.workspace)
            .expect_err("directory backup with valid main fails closed");
        assert_eq!(error.code, ProtectionErrorCode::CorruptProtection);
        assert_eq!(error.context["reason"], json!("invalid_file_type"));
        assert_blocked_delete(&fx, "valid-main-dir-backup").await;
        let _ = protection::repair_protection(&fx.workspace)
            .await
            .expect_err("repair preserves directory backup");
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_bytes);
        assert_eq!(fs::read(&sentinel).expect("sentinel"), b"keep-dir");
    }
    {
        let fx = locked_fx("主有效备份不可读").await;
        let main_bytes = fs::read(fx.protection_path()).expect("main");
        let backup_bytes = fs::read(fx.protection_backup_path()).expect("backup");
        fs::set_permissions(fx.protection_backup_path(), fs::Permissions::from_mode(0o000))
            .expect("chmod backup 000");
        if fs::read(fx.protection_backup_path()).is_err() {
            let error = protection::load_protection_file(&fx.workspace)
                .expect_err("unreadable backup with valid main fails closed");
            assert_eq!(error.code, ProtectionErrorCode::CorruptProtection);
            assert_eq!(error.context["reason"], json!("unreadable_file"));
            let details = assert_blocked_delete(&fx, "valid-main-unreadable-backup").await;
            assert_eq!(details["repairable"], json!(false));
            let _ = protection::repair_protection(&fx.workspace)
                .await
                .expect_err("repair preserves unreadable backup");
            assert_eq!(fs::read(fx.protection_path()).expect("main"), main_bytes);
        }
        fs::set_permissions(fx.protection_backup_path(), fs::Permissions::from_mode(0o644))
            .expect("restore perms");
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_bytes);
    }
    // 8. Main symlink + valid backup fails closed and preserves symlink target.
    {
        let fx = locked_fx("主符号链接").await;
        let main_bytes = fs::read(fx.protection_path()).expect("main bytes");
        let target = fx._temp.path().join("main-target.json");
        fs::write(&target, &main_bytes).expect("target");
        fs::remove_file(fx.protection_path()).expect("remove main");
        symlink(&target, fx.protection_path()).expect("symlink main");
        let error = protection::load_protection_file(&fx.workspace)
            .expect_err("symlink main fails closed");
        assert_eq!(error.code, ProtectionErrorCode::CorruptProtection);
        assert_eq!(error.context["reason"], json!("invalid_file_type"));
        assert_blocked_delete(&fx, "symlink-main").await;
        let _ = protection::repair_protection(&fx.workspace)
            .await
            .expect_err("repair preserves symlink main");
        assert!(
            fs::symlink_metadata(fx.protection_path())
                .expect("main metadata")
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&target).expect("target"), main_bytes);
    }
    // 9. Main valid + backup missing: normal edit continues and rewrites
    // backup; explicit repair also recreates it.
    {
        let fx = locked_fx("备份缺失").await;
        fs::remove_file(fx.protection_backup_path()).expect("remove backup");
        assert!(protection::load_protection_file(&fx.workspace)
            .expect("main valid with backup missing")
            .is_some());
        let v2 = apply(
            &fx,
            edit_input(
                fx.project_id,
                "edit-with-missing-backup",
                "v1",
                json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
            ),
        )
        .await
        .expect("valid main allows edit with missing backup")
        .commit
        .revision_id;
        assert_eq!(fx.version_count().await, 2);
        assert_eq!(
            fs::read(fx.protection_path()).expect("main"),
            fs::read(fx.protection_backup_path()).expect("backup recreated by commit")
        );
        fs::remove_file(fx.protection_backup_path()).expect("remove backup again");
        let repaired = protection::repair_protection(&fx.workspace)
            .await
            .expect("repair recreates missing backup");
        assert!(repaired.repaired);
        assert!(!repaired.restored_from_backup);
        assert!(fx.protection_backup_path().is_file());
        assert_eq!(
            fs::read(fx.protection_path()).expect("main"),
            fs::read(fx.protection_backup_path()).expect("backup")
        );
        let error = apply(
            &fx,
            edit_input(
                fx.project_id,
                "locked-delete-with-missing-backup",
                &v2.to_string(),
                json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 8}]}),
            ),
        )
        .await
        .expect_err("lock remains enforced after backup recreate");
        assert_eq!(error.details["protection_code"], json!("locked_region"));
        let details = assert_blocked_delete(&fx, "after-backup-recreate").await;
        assert_eq!(details["protection_code"], json!("locked_region"));
    }
    // 10. Parent path symlink replacement cannot escape the project data dir.
    {
        let fx = locked_fx("父目录符号链接").await;
        let outside = fx._temp.path().join("outside-escape");
        fs::create_dir(&outside).expect("outside");
        let real = fx.workspace.dir.with_file_name(format!(
            "{}-real",
            fx.workspace.dir.file_name().unwrap().to_string_lossy()
        ));
        fs::rename(&fx.workspace.dir, &real).expect("move real project dir");
        symlink(&outside, &fx.workspace.dir).expect("symlink project dir");
        let error = protection::load_protection_file(&fx.workspace)
            .expect_err("symlinked parent must fail closed");
        assert_eq!(error.code, ProtectionErrorCode::CorruptProtection);
        assert!(
            matches!(
                error.context["reason"].as_str(),
                Some("unsafe_parent_directory") | Some("unsafe_parent_path")
            ),
            "{error:?}"
        );
        let repair_error = protection::repair_protection(&fx.workspace)
            .await
            .expect_err("repair refuses symlinked parent");
        assert_eq!(repair_error.code, ProtectionErrorCode::CorruptProtection);
        assert_eq!(fs::read_dir(&outside).expect("outside dir").count(), 0);
        fs::remove_file(&fx.workspace.dir).expect("remove parent symlink");
        fs::rename(&real, &fx.workspace.dir).expect("restore project dir");
    }
}

#[tokio::test]
async fn unlock_matches_kind_exactly_and_rejects_ambiguous_targets() {
    let fx = Fx::new("解锁区分类型", false).await;
    let clip_lock = protection::lock_protection(
        &fx.workspace,
        lock_request(
            fx.project_id,
            "v1",
            "lock-clip-kind",
            ProtectionObjectInput::Clip {
                clip: fx.c1.to_string(),
            },
        ),
    )
    .await
    .expect("lock clip");
    let range_lock = lock_range(&fx, "v1", "lock-range-kind", fx.c1, 0, 40).await;
    assert_ne!(clip_lock.lock_id, range_lock.lock_id);
    let state = fx.state(fx.v1).await.expect("state");
    assert_eq!(state.locks.len(), 2);
    let unlocked_range = protection::unlock_protection(
        &fx.workspace,
        lock_request(
            fx.project_id,
            "v1",
            "unlock-range-kind",
            range_object(fx.c1, 0, 40),
        ),
    )
    .await
    .expect("unlock range only");
    assert_eq!(unlocked_range.unlocked_lock_id, range_lock.lock_id);
    let state = fx.state(fx.v1).await.expect("state");
    assert_eq!(state.locks.len(), 1);
    assert_eq!(state.locks[0].lock_id, clip_lock.lock_id);
    let error = apply(
        &fx,
        edit_input(
            fx.project_id,
            "clip-lock-still-blocks",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 8}]}),
        ),
    )
    .await
    .expect_err("clip lock still blocks");
    assert_eq!(error.details["protection_code"], json!("locked_region"));
    let unlocked_clip = protection::unlock_protection(
        &fx.workspace,
        lock_request(
            fx.project_id,
            "v1",
            "unlock-clip-kind",
            ProtectionObjectInput::Clip {
                clip: fx.c1.to_string(),
            },
        ),
    )
    .await
    .expect("unlock clip");
    assert_eq!(unlocked_clip.unlocked_lock_id, clip_lock.lock_id);
    apply(
        &fx,
        edit_input(
            fx.project_id,
            "after-both-kinds-unlocked",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 8}]}),
        ),
    )
    .await
    .expect("edit succeeds after exact-kind unlocks");

    // Word + Range sharing identical geometry still disambiguate by kind.
    let fx2 = Fx::new("解锁词与范围区分", false).await;
    let config = backend_config(&fx2);
    let transcript = build_transcript(&fx2, "v1").await;
    write_cache(&fx2, &config, Some("zh"), &transcript).await;
    let built = build_index(&fx2, "idx-unlock-kind", "v1", Some("zh"), &config).await;
    register_built_speech_index(&fx2.workspace, built).expect("register index");
    let word_lock = protection::lock_protection(
        &fx2.workspace,
        lock_request(
            fx2.project_id,
            "v1",
            "lock-word-kind",
            ProtectionObjectInput::WordRange {
                snapshot_id: "idx-unlock-kind".into(),
                clip: "c1".into(),
                sentence: "s1".into(),
                first: "w1".into(),
                last_inclusive: "w2".into(),
            },
        ),
    )
    .await
    .expect("lock word range");
    let geometry_range = protection::lock_protection(
        &fx2.workspace,
        lock_request(
            fx2.project_id,
            "v1",
            "lock-same-geometry-range",
            range_object(fx2.c1, 4, 20),
        ),
    )
    .await
    .expect("lock same-geometry range");
    assert_eq!(word_lock.targets[0].source_range, geometry_range.targets[0].source_range);
    let unlocked_range = protection::unlock_protection(
        &fx2.workspace,
        lock_request(
            fx2.project_id,
            "v1",
            "unlock-same-geometry-range",
            range_object(fx2.c1, 4, 20),
        ),
    )
    .await
    .expect("unlock only range kind");
    assert_eq!(unlocked_range.unlocked_lock_id, geometry_range.lock_id);
    let state = fx2.state(fx2.v1).await.expect("state");
    assert_eq!(state.locks.len(), 1);
    assert_eq!(state.locks[0].lock_id, word_lock.lock_id);
    let error = apply(
        &fx2,
        edit_input(
            fx2.project_id,
            "word-lock-still-blocks",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 4, "end_frame": 20}]}),
        ),
    )
    .await
    .expect_err("word lock still blocks geometry overlap");
    assert_eq!(error.details["protection_code"], json!("locked_region"));
    let unlocked_word = protection::unlock_protection(
        &fx2.workspace,
        lock_request(
            fx2.project_id,
            "v1",
            "unlock-word-kind",
            ProtectionObjectInput::WordRange {
                snapshot_id: "idx-unlock-kind".into(),
                clip: "c1".into(),
                sentence: "s1".into(),
                first: "w1".into(),
                last_inclusive: "w2".into(),
            },
        ),
    )
    .await
    .expect("unlock word kind");
    assert_eq!(unlocked_word.unlocked_lock_id, word_lock.lock_id);
    apply(
        &fx2,
        edit_input(
            fx2.project_id,
            "word-and-range-unlocked",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 4, "end_frame": 20}]}),
        ),
    )
    .await
    .expect("edit succeeds after both kinds unlocked");
}

#[tokio::test]
async fn unlock_ambiguous_same_kind_candidates_are_rejected_without_mutation() {
    let fx = Fx::new("解锁同类型歧义", false).await;
    let config = backend_config(&fx);
    let transcript = build_transcript(&fx, "v1").await;
    write_cache(&fx, &config, Some("zh"), &transcript).await;
    let first = build_index(&fx, "idx-amb-a", "v1", Some("zh"), &config).await;
    register_built_speech_index(&fx.workspace, first).expect("register first");
    let second = build_index(&fx, "idx-amb-b", "v1", Some("zh"), &config).await;
    register_built_speech_index(&fx.workspace, second).expect("register second");
    // Both Word locks share geometry but use different snapshot metadata; both
    // coexist. A third snapshot object cannot select one by exact equality, so
    // semantic fallback sees two candidates and must refuse ambiguity.
    let lock_a = protection::lock_protection(
        &fx.workspace,
        lock_request(
            fx.project_id,
            "v1",
            "lock-amb-a",
            ProtectionObjectInput::WordRange {
                snapshot_id: "idx-amb-a".into(),
                clip: "c1".into(),
                sentence: "s1".into(),
                first: "w1".into(),
                last_inclusive: "w2".into(),
            },
        ),
    )
    .await
    .expect("lock a");
    let lock_b = protection::lock_protection(
        &fx.workspace,
        lock_request(
            fx.project_id,
            "v1",
            "lock-amb-b",
            ProtectionObjectInput::WordRange {
                snapshot_id: "idx-amb-b".into(),
                clip: "c1".into(),
                sentence: "s1".into(),
                first: "w1".into(),
                last_inclusive: "w2".into(),
            },
        ),
    )
    .await
    .expect("lock b");
    assert_ne!(lock_a.lock_id, lock_b.lock_id);
    let third = build_index(&fx, "idx-amb-c", "v1", Some("zh"), &config).await;
    register_built_speech_index(&fx.workspace, third).expect("register third");
    let main_before = fs::read(fx.protection_path()).expect("main bytes");
    let error = protection::unlock_protection(
        &fx.workspace,
        lock_request(
            fx.project_id,
            "v1",
            "unlock-ambiguous",
            ProtectionObjectInput::WordRange {
                snapshot_id: "idx-amb-c".into(),
                clip: "c1".into(),
                sentence: "s1".into(),
                first: "w1".into(),
                last_inclusive: "w2".into(),
            },
        ),
    )
    .await
    .expect_err("ambiguous unlock rejected");
    assert_eq!(error.code, ProtectionErrorCode::RequestConflict);
    assert_eq!(error.context["reason"], json!("ambiguous_unlock_target"));
    assert_eq!(error.context["candidate_lock_ids"].as_array().map(Vec::len), Some(2));
    assert_eq!(fx.state(fx.v1).await.expect("state").locks.len(), 2);
    assert_eq!(fs::read(fx.protection_path()).expect("main bytes"), main_before);
}

// ---------------------------------------------------------------------------
// Round 2: real stdio MCP protection error passthrough
// ---------------------------------------------------------------------------

struct McpSeed {
    _temp: TempDir,
    data_dir: PathBuf,
    folder: PathBuf,
    project_id: Uuid,
    asset_id: Uuid,
    v1: Uuid,
    v2: Option<Uuid>,
    c1: Uuid,
    c2: Uuid,
    cap1: Uuid,
    lock_id: Option<Uuid>,
}

async fn seed_mcp(
    name: &str,
    with_caption: bool,
    manual_caption: bool,
    lock: bool,
) -> McpSeed {
    let fx = Fx::new(name, with_caption).await;
    let folder = fx._temp.path().join(format!("mcp-ws-{name}"));
    fs::create_dir_all(&folder).expect("mcp workspace dir");
    let folder = folder.canonicalize().expect("canonical mcp folder");
    fx.workspace
        .update(|project| {
            project.workspace_dir = Some(folder.clone());
            Ok(())
        })
        .await
        .expect("bind workspace_dir");
    let mut v2 = None;
    if manual_caption {
        let out = apply(
            &fx,
            caption_ops_edit(fx.project_id, "mcp-manual-caption", "v1", fx.cap1, "人工改字内容"),
        )
        .await
        .expect("manual caption edit");
        v2 = Some(out.commit.revision_id);
    }
    let expected = if v2.is_some() { "v2" } else { "v1" };
    let lock_id = if lock {
        Some(lock_range(&fx, expected, "mcp-seed-lock", fx.c1, 0, 10).await.lock_id)
    } else {
        None
    };
    let Fx {
        _temp,
        data_dir,
        store,
        workspace,
        project_id,
        asset_id,
        c1,
        c2,
        cap1,
        v1,
        model_path: _,
    } = fx;
    drop(workspace);
    drop(store);
    McpSeed {
        _temp,
        data_dir,
        folder,
        project_id,
        asset_id,
        v1,
        v2,
        c1,
        c2,
        cap1,
        lock_id,
    }
}

fn cutline_binary() -> PathBuf {
    match std::env::var_os("CUTLINE_BIN") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from(env!("CARGO_BIN_EXE_cutline")),
    }
}

struct McpStdio {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    threads: Vec<thread::JoinHandle<String>>,
    next_id: u64,
}

impl McpStdio {
    fn spawn(data_dir: &Path) -> Self {
        let mut command = Command::new(cutline_binary());
        for key in [
            "CUTLINE_URL",
            "CUTLINE_INTERNAL_TOKEN",
            "CUTLINE_PROJECT_ID",
            "CUTLINE_DATA",
            "CUTLINE_PORT",
            "OPENAI_API_KEY",
        ] {
            command.env_remove(key);
        }
        command
            .arg("mcp")
            .arg("serve")
            .arg("--data")
            .arg(data_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn cutline mcp serve");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let stderr = child.stderr.take().expect("stderr");
        let (tx, lines) = mpsc::channel();
        let stdout_thread = thread::spawn(move || {
            let mut collected = String::new();
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(['\n', '\r']).to_string();
                        collected.push_str(&trimmed);
                        collected.push('\n');
                        let _ = tx.send(trimmed);
                    }
                }
            }
            collected
        });
        let stderr_thread = thread::spawn(move || {
            let mut reader = stderr;
            let mut text = String::new();
            let _ = reader.read_to_string(&mut text);
            text
        });
        Self {
            child: Some(child),
            stdin: Some(stdin),
            lines,
            threads: vec![stdout_thread, stderr_thread],
            next_id: 1,
        }
    }

    fn write_value(&mut self, value: &Value) {
        let text = serde_json::to_string(value).expect("serialize JSON-RPC");
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{text}").expect("write JSON-RPC");
        stdin.flush().expect("flush JSON-RPC");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.write_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(90))
            .expect("timed out waiting for MCP response");
        let value: Value = serde_json::from_str(&line).expect("MCP stdout line is JSON");
        assert_eq!(value["id"], json!(id), "MCP response id mismatch: {value}");
        value
    }

    fn initialize(&mut self) {
        let response = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "c03-protection-stdio", "version": "0"}
            }),
        );
        assert_eq!(response["result"]["serverInfo"]["name"], json!("cutline"));
        self.write_value(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }));
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> (bool, Value, String) {
        let response = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        let raw = serde_json::to_string(&response).expect("raw response");
        let result = &response["result"];
        let is_error = result["isError"].as_bool().expect("tools/call isError");
        let content = result["content"].as_array().expect("tools/call content");
        let text = content
            .first()
            .and_then(|block| block["text"].as_str())
            .unwrap_or_else(|| panic!("missing text content block: {raw}"));
        let payload: Value = serde_json::from_str(text)
            .unwrap_or_else(|error| panic!("tool text is not JSON ({error}): {raw}"));
        (is_error, payload, raw)
    }

    fn finish(mut self) -> String {
        drop(self.stdin.take());
        let status = self.child.take().expect("child").wait().expect("wait mcp server");
        let stdin_thread = self.threads.remove(0).join().expect("stdout thread");
        let stderr = self.threads.remove(0).join().expect("stderr thread");
        assert!(status.success(), "mcp server failed: {status:?}; stderr={stderr}");
        assert!(stderr.is_empty(), "default mcp stderr must stay empty: {stderr}");
        stdin_thread
    }
}

fn mcp_open(client: &mut McpStdio, folder: &Path, expected_project: Uuid) -> Value {
    let (is_error, payload, raw) = client.call_tool(
        "project_task",
        json!({
            "folder": folder.to_str().expect("utf8 folder"),
            "action": "open"
        }),
    );
    assert!(!is_error, "MCP open failed: {raw}");
    assert_eq!(
        payload["project"]["id"],
        json!(expected_project.to_string()),
        "MCP open bound wrong project: {payload}"
    );
    payload
}

fn mcp_apply_edit(
    client: &mut McpStdio,
    seed: &McpSeed,
    request_id: &str,
    expected_revision: &str,
    extra: Value,
) -> (bool, Value, String) {
    let mut input = extra.as_object().cloned().unwrap_or_default();
    input.insert("project_id".into(), json!(seed.project_id.to_string()));
    input.insert("request_id".into(), json!(request_id));
    input.insert("expected_revision".into(), json!(expected_revision));
    input.insert("proof".into(), json!("none"));
    input.insert("compact".into(), json!(true));
    client.call_tool(
        "project_task",
        json!({
            "folder": seed.folder.to_str().expect("utf8 folder"),
            "action": "apply_edit",
            "input": Value::Object(input),
        }),
    )
}

fn assert_no_mcp_path_leak(raw: &str, seed: &McpSeed) {
    for forbidden in [
        seed.data_dir.to_string_lossy().into_owned(),
        seed.folder.to_string_lossy().into_owned(),
        seed._temp.path().to_string_lossy().into_owned(),
    ] {
        assert!(
            !forbidden.is_empty() && !raw.contains(&forbidden),
            "MCP response leaked absolute path {forbidden:?}: {raw}"
        );
    }
    for marker in ["PRIVATE_CAPTION_MARKER", "人工改字内容", "覆盖人工"] {
        assert!(!raw.contains(marker), "MCP response leaked free text {marker:?}: {raw}");
    }
}

impl McpSeed {
    fn manifest_path(&self) -> PathBuf {
        self.data_dir
            .join("projects")
            .join(self.project_id.to_string())
            .join("project.json")
    }

    fn protection_path(&self) -> PathBuf {
        self.data_dir
            .join("projects")
            .join(self.project_id.to_string())
            .join(protection::PROTECTION_FILE)
    }

    fn protection_backup_path(&self) -> PathBuf {
        self.data_dir
            .join("projects")
            .join(self.project_id.to_string())
            .join(protection::PROTECTION_BACKUP_FILE)
    }
}

#[tokio::test]
async fn mcp_stdio_protection_errors_keep_safe_structured_fields_and_zero_write() {
    // 1. Locked region (inside lock + cross-lock delete) through real stdio MCP.
    {
        let seed = seed_mcp("mcp-lock-probe", false, false, true).await;
        let manifest_before = fs::read(seed.manifest_path()).expect("manifest");
        let protection_before = fs::read(seed.protection_path()).expect("protection");
        let backup_before = fs::read(seed.protection_backup_path()).expect("backup");
        let mut client = McpStdio::spawn(&seed.data_dir);
        client.initialize();
        mcp_open(&mut client, &seed.folder, seed.project_id);
        for (request_id, start, end) in [
            ("mcp-locked-inside", 2_i64, 8_i64),
            ("mcp-locked-cross", 2_i64, 45_i64),
        ] {
            let (is_error, payload, raw) = mcp_apply_edit(
                &mut client,
                &seed,
                request_id,
                "v1",
                json!({"operations": [{"op": "remove_range", "start_frame": start, "end_frame": end}]}),
            );
            assert!(is_error, "locked MCP edit must fail: {raw}");
            assert_eq!(payload["ok"], json!(false));
            assert_eq!(payload["error"]["code"], json!("invalid_edit"), "{payload}");
            assert_eq!(payload["error"]["message"], json!("剪辑请求无效"));
            let details = &payload["error"]["details"];
            assert_eq!(details["protection_code"], json!("locked_region"), "{payload}");
            assert_eq!(details["protection_kind"], json!("locked_region"));
            assert_eq!(details["reason"], json!("locked_source_range_removed"));
            assert_eq!(details["repairable"], json!(false));
            assert_eq!(details["retryable"], json!(false));
            assert_eq!(
                details["repair_action"],
                json!("unlock_or_edit_outside_protection")
            );
            assert_eq!(details["lock_id"], json!(seed.lock_id.unwrap().to_string()));
            assert_eq!(details["object"]["clip_id"], json!(seed.c1.to_string()));
            assert_eq!(details["object"]["asset_id"], json!(seed.asset_id.to_string()));
            assert_eq!(details["object"]["lock_id"], json!(seed.lock_id.unwrap().to_string()));
            assert_eq!(
                details["object"]["source_range"],
                json!({"start_frame": 10, "end_frame": 20})
            );
            assert_eq!(
                details["object"]["timeline_range"],
                json!({"start_frame": 0, "end_frame": 10})
            );
            assert!(details.get("protection").is_none(), "full context must not leak: {payload}");
            assert_no_mcp_path_leak(&raw, &seed);
        }
        assert_eq!(fs::read(seed.manifest_path()).expect("manifest"), manifest_before);
        assert_eq!(fs::read(seed.protection_path()).expect("protection"), protection_before);
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), backup_before);
        let project: Value =
            serde_json::from_slice(&manifest_before).expect("parse manifest");
        assert_eq!(project["revisions"].as_array().map(Vec::len), Some(1));
        assert_eq!(project["current"], json!(seed.v1.to_string()));
        assert!(!client.finish().is_empty());
    }

    // 2. Manual caption overwrite through real stdio MCP.
    {
        let seed = seed_mcp("mcp-manual-probe", true, true, false).await;
        let manifest_before = fs::read(seed.manifest_path()).expect("manifest");
        let protection_before = fs::read(seed.protection_path()).expect("protection");
        let backup_before = fs::read(seed.protection_backup_path()).expect("backup");
        let v2 = seed.v2.expect("v2");
        let mut client = McpStdio::spawn(&seed.data_dir);
        client.initialize();
        mcp_open(&mut client, &seed.folder, seed.project_id);
        let (is_error, payload, raw) = mcp_apply_edit(
            &mut client,
            &seed,
            "mcp-manual-overwrite",
            &v2.to_string(),
            json!({"caption_ops": [{
                "op": "patch",
                "id": seed.cap1.to_string(),
                "text": "覆盖人工"
            }]}),
        );
        assert!(is_error, "manual caption overwrite must fail: {raw}");
        assert_eq!(payload["error"]["code"], json!("invalid_edit"));
        let details = &payload["error"]["details"];
        assert_eq!(details["protection_code"], json!("locked_region"));
        assert_eq!(details["protection_kind"], json!("manual_caption"));
        assert_eq!(details["reason"], json!("manual_caption_overwritten"));
        assert_eq!(details["repairable"], json!(false));
        assert_eq!(details["repair_action"], json!("manual_caption_protected"));
        assert_eq!(details["object"]["caption_id"], json!(seed.cap1.to_string()));
        assert!(
            details["object"]["edit_id"]
                .as_str()
                .and_then(|raw| Uuid::parse_str(raw).ok())
                .is_some(),
            "edit_id UUID missing: {payload}"
        );
        assert_no_mcp_path_leak(&raw, &seed);
        assert_eq!(fs::read(seed.manifest_path()).expect("manifest"), manifest_before);
        assert_eq!(fs::read(seed.protection_path()).expect("protection"), protection_before);
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), backup_before);
        let project: Value =
            serde_json::from_slice(&manifest_before).expect("parse manifest");
        assert_eq!(project["revisions"].as_array().map(Vec::len), Some(2));
        assert_eq!(
            project["revisions"][1]["captions"][0]["text"],
            json!("人工改字内容")
        );
        let _ = client.finish();
    }

    // 3. Corrupt protection record through real stdio MCP: repairable hint + zero write.
    {
        let seed = seed_mcp("mcp-corrupt-probe", false, false, true).await;
        fs::write(seed.protection_path(), b"{corrupt-record").expect("corrupt main");
        let backup_before = fs::read(seed.protection_backup_path()).expect("backup");
        let manifest_before = fs::read(seed.manifest_path()).expect("manifest");
        let mut client = McpStdio::spawn(&seed.data_dir);
        client.initialize();
        mcp_open(&mut client, &seed.folder, seed.project_id);
        let (is_error, payload, raw) = mcp_apply_edit(
            &mut client,
            &seed,
            "mcp-corrupt-edit",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 8}]}),
        );
        assert!(is_error, "corrupt protection must fail: {raw}");
        assert_eq!(payload["error"]["code"], json!("invalid_edit"));
        let details = &payload["error"]["details"];
        assert_eq!(details["protection_code"], json!("corrupt_protection"));
        assert_eq!(details["protection_kind"], json!("record_corrupt"));
        assert_eq!(details["repairable"], json!(true));
        assert_eq!(details["retryable"], json!(false));
        assert_eq!(details["repair_action"], json!("post_protections_repair"));
        assert_no_mcp_path_leak(&raw, &seed);
        assert_eq!(fs::read(seed.protection_path()).expect("main preserved"), b"{corrupt-record");
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), backup_before);
        assert_eq!(fs::read(seed.manifest_path()).expect("manifest"), manifest_before);
        let _ = client.finish();
        // Explicit repair endpoint-equivalent repairs the record while preserving lock.
        let store = open_store_retry(&seed.data_dir).await;
        let workspace = store.get(seed.project_id).await.expect("workspace");
        let repaired = protection::repair_protection(&workspace)
            .await
            .expect("repair from backup after MCP corrupt");
        assert!(repaired.repaired && repaired.restored_from_backup);
        assert_eq!(
            protection::protection_state_for_revision(&workspace, seed.v1)
                .expect("state")
                .expect("v1 state")
                .locks
                .len(),
            1
        );
    }

    // 4. Protection inconsistent (repairable) through real stdio MCP.
    {
        let seed = seed_mcp("mcp-inconsistent-probe", false, false, true).await;
        let v2 = {
            let store = open_store_retry(&seed.data_dir).await;
            let workspace = store.get(seed.project_id).await.expect("ws");
            let engines = engines();
            let provider = provider();
            let out = submit_edit_with_options(
                &workspace,
                &engines,
                &provider,
                &edit_input(
                    seed.project_id,
                    "mcp-inconsistent-v2",
                    "v1",
                    json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 75}]}),
                ),
                EditExecutionOptions { render_preview: false },
            )
            .await
            .expect("create v2");
            out.commit.revision_id
        };
        let store_for_file = open_store_retry(&seed.data_dir).await;
        let file = protection::load_protection_file(
            &store_for_file
                .get(seed.project_id)
                .await
                .expect("ws"),
        )
        .expect("load")
        .expect("file");
        drop(store_for_file);
        let mut tampered = file.clone();
        tampered.revisions.remove(&v2);
        tampered.checksum = protection::protection_checksum(&tampered).expect("checksum");
        let mut bytes = serde_json::to_vec_pretty(&tampered).expect("serialize");
        bytes.push(b'\n');
        fs::write(seed.protection_path(), &bytes).expect("write main");
        fs::write(seed.protection_backup_path(), &bytes).expect("write backup");
        let manifest_before = fs::read(seed.manifest_path()).expect("manifest");
        let mut client = McpStdio::spawn(&seed.data_dir);
        client.initialize();
        mcp_open(&mut client, &seed.folder, seed.project_id);
        let (is_error, payload, raw) = mcp_apply_edit(
            &mut client,
            &seed,
            "mcp-inconsistent-edit",
            &v2.to_string(),
            json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 8}]}),
        );
        assert!(is_error, "inconsistent protection must fail: {raw}");
        let details = &payload["error"]["details"];
        assert_eq!(details["protection_code"], json!("protection_inconsistent"));
        assert_eq!(details["protection_kind"], json!("record_inconsistent"));
        assert_eq!(details["reason"], json!("protection_state_inconsistent"));
        assert_eq!(details["repairable"], json!(true));
        assert_eq!(details["repair_action"], json!("post_protections_repair"));
        assert_no_mcp_path_leak(&raw, &seed);
        assert_eq!(fs::read(seed.protection_path()).expect("main"), bytes);
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), bytes);
        assert_eq!(fs::read(seed.manifest_path()).expect("manifest"), manifest_before);
        let _ = client.finish();
    }

    // 5. Unrepairable missing ancestor projection through real stdio MCP.
    {
        let seed = seed_mcp("mcp-unrepairable-probe", false, false, true).await;
        let store = open_store_retry(&seed.data_dir).await;
        let workspace = store.get(seed.project_id).await.expect("workspace");
        let snapshot = workspace.snapshot().await;
        let base = snapshot.revision(seed.v1).expect("v1").clone();
        let bad_id = Uuid::new_v4();
        let bad = Revision {
            id: bad_id,
            number: snapshot.revisions.len() + 1,
            parent: Some(seed.v1),
            actor: "external".into(),
            turn_id: Uuid::new_v4(),
            clips: vec![clip(seed.c2, seed.asset_id, 0, 60, 120)],
            frames: 60,
            ..base
        };
        workspace
            .update(|project| {
                project.revisions.push(bad);
                project.current = Some(bad_id);
                Ok(())
            })
            .await
            .expect("inject bypass revision");
        drop(workspace);
        drop(store);
        let manifest_before = fs::read(seed.manifest_path()).expect("manifest");
        let protection_before = fs::read(seed.protection_path()).expect("protection");
        let mut client = McpStdio::spawn(&seed.data_dir);
        client.initialize();
        mcp_open(&mut client, &seed.folder, seed.project_id);
        let (is_error, payload, raw) = mcp_apply_edit(
            &mut client,
            &seed,
            "mcp-unrepairable-edit",
            "v2",
            json!({"operations": [{"op": "remove_range", "start_frame": 10, "end_frame": 15}]}),
        );
        assert!(is_error, "unrepairable protection must fail: {raw}");
        let details = &payload["error"]["details"];
        assert_eq!(
            details["protection_code"],
            json!("unrepairable_protection"),
            "{payload}"
        );
        assert_eq!(details["protection_kind"], json!("record_unrepairable"));
        assert_eq!(details["reason"], json!("locked_clip_instance_missing"));
        assert_eq!(details["repairable"], json!(false));
        assert_eq!(details["retryable"], json!(false));
        assert_eq!(details["repair_action"], json!("manual_repair_required"));
        assert_eq!(details["lock_id"], json!(seed.lock_id.unwrap().to_string()));
        assert_eq!(details["object"]["clip_id"], json!(seed.c1.to_string()));
        assert_no_mcp_path_leak(&raw, &seed);
        assert_eq!(fs::read(seed.manifest_path()).expect("manifest"), manifest_before);
        assert_eq!(fs::read(seed.protection_path()).expect("protection"), protection_before);
        let _ = client.finish();
    }
}

#[tokio::test]
async fn main_valid_backup_stale_mismatch_fails_closed_and_preserves_both() {
    let fx = locked_fx("主有效备份陈旧不一致").await;
    let v2 = apply(
        &fx,
        edit_input(
            fx.project_id,
            "mismatch-v2",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 75}]}),
        ),
    )
    .await
    .expect("v2")
    .commit
    .revision_id;
    let file = protection::load_protection_file(&fx.workspace)
        .expect("load")
        .expect("file");
    assert!(file.revisions.contains_key(&v2));
    write_valid_file_both(&fx, &file);
    let main_before = fs::read(fx.protection_path()).expect("main before");
    let mut stale = file.clone();
    stale.revisions.remove(&v2);
    stale.checksum = protection::protection_checksum(&stale).expect("stale checksum");
    let mut stale_bytes = serde_json::to_vec_pretty(&stale).expect("serialize stale");
    stale_bytes.push(b'\n');
    fs::write(fx.protection_backup_path(), &stale_bytes).expect("write stale backup");
    let error = protection::load_protection_file(&fx.workspace)
        .expect_err("main/backup mismatch fails closed");
    assert_eq!(error.code, ProtectionErrorCode::CorruptProtection);
    assert_eq!(error.context["reason"], json!("main_backup_mismatch"));
    let details = assert_blocked_delete(&fx, "main-backup-mismatch").await;
    assert_eq!(details["protection_code"], json!("corrupt_protection"));
    assert_eq!(details["repairable"], json!(false));
    let repair_error = protection::repair_protection(&fx.workspace)
        .await
        .expect_err("no silent choice between divergent protection files");
    assert_eq!(repair_error.code, ProtectionErrorCode::UnrepairableProtection);
    assert_eq!(repair_error.context["reason"], json!("main_backup_mismatch"));
    assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
    assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), stale_bytes);
    assert_eq!(fx.version_count().await, 2);
}

// ---------------------------------------------------------------------------
// Round 3: main-valid backup recovery, truthful repairability, new probes
// ---------------------------------------------------------------------------

async fn assert_no_valid_copy_consistently_reports_manual_repair(fx: &Fx, label: &str) {
    let main_before = fs::read(fx.protection_path()).ok();
    let backup_before = fs::read(fx.protection_backup_path()).ok();
    let project_before = fx.project_bytes().await;
    let count_before = fx.version_count().await;
    let load_error = protection::load_protection_file(&fx.workspace)
        .expect_err(&format!("{label}: load must fail"));
    assert_eq!(load_error.code, ProtectionErrorCode::CorruptProtection, "{label}: {load_error:?}");
    assert_eq!(load_error.context["reason"], json!("main_and_backup_corrupt"), "{label}");
    assert_eq!(load_error.context["repairable"], json!(false), "{label}");
    assert_eq!(load_error.context["retryable"], json!(false), "{label}");
    assert!(!load_error.retryable, "{label}");
    let current = fx.workspace.snapshot().await.current.expect("current");
    let edit_error = apply(
        fx,
        edit_input(
            fx.project_id,
            &format!("{label}-edit"),
            &current.to_string(),
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        ),
    )
    .await
    .expect_err(&format!("{label}: edit must fail"));
    assert_eq!(edit_error.code, "invalid_edit", "{label}: {edit_error:?}");
    let details = &edit_error.details;
    assert_eq!(details["protection_code"], json!("corrupt_protection"), "{label}");
    assert_eq!(details["protection_kind"], json!("record_corrupt"), "{label}");
    assert_eq!(details["reason"], json!("main_and_backup_corrupt"), "{label}");
    assert_eq!(details["repairable"], json!(false), "{label}");
    assert_eq!(details["retryable"], json!(false), "{label}");
    assert_eq!(details["repair_action"], json!("manual_repair_required"), "{label}");
    assert_eq!(fx.version_count().await, count_before, "{label}");
    assert_eq!(fx.project_bytes().await, project_before, "{label}");
    for attempt in 0..2 {
        let repair_error = protection::repair_protection(&fx.workspace)
            .await
            .expect_err(&format!("{label}: repair attempt {attempt} must fail"));
        assert_eq!(repair_error.code, ProtectionErrorCode::CorruptProtection, "{label}");
        assert_eq!(repair_error.context["reason"], json!("main_and_backup_corrupt"), "{label}");
        assert_eq!(repair_error.context["repairable"], json!(false), "{label}");
        assert_eq!(repair_error.context["retryable"], json!(false), "{label}");
    }
    assert_eq!(fs::read(fx.protection_path()).ok(), main_before, "{label}");
    assert_eq!(fs::read(fx.protection_backup_path()).ok(), backup_before, "{label}");
}

#[tokio::test]
async fn double_corrupt_and_no_valid_copy_report_truthful_manual_repair_zero_write() {
    // Both main and backup malformed JSON.
    {
        let fx = locked_fx("双坏畸形").await;
        fs::write(fx.protection_path(), b"{corrupt-main").expect("bad main");
        fs::write(fx.protection_backup_path(), b"{corrupt-backup").expect("bad backup");
        assert_no_valid_copy_consistently_reports_manual_repair(&fx, "double-json").await;
    }
    // Truncated / half-written main + malformed backup.
    {
        let fx = locked_fx("双坏半写").await;
        fs::write(fx.protection_path(), br#"{"schema_version":1,"project_id":"#).expect("half main");
        fs::write(fx.protection_backup_path(), b"{}").expect("bad backup");
        assert_no_valid_copy_consistently_reports_manual_repair(&fx, "half-write").await;
    }
    // Main wrong checksum + backup malformed.
    {
        let fx = locked_fx("双坏校验和").await;
        let mut file = protection::load_protection_file(&fx.workspace)
            .expect("load")
            .expect("file");
        file.checksum = "0".repeat(64);
        let mutated = serde_json::to_vec_pretty(&file).expect("serialize");
        let mut bad_checksum = mutated.clone();
        bad_checksum.push(b'\n');
        fs::write(fx.protection_path(), &bad_checksum).expect("checksum-bad main");
        fs::write(fx.protection_backup_path(), b"not-json").expect("bad backup");
        assert_no_valid_copy_consistently_reports_manual_repair(&fx, "checksum-bad-backup-bad").await;
    }
    // Main corrupt + backup missing.
    {
        let fx = locked_fx("主坏备缺").await;
        fs::write(fx.protection_path(), b"{corrupt-main").expect("bad main");
        fs::remove_file(fx.protection_backup_path()).expect("remove backup");
        assert_no_valid_copy_consistently_reports_manual_repair(&fx, "main-bad-backup-missing").await;
    }
    // Main missing + backup corrupt.
    {
        let fx = locked_fx("主缺备坏").await;
        fs::remove_file(fx.protection_path()).expect("remove main");
        fs::write(fx.protection_backup_path(), b"{}").expect("bad backup");
        assert_no_valid_copy_consistently_reports_manual_repair(&fx, "main-missing-backup-bad").await;
    }
    // Main regular unreadable + backup corrupt (skip assertion if root can read).
    #[cfg(unix)]
    {
        let fx = locked_fx("主不可读备坏").await;
        let main_bytes = fs::read(fx.protection_path()).expect("main");
        fs::write(fx.protection_backup_path(), b"broken-backup").expect("bad backup");
        fs::set_permissions(fx.protection_path(), fs::Permissions::from_mode(0o000))
            .expect("chmod main 000");
        let readable = fs::read(fx.protection_path()).is_ok();
        if !readable {
            let load_error = protection::load_protection_file(&fx.workspace)
                .expect_err("unreadable main must fail");
            assert_eq!(load_error.code, ProtectionErrorCode::CorruptProtection);
            assert_eq!(load_error.context["reason"], json!("unreadable_file"));
            assert_eq!(load_error.context["repairable"], json!(false));
            let current = fx.workspace.snapshot().await.current.unwrap();
            let edit_error = apply(
                &fx,
                edit_input(
                    fx.project_id,
                    "unreadable-main-edit",
                    &current.to_string(),
                    json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
                ),
            )
            .await
            .expect_err("unreadable main blocks edit");
            assert_eq!(edit_error.details["protection_code"], json!("corrupt_protection"));
            assert_eq!(edit_error.details["repairable"], json!(false));
            assert_eq!(edit_error.details["repair_action"], json!("manual_repair_required"));
            let repair_error = protection::repair_protection(&fx.workspace)
                .await
                .expect_err("unreadable main cannot repair");
            assert_eq!(repair_error.code, ProtectionErrorCode::CorruptProtection);
            assert_eq!(repair_error.context["repairable"], json!(false));
            assert_eq!(fx.version_count().await, 1);
        }
        fs::set_permissions(fx.protection_path(), fs::Permissions::from_mode(0o644))
            .expect("restore main perms");
        assert_eq!(fs::read(fx.protection_path()).expect("main bytes"), main_bytes);
    }
}

#[tokio::test]
async fn backup_corrupt_concurrent_edit_repair_and_readonly_rebuild_fail_closed() {
    // New probe: valid main + corrupt backup with concurrent edit and repair.
    {
        let fx = locked_fx("备份损坏并发编辑修复").await;
        fs::write(fx.protection_backup_path(), b"broken-concurrent-backup")
            .expect("corrupt backup");
        let input = edit_input(
            fx.project_id,
            "concurrent-backup-edit",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        );
        let input_for_join = input.clone();
        let (edit_result, repair_result) = tokio::join!(
            apply(&fx, input_for_join),
            protection::repair_protection(&fx.workspace)
        );
        let outcome = edit_result.expect("valid main allows concurrent edit with corrupt backup");
        let replay = apply(&fx, input)
            .await
            .expect("same-id concurrent edit replay");
        assert!(replay.commit.replayed);
        assert_eq!(replay.commit.revision_id, outcome.commit.revision_id);
        repair_result.expect("concurrent repair succeeds");
        assert_eq!(fx.version_count().await, 2);
        let main = fs::read(fx.protection_path()).expect("main");
        let backup = fs::read(fx.protection_backup_path()).expect("backup");
        assert_eq!(main, backup, "concurrent edit/repair converge main and backup");
        let loaded = protection::load_protection_file(&fx.workspace)
            .expect("load after concurrent convergence")
            .expect("file");
        assert_eq!(loaded.revisions[&outcome.commit.revision_id].locks.len(), 1);
        let error = apply(
            &fx,
            edit_input(
                fx.project_id,
                "concurrent-backup-locked-delete",
                &outcome.commit.revision_id.to_string(),
                json!({"operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 8}]}),
            ),
        )
        .await
        .expect_err("lock remains active after concurrent repair");
        assert_eq!(error.details["protection_code"], json!("locked_region"));
    }
    // Prevent atomic replacement while letting readers inspect both files.
    #[cfg(any(unix, windows))]
    {
        let fx = locked_fx("备份重建只读目录").await;
        fs::write(fx.protection_backup_path(), b"broken-readonly-backup")
            .expect("corrupt backup before readonly");
        let main_before = fs::read(fx.protection_path()).expect("main before");
        let backup_before = fs::read(fx.protection_backup_path()).expect("backup before");
        let project_before = fx.project_bytes().await;
        #[cfg(unix)]
        let original_permissions = {
            let permissions = fs::metadata(&fx.workspace.dir).unwrap().permissions();
            fs::set_permissions(&fx.workspace.dir, fs::Permissions::from_mode(0o500))
                .expect("chmod project dir readonly");
            permissions
        };
        #[cfg(windows)]
        let held_backup = {
            use std::os::windows::fs::OpenOptionsExt;
            // A Windows directory's read-only attribute doesn't block writes.
            // Keep the backup open without FILE_SHARE_DELETE instead.
            fs::OpenOptions::new()
                .read(true)
                .share_mode(1) // FILE_SHARE_READ
                .open(fx.protection_backup_path())
                .expect("hold backup against replacement")
        };
        let lock_result = protection::lock_protection(
            &fx.workspace,
            lock_request(
                fx.project_id,
                "v1",
                "readonly-lock-c2",
                range_object(fx.c2, 50, 60),
            ),
        )
        .await;
        let repair_result = protection::repair_protection(&fx.workspace).await;
        let edit_result = apply(
            &fx,
            edit_input(
                fx.project_id,
                "readonly-backup-edit",
                "v1",
                json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 75}]}),
            ),
        )
        .await;
        #[cfg(unix)]
        fs::set_permissions(&fx.workspace.dir, original_permissions)
            .expect("restore project dir perms");
        #[cfg(windows)]
        drop(held_backup);
        let lock_error = lock_result.expect_err("blocked protection write prevents lock changes");
        assert_eq!(lock_error.code, ProtectionErrorCode::Storage, "{lock_error:?}");
        let repair_error = repair_result.expect_err("blocked protection write prevents backup rebuild");
        assert!(
            matches!(
                repair_error.code,
                ProtectionErrorCode::Storage | ProtectionErrorCode::CorruptProtection
            ),
            "{repair_error:?}"
        );
        assert!(repair_error.context["repairable"] == json!(false) || repair_error.retryable);
        assert!(edit_result.is_err(), "blocked protection write prevents edits");
        assert_eq!(fx.version_count().await, 1);
        assert_eq!(fx.project_bytes().await, project_before);
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);
        assert_eq!(fx.state(fx.v1).await.expect("state").locks.len(), 1);
        let repaired = protection::repair_protection(&fx.workspace)
            .await
            .expect("repair rebuilds corrupt backup after permissions restored");
        assert!(repaired.repaired);
        assert!(repaired.had_protection);
        assert_eq!(
            fs::read(fx.protection_path()).expect("main"),
            fs::read(fx.protection_backup_path()).expect("backup")
        );
        assert_eq!(fx.state(fx.v1).await.expect("state").locks.len(), 1);
    }
}

#[tokio::test]
async fn http_and_mcp_double_corrupt_report_manual_repair_and_preserve_original() {
    // HTTP protection endpoints + manual /edits consistency on double corrupt.
    {
        let fx = http_fixture("HTTP双坏").await;
        let v1 = fx.workspace.snapshot().await.current.expect("v1");
        let lock_path = format!("/api/projects/{}/protections/locks", fx.project_id);
        let lock_body = json!({
            "project_id": fx.project_id.to_string(),
            "expected_revision": "v1",
            "request_id": "http-double-corrupt-lock",
            "object": {"kind": "range", "clip": fx.c1.to_string(), "start_frame": 0, "end_frame": 10}
        });
        let (status, _, text) =
            send_json(&fx.router, fx.port, "POST", &lock_path, Some(&lock_body)).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let main_path = fx.workspace.dir.join(protection::PROTECTION_FILE);
        let backup_path = fx.workspace.dir.join(protection::PROTECTION_BACKUP_FILE);
        fs::write(&main_path, b"{corrupt-http-main").expect("bad main");
        fs::write(&backup_path, b"{corrupt-http-backup").expect("bad backup");
        let project_before = fs::read(fx.workspace.dir.join("project.json")).expect("project");
        let repair_path = format!("/api/projects/{}/protections/repair", fx.project_id);
        let (status, payload, text) =
            send_json(&fx.router, fx.port, "POST", &repair_path, Some(&json!({}))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(payload["ok"], json!(false));
        assert_eq!(payload["error"]["code"], json!("corrupt_protection"));
        assert_eq!(payload["error"]["context"]["reason"], json!("main_and_backup_corrupt"));
        assert_eq!(payload["error"]["context"]["repairable"], json!(false));
        assert_eq!(payload["error"]["context"]["retryable"], json!(false));
        assert_eq!(payload["error"]["retryable"], json!(false));
        let get_path = format!("/api/projects/{}/protections", fx.project_id);
        let (status, payload, _) = send_json(&fx.router, fx.port, "GET", &get_path, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(payload["error"]["code"], json!("corrupt_protection"));
        assert_eq!(payload["error"]["context"]["repairable"], json!(false));
        assert_eq!(payload["error"]["context"]["reason"], json!("main_and_backup_corrupt"));
        let edit_path = format!("/api/projects/{}/edits", fx.project_id);
        let manual = json!({
            "expected_revision": v1.to_string(),
            "action": "remove_range",
            "selection": {
                "revision_id": v1.to_string(),
                "start_frame": 2,
                "end_frame": 8,
                "clip_id": fx.c1.to_string()
            }
        });
        let (status, _, text) = send_json(&fx.router, fx.port, "POST", &edit_path, Some(&manual)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert!(text.contains("corrupt_protection"), "{text}");
        assert!(text.contains("main_and_backup_corrupt"), "{text}");
        assert_eq!(
            fs::read(fx.workspace.dir.join("project.json")).expect("project"),
            project_before
        );
        assert_eq!(fs::read(&main_path).expect("main"), b"{corrupt-http-main");
        assert_eq!(fs::read(&backup_path).expect("backup"), b"{corrupt-http-backup");
        assert_eq!(fx.workspace.snapshot().await.revisions.len(), 1);
    }
    // Real stdio MCP on double corrupt.
    {
        let seed = seed_mcp("mcp-double-corrupt", false, false, true).await;
        fs::write(seed.protection_path(), b"{corrupt-mcp-main").expect("bad main");
        fs::write(seed.protection_backup_path(), b"{corrupt-mcp-backup").expect("bad backup");
        let manifest_before = fs::read(seed.manifest_path()).expect("manifest");
        let main_before = fs::read(seed.protection_path()).expect("main");
        let backup_before = fs::read(seed.protection_backup_path()).expect("backup");
        let mut client = McpStdio::spawn(&seed.data_dir);
        client.initialize();
        mcp_open(&mut client, &seed.folder, seed.project_id);
        let (is_error, payload, raw) = mcp_apply_edit(
            &mut client,
            &seed,
            "mcp-double-corrupt-edit",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        );
        assert!(is_error, "double corrupt must fail in MCP: {raw}");
        assert_eq!(payload["error"]["code"], json!("invalid_edit"));
        let details = &payload["error"]["details"];
        assert_eq!(details["protection_code"], json!("corrupt_protection"));
        assert_eq!(details["protection_kind"], json!("record_corrupt"));
        assert_eq!(details["reason"], json!("main_and_backup_corrupt"));
        assert_eq!(details["repairable"], json!(false));
        assert_eq!(details["retryable"], json!(false));
        assert_eq!(details["repair_action"], json!("manual_repair_required"));
        assert_no_mcp_path_leak(&raw, &seed);
        assert_eq!(fs::read(seed.manifest_path()).expect("manifest"), manifest_before);
        assert_eq!(fs::read(seed.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), backup_before);
        let _ = client.finish();
        let store = open_store_retry(&seed.data_dir).await;
        let workspace = store.get(seed.project_id).await.expect("workspace");
        let repair_error = protection::repair_protection(&workspace)
            .await
            .expect_err("MCP double corrupt cannot repair");
        assert_eq!(repair_error.code, ProtectionErrorCode::CorruptProtection);
        assert_eq!(repair_error.context["reason"], json!("main_and_backup_corrupt"));
        assert_eq!(repair_error.context["repairable"], json!(false));
        assert_eq!(fs::read(seed.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), backup_before);
    }
}

// ---------------------------------------------------------------------------
// Round 4: future schema / unknown field / duplicate key fail-closed (no silent overwrite)
// ---------------------------------------------------------------------------

fn read_json_file(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read json")).expect("parse json")
}

fn write_json_file(path: &Path, value: &Value) {
    let mut bytes = serde_json::to_vec_pretty(value).expect("serialize json");
    bytes.push(b'\n');
    fs::write(path, bytes).expect("write json");
}

async fn assert_unmigratable_protection_rejected(
    fx: &Fx,
    label: &str,
    expected_reason: &str,
    expected_source: &str,
    expected_schema: Option<u64>,
) {
    let main_before = fs::read(fx.protection_path()).ok();
    let backup_before = fs::read(fx.protection_backup_path()).ok();
    let project_before = fx.project_bytes().await;
    let count_before = fx.version_count().await;
    let current = fx.workspace.snapshot().await.current.expect("current");

    let load_error = protection::load_protection_file(&fx.workspace)
        .expect_err(&format!("{label}: load must reject non-migratable protection"));
    assert_eq!(load_error.code, ProtectionErrorCode::CorruptProtection, "{label}: {load_error:?}");
    assert_eq!(load_error.context["reason"], json!(expected_reason), "{label}");
    assert_eq!(load_error.context["source"], json!(expected_source), "{label}");
    assert_eq!(load_error.context["repairable"], json!(false), "{label}");
    assert_eq!(load_error.context["retryable"], json!(false), "{label}");
    assert_eq!(load_error.context["future_format"], json!(true), "{label}");
    assert_eq!(load_error.context["unmigratable"], json!(true), "{label}");
    if let Some(version) = expected_schema {
        assert_eq!(load_error.context["schema_version"], json!(version), "{label}");
    }
    assert_eq!(load_error.retryable, false);

    let edit_error = apply(
        fx,
        edit_input(
            fx.project_id,
            &format!("{label}-edit"),
            &current.to_string(),
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        ),
    )
    .await
    .expect_err(&format!("{label}: edit must reject"));
    assert_eq!(edit_error.code, "invalid_edit", "{label}: {edit_error:?}");
    let details = &edit_error.details;
    assert_eq!(details["protection_code"], json!("corrupt_protection"), "{label}");
    assert_eq!(details["protection_kind"], json!("record_corrupt"), "{label}");
    assert_eq!(details["reason"], json!(expected_reason), "{label}");
    assert_eq!(details["source"], json!(expected_source), "{label}");
    assert_eq!(details["repairable"], json!(false), "{label}");
    assert_eq!(details["retryable"], json!(false), "{label}");
    assert_eq!(details["repair_action"], json!("manual_repair_required"), "{label}");
    assert_eq!(details["future_format"], json!(true), "{label}");
    assert_eq!(details["unmigratable"], json!(true), "{label}");
    if let Some(version) = expected_schema {
        assert_eq!(details["schema_version"], json!(version), "{label}");
    }

    let lock_error = protection::lock_protection(
        &fx.workspace,
        lock_request(
            fx.project_id,
            "v1",
            &format!("{label}-lock-new"),
            range_object(fx.c2, 50, 60),
        ),
    )
    .await
    .expect_err(&format!("{label}: lock must reject"));
    assert_eq!(lock_error.code, ProtectionErrorCode::CorruptProtection, "{label}");
    assert_eq!(lock_error.context["reason"], json!(expected_reason), "{label}");
    assert_eq!(lock_error.context["source"], json!(expected_source), "{label}");
    assert_eq!(lock_error.context["repairable"], json!(false), "{label}");

    let unlock_error = protection::unlock_protection(
        &fx.workspace,
        lock_request(
            fx.project_id,
            "v1",
            &format!("{label}-unlock-existing"),
            range_object(fx.c1, 0, 10),
        ),
    )
    .await
    .expect_err(&format!("{label}: unlock must reject"));
    assert_eq!(unlock_error.code, ProtectionErrorCode::CorruptProtection, "{label}");
    assert_eq!(unlock_error.context["reason"], json!(expected_reason), "{label}");
    assert_eq!(unlock_error.context["source"], json!(expected_source), "{label}");
    assert_eq!(unlock_error.context["repairable"], json!(false), "{label}");

    for attempt in 0..2 {
        let repair_error = protection::repair_protection(&fx.workspace)
            .await
            .expect_err(&format!("{label}: repair attempt {attempt} must reject"));
        assert_eq!(repair_error.code, ProtectionErrorCode::CorruptProtection, "{label}");
        assert_eq!(repair_error.context["reason"], json!(expected_reason), "{label}");
        assert_eq!(repair_error.context["source"], json!(expected_source), "{label}");
        assert_eq!(repair_error.context["repairable"], json!(false), "{label}");
        assert_eq!(repair_error.context["retryable"], json!(false), "{label}");
    }

    assert_eq!(fx.version_count().await, count_before, "{label}: version changed");
    assert_eq!(fx.project_bytes().await, project_before, "{label}: project bytes changed");
    assert_eq!(fs::read(fx.protection_path()).ok(), main_before, "{label}: main bytes changed");
    assert_eq!(
        fs::read(fx.protection_backup_path()).ok(),
        backup_before,
        "{label}: backup bytes changed"
    );
}

#[tokio::test]
async fn future_schema_unknown_field_and_duplicate_keys_fail_closed_without_overwrite() {
    // Backup schema_version=2 with valid main.
    {
        let fx = locked_fx("未来备份schema2").await;
        let mut value = read_json_file(&fx.protection_backup_path());
        value["schema_version"] = json!(2);
        write_json_file(&fx.protection_backup_path(), &value);
        assert_unmigratable_protection_rejected(
            &fx,
            "backup-schema2",
            "unsupported_protection_schema",
            "backup",
            Some(2),
        )
        .await;
    }
    // Future schema missing all v1 fields must still classify as unsupported schema,
    // not ordinary corruption that could be silently ignored/rebuilt.
    {
        let fx = locked_fx("未来备份schema2缺字段").await;
        fs::write(
            fx.protection_backup_path(),
            br#"{"schema_version":2}"#,
        )
        .expect("write minimal future backup");
        assert_unmigratable_protection_rejected(
            &fx,
            "backup-schema2-minimal",
            "unsupported_protection_schema",
            "backup",
            Some(2),
        )
        .await;
    }
    // Backup top-level unknown future field.
    {
        let fx = locked_fx("未来备份未知顶层字段").await;
        let mut value = read_json_file(&fx.protection_backup_path());
        value["future_protection_extension"] = json!({"future": true});
        write_json_file(&fx.protection_backup_path(), &value);
        assert_unmigratable_protection_rejected(
            &fx,
            "backup-unknown-top",
            "unknown_protection_field",
            "backup",
            Some(1),
        )
        .await;
    }
    // Backup nested unknown future field.
    {
        let fx = locked_fx("未来备份未知嵌套字段").await;
        let mut value = read_json_file(&fx.protection_backup_path());
        if let Some(revisions) = value["revisions"].as_object_mut() {
            for state in revisions.values_mut() {
                if let Some(object) = state.as_object_mut() {
                    object.insert("future_state_extension".into(), json!(true));
                }
            }
        }
        write_json_file(&fx.protection_backup_path(), &value);
        assert_unmigratable_protection_rejected(
            &fx,
            "backup-unknown-nested",
            "unknown_protection_field",
            "backup",
            Some(1),
        )
        .await;
    }
    // Backup unknown enum variant in a valid typed field.
    {
        let fx = locked_fx("未来备份未知枚举").await;
        let mut value = read_json_file(&fx.protection_backup_path());
        let mut mutated = false;
        if let Some(revisions) = value["revisions"].as_object_mut() {
            for state in revisions.values_mut() {
                if let Some(locks) = state.get_mut("locks").and_then(Value::as_array_mut)
                    && let Some(target) = locks
                        .first_mut()
                        .and_then(|lock| lock.get_mut("targets"))
                        .and_then(Value::as_array_mut)
                        .and_then(|targets| targets.first_mut())
                    && let Some(object) = target.as_object_mut()
                {
                    object.insert("kind".into(), json!("future_kind"));
                    mutated = true;
                    break;
                }
            }
        }
        assert!(mutated, "lock target kind must be mutated");
        write_json_file(&fx.protection_backup_path(), &value);
        assert_unmigratable_protection_rejected(
            &fx,
            "backup-unknown-enum",
            "unknown_protection_enum",
            "backup",
            Some(1),
        )
        .await;
    }
    // Duplicate JSON keys: top-level, nested, escaped equivalent key, null duplicate.
    for (label, bytes) in [
        ("dup-top", br#"{"schema_version":1,"schema_version":1}"#.as_slice()),
        (
            "dup-nested",
            br#"{"schema_version":1,"revisions":{"00000000-0000-0000-0000-000000000000":{"revision_id":"00000000-0000-0000-0000-000000000000","revision_id":"00000000-0000-0000-0000-000000000000"}}}"#.as_slice(),
        ),
        (
            "dup-escaped",
            r#"{"schema_version":1,"schema_vers\u0069on":1}"#.as_bytes(),
        ),
        (
            "dup-null",
            br#"{"schema_version":1,"requests":null,"requests":null}"#.as_slice(),
        ),
    ] {
        let fx = locked_fx(&format!("未来备份重复键-{label}")).await;
        fs::write(fx.protection_backup_path(), bytes).expect("write duplicate backup");
        assert_unmigratable_protection_rejected(&fx, label, "duplicate_key", "backup", Some(1))
            .await;
    }
    // Main future schema/unknown field/duplicate with valid backup: never restore/overwrite.
    {
        let fx = locked_fx("未来主schema2").await;
        let mut value = read_json_file(&fx.protection_path());
        value["schema_version"] = json!(2);
        write_json_file(&fx.protection_path(), &value);
        assert_unmigratable_protection_rejected(
            &fx,
            "main-schema2",
            "unsupported_protection_schema",
            "main",
            Some(2),
        )
        .await;
    }
    {
        let fx = locked_fx("未来主未知字段").await;
        let mut value = read_json_file(&fx.protection_path());
        value["Future_Protection_Extension"] = json!(true);
        write_json_file(&fx.protection_path(), &value);
        assert_unmigratable_protection_rejected(
            &fx,
            "main-unknown-field",
            "unknown_protection_field",
            "main",
            Some(1),
        )
        .await;
    }
    {
        let fx = locked_fx("未来主重复键").await;
        fs::write(
            fx.protection_path(),
            br#"{"schema_version":1,"schema_version":1}"#,
        )
        .expect("write duplicate main");
        assert_unmigratable_protection_rejected(
            &fx,
            "main-duplicate",
            "duplicate_key",
            "main",
            Some(1),
        )
        .await;
    }
    // Mixed main ordinary corruption + backup future schema: reject future backup, preserve both.
    {
        let fx = locked_fx("主普通坏备未来schema").await;
        fs::write(fx.protection_path(), b"{ordinary-bad-main").expect("bad main");
        let mut value = read_json_file(&fx.protection_backup_path());
        value["schema_version"] = json!(2);
        write_json_file(&fx.protection_backup_path(), &value);
        assert_unmigratable_protection_rejected(
            &fx,
            "main-ordinary-backup-schema2",
            "unsupported_protection_schema",
            "backup",
            Some(2),
        )
        .await;
    }
    // Main missing + backup future schema: reject backup, do not create main.
    {
        let fx = locked_fx("主缺备未来schema").await;
        fs::remove_file(fx.protection_path()).expect("remove main");
        let mut value = read_json_file(&fx.protection_backup_path());
        value["schema_version"] = json!(2);
        write_json_file(&fx.protection_backup_path(), &value);
        assert_unmigratable_protection_rejected(
            &fx,
            "main-missing-backup-schema2",
            "unsupported_protection_schema",
            "backup",
            Some(2),
        )
        .await;
    }
    // Both future structures: main source reported first; both bytes untouched.
    {
        let fx = locked_fx("主备均未来结构").await;
        let mut main_value = read_json_file(&fx.protection_path());
        main_value["schema_version"] = json!(2);
        write_json_file(&fx.protection_path(), &main_value);
        let mut backup_value = read_json_file(&fx.protection_backup_path());
        backup_value["future_backup_extension"] = json!(true);
        write_json_file(&fx.protection_backup_path(), &backup_value);
        assert_unmigratable_protection_rejected(
            &fx,
            "both-future-main-schema2",
            "unsupported_protection_schema",
            "main",
            Some(2),
        )
        .await;
    }
    // Ordinary same-format backup damage (invalid syntax / malformed `{}` / bad checksum)
    // must still be recoverable from valid main (classification not over-broadened).
    for (label, make_bad) in [
        ("syntax", 0usize),
        ("empty-object", 1usize),
        ("bad-checksum", 2usize),
    ] {
        let fx = locked_fx(&format!("普通坏备份仍可恢复-{label}")).await;
        match make_bad {
            0 => fs::write(fx.protection_backup_path(), b"{\"schema_version\":1")
                .expect("truncate backup"),
            1 => fs::write(fx.protection_backup_path(), b"{}").expect("malformed backup"),
            _ => {
                let mut value = read_json_file(&fx.protection_backup_path());
                value["checksum"] = json!("0".repeat(64));
                write_json_file(&fx.protection_backup_path(), &value);
            }
        }
        assert!(protection::load_protection_file(&fx.workspace)
            .expect("ordinary corrupt backup must not block main")
            .is_some());
        let repaired = protection::repair_protection(&fx.workspace)
            .await
            .expect("ordinary corrupt backup repaired from valid main");
        assert!(repaired.repaired, "{label}");
        assert!(!repaired.restored_from_backup, "{label}");
        assert_eq!(
            fs::read(fx.protection_path()).expect("main"),
            fs::read(fx.protection_backup_path()).expect("backup"),
            "{label}"
        );
        let details = assert_blocked_delete(&fx, &format!("ordinary-repaired-{label}")).await;
        assert_eq!(details["protection_code"], json!("locked_region"));
    }
}

#[tokio::test]
async fn future_backup_rejects_restart_replay_and_allows_original_replay_without_overwrite() {
    // Commit v2 before introducing future backup, then check replay is read-only
    // and does not overwrite future bytes; new edits/restart reject.
    let fx = locked_fx("未来备份重放重启").await;
    let base_input = edit_input(
        fx.project_id,
        "future-replay-base",
        "v1",
        json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
    );
    let v2 = apply(&fx, base_input.clone())
        .await
        .expect("base v2")
        .commit
        .revision_id;
    let mut value = read_json_file(&fx.protection_backup_path());
    value["schema_version"] = json!(2);
    write_json_file(&fx.protection_backup_path(), &value);
    let main_before = fs::read(fx.protection_path()).expect("main");
    let backup_before = fs::read(fx.protection_backup_path()).expect("backup");
    let project_before = fx.project_bytes().await;
    let replay = apply(&fx, base_input)
        .await
        .expect("T07 replay does not overwrite future backup");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, v2);
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.project_bytes().await, project_before);
    assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
    assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);
    let new_edit = edit_input(
        fx.project_id,
        "future-replay-new-edit",
        &v2.to_string(),
        json!({"operations": [{"op": "remove_range", "start_frame": 60, "end_frame": 65}]}),
    );
    let error = apply(&fx, new_edit.clone())
        .await
        .expect_err("new edit rejected under future backup");
    assert_eq!(error.details["reason"], json!("unsupported_protection_schema"));
    assert_eq!(error.details["source"], json!("backup"));
    assert_eq!(error.details["schema_version"], json!(2));
    assert_eq!(error.details["repairable"], json!(false));
    assert_eq!(error.details["repair_action"], json!("manual_repair_required"));
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
    assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);

    // Concurrent new edit + repair both reject under the future backup and
    // leave every original byte untouched.
    let concurrent_edit = edit_input(
        fx.project_id,
        "future-concurrent-edit",
        &v2.to_string(),
        json!({"operations": [{"op": "remove_range", "start_frame": 60, "end_frame": 65}]}),
    );
    let (edit_result, repair_result) = tokio::join!(
        apply(&fx, concurrent_edit),
        protection::repair_protection(&fx.workspace),
    );
    let concurrent_error = edit_result.expect_err("concurrent edit rejected under future backup");
    assert_eq!(
        concurrent_error.details["reason"],
        json!("unsupported_protection_schema")
    );
    assert_eq!(concurrent_error.details["source"], json!("backup"));
    assert_eq!(concurrent_error.details["repairable"], json!(false));
    let concurrent_repair_error =
        repair_result.expect_err("concurrent repair rejected under future backup");
    assert_eq!(
        concurrent_repair_error.context["reason"],
        json!("unsupported_protection_schema")
    );
    assert_eq!(concurrent_repair_error.context["source"], json!("backup"));
    assert_eq!(concurrent_repair_error.context["repairable"], json!(false));
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.project_bytes().await, project_before);
    assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
    assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);

    // Restart (Store reopen) keeps the same fail-closed classification/bytes.
    let fx = fx.reopen().await;
    let load_error = protection::load_protection_file(&fx.workspace)
        .expect_err("after restart future backup still rejected");
    assert_eq!(load_error.context["reason"], json!("unsupported_protection_schema"));
    assert_eq!(load_error.context["source"], json!("backup"));
    assert_eq!(load_error.context["schema_version"], json!(2));
    assert_eq!(load_error.context["repairable"], json!(false));
    let error = apply(
        &fx,
        edit_input(
            fx.project_id,
            "future-after-restart-edit",
            &v2.to_string(),
            json!({"operations": [{"op": "remove_range", "start_frame": 60, "end_frame": 65}]}),
        ),
    )
    .await
    .expect_err("edit after restart rejected");
    assert_eq!(error.details["reason"], json!("unsupported_protection_schema"));
    let repair_error = protection::repair_protection(&fx.workspace)
        .await
        .expect_err("repair after restart rejected");
    assert_eq!(repair_error.context["reason"], json!("unsupported_protection_schema"));
    assert_eq!(repair_error.context["source"], json!("backup"));
    assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
    assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);
    let _ = value;
}

#[tokio::test]
async fn future_backup_rejects_t29_speech_http_and_mcp_with_structured_fields_and_no_write() {
    // T29 submit_speech_edit_value path.
    {
        let fx = Fx::new("未来备份T29", false).await;
        let config = backend_config(&fx);
        let transcript = build_transcript(&fx, "v1").await;
        write_cache(&fx, &config, Some("zh"), &transcript).await;
        let built = build_index(&fx, "idx-future-backup", "v1", Some("zh"), &config).await;
        register_built_speech_index(&fx.workspace, built).expect("register index");
        protection::lock_protection(
            &fx.workspace,
            lock_request(
                fx.project_id,
                "v1",
                "lock-future-t29",
                range_object(fx.c1, 0, 10),
            ),
        )
        .await
        .expect("lock creates protection files for T29 fixture");
        let mut value = read_json_file(&fx.protection_backup_path());
        value["schema_version"] = json!(2);
        write_json_file(&fx.protection_backup_path(), &value);
        let main_before = fs::read(fx.protection_path()).expect("main");
        let backup_before = fs::read(fx.protection_backup_path()).expect("backup");
        let project_before = fx.project_bytes().await;
        let request = speech_request(
            &fx,
            "idx-future-backup",
            &fx.v1.to_string(),
            "speech-future-backup",
            json!([{"op": "remove_words", "clip": "c2", "first": "w7", "last_inclusive": "w8"}]),
        );
        let error = submit_speech_edit_value(&fx.workspace, &request)
            .await
            .expect_err("T29 must reject future backup");
        assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord, "{error:?}");
        assert_eq!(error.context["reason"], json!("unsupported_protection_schema"));
        assert_eq!(error.context["source"], json!("backup"));
        assert_eq!(error.context["schema_version"], json!(2));
        assert_eq!(error.context["repairable"], json!(false));
        assert_eq!(error.context["retryable"], json!(false));
        assert_eq!(fx.version_count().await, 1);
        assert_eq!(fx.project_bytes().await, project_before);
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);
    }
    // HTTP protections/repair, edges and manual /edits.
    {
        let fx = http_fixture("HTTP未来备份").await;
        let lock_path = format!("/api/projects/{}/protections/locks", fx.project_id);
        let lock_body = json!({
            "project_id": fx.project_id.to_string(),
            "expected_revision": "v1",
            "request_id": "http-future-backup-lock",
            "object": {"kind": "range", "clip": fx.c1.to_string(), "start_frame": 0, "end_frame": 10}
        });
        let (status, _, text) =
            send_json(&fx.router, fx.port, "POST", &lock_path, Some(&lock_body)).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let backup_path = fx.workspace.dir.join(protection::PROTECTION_BACKUP_FILE);
        let main_path = fx.workspace.dir.join(protection::PROTECTION_FILE);
        let mut value = read_json_file(&backup_path);
        value["schema_version"] = json!(2);
        write_json_file(&backup_path, &value);
        let main_before = fs::read(&main_path).expect("main");
        let backup_before = fs::read(&backup_path).expect("backup");
        let project_before = fs::read(fx.workspace.dir.join("project.json")).expect("project");
        let repair_path = format!("/api/projects/{}/protections/repair", fx.project_id);
        let (status, payload, text) =
            send_json(&fx.router, fx.port, "POST", &repair_path, Some(&json!({}))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(payload["error"]["code"], json!("corrupt_protection"));
        assert_eq!(payload["error"]["context"]["reason"], json!("unsupported_protection_schema"));
        assert_eq!(payload["error"]["context"]["source"], json!("backup"));
        assert_eq!(payload["error"]["context"]["schema_version"], json!(2));
        assert_eq!(payload["error"]["context"]["repairable"], json!(false));
        let (status, payload, _) =
            send_json(&fx.router, fx.port, "POST", &lock_path, Some(&lock_body)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(payload["error"]["context"]["reason"], json!("unsupported_protection_schema"));
        let get_path = format!("/api/projects/{}/protections", fx.project_id);
        let (status, payload, text) =
            send_json(&fx.router, fx.port, "GET", &get_path, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(payload["error"]["code"], json!("corrupt_protection"));
        assert_eq!(payload["error"]["context"]["reason"], json!("unsupported_protection_schema"));
        assert_eq!(payload["error"]["context"]["source"], json!("backup"));
        assert_eq!(payload["error"]["context"]["schema_version"], json!(2));
        assert_eq!(payload["error"]["context"]["repairable"], json!(false));
        let unlock_path = format!("/api/projects/{}/protections/unlocks", fx.project_id);
        let unlock_body = json!({
            "project_id": fx.project_id.to_string(),
            "expected_revision": "v1",
            "request_id": "http-future-backup-unlock",
            "object": {"kind": "range", "clip": fx.c1.to_string(), "start_frame": 0, "end_frame": 10}
        });
        let (status, payload, text) =
            send_json(&fx.router, fx.port, "POST", &unlock_path, Some(&unlock_body)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(payload["error"]["code"], json!("corrupt_protection"));
        assert_eq!(payload["error"]["context"]["reason"], json!("unsupported_protection_schema"));
        assert_eq!(payload["error"]["context"]["source"], json!("backup"));
        assert_eq!(payload["error"]["context"]["schema_version"], json!(2));
        assert_eq!(payload["error"]["context"]["repairable"], json!(false));
        let edit_path = format!("/api/projects/{}/edits", fx.project_id);
        let v1 = fx.workspace.snapshot().await.current.expect("v1");
        let manual = json!({
            "expected_revision": v1.to_string(),
            "action": "remove_range",
            "selection": {
                "revision_id": v1.to_string(),
                "start_frame": 2,
                "end_frame": 8,
                "clip_id": fx.c1.to_string()
            }
        });
        let (status, payload, text) =
            send_json(&fx.router, fx.port, "POST", &edit_path, Some(&manual)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        let message = payload["error"]
            .as_str()
            .or_else(|| text.strip_prefix(r#"{"error":""#))
            .unwrap_or(&text);
        assert!(message.contains("unsupported_protection_schema"), "{text}");
        assert!(message.contains("\"source\":\"backup\""), "{text}");
        assert_eq!(fs::read(&main_path).expect("main"), main_before);
        assert_eq!(fs::read(&backup_path).expect("backup"), backup_before);
        assert_eq!(fs::read(fx.workspace.dir.join("project.json")).expect("project"), project_before);
    }
    // Real stdio MCP apply_edit + job=true zero write.
    {
        let seed = seed_mcp("mcp-future-backup", false, false, true).await;
        let mut value = read_json_file(&seed.protection_backup_path());
        value["schema_version"] = json!(2);
        write_json_file(&seed.protection_backup_path(), &value);
        let manifest_before = fs::read(seed.manifest_path()).expect("manifest");
        let main_before = fs::read(seed.protection_path()).expect("main");
        let backup_before = fs::read(seed.protection_backup_path()).expect("backup");
        let mut client = McpStdio::spawn(&seed.data_dir);
        client.initialize();
        mcp_open(&mut client, &seed.folder, seed.project_id);
        let (is_error, payload, raw) = mcp_apply_edit(
            &mut client,
            &seed,
            "mcp-future-backup-edit",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        );
        assert!(is_error, "future backup must fail in MCP: {raw}");
        assert_eq!(payload["error"]["code"], json!("invalid_edit"));
        let details = &payload["error"]["details"];
        assert_eq!(details["protection_code"], json!("corrupt_protection"));
        assert_eq!(details["protection_kind"], json!("record_corrupt"));
        assert_eq!(details["reason"], json!("unsupported_protection_schema"));
        assert_eq!(details["source"], json!("backup"));
        assert_eq!(details["schema_version"], json!(2));
        assert_eq!(details["repairable"], json!(false));
        assert_eq!(details["retryable"], json!(false));
        assert_eq!(details["future_format"], json!(true));
        assert_eq!(details["unmigratable"], json!(true));
        assert_eq!(details["repair_action"], json!("manual_repair_required"));
        assert_no_mcp_path_leak(&raw, &seed);
        // job=true uses same apply_edit path; failed job keeps fixed B05 error-only envelope.
        let (is_error, submitted, raw_submit) = client.call_tool(
            "project_task",
            json!({
                "folder": seed.folder.to_str().expect("folder"),
                "action": "apply_edit",
                "job": true,
                "input": {
                    "project_id": seed.project_id.to_string(),
                    "request_id": "mcp-future-backup-job",
                    "expected_revision": "v1",
                    "operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}],
                    "proof": "none",
                    "compact": true
                }
            }),
        );
        assert!(!is_error, "job submit failed: {raw_submit}");
        let job_id = submitted["job_id"].as_str().expect("job id").to_string();
        let mut terminal = Value::Null;
        for _ in 0..200 {
            let (is_error, status, raw_status) = client.call_tool(
                "project_task",
                json!({
                    "folder": seed.folder.to_str().expect("folder"),
                    "action": "job_status",
                    "input": {"job_id": job_id}
                }),
            );
            assert!(!is_error, "job status failed: {raw_status}");
            if matches!(status["state"].as_str(), Some("failed" | "cancelled")) {
                terminal = status;
                break;
            }
            assert_ne!(status["state"], json!("completed"), "future protection job must not complete");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(terminal["state"], json!("failed"), "job must terminate failed: {terminal}");
        assert_eq!(terminal["error"]["code"], json!("invalid_edit"), "{terminal}");
        assert_eq!(terminal["result"], Value::Null, "{terminal}");
        assert_eq!(fs::read(seed.manifest_path()).expect("manifest"), manifest_before);
        assert_eq!(fs::read(seed.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), backup_before);
        let _ = client.finish();
        let store = open_store_retry(&seed.data_dir).await;
        let workspace = store.get(seed.project_id).await.expect("workspace");
        let repair_error = protection::repair_protection(&workspace)
            .await
            .expect_err("future backup repair rejected after MCP");
        assert_eq!(repair_error.context["reason"], json!("unsupported_protection_schema"));
        assert_eq!(repair_error.context["source"], json!("backup"));
        assert_eq!(repair_error.context["repairable"], json!(false));
        assert_eq!(fs::read(seed.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), backup_before);
    }
}

// ---------------------------------------------------------------------------
// Round 5: extreme numeric / lexical schema_version and parser boundaries
// ---------------------------------------------------------------------------

fn replace_schema_member(path: &Path, replacement: &str) {
    let text = fs::read_to_string(path).expect("read protection text");
    let needle = "\"schema_version\": 1";
    let index = text.find(needle).expect("schema_version member");
    let mut output = String::new();
    output.push_str(&text[..index]);
    output.push_str(replacement);
    output.push_str(&text[index + needle.len()..]);
    fs::write(path, output).expect("write protection replacement");
}

fn replace_schema_token(path: &Path, token: &str) {
    replace_schema_member(path, &format!("\"schema_version\": {token}"));
}

fn prepend_bom(path: &Path) {
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend(fs::read(path).expect("read for bom"));
    fs::write(path, bytes).expect("write bom");
}

async fn assert_extreme_protection_rejected(
    fx: &Fx,
    label: &str,
    expected_reason: &str,
    expected_source: &str,
    expected_schema: &Value,
) {
    let main_before = fs::read(fx.protection_path()).ok();
    let backup_before = fs::read(fx.protection_backup_path()).ok();
    let project_before = fx.project_bytes().await;
    let count_before = fx.version_count().await;
    let current = fx.workspace.snapshot().await.current.expect("current");

    let load_error = protection::load_protection_file(&fx.workspace)
        .expect_err(&format!("{label}: load must reject"));
    assert_eq!(load_error.code, ProtectionErrorCode::CorruptProtection, "{label}: {load_error:?}");
    assert_eq!(load_error.context["reason"], json!(expected_reason), "{label}");
    assert_eq!(load_error.context["source"], json!(expected_source), "{label}");
    assert_eq!(load_error.context["repairable"], json!(false), "{label}");
    assert_eq!(load_error.context["retryable"], json!(false), "{label}");
    assert_eq!(load_error.context["future_format"], json!(true), "{label}");
    assert_eq!(load_error.context["unmigratable"], json!(true), "{label}");
    assert_eq!(
        load_error.context["repair_action"],
        json!("manual_repair_required"),
        "{label}"
    );
    assert_eq!(&load_error.context["schema_version"], expected_schema, "{label}");
    assert!(load_error.message.len() <= 2048, "{label}: huge message");
    let context_text = serde_json::to_string(&load_error.context).expect("context json");
    assert!(context_text.len() <= 4096, "{label}: huge context {}", context_text.len());

    let edit_error = apply(
        fx,
        edit_input(
            fx.project_id,
            &format!("{label}-edit"),
            &current.to_string(),
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        ),
    )
    .await
    .expect_err(&format!("{label}: edit must reject"));
    assert_eq!(edit_error.code, "invalid_edit", "{label}: {edit_error:?}");
    let details = &edit_error.details;
    assert_eq!(details["protection_code"], json!("corrupt_protection"), "{label}");
    assert_eq!(details["protection_kind"], json!("record_corrupt"), "{label}");
    assert_eq!(details["reason"], json!(expected_reason), "{label}");
    assert_eq!(details["source"], json!(expected_source), "{label}");
    assert_eq!(details["schema_version"], *expected_schema, "{label}");
    assert_eq!(details["repairable"], json!(false), "{label}");
    assert_eq!(details["retryable"], json!(false), "{label}");
    assert_eq!(details["future_format"], json!(true), "{label}");
    assert_eq!(details["unmigratable"], json!(true), "{label}");
    assert_eq!(details["repair_action"], json!("manual_repair_required"), "{label}");

    let lock_error = protection::lock_protection(
        &fx.workspace,
        lock_request(
            fx.project_id,
            "v1",
            &format!("{label}-lock-new"),
            range_object(fx.c2, 50, 60),
        ),
    )
    .await
    .expect_err(&format!("{label}: lock must reject"));
    assert_eq!(lock_error.code, ProtectionErrorCode::CorruptProtection, "{label}");
    assert_eq!(lock_error.context["reason"], json!(expected_reason), "{label}");
    assert_eq!(lock_error.context["source"], json!(expected_source), "{label}");
    assert_eq!(lock_error.context["schema_version"], *expected_schema, "{label}");
    assert_eq!(lock_error.context["repairable"], json!(false), "{label}");

    let unlock_error = protection::unlock_protection(
        &fx.workspace,
        lock_request(
            fx.project_id,
            "v1",
            &format!("{label}-unlock-existing"),
            range_object(fx.c1, 0, 10),
        ),
    )
    .await
    .expect_err(&format!("{label}: unlock must reject"));
    assert_eq!(unlock_error.code, ProtectionErrorCode::CorruptProtection, "{label}");
    assert_eq!(unlock_error.context["reason"], json!(expected_reason), "{label}");
    assert_eq!(unlock_error.context["source"], json!(expected_source), "{label}");
    assert_eq!(unlock_error.context["schema_version"], *expected_schema, "{label}");
    assert_eq!(unlock_error.context["repairable"], json!(false), "{label}");

    for attempt in 0..2 {
        let repair_error = protection::repair_protection(&fx.workspace)
            .await
            .expect_err(&format!("{label}: repair attempt {attempt} must reject"));
        assert_eq!(repair_error.code, ProtectionErrorCode::CorruptProtection, "{label}");
        assert_eq!(repair_error.context["reason"], json!(expected_reason), "{label}");
        assert_eq!(repair_error.context["source"], json!(expected_source), "{label}");
        assert_eq!(repair_error.context["schema_version"], *expected_schema, "{label}");
        assert_eq!(repair_error.context["repairable"], json!(false), "{label}");
        assert_eq!(repair_error.context["retryable"], json!(false), "{label}");
        assert_eq!(repair_error.context["future_format"], json!(true), "{label}");
        assert_eq!(repair_error.context["unmigratable"], json!(true), "{label}");
        assert_eq!(repair_error.context["repaired"], json!(false), "{label}");
        assert_eq!(repair_error.context["main_preserved"], json!(true), "{label}");
        assert_eq!(repair_error.context["backup_preserved"], json!(true), "{label}");
    }

    assert_eq!(fx.version_count().await, count_before, "{label}: version changed");
    assert_eq!(fx.project_bytes().await, project_before, "{label}: project bytes changed");
    assert_eq!(fs::read(fx.protection_path()).ok(), main_before, "{label}: main bytes changed");
    assert_eq!(
        fs::read(fx.protection_backup_path()).ok(),
        backup_before,
        "{label}: backup bytes changed"
    );
}

#[tokio::test]
async fn extreme_schema_version_tokens_rejected_with_all_entry_points_and_bytes_preserved() {
    let long_integer = "9".repeat(200);
    let huge_exponent = format!("1e{}", "9".repeat(150));
    let giant_exponent = format!("1e{}", "9".repeat(10_000));
    let long_integer_expected = json!(format!("{}...", &long_integer[..64]));
    let huge_exponent_expected = json!(format!("{}...", &huge_exponent[..64]));
    let giant_exponent_expected = json!(format!("{}...", &giant_exponent[..64]));

    // Backup-side extreme / non-exact schema_version forms with a valid main.
    let backup_cases: Vec<(&str, String, Value)> = vec![
        ("1e400", "1e400".into(), json!("1e400")),
        ("1e999999", "1e999999".into(), json!("1e999999")),
        ("neg-1e400", "-1e400".into(), json!("-1e400")),
        ("1e309", "1e309".into(), json!("1e309")),
        ("huge-int", "18446744073709551616".into(), json!("18446744073709551616")),
        (
            "neg-huge-int",
            "-9223372036854775809".into(),
            json!("-9223372036854775809"),
        ),
        ("long-int", long_integer.clone(), long_integer_expected.clone()),
        ("huge-exp", huge_exponent.clone(), huge_exponent_expected.clone()),
        ("giant-exp", giant_exponent.clone(), giant_exponent_expected.clone()),
        ("float", "1.0".into(), json!("1.0")),
        ("neg", "-1".into(), json!(-1)),
        ("zero", "0".into(), json!(0)),
        ("u32-over", "4294967296".into(), json!(4294967296u64)),
        ("string", "\"1\"".into(), json!("<string>")),
        ("null", "null".into(), Value::Null),
        ("true", "true".into(), json!(true)),
        ("false", "false".into(), json!(false)),
        ("object", "{}".into(), json!("<object>")),
        ("array", "[]".into(), json!("<array>")),
        ("leading-zero", "01".into(), json!("01")),
        ("ws-1e400", " \n\t1e400\r\n".into(), json!("1e400")),
        ("plus", "+1".into(), json!("+1")),
    ];
    for (label, token, expected) in backup_cases {
        let fx = locked_fx(&format!("极端备份schema-{label}")).await;
        replace_schema_token(&fx.protection_backup_path(), &token);
        assert_extreme_protection_rejected(
            &fx,
            &format!("backup-extreme-{label}"),
            "unsupported_protection_schema",
            "backup",
            &expected,
        )
        .await;
    }

    // Main-side forms with a valid backup: must not fall back to backup/restore.
    let main_cases: Vec<(&str, String, Value)> = vec![
        ("main-1e400", "1e400".into(), json!("1e400")),
        ("main-1e999999", "1e999999".into(), json!("1e999999")),
        ("main-neg-1e400", "-1e400".into(), json!("-1e400")),
        ("main-long-int", long_integer.clone(), long_integer_expected),
        ("main-huge-exp", huge_exponent, huge_exponent_expected),
        ("main-float", "1.0".into(), json!("1.0")),
        ("main-string", "\"1\"".into(), json!("<string>")),
        ("main-null", "null".into(), Value::Null),
        ("main-object", "{}".into(), json!("<object>")),
    ];
    for (label, token, expected) in main_cases {
        let fx = locked_fx(&format!("极端主schema-{label}")).await;
        replace_schema_token(&fx.protection_path(), &token);
        assert_extreme_protection_rejected(
            &fx,
            label,
            "unsupported_protection_schema",
            "main",
            &expected,
        )
        .await;
    }

    // Escaped key forms: unsupported value rejected; canonical duplicate rejected.
    {
        let fx = locked_fx("转义schema键极端值").await;
        replace_schema_member(
            &fx.protection_backup_path(),
            "\"schema_\\u0076ersion\": 1e400",
        );
        assert_extreme_protection_rejected(
            &fx,
            "backup-escaped-key-1e400",
            "unsupported_protection_schema",
            "backup",
            &json!("1e400"),
        )
        .await;
    }
    {
        let fx = locked_fx("转义主schema键极端值").await;
        replace_schema_member(&fx.protection_path(), "\"schema_\\u0076ersion\": 1e400");
        assert_extreme_protection_rejected(
            &fx,
            "main-escaped-key-1e400",
            "unsupported_protection_schema",
            "main",
            &json!("1e400"),
        )
        .await;
    }
    {
        let fx = locked_fx("重复转义键极端值备份").await;
        fs::write(
            fx.protection_backup_path(),
            br#"{"schema_version":1,"schema_\u0076ersion":1e400}"#,
        )
        .expect("write duplicate extreme backup");
        assert_extreme_protection_rejected(
            &fx,
            "backup-duplicate-escaped-extreme",
            "duplicate_key",
            "backup",
            &json!(1),
        )
        .await;
    }
    {
        let fx = locked_fx("重复转义键极端值主").await;
        fs::write(
            fx.protection_path(),
            br#"{"schema_version":1,"schema_\u0076ersion":1e400}"#,
        )
        .expect("write duplicate extreme main");
        assert_extreme_protection_rejected(
            &fx,
            "main-duplicate-escaped-extreme",
            "duplicate_key",
            "main",
            &json!(1),
        )
        .await;
    }

    // Mixed combinations: main ordinary corrupt + backup extreme, main missing +
    // backup extreme, both extreme (main reported first), BOM and trailing garbage.
    {
        let fx = locked_fx("主普通坏备极端").await;
        fs::write(fx.protection_path(), b"{ordinary-bad-main").expect("bad main");
        replace_schema_token(&fx.protection_backup_path(), "1e400");
        assert_extreme_protection_rejected(
            &fx,
            "main-ordinary-backup-1e400",
            "unsupported_protection_schema",
            "backup",
            &json!("1e400"),
        )
        .await;
    }
    {
        let fx = locked_fx("主缺备极端").await;
        fs::remove_file(fx.protection_path()).expect("remove main");
        replace_schema_token(&fx.protection_backup_path(), "1e999999");
        assert_extreme_protection_rejected(
            &fx,
            "main-missing-backup-1e999999",
            "unsupported_protection_schema",
            "backup",
            &json!("1e999999"),
        )
        .await;
    }
    {
        let fx = locked_fx("主备均极端").await;
        replace_schema_token(&fx.protection_path(), "1e400");
        replace_schema_token(&fx.protection_backup_path(), "1e999999");
        assert_extreme_protection_rejected(
            &fx,
            "both-extreme-main-first",
            "unsupported_protection_schema",
            "main",
            &json!("1e400"),
        )
        .await;
    }
    {
        let fx = locked_fx("BOM极端备份").await;
        replace_schema_token(&fx.protection_backup_path(), "1e400");
        prepend_bom(&fx.protection_backup_path());
        assert_extreme_protection_rejected(
            &fx,
            "bom-backup-1e400",
            "unsupported_protection_schema",
            "backup",
            &json!("1e400"),
        )
        .await;
    }
    {
        let fx = locked_fx("末尾垃圾极端备份").await;
        replace_schema_token(&fx.protection_backup_path(), "1e400");
        let mut bytes = fs::read(fx.protection_backup_path()).expect("read backup");
        bytes.extend_from_slice(b"\n trailing-garbage");
        fs::write(fx.protection_backup_path(), bytes).expect("append garbage");
        assert_extreme_protection_rejected(
            &fx,
            "trailing-garbage-1e400",
            "unsupported_protection_schema",
            "backup",
            &json!("1e400"),
        )
        .await;
    }

    // Positive control: escaped but single canonical key with exact schema 1 is accepted.
    {
        let fx = locked_fx("转义schema键当前版本").await;
        replace_schema_member(
            &fx.protection_backup_path(),
            "\"schema_\\u0076ersion\": 1",
        );
        assert!(protection::load_protection_file(&fx.workspace)
            .expect("escaped current schema key accepted")
            .is_some());
        let outcome = apply(
            &fx,
            edit_input(
                fx.project_id,
                "escaped-schema-key-edit",
                "v1",
                json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
            ),
        )
        .await
        .expect("edit accepted with escaped current schema key");
        assert_eq!(outcome.commit.revision_number, 2);
        assert_eq!(
            fs::read(fx.protection_path()).expect("main"),
            fs::read(fx.protection_backup_path()).expect("backup")
        );
    }
}

#[tokio::test]
async fn extreme_schema_version_rejects_http_t29_mcp_restart_concurrent_and_replay() {
    // HTTP GET/repair/locks/unlocks/edits all fail closed with safe fields.
    {
        let fx = http_fixture("HTTP极端备份").await;
        let lock_path = format!("/api/projects/{}/protections/locks", fx.project_id);
        let lock_body = json!({
            "project_id": fx.project_id.to_string(),
            "expected_revision": "v1",
            "request_id": "http-extreme-lock",
            "object": {"kind": "range", "clip": fx.c1.to_string(), "start_frame": 0, "end_frame": 10}
        });
        let (status, _, text) =
            send_json(&fx.router, fx.port, "POST", &lock_path, Some(&lock_body)).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let backup_path = fx.workspace.dir.join(protection::PROTECTION_BACKUP_FILE);
        let main_path = fx.workspace.dir.join(protection::PROTECTION_FILE);
        replace_schema_token(&backup_path, "1e400");
        let main_before = fs::read(&main_path).expect("main");
        let backup_before = fs::read(&backup_path).expect("backup");
        let project_before = fs::read(fx.workspace.dir.join("project.json")).expect("project");

        let get_path = format!("/api/projects/{}/protections", fx.project_id);
        let (status, payload, text) = send_json(&fx.router, fx.port, "GET", &get_path, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(payload["error"]["code"], json!("corrupt_protection"));
        assert_eq!(payload["error"]["context"]["reason"], json!("unsupported_protection_schema"));
        assert_eq!(payload["error"]["context"]["source"], json!("backup"));
        assert_eq!(payload["error"]["context"]["schema_version"], json!("1e400"));
        assert_eq!(payload["error"]["context"]["repairable"], json!(false));
        assert_eq!(payload["error"]["context"]["future_format"], json!(true));
        assert_eq!(payload["error"]["context"]["unmigratable"], json!(true));
        assert!(text.len() <= 4096, "huge HTTP error: {}", text.len());

        let repair_path = format!("/api/projects/{}/protections/repair", fx.project_id);
        let (status, payload, text) =
            send_json(&fx.router, fx.port, "POST", &repair_path, Some(&json!({}))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(payload["error"]["context"]["reason"], json!("unsupported_protection_schema"));
        assert_eq!(payload["error"]["context"]["source"], json!("backup"));
        assert_eq!(payload["error"]["context"]["schema_version"], json!("1e400"));
        assert_eq!(payload["error"]["context"]["repairable"], json!(false));
        assert_eq!(payload["error"]["context"]["repaired"], json!(false));
        assert_eq!(payload["error"]["context"]["main_preserved"], json!(true));
        assert_eq!(payload["error"]["context"]["backup_preserved"], json!(true));

        let (status, payload, _) =
            send_json(&fx.router, fx.port, "POST", &lock_path, Some(&lock_body)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(payload["error"]["context"]["reason"], json!("unsupported_protection_schema"));
        assert_eq!(payload["error"]["context"]["schema_version"], json!("1e400"));

        let unlock_path = format!("/api/projects/{}/protections/unlocks", fx.project_id);
        let unlock_body = json!({
            "project_id": fx.project_id.to_string(),
            "expected_revision": "v1",
            "request_id": "http-extreme-unlock",
            "object": {"kind": "range", "clip": fx.c1.to_string(), "start_frame": 0, "end_frame": 10}
        });
        let (status, payload, _) =
            send_json(&fx.router, fx.port, "POST", &unlock_path, Some(&unlock_body)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(payload["error"]["context"]["reason"], json!("unsupported_protection_schema"));
        assert_eq!(payload["error"]["context"]["source"], json!("backup"));
        assert_eq!(payload["error"]["context"]["schema_version"], json!("1e400"));

        let edit_path = format!("/api/projects/{}/edits", fx.project_id);
        let v1 = fx.workspace.snapshot().await.current.expect("v1");
        let manual = json!({
            "expected_revision": v1.to_string(),
            "action": "remove_range",
            "selection": {
                "revision_id": v1.to_string(),
                "start_frame": 2,
                "end_frame": 8,
                "clip_id": fx.c1.to_string()
            }
        });
        let (status, _, text) =
            send_json(&fx.router, fx.port, "POST", &edit_path, Some(&manual)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert!(text.contains("unsupported_protection_schema"), "{text}");
        assert!(text.contains("\\\"source\\\":\\\"backup\\\""), "{text}");
        assert!(text.contains("1e400"), "{text}");
        assert!(text.len() <= 4096, "huge HTTP edit error: {}", text.len());
        assert_eq!(fs::read(&main_path).expect("main"), main_before);
        assert_eq!(fs::read(&backup_path).expect("backup"), backup_before);
        assert_eq!(
            fs::read(fx.workspace.dir.join("project.json")).expect("project"),
            project_before
        );
    }

    // T29 speech submit path.
    {
        let fx = Fx::new("极端备份T29", false).await;
        let config = backend_config(&fx);
        let transcript = build_transcript(&fx, "v1").await;
        write_cache(&fx, &config, Some("zh"), &transcript).await;
        let built = build_index(&fx, "idx-extreme-backup", "v1", Some("zh"), &config).await;
        register_built_speech_index(&fx.workspace, built).expect("register index");
        protection::lock_protection(
            &fx.workspace,
            lock_request(fx.project_id, "v1", "lock-extreme-t29", range_object(fx.c1, 0, 10)),
        )
        .await
        .expect("lock for T29");
        replace_schema_token(&fx.protection_backup_path(), "1e400");
        let main_before = fs::read(fx.protection_path()).expect("main");
        let backup_before = fs::read(fx.protection_backup_path()).expect("backup");
        let project_before = fx.project_bytes().await;
        let request = speech_request(
            &fx,
            "idx-extreme-backup",
            &fx.v1.to_string(),
            "speech-extreme-backup",
            json!([{"op": "remove_words", "clip": "c2", "first": "w7", "last_inclusive": "w8"}]),
        );
        let error = submit_speech_edit_value(&fx.workspace, &request)
            .await
            .expect_err("T29 must reject extreme backup schema");
        assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord, "{error:?}");
        assert_eq!(error.context["reason"], json!("unsupported_protection_schema"));
        assert_eq!(error.context["source"], json!("backup"));
        assert_eq!(error.context["schema_version"], json!("1e400"));
        assert_eq!(error.context["repairable"], json!(false));
        assert_eq!(error.context["retryable"], json!(false));
        assert_eq!(error.context["future_format"], json!(true));
        assert_eq!(error.context["unmigratable"], json!(true));
        assert_eq!(error.context["repair_action"], json!("manual_repair_required"));
        assert_eq!(fx.version_count().await, 1);
        assert_eq!(fx.project_bytes().await, project_before);
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);
    }

    // Real stdio MCP synchronous apply_edit + job=true + repair after exit.
    {
        let seed = seed_mcp("mcp-extreme-backup", false, false, true).await;
        replace_schema_token(&seed.protection_backup_path(), "1e400");
        let manifest_before = fs::read(seed.manifest_path()).expect("manifest");
        let main_before = fs::read(seed.protection_path()).expect("main");
        let backup_before = fs::read(seed.protection_backup_path()).expect("backup");
        let mut client = McpStdio::spawn(&seed.data_dir);
        client.initialize();
        mcp_open(&mut client, &seed.folder, seed.project_id);
        let (is_error, payload, raw) = mcp_apply_edit(
            &mut client,
            &seed,
            "mcp-extreme-backup-edit",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        );
        assert!(is_error, "extreme backup must fail in MCP: {raw}");
        assert_eq!(payload["error"]["code"], json!("invalid_edit"));
        let details = &payload["error"]["details"];
        assert_eq!(details["protection_code"], json!("corrupt_protection"));
        assert_eq!(details["protection_kind"], json!("record_corrupt"));
        assert_eq!(details["reason"], json!("unsupported_protection_schema"));
        assert_eq!(details["source"], json!("backup"));
        assert_eq!(details["schema_version"], json!("1e400"));
        assert_eq!(details["repairable"], json!(false));
        assert_eq!(details["retryable"], json!(false));
        assert_eq!(details["future_format"], json!(true));
        assert_eq!(details["unmigratable"], json!(true));
        assert_eq!(details["repair_action"], json!("manual_repair_required"));
        assert_no_mcp_path_leak(&raw, &seed);
        assert!(raw.len() <= 4096, "huge MCP error: {}", raw.len());
        let (is_error, submitted, raw_submit) = client.call_tool(
            "project_task",
            json!({
                "folder": seed.folder.to_str().expect("folder"),
                "action": "apply_edit",
                "job": true,
                "input": {
                    "project_id": seed.project_id.to_string(),
                    "request_id": "mcp-extreme-backup-job",
                    "expected_revision": "v1",
                    "operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}],
                    "proof": "none",
                    "compact": true
                }
            }),
        );
        assert!(!is_error, "job submit failed: {raw_submit}");
        let job_id = submitted["job_id"].as_str().expect("job id").to_string();
        let mut terminal = Value::Null;
        for _ in 0..200 {
            let (is_error, status, raw_status) = client.call_tool(
                "project_task",
                json!({
                    "folder": seed.folder.to_str().expect("folder"),
                    "action": "job_status",
                    "input": {"job_id": job_id}
                }),
            );
            assert!(!is_error, "job status failed: {raw_status}");
            if matches!(status["state"].as_str(), Some("failed" | "cancelled")) {
                terminal = status;
                break;
            }
            assert_ne!(status["state"], json!("completed"));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(terminal["state"], json!("failed"), "{terminal}");
        assert_eq!(terminal["error"]["code"], json!("invalid_edit"), "{terminal}");
        assert_eq!(terminal["result"], Value::Null, "{terminal}");
        assert_eq!(fs::read(seed.manifest_path()).expect("manifest"), manifest_before);
        assert_eq!(fs::read(seed.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), backup_before);
        let _ = client.finish();
        let store = open_store_retry(&seed.data_dir).await;
        let workspace = store.get(seed.project_id).await.expect("workspace");
        let repair_error = protection::repair_protection(&workspace)
            .await
            .expect_err("extreme backup repair rejected after MCP");
        assert_eq!(repair_error.context["reason"], json!("unsupported_protection_schema"));
        assert_eq!(repair_error.context["source"], json!("backup"));
        assert_eq!(repair_error.context["schema_version"], json!("1e400"));
        assert_eq!(repair_error.context["repaired"], json!(false));
        assert_eq!(repair_error.context["main_preserved"], json!(true));
        assert_eq!(repair_error.context["backup_preserved"], json!(true));
        assert_eq!(fs::read(seed.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), backup_before);
    }

    // Restart, original read-only replay, concurrent new edit + repair.
    {
        let fx = locked_fx("极端备份重启并发").await;
        let base_input = edit_input(
            fx.project_id,
            "extreme-replay-base",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        );
        let v2 = apply(&fx, base_input.clone())
            .await
            .expect("base v2")
            .commit
            .revision_id;
        replace_schema_token(&fx.protection_backup_path(), "1e400");
        let main_before = fs::read(fx.protection_path()).expect("main");
        let backup_before = fs::read(fx.protection_backup_path()).expect("backup");
        let project_before = fx.project_bytes().await;

        let replay = apply(&fx, base_input)
            .await
            .expect("original T07 replay stays read-only");
        assert!(replay.commit.replayed);
        assert_eq!(replay.commit.revision_id, v2);
        assert_eq!(fx.version_count().await, 2);
        assert_eq!(fx.project_bytes().await, project_before);
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);

        let concurrent_edit = edit_input(
            fx.project_id,
            "extreme-concurrent-edit",
            &v2.to_string(),
            json!({"operations": [{"op": "remove_range", "start_frame": 60, "end_frame": 65}]}),
        );
        let (edit_result, repair_result) = tokio::join!(
            apply(&fx, concurrent_edit),
            protection::repair_protection(&fx.workspace),
        );
        let edit_error = edit_result.expect_err("concurrent edit rejected");
        assert_eq!(
            edit_error.details["reason"],
            json!("unsupported_protection_schema")
        );
        assert_eq!(edit_error.details["source"], json!("backup"));
        assert_eq!(edit_error.details["schema_version"], json!("1e400"));
        assert_eq!(edit_error.details["repairable"], json!(false));
        let repair_error = repair_result.expect_err("concurrent repair rejected");
        assert_eq!(
            repair_error.context["reason"],
            json!("unsupported_protection_schema")
        );
        assert_eq!(repair_error.context["source"], json!("backup"));
        assert_eq!(repair_error.context["schema_version"], json!("1e400"));
        assert_eq!(repair_error.context["repaired"], json!(false));
        assert_eq!(repair_error.context["main_preserved"], json!(true));
        assert_eq!(repair_error.context["backup_preserved"], json!(true));
        assert_eq!(fx.version_count().await, 2);
        assert_eq!(fx.project_bytes().await, project_before);
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);

        let fx = fx.reopen().await;
        let load_error = protection::load_protection_file(&fx.workspace)
            .expect_err("restart keeps extreme backup rejected");
        assert_eq!(load_error.context["reason"], json!("unsupported_protection_schema"));
        assert_eq!(load_error.context["source"], json!("backup"));
        assert_eq!(load_error.context["schema_version"], json!("1e400"));
        assert_eq!(load_error.context["repairable"], json!(false));
        let after_reopen_edit = apply(
            &fx,
            edit_input(
                fx.project_id,
                "extreme-after-reopen-edit",
                &v2.to_string(),
                json!({"operations": [{"op": "remove_range", "start_frame": 60, "end_frame": 65}]}),
            ),
        )
        .await
        .expect_err("edit after reopen rejected");
        assert_eq!(
            after_reopen_edit.details["reason"],
            json!("unsupported_protection_schema")
        );
        let after_reopen_repair = protection::repair_protection(&fx.workspace)
            .await
            .expect_err("repair after reopen rejected");
        assert_eq!(
            after_reopen_repair.context["reason"],
            json!("unsupported_protection_schema")
        );
        assert_eq!(after_reopen_repair.context["main_preserved"], json!(true));
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);
    }

    // Main-side extreme with concurrent edit+repair never restores old backup.
    {
        let fx = locked_fx("主极端并发修复").await;
        replace_schema_token(&fx.protection_path(), "1e400");
        let main_before = fs::read(fx.protection_path()).expect("main");
        let backup_before = fs::read(fx.protection_backup_path()).expect("backup");
        let edit = edit_input(
            fx.project_id,
            "extreme-main-concurrent-edit",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        );
        let (edit_result, repair_result) = tokio::join!(
            apply(&fx, edit),
            protection::repair_protection(&fx.workspace),
        );
        let edit_error = edit_result.expect_err("edit rejected under extreme main");
        assert_eq!(
            edit_error.details["reason"],
            json!("unsupported_protection_schema")
        );
        assert_eq!(edit_error.details["source"], json!("main"));
        assert_eq!(edit_error.details["schema_version"], json!("1e400"));
        let repair_error = repair_result.expect_err("repair rejected under extreme main");
        assert_eq!(
            repair_error.context["reason"],
            json!("unsupported_protection_schema")
        );
        assert_eq!(repair_error.context["source"], json!("main"));
        assert_eq!(repair_error.context["schema_version"], json!("1e400"));
        assert_eq!(repair_error.context["repaired"], json!(false));
        assert_eq!(repair_error.context["main_preserved"], json!(true));
        assert_eq!(repair_error.context["backup_preserved"], json!(true));
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);
        assert_eq!(fx.version_count().await, 1);
    }
}

#[tokio::test]
async fn parser_boundaries_classified_safely_without_panic_overwrite_or_unbounded_recursion() {
    // Nested huge number in a known state field and in a future nested field:
    // classify as non-migratable numeric out-of-range, never ordinary rebuild.
    {
        let fx = locked_fx("嵌套超大数已知字段").await;
        let text = fs::read_to_string(fx.protection_backup_path()).expect("backup text");
        assert!(text.contains("\"manual_capture_enabled\": false"));
        let mutated = text.replacen(
            "\"manual_capture_enabled\": false",
            "\"manual_capture_enabled\": 1e400",
            1,
        );
        fs::write(fx.protection_backup_path(), mutated).expect("write nested huge");
        assert_extreme_protection_rejected(
            &fx,
            "backup-nested-huge-number",
            "unsupported_protection_number",
            "backup",
            &json!(1),
        )
        .await;
    }
    {
        let fx = locked_fx("嵌套超大数未知字段").await;
        let text = fs::read_to_string(fx.protection_backup_path()).expect("backup text");
        let mutated = text.replacen(
            "\"manual_capture_enabled\": false",
            "\"manual_capture_enabled\": false, \"future_state_extension\": 1e400",
            1,
        );
        fs::write(fx.protection_backup_path(), mutated).expect("write nested unknown huge");
        assert_extreme_protection_rejected(
            &fx,
            "backup-nested-unknown-huge-number",
            "unsupported_protection_number",
            "backup",
            &json!(1),
        )
        .await;
    }
    {
        let fx = locked_fx("嵌套重复键超大数").await;
        let text = fs::read_to_string(fx.protection_backup_path()).expect("backup text");
        let mutated = text.replacen(
            "\"manual_capture_enabled\": false",
            "\"manual_capture_enabled\": false, \"manual_capture_enabled\": 1e400",
            1,
        );
        fs::write(fx.protection_backup_path(), mutated).expect("write nested duplicate huge");
        assert_extreme_protection_rejected(
            &fx,
            "backup-nested-duplicate-huge-number",
            "duplicate_key",
            "backup",
            &json!(1),
        )
        .await;
    }
    // Top-level case-variant unknown field carrying a huge number is classified
    // as unknown field (structural), not ordinary corruption.
    {
        let fx = locked_fx("顶层大小写未知字段超大数").await;
        let text = fs::read_to_string(fx.protection_backup_path()).expect("backup text");
        let mutated = text.replacen(
            "\"schema_version\": 1",
            "\"schema_version\": 1, \"Schema_Version\": 1e400",
            1,
        );
        fs::write(fx.protection_backup_path(), mutated).expect("write uppercase unknown");
        assert_extreme_protection_rejected(
            &fx,
            "backup-top-uppercase-unknown-huge",
            "unknown_protection_field",
            "backup",
            &json!(1),
        )
        .await;
    }

    // Non-UTF-8 bytes and raw control characters in backup are ordinary JSON
    // syntax corruption: valid main remains readable and repair rebuilds backup.
    for (label, bytes) in [
        ("non-utf8", b"{\"schema_version\":1,\"checksum\":\"\xff\"}".as_slice()),
        ("control-char", b"{\"schema_version\":1,\"checksum\":\"\x01\"}".as_slice()),
    ] {
        let fx = locked_fx(&format!("备份普通语法损坏-{label}")).await;
        let main_before = fs::read(fx.protection_path()).expect("main");
        fs::write(fx.protection_backup_path(), bytes).expect("write bad backup");
        assert!(
            protection::load_protection_file(&fx.workspace)
                .expect("valid main must not be blocked by ordinary syntax-corrupt backup")
                .is_some()
        );
        assert_eq!(fs::read(fx.protection_path()).expect("main unchanged"), main_before);
        let repaired = protection::repair_protection(&fx.workspace)
            .await
            .expect("repair ordinary syntax-corrupt backup from main");
        assert!(repaired.repaired, "{label}");
        assert!(!repaired.restored_from_backup, "{label}");
        assert_eq!(
            fs::read(fx.protection_path()).expect("main"),
            fs::read(fx.protection_backup_path()).expect("backup"),
            "{label}"
        );
        let details = assert_blocked_delete(&fx, &format!("after-repair-{label}")).await;
        assert_eq!(details["protection_code"], json!("locked_region"), "{label}");
    }

    // UTF-8 BOM and trailing garbage are ordinary invalid_json when schema is
    // exactly 1; they do not panic and repair rebuilds from a valid main.
    for (label, mutate) in [
        ("bom", true),
        ("trailing-garbage", false),
    ] {
        let fx = locked_fx(&format!("备份普通JSON边界-{label}")).await;
        if mutate {
            prepend_bom(&fx.protection_backup_path());
        } else {
            let mut bytes = fs::read(fx.protection_backup_path()).expect("backup");
            bytes.extend_from_slice(b" garbage");
            fs::write(fx.protection_backup_path(), bytes).expect("append garbage");
        }
        assert_eq!(
            protection::load_protection_file(&fx.workspace)
                .expect("main valid")
                .is_some(),
            true,
            "{label}"
        );
        let repaired = protection::repair_protection(&fx.workspace)
            .await
            .expect("repair ordinary boundary corruption");
        assert!(repaired.repaired, "{label}");
        assert!(!repaired.restored_from_backup, "{label}");
    }

    // Deeply nested backup JSON after the complete top-level scan is a
    // structured non-migratable depth rejection (Round 6 strong fail-closed);
    // it is never silently rebuilt or allowed to overwrite original bytes.
    {
        let fx = locked_fx("备份深度攻击").await;
        let mut bytes = b"{\"schema_version\":1,\"revisions\":".to_vec();
        bytes.extend(std::iter::repeat_n(b'[', 5000));
        bytes.push(b'0');
        bytes.extend(std::iter::repeat_n(b']', 5000));
        bytes.push(b'}');
        fs::write(fx.protection_backup_path(), bytes).expect("write deep backup");
        let main_before = fs::read(fx.protection_path()).expect("main");
        let backup_before = fs::read(fx.protection_backup_path()).expect("backup");
        let load_error = protection::load_protection_file(&fx.workspace)
            .expect_err("deeply nested schema1 backup must reject as unmigratable depth");
        assert_eq!(load_error.context["reason"], json!("unsupported_protection_depth"));
        assert_eq!(load_error.context["source"], json!("backup"));
        assert_eq!(load_error.context["repairable"], json!(false));
        assert_eq!(load_error.context["future_format"], json!(true));
        assert_eq!(load_error.context["unmigratable"], json!(true));
        let repair_error = protection::repair_protection(&fx.workspace)
            .await
            .expect_err("deeply nested backup must not be rebuilt over");
        assert_eq!(repair_error.context["reason"], json!("unsupported_protection_depth"));
        assert_eq!(repair_error.context["repaired"], json!(false));
        assert_eq!(repair_error.context["main_preserved"], json!(true));
        assert_eq!(repair_error.context["backup_preserved"], json!(true));
        assert_eq!(fs::read(fx.protection_path()).expect("main unchanged"), main_before);
        assert_eq!(
            fs::read(fx.protection_backup_path()).expect("backup unchanged"),
            backup_before
        );
    }

    // Main non-UTF-8 with a valid backup: ordinary invalid_json, truthful
    // repairable=true/post_protections_repair, repair restores from backup.
    {
        let fx = locked_fx("主非UTF8备份有效").await;
        fs::write(fx.protection_path(), b"{\"schema_version\":1,\"checksum\":\"\xff\"}")
            .expect("write nonutf8 main");
        let load_error = protection::load_protection_file(&fx.workspace)
            .expect_err("non-utf8 main rejected");
        assert_eq!(load_error.context["reason"], json!("invalid_json"));
        assert_eq!(load_error.context["source"], json!("main"));
        assert_eq!(load_error.context["repairable"], json!(true));
        assert_eq!(load_error.context["future_format"], json!(false));
        let edit_error = apply(
            &fx,
            edit_input(
                fx.project_id,
                "nonutf8-main-edit",
                "v1",
                json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
            ),
        )
        .await
        .expect_err("non-utf8 main blocks edit until repair");
        assert_eq!(edit_error.details["reason"], json!("invalid_json"));
        assert_eq!(edit_error.details["source"], json!("main"));
        assert_eq!(edit_error.details["repairable"], json!(true));
        assert_eq!(
            edit_error.details["repair_action"],
            json!("post_protections_repair")
        );
        let repaired = protection::repair_protection(&fx.workspace)
            .await
            .expect("restore from valid backup");
        assert!(repaired.repaired);
        assert!(repaired.restored_from_backup);
    }

    // Real MCP preserves the new numeric-boundary reason safely.
    {
        let seed = seed_mcp("mcp-nested-huge-number", false, false, true).await;
        let text = fs::read_to_string(seed.protection_backup_path()).expect("backup text");
        let mutated = text.replacen(
            "\"manual_capture_enabled\": false",
            "\"manual_capture_enabled\": 1e400",
            1,
        );
        fs::write(seed.protection_backup_path(), mutated).expect("write nested huge backup");
        let manifest_before = fs::read(seed.manifest_path()).expect("manifest");
        let main_before = fs::read(seed.protection_path()).expect("main");
        let backup_before = fs::read(seed.protection_backup_path()).expect("backup");
        let mut client = McpStdio::spawn(&seed.data_dir);
        client.initialize();
        mcp_open(&mut client, &seed.folder, seed.project_id);
        let (is_error, payload, raw) = mcp_apply_edit(
            &mut client,
            &seed,
            "mcp-nested-huge-edit",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        );
        assert!(is_error, "nested huge number must fail in MCP: {raw}");
        assert_eq!(payload["error"]["code"], json!("invalid_edit"));
        let details = &payload["error"]["details"];
        assert_eq!(details["protection_code"], json!("corrupt_protection"));
        assert_eq!(details["reason"], json!("unsupported_protection_number"));
        assert_eq!(details["source"], json!("backup"));
        assert_eq!(details["schema_version"], json!(1));
        assert_eq!(details["repairable"], json!(false));
        assert_eq!(details["future_format"], json!(true));
        assert_eq!(details["unmigratable"], json!(true));
        assert_eq!(details["repair_action"], json!("manual_repair_required"));
        assert_no_mcp_path_leak(&raw, &seed);
        assert_eq!(fs::read(seed.manifest_path()).expect("manifest"), manifest_before);
        assert_eq!(fs::read(seed.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), backup_before);
        let _ = client.finish();
    }
}

// ---------------------------------------------------------------------------
// Round 6: iterative deep scanning and bounded safe error descriptions
// ---------------------------------------------------------------------------

fn deep_nested_array(depth: usize) -> String {
    let mut text = String::with_capacity(depth * 2 + 1);
    for _ in 0..depth {
        text.push('[');
    }
    text.push('0');
    for _ in 0..depth {
        text.push(']');
    }
    text
}

fn assert_bounded_protection_error(error: &protection::ProtectionError, marker: &str, label: &str) {
    assert!(error.message.len() <= 256, "{label}: message too long {}", error.message.len());
    assert!(error.path.len() <= 128, "{label}: path too long {}", error.path.len());
    let context = serde_json::to_string(&error.context).expect("context json");
    assert!(context.len() <= 4096, "{label}: context too long {}", context.len());
    let long_marker = marker.repeat(100);
    assert!(!error.message.contains(&long_marker), "{label}: message echoed long input");
    assert!(!context.contains(&long_marker), "{label}: context echoed long input");
    if let Some(detail) = error.context.get("detail").and_then(Value::as_str) {
        assert!(detail.len() <= 256, "{label}: detail too long {}", detail.len());
        assert!(!detail.contains(&long_marker), "{label}: detail echoed long input");
    }
}

#[tokio::test]
async fn deep_nesting_schema_order_and_depth_rejection_preserve_bytes() {
    // Future schema AFTER a deeply nested value (200 / 5000 / 10000 layers):
    // backup and main must both be structurally rejected, never overwritten.
    for (placement, depth, token, expected_schema) in [
        ("backup", 200usize, "2", json!(2)),
        ("backup", 5000, "2", json!(2)),
        ("backup", 10000, "2", json!(2)),
        ("backup", 200, "1e400", json!("1e400")),
        ("main", 200, "2", json!(2)),
        ("main", 5000, "2", json!(2)),
        ("main", 10000, "2", json!(2)),
    ] {
        let fx = locked_fx(&format!("深层前置schema-{placement}-{depth}-{token}")).await;
        let bytes = format!(
            "{{\"future_nested\": {}, \"schema_version\": {token}}}",
            deep_nested_array(depth)
        );
        if placement == "backup" {
            fs::write(fx.protection_backup_path(), bytes).expect("write deep future backup");
        } else {
            fs::write(fx.protection_path(), bytes).expect("write deep future main");
        }
        assert_extreme_protection_rejected(
            &fx,
            &format!("deep-{placement}-{depth}-{token}"),
            "unsupported_protection_schema",
            placement,
            &expected_schema,
        )
        .await;
    }

    // Schema BEFORE the deep value and equal future/current schema forms must
    // not depend on key order.
    for (placement, depth, label) in [
        ("backup", 200usize, "deep-before-backup-200"),
        ("backup", 5000, "deep-before-backup-5000"),
        ("main", 5000, "deep-before-main-5000"),
    ] {
        let fx = locked_fx(label).await;
        let bytes = format!(
            "{{\"schema_version\": 2, \"future_nested\": {}}}",
            deep_nested_array(depth)
        );
        if placement == "backup" {
            fs::write(fx.protection_backup_path(), bytes).expect("write deep future before backup");
        } else {
            fs::write(fx.protection_path(), bytes).expect("write deep future before main");
        }
        assert_extreme_protection_rejected(
            &fx,
            label,
            "unsupported_protection_schema",
            placement,
            &json!(2),
        )
        .await;
    }

    // BOM, escaped key and duplicate-key combinations after deep nesting.
    {
        let fx = locked_fx("深层BOM未来schema").await;
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(
            format!(
                "{{\"future_nested\": {}, \"schema_version\": 2}}",
                deep_nested_array(5000)
            )
            .as_bytes(),
        );
        fs::write(fx.protection_backup_path(), bytes).expect("write bom deep future");
        assert_extreme_protection_rejected(
            &fx,
            "deep-bom-future",
            "unsupported_protection_schema",
            "backup",
            &json!(2),
        )
        .await;
    }
    {
        let fx = locked_fx("深层转义未来schema").await;
        let bytes = format!(
            "{{\"future_nested\": {}, \"schema_\\u0076ersion\": 2}}",
            deep_nested_array(200)
        );
        fs::write(fx.protection_backup_path(), bytes).expect("write escaped deep future");
        assert_extreme_protection_rejected(
            &fx,
            "deep-escaped-future",
            "unsupported_protection_schema",
            "backup",
            &json!(2),
        )
        .await;
    }
    {
        let fx = locked_fx("深层重复键").await;
        let bytes = format!(
            "{{\"future_nested\": {}, \"schema_version\": 1, \"schema_version\": 2}}",
            deep_nested_array(200)
        );
        fs::write(fx.protection_backup_path(), bytes).expect("write deep duplicate");
        assert_extreme_protection_rejected(
            &fx,
            "deep-duplicate",
            "duplicate_key",
            "backup",
            &json!(1),
        )
        .await;
    }

    // Current schema1 with deep nesting is a structured non-migratable depth
    // rejection, never ordinary invalid_json/repairable or silent rebuild.
    for (placement, depth, label) in [
        ("backup", 200usize, "current-deep-backup-200"),
        ("backup", 5000, "current-deep-backup-5000"),
        ("main", 200, "current-deep-main-200"),
        ("main", 5000, "current-deep-main-5000"),
    ] {
        let fx = locked_fx(label).await;
        let bytes = format!(
            "{{\"schema_version\": 1, \"revisions\": {}}}",
            deep_nested_array(depth)
        );
        if placement == "backup" {
            fs::write(fx.protection_backup_path(), bytes).expect("write deep current backup");
        } else {
            fs::write(fx.protection_path(), bytes).expect("write deep current main");
        }
        assert_extreme_protection_rejected(
            &fx,
            label,
            "unsupported_protection_depth",
            placement,
            &json!(1),
        )
        .await;
    }
    {
        let fx = locked_fx("深层前置未知字段").await;
        let bytes = format!(
            "{{\"schema_version\": 1, \"future_nested\": {}}}",
            deep_nested_array(5000)
        );
        fs::write(fx.protection_backup_path(), bytes).expect("write deep unknown");
        assert_extreme_protection_rejected(
            &fx,
            "deep-unknown-after",
            "unsupported_protection_depth",
            "backup",
            &json!(1),
        )
        .await;
    }
    {
        let fx = locked_fx("深层未知字段在schema后").await;
        let bytes = format!(
            "{{\"schema_version\": 1, \"future_nested\": {}, \"future_field\": 1}}",
            deep_nested_array(200)
        );
        fs::write(fx.protection_backup_path(), bytes).expect("write deep unknown field after");
        assert_extreme_protection_rejected(
            &fx,
            "deep-unknown-last",
            "unsupported_protection_depth",
            "backup",
            &json!(1),
        )
        .await;
    }
}

#[tokio::test]
async fn deep_future_schema_rejected_across_http_mcp_restart_concurrency() {
    // HTTP entry points.
    {
        let fx = http_fixture("HTTP深层未来schema").await;
        let lock_path = format!("/api/projects/{}/protections/locks", fx.project_id);
        let lock_body = json!({
            "project_id": fx.project_id.to_string(),
            "expected_revision": "v1",
            "request_id": "http-deep-future-lock",
            "object": {"kind": "range", "clip": fx.c1.to_string(), "start_frame": 0, "end_frame": 10}
        });
        let (status, _, text) =
            send_json(&fx.router, fx.port, "POST", &lock_path, Some(&lock_body)).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let backup_path = fx.workspace.dir.join(protection::PROTECTION_BACKUP_FILE);
        let main_path = fx.workspace.dir.join(protection::PROTECTION_FILE);
        let deep_future = format!(
            "{{\"future_nested\": {}, \"schema_version\": 2}}",
            deep_nested_array(5000)
        );
        fs::write(&backup_path, deep_future).expect("write deep future backup");
        let main_before = fs::read(&main_path).expect("main");
        let backup_before = fs::read(&backup_path).expect("backup");
        let project_before = fs::read(fx.workspace.dir.join("project.json")).expect("project");

        for (method, path, body) in [
            ("GET", format!("/api/projects/{}/protections", fx.project_id), None),
            (
                "POST",
                format!("/api/projects/{}/protections/repair", fx.project_id),
                Some(json!({})),
            ),
            ("POST", lock_path.clone(), Some(lock_body.clone())),
            (
                "POST",
                format!("/api/projects/{}/protections/unlocks", fx.project_id),
                Some(json!({
                    "project_id": fx.project_id.to_string(),
                    "expected_revision": "v1",
                    "request_id": "http-deep-future-unlock",
                    "object": {"kind": "range", "clip": fx.c1.to_string(), "start_frame": 0, "end_frame": 10}
                })),
            ),
        ] {
            let (status, payload, text) =
                send_json(&fx.router, fx.port, method, &path, body.as_ref()).await;
            assert_eq!(status, StatusCode::CONFLICT, "{method} {path}: {text}");
            assert_eq!(
                payload["error"]["context"]["reason"],
                json!("unsupported_protection_schema"),
                "{method} {path}"
            );
            assert_eq!(payload["error"]["context"]["source"], json!("backup"));
            assert_eq!(payload["error"]["context"]["schema_version"], json!(2));
            assert_eq!(payload["error"]["context"]["repairable"], json!(false));
            assert_eq!(payload["error"]["context"]["future_format"], json!(true));
            assert_eq!(payload["error"]["context"]["unmigratable"], json!(true));
            assert!(text.len() <= 4096, "{method} {path}: huge body {}", text.len());
        }
        let edit_path = format!("/api/projects/{}/edits", fx.project_id);
        let v1 = fx.workspace.snapshot().await.current.expect("v1");
        let manual = json!({
            "expected_revision": v1.to_string(),
            "action": "remove_range",
            "selection": {
                "revision_id": v1.to_string(),
                "start_frame": 2,
                "end_frame": 8,
                "clip_id": fx.c1.to_string()
            }
        });
        let (status, _, text) =
            send_json(&fx.router, fx.port, "POST", &edit_path, Some(&manual)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert!(text.len() <= 4096, "huge /edits body {}", text.len());
        assert!(text.contains("unsupported_protection_schema"), "{text}");
        assert!(text.contains("\\\"source\\\":\\\"backup\\\""), "{text}");
        assert_eq!(fs::read(&main_path).expect("main"), main_before);
        assert_eq!(fs::read(&backup_path).expect("backup"), backup_before);
        assert_eq!(
            fs::read(fx.workspace.dir.join("project.json")).expect("project"),
            project_before
        );
    }

    // Real stdio MCP synchronous + job path with deep value after future schema.
    {
        let seed = seed_mcp("mcp-deep-future", false, false, true).await;
        let deep_future = format!(
            "{{\"future_nested\": {}, \"schema_version\": 2}}",
            deep_nested_array(5000)
        );
        fs::write(seed.protection_backup_path(), deep_future).expect("write deep future mcp");
        let manifest_before = fs::read(seed.manifest_path()).expect("manifest");
        let main_before = fs::read(seed.protection_path()).expect("main");
        let backup_before = fs::read(seed.protection_backup_path()).expect("backup");
        let mut client = McpStdio::spawn(&seed.data_dir);
        client.initialize();
        mcp_open(&mut client, &seed.folder, seed.project_id);
        let (is_error, payload, raw) = mcp_apply_edit(
            &mut client,
            &seed,
            "mcp-deep-future-edit",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        );
        assert!(is_error, "deep future backup must fail in MCP: {raw}");
        assert_eq!(payload["error"]["code"], json!("invalid_edit"));
        let details = &payload["error"]["details"];
        assert_eq!(details["protection_code"], json!("corrupt_protection"));
        assert_eq!(details["reason"], json!("unsupported_protection_schema"));
        assert_eq!(details["source"], json!("backup"));
        assert_eq!(details["schema_version"], json!(2));
        assert_eq!(details["repairable"], json!(false));
        assert_eq!(details["future_format"], json!(true));
        assert_eq!(details["unmigratable"], json!(true));
        assert_eq!(details["repair_action"], json!("manual_repair_required"));
        assert_no_mcp_path_leak(&raw, &seed);
        assert!(raw.len() <= 4096, "huge MCP response {}", raw.len());
        let (is_error, submitted, raw_submit) = client.call_tool(
            "project_task",
            json!({
                "folder": seed.folder.to_str().expect("folder"),
                "action": "apply_edit",
                "job": true,
                "input": {
                    "project_id": seed.project_id.to_string(),
                    "request_id": "mcp-deep-future-job",
                    "expected_revision": "v1",
                    "operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}],
                    "proof": "none",
                    "compact": true
                }
            }),
        );
        assert!(!is_error, "job submit failed: {raw_submit}");
        let job_id = submitted["job_id"].as_str().expect("job id").to_string();
        let mut terminal = Value::Null;
        for _ in 0..200 {
            let (is_error, status, raw_status) = client.call_tool(
                "project_task",
                json!({
                    "folder": seed.folder.to_str().expect("folder"),
                    "action": "job_status",
                    "input": {"job_id": job_id}
                }),
            );
            assert!(!is_error, "job status failed: {raw_status}");
            if matches!(status["state"].as_str(), Some("failed" | "cancelled")) {
                terminal = status;
                break;
            }
            assert_ne!(status["state"], json!("completed"));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(terminal["state"], json!("failed"), "{terminal}");
        assert_eq!(terminal["error"]["code"], json!("invalid_edit"), "{terminal}");
        assert_eq!(terminal["result"], Value::Null, "{terminal}");
        assert_eq!(fs::read(seed.manifest_path()).expect("manifest"), manifest_before);
        assert_eq!(fs::read(seed.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), backup_before);
        let _ = client.finish();
        let store = open_store_retry(&seed.data_dir).await;
        let workspace = store.get(seed.project_id).await.expect("workspace");
        let repair_error = protection::repair_protection(&workspace)
            .await
            .expect_err("deep future repair rejected after MCP");
        assert_eq!(repair_error.context["reason"], json!("unsupported_protection_schema"));
        assert_eq!(repair_error.context["repaired"], json!(false));
        assert_eq!(repair_error.context["main_preserved"], json!(true));
        assert_eq!(repair_error.context["backup_preserved"], json!(true));
        assert_eq!(fs::read(seed.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), backup_before);
    }

    // Restart, concurrent edit+repair, original read-only replay and main-side
    // deep current schema1 must all preserve originals.
    {
        let fx = locked_fx("深层重启并发").await;
        let base_input = edit_input(
            fx.project_id,
            "deep-replay-base",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        );
        let v2 = apply(&fx, base_input.clone())
            .await
            .expect("base v2")
            .commit
            .revision_id;
        let deep_future = format!(
            "{{\"future_nested\": {}, \"schema_version\": 2}}",
            deep_nested_array(200)
        );
        fs::write(fx.protection_backup_path(), deep_future).expect("write deep future backup");
        let main_before = fs::read(fx.protection_path()).expect("main");
        let backup_before = fs::read(fx.protection_backup_path()).expect("backup");
        let project_before = fx.project_bytes().await;

        let replay = apply(&fx, base_input)
            .await
            .expect("original T07 replay stays read-only");
        assert!(replay.commit.replayed);
        assert_eq!(replay.commit.revision_id, v2);
        assert_eq!(fx.version_count().await, 2);
        assert_eq!(fx.project_bytes().await, project_before);
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);

        let concurrent_edit = edit_input(
            fx.project_id,
            "deep-concurrent-edit",
            &v2.to_string(),
            json!({"operations": [{"op": "remove_range", "start_frame": 60, "end_frame": 65}]}),
        );
        let (edit_result, repair_result) = tokio::join!(
            apply(&fx, concurrent_edit),
            protection::repair_protection(&fx.workspace),
        );
        let edit_error = edit_result.expect_err("concurrent edit rejected under deep future backup");
        assert_eq!(
            edit_error.details["reason"],
            json!("unsupported_protection_schema")
        );
        assert_eq!(edit_error.details["source"], json!("backup"));
        assert_eq!(edit_error.details["repairable"], json!(false));
        let repair_error = repair_result.expect_err("concurrent repair rejected");
        assert_eq!(
            repair_error.context["reason"],
            json!("unsupported_protection_schema")
        );
        assert_eq!(repair_error.context["source"], json!("backup"));
        assert_eq!(repair_error.context["repaired"], json!(false));
        assert_eq!(repair_error.context["main_preserved"], json!(true));
        assert_eq!(repair_error.context["backup_preserved"], json!(true));
        assert_eq!(fx.version_count().await, 2);
        assert_eq!(fx.project_bytes().await, project_before);
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);

        let fx = fx.reopen().await;
        let load_error = protection::load_protection_file(&fx.workspace)
            .expect_err("restart keeps deep future backup rejected");
        assert_eq!(
            load_error.context["reason"],
            json!("unsupported_protection_schema")
        );
        assert_eq!(load_error.context["source"], json!("backup"));
        assert_eq!(load_error.context["repairable"], json!(false));
        let after_reopen_repair = protection::repair_protection(&fx.workspace)
            .await
            .expect_err("restart repair rejected");
        assert_eq!(
            after_reopen_repair.context["reason"],
            json!("unsupported_protection_schema")
        );
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);
    }
    {
        let fx = locked_fx("主深层当前schema并发").await;
        let deep_current = format!(
            "{{\"schema_version\": 1, \"revisions\": {}}}",
            deep_nested_array(5000)
        );
        fs::write(fx.protection_path(), deep_current).expect("write deep current main");
        let main_before = fs::read(fx.protection_path()).expect("main");
        let backup_before = fs::read(fx.protection_backup_path()).expect("backup");
        let edit = edit_input(
            fx.project_id,
            "deep-current-main-edit",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        );
        let (edit_result, repair_result) = tokio::join!(
            apply(&fx, edit),
            protection::repair_protection(&fx.workspace),
        );
        let edit_error = edit_result.expect_err("edit rejected under deep current main");
        assert_eq!(
            edit_error.details["reason"],
            json!("unsupported_protection_depth")
        );
        assert_eq!(edit_error.details["source"], json!("main"));
        assert_eq!(edit_error.details["repairable"], json!(false));
        let repair_error = repair_result.expect_err("repair rejected under deep current main");
        assert_eq!(
            repair_error.context["reason"],
            json!("unsupported_protection_depth")
        );
        assert_eq!(repair_error.context["source"], json!("main"));
        assert_eq!(repair_error.context["repaired"], json!(false));
        assert_eq!(repair_error.context["main_preserved"], json!(true));
        assert_eq!(repair_error.context["backup_preserved"], json!(true));
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);
        assert_eq!(fx.version_count().await, 1);
    }
}

#[tokio::test]
async fn long_nested_unknown_field_enum_and_type_errors_are_bounded_and_safe() {
    // 20,000-char nested unknown field: message/context/detail/field bounded;
    // no long echo via load, edit, repair, HTTP protections/repair/edits, MCP.
    {
        let fx = locked_fx("长未知字段备份").await;
        let long_key = "Z".repeat(20_000);
        let text = fs::read_to_string(fx.protection_backup_path()).expect("backup text");
        let mutated = text.replacen(
            "\"manual_capture_enabled\": false",
            &format!("\"manual_capture_enabled\": false, \"{long_key}\": true"),
            1,
        );
        fs::write(fx.protection_backup_path(), mutated).expect("write long unknown field");
        let main_before = fs::read(fx.protection_path()).expect("main");
        let backup_before = fs::read(fx.protection_backup_path()).expect("backup");
        let project_before = fx.project_bytes().await;
        let load_error = protection::load_protection_file(&fx.workspace)
            .expect_err("long nested unknown field rejected");
        assert_eq!(load_error.code, ProtectionErrorCode::CorruptProtection);
        assert_eq!(load_error.context["reason"], json!("unknown_protection_field"));
        assert_eq!(load_error.context["source"], json!("backup"));
        assert_eq!(load_error.context["repairable"], json!(false));
        assert_eq!(load_error.context["future_format"], json!(true));
        assert_eq!(load_error.context["unmigratable"], json!(true));
        assert_bounded_protection_error(&load_error, "Z", "long-unknown-load");
        let field = load_error.context["unknown_field"].as_str().expect("safe field");
        assert!(field.len() <= 64, "field too long {}", field.len());
        let context_text = serde_json::to_string(&load_error.context).expect("context");
        assert!(context_text.len() <= 2048, "context too long {}", context_text.len());
        assert!(!context_text.contains(&"Z".repeat(100)));
        let edit_error = apply(
            &fx,
            edit_input(
                fx.project_id,
                "long-unknown-edit",
                "v1",
                json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
            ),
        )
        .await
        .expect_err("long unknown edit rejected");
        assert_eq!(edit_error.details["reason"], json!("unknown_protection_field"));
        assert_eq!(edit_error.details["source"], json!("backup"));
        assert_eq!(edit_error.details["repairable"], json!(false));
        let details_text = serde_json::to_string(&edit_error.details).expect("details");
        assert!(details_text.len() <= 4096, "details too long {}", details_text.len());
        assert!(!details_text.contains(&"Z".repeat(100)));
        let repair_error = protection::repair_protection(&fx.workspace)
            .await
            .expect_err("long unknown repair rejected");
        assert_eq!(repair_error.context["reason"], json!("unknown_protection_field"));
        assert_eq!(repair_error.context["repaired"], json!(false));
        assert_eq!(repair_error.context["main_preserved"], json!(true));
        assert_eq!(repair_error.context["backup_preserved"], json!(true));
        assert_bounded_protection_error(&repair_error, "Z", "long-unknown-repair");
        assert_eq!(fx.version_count().await, 1);
        assert_eq!(fx.project_bytes().await, project_before);
        assert_eq!(fs::read(fx.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);
    }

    // Long nested unknown field through HTTP and MCP.
    {
        let fx = http_fixture("HTTP长未知字段").await;
        let lock_path = format!("/api/projects/{}/protections/locks", fx.project_id);
        let lock_body = json!({
            "project_id": fx.project_id.to_string(),
            "expected_revision": "v1",
            "request_id": "http-long-unknown-lock",
            "object": {"kind": "range", "clip": fx.c1.to_string(), "start_frame": 0, "end_frame": 10}
        });
        let (status, _, text) =
            send_json(&fx.router, fx.port, "POST", &lock_path, Some(&lock_body)).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let backup_path = fx.workspace.dir.join(protection::PROTECTION_BACKUP_FILE);
        let main_path = fx.workspace.dir.join(protection::PROTECTION_FILE);
        let long_key = "Z".repeat(20_000);
        let text = fs::read_to_string(&backup_path).expect("backup text");
        let mutated = text.replacen(
            "\"manual_capture_enabled\": false",
            &format!("\"manual_capture_enabled\": false, \"{long_key}\": true"),
            1,
        );
        fs::write(&backup_path, mutated).expect("write long unknown http");
        let main_before = fs::read(&main_path).expect("main");
        let backup_before = fs::read(&backup_path).expect("backup");
        let project_before = fs::read(fx.workspace.dir.join("project.json")).expect("project");
        let get_path = format!("/api/projects/{}/protections", fx.project_id);
        let (status, payload, body) =
            send_json(&fx.router, fx.port, "GET", &get_path, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            payload["error"]["context"]["reason"],
            json!("unknown_protection_field")
        );
        assert!(body.len() <= 4096, "HTTP long unknown body too long {}", body.len());
        assert!(!body.contains(&"Z".repeat(100)), "HTTP echoed long key");
        assert!(!body.contains(fx.workspace.dir.to_string_lossy().as_ref()));
        let repair_path = format!("/api/projects/{}/protections/repair", fx.project_id);
        let (status, payload, body) =
            send_json(&fx.router, fx.port, "POST", &repair_path, Some(&json!({}))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            payload["error"]["context"]["reason"],
            json!("unknown_protection_field")
        );
        assert!(body.len() <= 4096, "HTTP long unknown repair body too long {}", body.len());
        assert!(!body.contains(&"Z".repeat(100)));
        let edit_path = format!("/api/projects/{}/edits", fx.project_id);
        let v1 = fx.workspace.snapshot().await.current.expect("v1");
        let manual = json!({
            "expected_revision": v1.to_string(),
            "action": "remove_range",
            "selection": {
                "revision_id": v1.to_string(),
                "start_frame": 2,
                "end_frame": 8,
                "clip_id": fx.c1.to_string()
            }
        });
        let (status, _, body) =
            send_json(&fx.router, fx.port, "POST", &edit_path, Some(&manual)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.len() <= 4096, "HTTP long unknown /edits body too long {}", body.len());
        assert!(body.contains("unknown_protection_field"), "{body}");
        assert!(!body.contains(&"Z".repeat(100)));
        assert!(!body.contains(fx.workspace.dir.to_string_lossy().as_ref()));
        assert_eq!(fs::read(&main_path).expect("main"), main_before);
        assert_eq!(fs::read(&backup_path).expect("backup"), backup_before);
        assert_eq!(
            fs::read(fx.workspace.dir.join("project.json")).expect("project"),
            project_before
        );
    }
    {
        let seed = seed_mcp("mcp-long-unknown", false, false, true).await;
        let long_key = "Z".repeat(20_000);
        let text = fs::read_to_string(seed.protection_backup_path()).expect("backup text");
        let mutated = text.replacen(
            "\"manual_capture_enabled\": false",
            &format!("\"manual_capture_enabled\": false, \"{long_key}\": true"),
            1,
        );
        fs::write(seed.protection_backup_path(), mutated).expect("write long unknown mcp");
        let manifest_before = fs::read(seed.manifest_path()).expect("manifest");
        let main_before = fs::read(seed.protection_path()).expect("main");
        let backup_before = fs::read(seed.protection_backup_path()).expect("backup");
        let mut client = McpStdio::spawn(&seed.data_dir);
        client.initialize();
        mcp_open(&mut client, &seed.folder, seed.project_id);
        let (is_error, payload, raw) = mcp_apply_edit(
            &mut client,
            &seed,
            "mcp-long-unknown-edit",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        );
        assert!(is_error, "long unknown must fail in MCP: {raw}");
        assert_eq!(payload["error"]["code"], json!("invalid_edit"));
        let details = &payload["error"]["details"];
        assert_eq!(details["reason"], json!("unknown_protection_field"));
        assert_eq!(details["source"], json!("backup"));
        assert_eq!(details["repairable"], json!(false));
        assert_eq!(details["future_format"], json!(true));
        assert_eq!(details["unmigratable"], json!(true));
        assert_eq!(details["repair_action"], json!("manual_repair_required"));
        assert_no_mcp_path_leak(&raw, &seed);
        assert!(raw.len() <= 4096, "huge MCP long unknown {}", raw.len());
        assert!(!raw.contains(&"Z".repeat(64)), "MCP echoed long key");
        assert_eq!(fs::read(seed.manifest_path()).expect("manifest"), manifest_before);
        assert_eq!(fs::read(seed.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), backup_before);
        let _ = client.finish();
    }

    // 20,000-char unknown enum variant and long invalid UUID string.
    {
        let fx = locked_fx("长未知枚举").await;
        let mut value = read_json_file(&fx.protection_backup_path());
        let long_variant = "E".repeat(20_000);
        let mut mutated = false;
        if let Some(revisions) = value["revisions"].as_object_mut() {
            for state in revisions.values_mut() {
                if let Some(locks) = state.get_mut("locks").and_then(Value::as_array_mut)
                    && let Some(target) = locks
                        .first_mut()
                        .and_then(|lock| lock.get_mut("targets"))
                        .and_then(Value::as_array_mut)
                        .and_then(|targets| targets.first_mut())
                    && let Some(object) = target.as_object_mut()
                {
                    object.insert("kind".into(), json!(long_variant));
                    mutated = true;
                    break;
                }
            }
        }
        assert!(mutated, "lock target kind mutated");
        write_json_file(&fx.protection_backup_path(), &value);
        let backup_before = fs::read(fx.protection_backup_path()).expect("backup");
        let load_error = protection::load_protection_file(&fx.workspace)
            .expect_err("long unknown enum rejected");
        assert_eq!(load_error.context["reason"], json!("unknown_protection_enum"));
        assert_eq!(load_error.context["source"], json!("backup"));
        assert_eq!(load_error.context["repairable"], json!(false));
        assert_bounded_protection_error(&load_error, "E", "long-enum-load");
        let variant = load_error.context["unknown_variant"]
            .as_str()
            .expect("safe variant");
        assert!(variant.len() <= 64, "variant too long {}", variant.len());
        let context_text = serde_json::to_string(&load_error.context).expect("context");
        assert!(!context_text.contains(&"E".repeat(100)));
        let repair_error = protection::repair_protection(&fx.workspace)
            .await
            .expect_err("long enum repair rejected");
        assert_eq!(
            repair_error.context["reason"],
            json!("unknown_protection_enum")
        );
        assert_bounded_protection_error(&repair_error, "E", "long-enum-repair");
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);
    }
    {
        let fx = locked_fx("长类型错误").await;
        let mut value = read_json_file(&fx.protection_backup_path());
        let long_value = "P".repeat(20_000);
        value["project_id"] = json!(long_value);
        write_json_file(&fx.protection_backup_path(), &value);
        fs::remove_file(fx.protection_path()).expect("remove main to surface backup error");
        let backup_before = fs::read(fx.protection_backup_path()).expect("backup");
        let load_error = protection::load_protection_file(&fx.workspace)
            .expect_err("long invalid structure rejected");
        assert_eq!(load_error.context["reason"], json!("main_and_backup_corrupt"));
        assert_eq!(load_error.context["repairable"], json!(false));
        assert_bounded_protection_error(&load_error, "P", "long-type-load");
        let context_text = serde_json::to_string(&load_error.context).expect("context");
        assert!(!context_text.contains(&"P".repeat(100)));
        assert!(context_text.len() <= 4096, "context too large {}", context_text.len());
        let repair_error = protection::repair_protection(&fx.workspace)
            .await
            .expect_err("long type repair rejected");
        assert_eq!(repair_error.context["reason"], json!("main_and_backup_corrupt"));
        assert_bounded_protection_error(&repair_error, "P", "long-type-repair");
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);
        assert!(!fx.protection_path().exists());
    }

    // Long duplicate nested key and truncated/invalid-UTF8 JSON descriptions.
    {
        let fx = locked_fx("长重复键").await;
        let long_key = "Y".repeat(20_000);
        let text = fs::read_to_string(fx.protection_backup_path()).expect("backup text");
        let mutated = text.replacen(
            "\"manual_capture_enabled\": false",
            &format!(
                "\"manual_capture_enabled\": false, \"{long_key}\": true, \"{long_key}\": true"
            ),
            1,
        );
        fs::write(fx.protection_backup_path(), mutated).expect("write long duplicate");
        let backup_before = fs::read(fx.protection_backup_path()).expect("backup");
        let load_error = protection::load_protection_file(&fx.workspace)
            .expect_err("long duplicate rejected");
        assert_eq!(load_error.context["reason"], json!("duplicate_key"));
        assert_eq!(load_error.context["source"], json!("backup"));
        assert_eq!(load_error.context["repairable"], json!(false));
        assert_bounded_protection_error(&load_error, "Y", "long-duplicate-load");
        let context_text = serde_json::to_string(&load_error.context).expect("context");
        assert!(!context_text.contains(&"Y".repeat(100)));
        assert!(context_text.len() <= 2048);
        assert_eq!(fs::read(fx.protection_backup_path()).expect("backup"), backup_before);
    }
    {
        let fx = locked_fx("截断与非法UTF8错误长度").await;
        fs::write(fx.protection_path(), br#"{"schema_version":1,"project_id":"#)
            .expect("truncated main");
        fs::write(
            fx.protection_backup_path(),
            b"{\"schema_version\":1,\"checksum\":\"\xff\"}",
        )
        .expect("invalid utf8 backup");
        let load_error = protection::load_protection_file(&fx.workspace)
            .expect_err("both malformed rejected");
        assert_eq!(load_error.context["reason"], json!("main_and_backup_corrupt"));
        assert_eq!(load_error.context["repairable"], json!(false));
        assert_bounded_protection_error(&load_error, "Q", "truncated-invalid-load");
        let context_text = serde_json::to_string(&load_error.context).expect("context");
        assert!(context_text.len() <= 4096, "context too large {}", context_text.len());
    }
    // Long unknown enum through real MCP remains safe/bounded.
    {
        let seed = seed_mcp("mcp-long-enum", false, false, true).await;
        let mut value = read_json_file(&seed.protection_backup_path());
        let long_variant = "E".repeat(20_000);
        let mut mutated = false;
        if let Some(revisions) = value["revisions"].as_object_mut() {
            for state in revisions.values_mut() {
                if let Some(locks) = state.get_mut("locks").and_then(Value::as_array_mut)
                    && let Some(target) = locks
                        .first_mut()
                        .and_then(|lock| lock.get_mut("targets"))
                        .and_then(Value::as_array_mut)
                        .and_then(|targets| targets.first_mut())
                    && let Some(object) = target.as_object_mut()
                {
                    object.insert("kind".into(), json!(long_variant));
                    mutated = true;
                    break;
                }
            }
        }
        assert!(mutated, "MCP lock target kind mutated");
        write_json_file(&seed.protection_backup_path(), &value);
        let manifest_before = fs::read(seed.manifest_path()).expect("manifest");
        let main_before = fs::read(seed.protection_path()).expect("main");
        let backup_before = fs::read(seed.protection_backup_path()).expect("backup");
        let mut client = McpStdio::spawn(&seed.data_dir);
        client.initialize();
        mcp_open(&mut client, &seed.folder, seed.project_id);
        let (is_error, payload, raw) = mcp_apply_edit(
            &mut client,
            &seed,
            "mcp-long-enum-edit",
            "v1",
            json!({"operations": [{"op": "remove_range", "start_frame": 70, "end_frame": 80}]}),
        );
        assert!(is_error, "long enum must fail in MCP: {raw}");
        assert_eq!(payload["error"]["code"], json!("invalid_edit"));
        let details = &payload["error"]["details"];
        assert_eq!(details["reason"], json!("unknown_protection_enum"));
        assert_eq!(details["source"], json!("backup"));
        assert_eq!(details["repairable"], json!(false));
        assert_eq!(details["future_format"], json!(true));
        assert_eq!(details["unmigratable"], json!(true));
        assert_eq!(details["repair_action"], json!("manual_repair_required"));
        assert_no_mcp_path_leak(&raw, &seed);
        assert!(raw.len() <= 4096, "huge MCP long enum {}", raw.len());
        assert!(!raw.contains(&"E".repeat(64)), "MCP echoed long enum");
        assert_eq!(fs::read(seed.manifest_path()).expect("manifest"), manifest_before);
        assert_eq!(fs::read(seed.protection_path()).expect("main"), main_before);
        assert_eq!(fs::read(seed.protection_backup_path()).expect("backup"), backup_before);
        let _ = client.finish();
    }
}
