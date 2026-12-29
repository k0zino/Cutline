//! B01: ordinary-edit application transaction matrix.
//!
//! Covers fixed request identity and replay (including restart/undo/new version),
//! same-ID conflicts with zero writes, explicit parent validation, concurrent
//! same-parent commits, preflight/preparation isolation, locked writer rejection,
//! commit/preview separation with failed preview credentials, legacy Pi entry
//! compatibility and lookup of committed credentials.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use cutline::{
    agent::{self, Provider},
    application::{
        ApplicationError,
        edit::{
            EditApplicationContent, EditApplicationError, EditExecutionOptions,
            lookup_edit_commit, submit_edit, submit_edit_with_options,
        },
    },
    media::Engines,
    project::{Asset, PreviewState, Status, Turn},
    store::{Store, Workspace},
    time::Rate,
    transcribe::{
        LocalBackendConfig, SourceBindingInput, TranscribePolicy, Transcript, TranscriptIdentity,
        TranscriptSegment, write_verified_transcript,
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
    asset_id: Uuid,
}

struct EnvRestore {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvRestore {
    fn set(vars: &[(&'static str, OsString)]) -> Self {
        let saved = vars
            .iter()
            .map(|(key, _)| (*key, std::env::var_os(key)))
            .collect();
        // These process-global variables are only read by transcription backend
        // discovery; this test binary has no concurrent transcription test.
        for (key, value) in vars {
            unsafe {
                std::env::set_var(key, value);
            }
        }
        Self { saved }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (key, old) in &self.saved {
            unsafe {
                match old {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

fn make_clip(path: &Path) {
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=25:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(path)
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "ffmpeg failed to create test clip");
}

impl Fixture {
    async fn new(name: &str, real_media: bool) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_dir = temp.path().join("data");
        let store = Store::open(&data_dir).expect("open store");
        let created = store.create(name.into()).await.expect("create project");
        let project_id = created.id;
        let workspace = store.get(project_id).await.expect("workspace");
        let asset_id = Uuid::new_v4();
        let asset = Asset {
            id: asset_id,
            name: "clip".into(),
            extension: "mp4".into(),
            frames: 25,
            width: 160,
            height: 90,
            has_audio: true,
            cuts: Vec::new(),
            samples: Vec::new(),
            external_path: None,
            workspace_rel: None,
        };
        let source_path = workspace.source_path(&asset);
        if real_media {
            fs::create_dir_all(source_path.parent().expect("media dir")).expect("media dir");
            make_clip(&source_path);
        } else {
            fs::write(&source_path, b"placeholder").expect("placeholder media");
        }
        workspace
            .update(|project| {
                project.rate = Some(Rate { num: 25, den: 1 });
                project.assets.push(asset);
                Ok(())
            })
            .await
            .expect("populate project");
        Self {
            _temp: temp,
            data_dir,
            store,
            workspace,
            project_id,
            asset_id,
        }
    }

    async fn reopen(self) -> Self {
        let Self {
            _temp,
            data_dir,
            store,
            workspace,
            project_id,
            asset_id,
        } = self;
        drop(workspace);
        drop(store);
        let store = Store::open(&data_dir).expect("reopen store");
        let workspace = store.get(project_id).await.expect("reopened workspace");
        Self {
            _temp,
            data_dir,
            store,
            workspace,
            project_id,
            asset_id,
        }
    }

    fn manifest_bytes(&self) -> Vec<u8> {
        fs::read(self.workspace.dir.join("project.json")).expect("read manifest")
    }

    async fn seed_v1(&self, engines: &Engines, provider: &Provider) -> Value {
        let input = json!({
            "project_id": self.project_id.to_string(),
            "request_id": "seed-v1",
            "expected_revision": null,
            "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 25}],
            "proof": "none",
            "compact": true,
        });
        let outcome = submit_edit_with_options(
            &self.workspace,
            engines,
            provider,
            &input,
            EditExecutionOptions { render_preview: false },
        )
        .await
        .expect("seed v1");
        assert_eq!(outcome.commit.revision_number, 1);
        assert_eq!(outcome.commit.revision_id, outcome.project.current.unwrap());
        assert_eq!(outcome.revision.frames, 25);
        serde_json::to_value(&outcome.commit).expect("credential json")
    }
}

fn fixed_remove_input(project_id: Uuid, expected: Value, request_id: &str, end: i64) -> Value {
    json!({
        "project_id": project_id.to_string(),
        "request_id": request_id,
        "expected_revision": expected,
        "operations": [{"op": "remove_range", "start_frame": 5, "end_frame": end}],
        "proof": "none",
        "compact": true,
    })
}

#[tokio::test]
async fn fixed_request_id_replay_conflicts_restart_undo_and_new_version() {
    let fixture = Fixture::new("B01 重放矩阵", false).await;
    let engines = Engines::from_env();
    let provider = Provider::from_env().expect("default provider");
    let v1_commit = fixture.seed_v1(&engines, &provider).await;
    let v1_id = Uuid::parse_str(v1_commit["revision_id"].as_str().unwrap()).unwrap();
    assert_eq!(fixture.workspace.snapshot().await.turns.len(), 0);

    let p_input = fixed_remove_input(fixture.project_id, json!("v1"), "req-P", 10);
    let first = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &p_input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("first P commit");
    let v2_id = first.commit.revision_id;
    assert_eq!(first.commit.revision_number, 2);
    assert!(!first.commit.replayed);
    assert_eq!(first.commit.request_id.as_deref(), Some("req-P"));
    assert_eq!(first.commit.preview_state, PreviewState::Saved);
    assert_eq!(first.revision.frames, 20);
    assert_eq!(first.project.current, Some(v2_id));
    assert_eq!(first.project.revisions.len(), 2);
    assert_eq!(first.project.turns.len(), 0, "new path must not create turns");

    // Exact replay with changed presentation options, reordered keys/formatting,
    // explicit defaults normalized, and fixed parent alias resolved to v1 UUID.
    let replay_input = json!({
        "compact": false,
        "proof": "overview",
        "operations": [
            {"start_frame": 5, "end_frame": 10, "op": "remove_range"}
        ],
        "caption_ops": [],
        "expected_revision": v1_id.to_string(),
        "request_id": "req-P",
        "project_id": fixture.project_id.to_string(),
    });
    let manifest_before_replay = fixture.manifest_bytes();
    let replay = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &replay_input,
        EditExecutionOptions { render_preview: true },
    )
    .await
    .expect("exact replay (must not render or create version)");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, v2_id);
    assert_eq!(replay.commit.revision_number, 2);
    assert_eq!(replay.project.current, Some(v2_id));
    assert_eq!(replay.project.revisions.len(), 2);
    assert_eq!(replay.project.turns.len(), 0);
    assert_eq!(fixture.manifest_bytes(), manifest_before_replay, "replay must not rewrite project");
    assert!(matches!(replay.content, EditApplicationContent::Json(_)));

    // Same request_id with changed content -> structured conflict and zero writes.
    let manifest_before_conflict = fixture.manifest_bytes();
    let changed = fixed_remove_input(fixture.project_id, json!("v1"), "req-P", 11);
    let error = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &changed,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect_err("same id different content must conflict");
    assert_eq!(error.code, "request_conflict");
    assert!(error.commit.is_none());
    assert_eq!(fixture.manifest_bytes(), manifest_before_conflict);
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 2);

    // Same request_id with changed parent v2 -> request_conflict zero writes.
    let changed_parent = fixed_remove_input(
        fixture.project_id,
        json!(v2_id.to_string()),
        "req-P",
        10,
    );
    let error = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &changed_parent,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect_err("same id different parent must conflict");
    assert_eq!(error.code, "request_conflict");
    assert_eq!(fixture.manifest_bytes(), manifest_before_conflict);

    // New request_id against stale parent v1 -> parent_conflict zero writes.
    let stale = fixed_remove_input(fixture.project_id, json!("v1"), "req-Q-stale", 10);
    let error = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &stale,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect_err("stale new id must conflict");
    assert_eq!(error.code, "parent_conflict");
    assert_eq!(fixture.manifest_bytes(), manifest_before_conflict);

    // Explicit pseudo-parent / missing parent / invalid request_id / wrong project
    // are rejected before any write.
    for bad_parent in [json!("current"), json!("LATEST"), json!("null"), json!("none"), json!("empty"), json!("  ")] {
        let mut input = fixed_remove_input(fixture.project_id, bad_parent.clone(), "req-bad-parent", 10);
        input["request_id"] = json!(format!("bad-parent-{bad_parent}"));
        let error = submit_edit(&fixture.workspace, &engines, &provider, &input)
            .await
            .expect_err("floating/empty parent must fail");
        assert_eq!(error.code, "invalid_request", "parent {bad_parent}");
    }
    let mut missing_parent = fixed_remove_input(fixture.project_id, json!(null), "req-missing-parent", 10);
    missing_parent.as_object_mut().unwrap().remove("expected_revision");
    let error = submit_edit(&fixture.workspace, &engines, &provider, &missing_parent)
        .await
        .expect_err("missing parent must fail");
    assert_eq!(error.code, "invalid_request");
    // JSON null is only legal for an empty timeline; on v2 it is a parent conflict.
    let null_on_occupied = fixed_remove_input(fixture.project_id, json!(null), "req-null-occupied", 10);
    let error = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &null_on_occupied,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect_err("null parent on occupied timeline must fail");
    assert_eq!(error.code, "parent_conflict");
    assert_eq!(fixture.manifest_bytes(), manifest_before_conflict);
    let mut bad_request = fixed_remove_input(fixture.project_id, json!("v2"), "  padded", 10);
    let error = submit_edit(&fixture.workspace, &engines, &provider, &bad_request)
        .await
        .expect_err("padded request id must fail");
    assert_eq!(error.code, "invalid_request");
    bad_request["request_id"] = json!("wrong-project");
    bad_request["project_id"] = json!(Uuid::new_v4().to_string());
    let error = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &bad_request,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect_err("wrong project must fail");
    assert_eq!(error.code, "project_mismatch");
    assert_eq!(fixture.manifest_bytes(), manifest_before_conflict);

    // "Lost response" + restart: exact same request replays original UUID.
    let fixture = fixture.reopen().await;
    let replay_after_restart = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &p_input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("replay after restart");
    assert!(replay_after_restart.commit.replayed);
    assert_eq!(replay_after_restart.commit.revision_id, v2_id);
    assert_eq!(replay_after_restart.project.current, Some(v2_id));
    assert_eq!(replay_after_restart.project.revisions.len(), 2);

    // Undo cursor back to v1; replaying P returns v2 but keeps current at v1.
    let fixture = fixture.reopen().await;
    fixture
        .workspace
        .update(|project| {
            project.current = Some(v1_id);
            Ok(())
        })
        .await
        .expect("undo cursor");
    let after_undo = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &p_input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("replay after undo");
    assert!(after_undo.commit.replayed);
    assert_eq!(after_undo.commit.revision_id, v2_id);
    assert_eq!(after_undo.project.current, Some(v1_id));
    assert_eq!(after_undo.project.revisions.len(), 2);

    // Restore v2 as current, create legitimate v3 with new id Q, then replay P:
    // P still returns v2 while current stays v3.
    fixture
        .workspace
        .update(|project| {
            project.current = Some(v2_id);
            Ok(())
        })
        .await
        .expect("restore v2 cursor");
    let q_input = fixed_remove_input(
        fixture.project_id,
        json!(v2_id.to_string()),
        "req-Q",
        10,
    );
    let q = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &q_input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("new Q commit");
    let v3_id = q.commit.revision_id;
    assert_eq!(q.commit.revision_number, 3);
    assert_eq!(q.revision.frames, 15);
    assert!(!q.commit.replayed);

    let replay_after_v3 = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &p_input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("replay P after v3");
    assert!(replay_after_v3.commit.replayed);
    assert_eq!(replay_after_v3.commit.revision_id, v2_id);
    assert_eq!(replay_after_v3.project.current, Some(v3_id));
    assert_eq!(replay_after_v3.project.revisions.len(), 3);
    assert_eq!(replay_after_v3.project.turns.len(), 0);

    let last = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &q_input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("replay Q after v3");
    assert!(last.commit.replayed);
    assert_eq!(last.commit.revision_id, v3_id);
    assert_eq!(last.project.current, Some(v3_id));
}

#[tokio::test]
async fn canonical_normalization_equates_option_nulls_defaults_and_key_order() {
    let engines = Engines::from_env();
    let provider = Provider::from_env().expect("default provider");
    let options = EditExecutionOptions { render_preview: false };

    // captions:null == omitted; overlays:null == omitted.
    let fixture = Fixture::new("B01 规范化 null", false).await;
    fixture.seed_v1(&engines, &provider).await;
    let captions_null = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "caption-null",
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 5, "end_frame": 10}],
        "captions": null,
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(&fixture.workspace, &engines, &provider, &captions_null, options)
        .await
        .expect("captions:null commit");
    let v2_id = first.commit.revision_id;
    let after_first = fixture.manifest_bytes();
    let no_captions = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "caption-null",
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 5, "end_frame": 10}],
        "proof": "overview",
        "compact": false,
    });
    let replay = submit_edit_with_options(&fixture.workspace, &engines, &provider, &no_captions, options)
        .await
        .expect("captions omitted replay");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, v2_id);
    assert_eq!(fixture.manifest_bytes(), after_first);

    let overlays_null = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "overlay-null",
        "expected_revision": "v2",
        "operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 4}],
        "overlays": null,
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(&fixture.workspace, &engines, &provider, &overlays_null, options)
        .await
        .expect("overlays:null commit");
    let v3_id = first.commit.revision_id;
    let after_second = fixture.manifest_bytes();
    let no_overlays = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "overlay-null",
        "expected_revision": "v2",
        "operations": [{"op": "remove_range", "start_frame": 2, "end_frame": 4}],
        "proof": "none",
        "compact": true,
    });
    let replay = submit_edit_with_options(&fixture.workspace, &engines, &provider, &no_overlays, options)
        .await
        .expect("overlays omitted replay");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, v3_id);
    assert_eq!(fixture.manifest_bytes(), after_second);

    // Move.after_clip_id null / blank / "null" == omitted.
    let fixture = Fixture::new("B01 规范化 move", false).await;
    let two_clip_seed = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "two-clip-seed",
        "expected_revision": null,
        "operations": [
            {"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 10},
            {"op": "append", "asset_id": "a1", "in_frame": 10, "out_frame": 25}
        ],
        "proof": "none",
        "compact": true,
    });
    let seeded = submit_edit_with_options(&fixture.workspace, &engines, &provider, &two_clip_seed, options)
        .await
        .expect("two clip seed");
    assert_eq!(seeded.revision.clips.len(), 2);
    let move_null = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "move-null",
        "expected_revision": "v1",
        "operations": [{"op": "move", "clip_id": "c2", "after_clip_id": null}],
        "proof": "none",
        "compact": true,
    });
    let moved = submit_edit_with_options(&fixture.workspace, &engines, &provider, &move_null, options)
        .await
        .expect("move with null target");
    let moved_id = moved.commit.revision_id;
    assert_eq!(moved.commit.revision_number, 2);
    let manifest = fixture.manifest_bytes();
    for (variant, extra) in [
        ("omitted", None),
        ("empty", Some("")),
        ("literal-null", Some("null")),
    ] {
        let mut input = json!({
            "project_id": fixture.project_id.to_string(),
            "request_id": "move-null",
            "expected_revision": "v1",
            "operations": [{"op": "move", "clip_id": "c2"}],
            "proof": "none",
            "compact": true,
        });
        if let Some(after) = extra {
            input["operations"][0]["after_clip_id"] = json!(after);
        }
        let replay = submit_edit_with_options(&fixture.workspace, &engines, &provider, &input, options)
            .await
            .unwrap_or_else(|error| panic!("move replay {variant} failed: {error:?}"));
        assert!(replay.commit.replayed, "move replay {variant}");
        assert_eq!(replay.commit.revision_id, moved_id, "move replay {variant}");
        assert_eq!(fixture.manifest_bytes(), manifest, "move replay {variant}");
    }

    // Nested defaults: append defaults/transition null, mix defaults, overlay
    // defaults/id:null, caption_ops patch nulls.
    let defaults_input = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "defaults-null",
        "expected_revision": "v2",
        "operations": [{
            "op": "append",
            "asset_id": "a1",
            "in_frame": 0,
            "out_frame": 10,
            "scale": 1.0,
            "focus_x": 50,
            "focus_y": 50,
            "speed": 1.0,
            "gain_db": 0.0,
            "transition_in": null
        }],
        "mix": {"source_gain_db": 0.0, "duck_music": false, "cues": []},
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(&fixture.workspace, &engines, &provider, &defaults_input, options)
        .await
        .expect("explicit defaults commit");
    let defaults_id = first.commit.revision_id;
    let manifest = fixture.manifest_bytes();
    let defaults_omitted = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "defaults-null",
        "expected_revision": "v2",
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 10}],
        "mix": {},
        "proof": "none",
        "compact": true,
    });
    let replay = submit_edit_with_options(&fixture.workspace, &engines, &provider, &defaults_omitted, options)
        .await
        .expect("defaults omitted replay");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, defaults_id);
    assert_eq!(fixture.manifest_bytes(), manifest);

    // Overlay input id:null/explicit defaults vs omitted defaults.
    let fixture_overlay = Fixture::new("B01 规范化 overlay", false).await;
    fixture_overlay.seed_v1(&engines, &provider).await;
    let overlay_defaults = json!({
        "project_id": fixture_overlay.project_id.to_string(),
        "request_id": "overlay-defaults",
        "expected_revision": "v1",
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 10}],
        "overlays": [{
            "id": null,
            "source": {"kind": "asset", "id": "a1", "in_frame": 0},
            "start_frame": 0,
            "end_frame": 5,
            "track": 1,
            "mode": "full",
            "x": 72,
            "y": 8,
            "width_pct": 24,
            "opacity": 100,
            "fade_frames": 0,
            "scale": 1.0,
            "focus_x": 50,
            "focus_y": 50,
            "speed": 1.0,
            "gain_db": -96.0
        }],
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(&fixture_overlay.workspace, &engines, &provider, &overlay_defaults, options)
        .await
        .expect("overlay explicit defaults commit");
    let overlay_id = first.commit.revision_id;
    let manifest = fixture_overlay.manifest_bytes();
    let overlay_omitted = json!({
        "project_id": fixture_overlay.project_id.to_string(),
        "request_id": "overlay-defaults",
        "expected_revision": "v1",
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 10}],
        "overlays": [{
            "source": {"kind": "asset", "id": "a1"},
            "start_frame": 0,
            "end_frame": 5
        }],
        "proof": "none",
        "compact": true,
    });
    let replay = submit_edit_with_options(&fixture_overlay.workspace, &engines, &provider, &overlay_omitted, options)
        .await
        .expect("overlay defaults omitted replay");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, overlay_id);
    assert_eq!(fixture_overlay.manifest_bytes(), manifest);

    // caption_ops patch optional nulls and clear_highlight:false.
    let fixture_caption = Fixture::new("B01 规范化 caption_ops", false).await;
    let caption_seed = json!({
        "project_id": fixture_caption.project_id.to_string(),
        "request_id": "caption-seed",
        "expected_revision": null,
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 25}],
        "captions": [
            {"start_frame": 0, "end_frame": 10, "text": "a"},
            {"start_frame": 10, "end_frame": 20, "text": "b"}
        ],
        "proof": "none",
        "compact": true,
    });
    submit_edit_with_options(&fixture_caption.workspace, &engines, &provider, &caption_seed, options)
        .await
        .expect("caption seed");
    let patch_nulls = json!({
        "project_id": fixture_caption.project_id.to_string(),
        "request_id": "caption-patch-null",
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 20, "end_frame": 25}],
        "caption_ops": [{
            "op": "patch",
            "id": "cap1",
            "start_frame": null,
            "end_frame": null,
            "text": null,
            "style": null,
            "position": null,
            "color": null,
            "size": null,
            "highlight": null,
            "clear_highlight": false
        }],
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(&fixture_caption.workspace, &engines, &provider, &patch_nulls, options)
        .await
        .expect("caption patch nulls commit");
    let patch_id = first.commit.revision_id;
    let manifest = fixture_caption.manifest_bytes();
    let patch_omitted = json!({
        "project_id": fixture_caption.project_id.to_string(),
        "request_id": "caption-patch-null",
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 20, "end_frame": 25}],
        "caption_ops": [{"op": "patch", "id": "cap1"}],
        "proof": "none",
        "compact": true,
    });
    let replay = submit_edit_with_options(&fixture_caption.workspace, &engines, &provider, &patch_omitted, options)
        .await
        .expect("caption patch omitted replay");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, patch_id);
    assert_eq!(fixture_caption.manifest_bytes(), manifest);

    // JSON object key order and whitespace are irrelevant.
    let fixture_key = Fixture::new("B01 规范化键序", false).await;
    fixture_key.seed_v1(&engines, &provider).await;
    let first_raw = format!(
        r#"{{
            "project_id": "{}",
            "request_id": "key-order",
            "expected_revision": "v1",
            "operations": [{{"op":"remove_range","start_frame":5,"end_frame":10}}],
            "proof": "none",
            "compact": true
        }}"#,
        fixture_key.project_id
    );
    let second_raw = format!(
        r#"{{"compact":false,"proof":"overview","operations":[{{"start_frame":5,"end_frame":10,"op":"remove_range"}}],"expected_revision":"{}","request_id":"key-order","project_id":"{}"}}"#,
        fixture_key.workspace.snapshot().await.revisions[0].id,
        fixture_key.project_id
    );
    let first_value: Value = serde_json::from_str(&first_raw).unwrap();
    let second_value: Value = serde_json::from_str(&second_raw).unwrap();
    let first = submit_edit_with_options(&fixture_key.workspace, &engines, &provider, &first_value, options)
        .await
        .expect("key order first commit");
    let manifest = fixture_key.manifest_bytes();
    let replay = submit_edit_with_options(&fixture_key.workspace, &engines, &provider, &second_value, options)
        .await
        .expect("key order replay");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, first.commit.revision_id);
    assert_eq!(fixture_key.manifest_bytes(), manifest);
}

#[tokio::test]
async fn canonical_differences_array_order_empty_clear_semantics_and_values_still_conflict() {
    let engines = Engines::from_env();
    let provider = Provider::from_env().expect("default provider");
    let options = EditExecutionOptions { render_preview: false };

    // Array order in operations is meaningful.
    let fixture = Fixture::new("B01 规范化顺序", false).await;
    fixture.seed_v1(&engines, &provider).await;
    let ordered = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "operation-order",
        "expected_revision": "v1",
        "operations": [
            {"op": "remove_range", "start_frame": 2, "end_frame": 4},
            {"op": "remove_range", "start_frame": 8, "end_frame": 10}
        ],
        "proof": "none",
        "compact": true,
    });
    submit_edit_with_options(&fixture.workspace, &engines, &provider, &ordered, options)
        .await
        .expect("ordered operations commit");
    let manifest = fixture.manifest_bytes();
    let mut reordered = ordered.clone();
    reordered["operations"] = json!([
        {"op": "remove_range", "start_frame": 8, "end_frame": 10},
        {"op": "remove_range", "start_frame": 2, "end_frame": 4}
    ]);
    let error = submit_edit_with_options(&fixture.workspace, &engines, &provider, &reordered, options)
        .await
        .expect_err("swapped operation order must conflict");
    assert_eq!(error.code, "request_conflict");
    assert_eq!(fixture.manifest_bytes(), manifest);

    // Empty captions array (clear) differs from omission (preserve).
    let fixture = Fixture::new("B01 规范化清空字幕", false).await;
    let seed = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "clear-seed",
        "expected_revision": null,
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 25}],
        "captions": [{"start_frame": 0, "end_frame": 10, "text": "keep"}],
        "proof": "none",
        "compact": true,
    });
    submit_edit_with_options(&fixture.workspace, &engines, &provider, &seed, options)
        .await
        .expect("caption seed");
    let clear_captions = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "clear-captions",
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 20, "end_frame": 25}],
        "captions": [],
        "proof": "none",
        "compact": true,
    });
    let cleared = submit_edit_with_options(&fixture.workspace, &engines, &provider, &clear_captions, options)
        .await
        .expect("clearing captions commit");
    assert!(cleared.revision.captions.is_empty());
    let manifest = fixture.manifest_bytes();
    let mut omitted = clear_captions.clone();
    omitted.as_object_mut().unwrap().remove("captions");
    let error = submit_edit_with_options(&fixture.workspace, &engines, &provider, &omitted, options)
        .await
        .expect_err("captions:[] must differ from omission");
    assert_eq!(error.code, "request_conflict");
    assert_eq!(fixture.manifest_bytes(), manifest);

    // Empty overlays array (clear) differs from omission (preserve).
    let fixture = Fixture::new("B01 规范化清空叠画", false).await;
    let seed = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "overlay-clear-seed",
        "expected_revision": null,
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 25}],
        "overlays": [{"source": {"kind": "asset", "id": "a1"}, "start_frame": 0, "end_frame": 5}],
        "proof": "none",
        "compact": true,
    });
    submit_edit_with_options(&fixture.workspace, &engines, &provider, &seed, options)
        .await
        .expect("overlay seed");
    let clear_overlays = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "clear-overlays",
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 20, "end_frame": 25}],
        "overlays": [],
        "proof": "none",
        "compact": true,
    });
    let cleared = submit_edit_with_options(&fixture.workspace, &engines, &provider, &clear_overlays, options)
        .await
        .expect("clearing overlays commit");
    assert!(cleared.revision.overlays.is_empty());
    let manifest = fixture.manifest_bytes();
    let mut omitted = clear_overlays.clone();
    omitted.as_object_mut().unwrap().remove("overlays");
    let error = submit_edit_with_options(&fixture.workspace, &engines, &provider, &omitted, options)
        .await
        .expect_err("overlays:[] must differ from omission");
    assert_eq!(error.code, "request_conflict");
    assert_eq!(fixture.manifest_bytes(), manifest);

    // A changed default value, move target, or caption set is still a different edit intent.
    let fixture = Fixture::new("B01 规范化异值", false).await;
    let seed = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "two-clip-seed",
        "expected_revision": null,
        "operations": [
            {"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 10},
            {"op": "append", "asset_id": "a1", "in_frame": 10, "out_frame": 25}
        ],
        "proof": "none",
        "compact": true,
    });
    submit_edit_with_options(&fixture.workspace, &engines, &provider, &seed, options)
        .await
        .expect("seed");
    let moved = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "move-target",
        "expected_revision": "v1",
        "operations": [{"op": "move", "clip_id": "c2"}],
        "proof": "none",
        "compact": true,
    });
    submit_edit_with_options(&fixture.workspace, &engines, &provider, &moved, options)
        .await
        .expect("move commit");
    let manifest = fixture.manifest_bytes();
    let mut changed_target = moved.clone();
    changed_target["operations"] = json!([{"op": "move", "clip_id": "c2", "after_clip_id": "c1"}]);
    let error = submit_edit_with_options(&fixture.workspace, &engines, &provider, &changed_target, options)
        .await
        .expect_err("different move target must conflict");
    assert_eq!(error.code, "request_conflict");
    assert_eq!(fixture.manifest_bytes(), manifest);

    let scaled = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "scale-default",
        "expected_revision": "v2",
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 5, "scale": 1.0}],
        "proof": "none",
        "compact": true,
    });
    submit_edit_with_options(&fixture.workspace, &engines, &provider, &scaled, options)
        .await
        .expect("scale commit");
    let manifest = fixture.manifest_bytes();
    let mut changed_scale = scaled.clone();
    changed_scale["operations"][0]["scale"] = json!(1.1);
    let error = submit_edit_with_options(&fixture.workspace, &engines, &provider, &changed_scale, options)
        .await
        .expect_err("changed scale must conflict");
    assert_eq!(error.code, "request_conflict");
    assert_eq!(fixture.manifest_bytes(), manifest);
}

#[tokio::test]
async fn set_clip_clear_transition_and_caption_clear_highlight_overrides_normalize() {
    let engines = Engines::from_env();
    let provider = Provider::from_env().expect("default provider");
    let options = EditExecutionOptions { render_preview: false };

    let fixture = Fixture::new("B01 规范化 clear_transition", false).await;
    let seed = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "transition-seed",
        "expected_revision": null,
        "operations": [{
            "op": "append",
            "asset_id": "a1",
            "in_frame": 0,
            "out_frame": 25,
            "transition_in": {"kind": "fade", "duration_frames": 2}
        }],
        "proof": "none",
        "compact": true,
    });
    let seeded = submit_edit_with_options(&fixture.workspace, &engines, &provider, &seed, options)
        .await
        .expect("transition seed");
    assert!(seeded.revision.clips[0].transition_in.is_some());

    // clear_transition:true ignores transition_in; with/without transition_in
    // (and even with a different transition payload) is the same edit intent.
    let clear_with_transition = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "clear-transition",
        "expected_revision": "v1",
        "operations": [{
            "op": "set_clip",
            "clip_id": "c1",
            "scale": 1.1,
            "clear_transition": true,
            "transition_in": {"kind": "fade", "duration_frames": 3}
        }],
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(&fixture.workspace, &engines, &provider, &clear_with_transition, options)
        .await
        .expect("clear transition commit");
    let v2_id = first.commit.revision_id;
    assert!(first.revision.clips[0].transition_in.is_none());
    assert!((first.revision.clips[0].scale - 1.1).abs() < 1e-4);
    let manifest = fixture.manifest_bytes();
    for (label, transition) in [
        ("omitted", None),
        ("different", Some(json!({"kind": "fade", "duration_frames": 8}))),
    ] {
        let mut replay_input = json!({
            "project_id": fixture.project_id.to_string(),
            "request_id": "clear-transition",
            "expected_revision": "v1",
            "operations": [{"op": "set_clip", "clip_id": "c1", "scale": 1.1, "clear_transition": true}],
            "proof": "none",
            "compact": true,
        });
        if let Some(transition) = transition {
            replay_input["operations"][0]["transition_in"] = transition;
        }
        let replay = submit_edit_with_options(&fixture.workspace, &engines, &provider, &replay_input, options)
            .await
            .unwrap_or_else(|error| panic!("clear_transition replay {label}: {error:?}"));
        assert!(replay.commit.replayed, "{label}");
        assert_eq!(replay.commit.revision_id, v2_id, "{label}");
        assert_eq!(fixture.manifest_bytes(), manifest, "{label}");
    }

    // clear_transition:false/omitted sets transition_in instead of clearing -> conflict.
    let set_transition = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "clear-transition",
        "expected_revision": "v1",
        "operations": [{
            "op": "set_clip",
            "clip_id": "c1",
            "scale": 1.1,
            "clear_transition": false,
            "transition_in": {"kind": "fade", "duration_frames": 3}
        }],
        "proof": "none",
        "compact": true,
    });
    let error = submit_edit_with_options(&fixture.workspace, &engines, &provider, &set_transition, options)
        .await
        .expect_err("set vs clear transition must conflict");
    assert_eq!(error.code, "request_conflict");
    assert_eq!(fixture.manifest_bytes(), manifest);

    // Caption clear_highlight:true ignores highlight, matching caption patch semantics.
    let fixture = Fixture::new("B01 规范化 clear_highlight", false).await;
    let seed = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "caption-highlight-seed",
        "expected_revision": null,
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 25}],
        "captions": [{
            "start_frame": 0,
            "end_frame": 10,
            "text": "a",
            "highlight": "word"
        }],
        "proof": "none",
        "compact": true,
    });
    submit_edit_with_options(&fixture.workspace, &engines, &provider, &seed, options)
        .await
        .expect("caption highlight seed");
    let clear_highlight = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "clear-highlight",
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 20, "end_frame": 25}],
        "caption_ops": [{
            "op": "patch",
            "id": " CAP1 ",
            "clear_highlight": true,
            "highlight": "ignored"
        }],
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(&fixture.workspace, &engines, &provider, &clear_highlight, options)
        .await
        .expect("clear highlight commit");
    assert!(first.revision.captions[0].highlight.is_none());
    let manifest = fixture.manifest_bytes();
    let replay_input = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "clear-highlight",
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 20, "end_frame": 25}],
        "caption_ops": [{"op": "patch", "id": "cap1", "clear_highlight": true}],
        "proof": "none",
        "compact": true,
    });
    let replay = submit_edit_with_options(&fixture.workspace, &engines, &provider, &replay_input, options)
        .await
        .expect("clear highlight replay");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, first.commit.revision_id);
    assert_eq!(fixture.manifest_bytes(), manifest);
}

#[tokio::test]
async fn overlay_uuid_and_short_alias_whitespace_case_format_normalize() {
    let engines = Engines::from_env();
    let provider = Provider::from_env().expect("default provider");
    let options = EditExecutionOptions { render_preview: false };

    let fixture = Fixture::new("B01 ID 规范化 overlay", false).await;
    fixture.seed_v1(&engines, &provider).await;
    let overlay_uuid = Uuid::new_v4();
    let with_spaces = format!("  {}  ", overlay_uuid.to_string().to_uppercase());
    let first_input = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "overlay-id-space",
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 5, "end_frame": 10}],
        "overlays": [{
            "id": with_spaces,
            "source": {"kind": "asset", "id": " A1 "},
            "start_frame": 0,
            "end_frame": 5
        }],
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(&fixture.workspace, &engines, &provider, &first_input, options)
        .await
        .expect("overlay explicit UUID with whitespace commit");
    assert_eq!(first.revision.overlays[0].id, overlay_uuid);
    let v2_id = first.commit.revision_id;
    let manifest = fixture.manifest_bytes();
    let replay_input = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "overlay-id-space",
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 5, "end_frame": 10}],
        "overlays": [{
            "id": overlay_uuid.to_string(),
            "source": {"kind": "asset", "id": "a1"},
            "start_frame": 0,
            "end_frame": 5
        }],
        "proof": "none",
        "compact": true,
    });
    let replay = submit_edit_with_options(&fixture.workspace, &engines, &provider, &replay_input, options)
        .await
        .expect("overlay trim/case/UUID format replay");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, v2_id);
    assert_eq!(fixture.manifest_bytes(), manifest);

    // A different explicit overlay UUID is a different edit intent.
    let mut different_uuid = replay_input.clone();
    different_uuid["overlays"][0]["id"] = json!(Uuid::new_v4().to_string());
    let error = submit_edit_with_options(&fixture.workspace, &engines, &provider, &different_uuid, options)
        .await
        .expect_err("different overlay UUID must conflict");
    assert_eq!(error.code, "request_conflict");
    assert_eq!(fixture.manifest_bytes(), manifest);

    // Short aliases: whitespace + ASCII case normalize; UUID spellings format-normalize.
    let fixture = Fixture::new("B01 ID 规范化 alias", false).await;
    fixture.seed_v1(&engines, &provider).await;
    let alias_first = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "alias-space",
        "expected_revision": "v1",
        "operations": [{"op": "set_clip", "clip_id": " C1 ", "scale": 1.1}],
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(&fixture.workspace, &engines, &provider, &alias_first, options)
        .await
        .expect("alias whitespace/case commit");
    let manifest = fixture.manifest_bytes();
    let alias_replay = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "alias-space",
        "expected_revision": "v1",
        "operations": [{"op": "set_clip", "clip_id": "c1", "scale": 1.1}],
        "proof": "none",
        "compact": true,
    });
    let replay = submit_edit_with_options(&fixture.workspace, &engines, &provider, &alias_replay, options)
        .await
        .expect("alias replay");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, first.commit.revision_id);
    assert_eq!(fixture.manifest_bytes(), manifest);

    // UUID-form asset_id with whitespace/uppercase equals canonical lowercase UUID.
    let uuid_upper = format!("  {}  ", fixture.asset_id.to_string().to_uppercase());
    let asset_uuid_request = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "asset-uuid-format",
        "expected_revision": "v2",
        "operations": [{"op": "append", "asset_id": uuid_upper, "in_frame": 0, "out_frame": 5}],
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(&fixture.workspace, &engines, &provider, &asset_uuid_request, options)
        .await
        .expect("asset UUID format commit");
    let manifest = fixture.manifest_bytes();
    let asset_uuid_replay = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "asset-uuid-format",
        "expected_revision": "v2",
        "operations": [{"op": "append", "asset_id": fixture.asset_id.to_string(), "in_frame": 0, "out_frame": 5}],
        "proof": "none",
        "compact": true,
    });
    let replay = submit_edit_with_options(&fixture.workspace, &engines, &provider, &asset_uuid_replay, options)
        .await
        .expect("asset UUID format replay");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, first.commit.revision_id);
    assert_eq!(fixture.manifest_bytes(), manifest);

    // Short asset alias with whitespace/case also normalizes.
    let asset_alias_first = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "asset-alias-space",
        "expected_revision": "v3",
        "operations": [{"op": "append", "asset_id": " A1 ", "in_frame": 0, "out_frame": 5}],
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(&fixture.workspace, &engines, &provider, &asset_alias_first, options)
        .await
        .expect("asset alias whitespace commit");
    let manifest = fixture.manifest_bytes();
    let asset_alias_replay = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "asset-alias-space",
        "expected_revision": "v3",
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 5}],
        "proof": "none",
        "compact": true,
    });
    let replay = submit_edit_with_options(&fixture.workspace, &engines, &provider, &asset_alias_replay, options)
        .await
        .expect("asset alias replay");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, first.commit.revision_id);
    assert_eq!(fixture.manifest_bytes(), manifest);
}

#[tokio::test]
async fn cross_field_overrides_and_trim_silences_asset_normalize() {
    let engines = Engines::from_env();
    let provider = Provider::from_env().expect("default provider");
    let options = EditExecutionOptions { render_preview: false };

    // Top-level source_gain_db/duck_music override mix.source_gain_db/mix.duck_music.
    let fixture = Fixture::new("B01 覆盖字段", false).await;
    fixture.seed_v1(&engines, &provider).await;
    let gain_override = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "gain-duck-override",
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 5, "end_frame": 10}],
        "mix": {"source_gain_db": 5.0, "duck_music": true},
        "source_gain_db": 3.0,
        "duck_music": false,
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(&fixture.workspace, &engines, &provider, &gain_override, options)
        .await
        .expect("gain/duck override commit");
    let v2_id = first.commit.revision_id;
    assert!((first.revision.mix.source_gain_db - 3.0).abs() < 1e-4);
    assert!(!first.revision.mix.duck_music);
    let manifest = fixture.manifest_bytes();
    // Different ignored nested mix values still normalize to the same intent.
    let replay_override = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "gain-duck-override",
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 5, "end_frame": 10}],
        "mix": {"source_gain_db": -12.0, "duck_music": false},
        "source_gain_db": 3.0,
        "duck_music": false,
        "proof": "none",
        "compact": true,
    });
    let replay = submit_edit_with_options(&fixture.workspace, &engines, &provider, &replay_override, options)
        .await
        .expect("overridden mix fields replay");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, v2_id);
    assert_eq!(fixture.manifest_bytes(), manifest);
    // A genuinely different effective top-level gain still conflicts.
    let mut changed_gain = replay_override.clone();
    changed_gain["source_gain_db"] = json!(4.0);
    let error = submit_edit_with_options(&fixture.workspace, &engines, &provider, &changed_gain, options)
        .await
        .expect_err("changed effective gain must conflict");
    assert_eq!(error.code, "request_conflict");
    assert_eq!(fixture.manifest_bytes(), manifest);

    // trim_silences.asset_id is ignored once a current timeline exists; replay
    // with/without it is the same intent (requires real media + preview audio).
    let fixture = Fixture::new("B01 trim asset 规范化", true).await;
    let real_seed = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "real-seed",
        "expected_revision": null,
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 25}],
        "proof": "none",
        "compact": true,
    });
    submit_edit(&fixture.workspace, &engines, &provider, &real_seed)
        .await
        .expect("real preview seed");
    let trim_first = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "trim-asset",
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 5, "end_frame": 10}],
        "trim_silences": {"asset_id": " A1 ", "min_quiet_ms": 450, "pad_ms": 80},
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(&fixture.workspace, &engines, &provider, &trim_first, options)
        .await
        .expect("trim_silences asset commit");
    let manifest = fixture.manifest_bytes();
    let trim_replay = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "trim-asset",
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 5, "end_frame": 10}],
        "trim_silences": {"min_quiet_ms": 450, "pad_ms": 80},
        "proof": "none",
        "compact": true,
    });
    let replay = submit_edit_with_options(&fixture.workspace, &engines, &provider, &trim_replay, options)
        .await
        .expect("trim_silences without asset_id replay");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, first.commit.revision_id);
    assert_eq!(fixture.manifest_bytes(), manifest);
}

#[tokio::test]
async fn committed_replay_while_writer_busy_returns_original_without_rendering() {
    let fixture = Fixture::new("B01 持锁重放", false).await;
    let engines = Engines::from_env();
    let provider = Provider::from_env().expect("default provider");
    fixture.seed_v1(&engines, &provider).await;
    let input = fixed_remove_input(fixture.project_id, json!("v1"), "replay-busy", 10);
    let first = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("commit replay-busy");
    let v2_id = first.commit.revision_id;
    let manifest = fixture.manifest_bytes();

    let guard = fixture.workspace.acquire().expect("hold writer");
    let (replay_a, replay_b) = tokio::join!(
        submit_edit(&fixture.workspace, &engines, &provider, &input),
        submit_edit(&fixture.workspace, &engines, &provider, &input),
    );
    for (label, replay) in [("a", replay_a), ("b", replay_b)] {
        let replay = replay.unwrap_or_else(|error| panic!("busy replay {label} failed: {error:?}"));
        assert!(replay.commit.replayed, "busy replay {label}");
        assert_eq!(replay.commit.revision_id, v2_id, "busy replay {label}");
        assert_eq!(replay.commit.preview_state, PreviewState::Saved);
        assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 2);
    }
    assert_eq!(fixture.manifest_bytes(), manifest);
    assert!(!fixture.workspace.revision_dir(v2_id).join("preview.mp4").exists());

    // Same-ID conflict is also answered without waiting on the writer and writes nothing.
    let changed = fixed_remove_input(fixture.project_id, json!("v1"), "replay-busy", 11);
    let error = submit_edit(&fixture.workspace, &engines, &provider, &changed)
        .await
        .expect_err("busy same-id conflict");
    assert_eq!(error.code, "request_conflict");
    assert_eq!(fixture.manifest_bytes(), manifest);
    drop(guard);
}

#[tokio::test]
async fn error_conversion_preserves_all_stable_codes() {
    for code in [
        "invalid_request",
        "project_mismatch",
        "revision_not_found",
        "parent_conflict",
        "request_conflict",
        "workspace_busy",
        "corrupt_ledger",
        "preview_failed",
        "invalid_edit",
        "edit_dependency_changed",
        "storage",
    ] {
        let error = EditApplicationError::new(code, "message");
        let mapped = ApplicationError::from(&error);
        assert_eq!(mapped.code, code);
        assert_eq!(mapped.message, "message");
    }
    let mapped = ApplicationError::from(&EditApplicationError::new("unknown-code", "x"));
    assert_eq!(mapped.code, "internal");
}

#[tokio::test]
async fn corrupt_ledger_replay_reports_error_and_preserves_original_bytes() {
    let fixture = Fixture::new("B01 损坏账本重放", false).await;
    let engines = Engines::from_env();
    let provider = Provider::from_env().expect("default provider");
    fixture.seed_v1(&engines, &provider).await;
    let input = fixed_remove_input(fixture.project_id, json!("v1"), "corrupt-req", 10);
    submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("seed commit");
    let manifest = fixture.manifest_bytes();
    let index_path = fixture.workspace.dir.join("commits.json");
    let healthy_index = fs::read(&index_path).expect("read healthy index");
    let corrupt = b"{not-json".to_vec();
    fs::write(&index_path, &corrupt).expect("corrupt index");

    let guard = fixture.workspace.acquire().expect("hold writer");
    let error = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect_err("corrupt ledger must fail replay");
    drop(guard);
    assert_eq!(error.code, "corrupt_ledger");
    assert!(error.commit.is_none());
    assert_eq!(fs::read(&index_path).unwrap(), corrupt, "corrupt ledger must be preserved");
    assert_eq!(fixture.manifest_bytes(), manifest);

    // Restoring the original healthy ledger allows the same replay again.
    fs::write(&index_path, healthy_index).expect("restore healthy index");
    let replay = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("replay after restore");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_number, 2);
}

#[tokio::test]
async fn replay_repairs_interrupted_commit_journal_and_index_without_new_revision() {
    let fixture = Fixture::new("B01 落盘后修复", false).await;
    let engines = Engines::from_env();
    let provider = Provider::from_env().expect("default provider");
    fixture.seed_v1(&engines, &provider).await;
    let input = fixed_remove_input(fixture.project_id, json!("v1"), "repair-req", 10);
    let first = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("seed committed request");
    let v2_id = first.commit.revision_id;
    let manifest_after_commit = fixture.manifest_bytes();

    // Simulate a crash after project.json committed the revision but before
    // the commit index/journal were finalized.
    let index_path = fixture.workspace.dir.join("commits.json");
    fs::write(&index_path, br#"{"schema_version":1,"requests":{}}"#).expect("reset index");
    let journal_dir = fixture.workspace.dir.join("commit-journal");
    let journal_path = fs::read_dir(&journal_dir)
        .expect("journal dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| {
            fs::read_to_string(path)
                .map(|text| text.contains("\"repair-req\""))
                .unwrap_or(false)
        })
        .expect("repair-req journal");
    let text = fs::read_to_string(&journal_path).expect("read journal");
    assert!(text.contains("\"committed\""));
    fs::write(&journal_path, text.replace("\"committed\"", "\"pending\""))
        .expect("downgrade journal to pending");

    // Replay ledger repair must not require the workspace writer lock.
    let guard = fixture.workspace.acquire().expect("hold writer during replay repair");
    let replay = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("replay repairs ledger while writer is busy");
    drop(guard);
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, v2_id);
    assert_eq!(fixture.manifest_bytes(), manifest_after_commit);
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 2);
    let repaired_index: Value =
        serde_json::from_slice(&fs::read(&index_path).expect("read repaired index")).unwrap();
    assert!(repaired_index["requests"]["repair-req"].is_object());
    let repaired_journal = fs::read_to_string(&journal_path).expect("read repaired journal");
    assert!(repaired_journal.contains("\"committed\""));
}

#[tokio::test]
async fn legacy_no_request_id_explicit_parent_commits_but_is_not_cross_undo_idempotent() {
    let fixture = Fixture::new("B01 无号兼容", false).await;
    let engines = Engines::from_env();
    let provider = Provider::from_env().expect("default provider");
    fixture.seed_v1(&engines, &provider).await;

    // Old explicit-parent script shape (no request_id/project_id) still commits.
    let input = json!({
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 5, "end_frame": 10}],
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("no-request-id explicit parent edit");
    assert_eq!(first.commit.revision_number, 2);
    assert!(first.commit.request_id.is_none());

    // Without request_id, retry after stale parent has only parent-conflict
    // protection (no cross-undo dedupe guarantee), and writes nothing.
    let before = fixture.manifest_bytes();
    let error = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect_err("stale explicit parent without request_id must fail");
    assert_eq!(error.code, "parent_conflict");
    assert_eq!(fixture.manifest_bytes(), before);
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 2);
}

#[tokio::test]
async fn concurrent_different_ids_same_parent_commit_once_and_writer_busy_writes_nothing() {
    let fixture = Fixture::new("B01 并发同父", false).await;
    let engines = Engines::from_env();
    let provider = Provider::from_env().expect("default provider");
    fixture.seed_v1(&engines, &provider).await;
    let v1_id = fixture.workspace.snapshot().await.current.unwrap();

    let input_a = fixed_remove_input(fixture.project_id, json!("v1"), "concurrent-A", 10);
    let input_b = fixed_remove_input(fixture.project_id, json!("v1"), "concurrent-B", 10);
    let options = EditExecutionOptions { render_preview: false };
    let workspace = fixture.workspace.clone();
    let (result_a, result_b) = tokio::join!(
        submit_edit_with_options(&workspace, &engines, &provider, &input_a, options),
        submit_edit_with_options(&workspace, &engines, &provider, &input_b, options),
    );
    let successes = usize::from(result_a.is_ok()) + usize::from(result_b.is_ok());
    assert_eq!(successes, 1, "only one same-parent request may succeed");
    let loser = if let Err(error) = result_a {
        error
    } else {
        result_b.expect_err("one request must lose")
    };
    assert!(
        matches!(loser.code.as_str(), "parent_conflict" | "workspace_busy"),
        "unexpected loser: {loser:?}"
    );
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 2);
    assert_ne!(snapshot.current, Some(v1_id));
    assert_eq!(snapshot.turns.len(), 0);

    // Holding the workspace writer => workspace_busy, zero ledger/revision writes.
    let before = fixture.manifest_bytes();
    let guard = fixture.workspace.acquire().expect("writer guard");
    let busy_input = fixed_remove_input(fixture.project_id, json!("v2"), "busy-req", 10);
    let error = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &busy_input,
        options,
    )
    .await
    .expect_err("busy writer must fail");
    assert_eq!(error.code, "workspace_busy");
    assert!(error.retryable);
    assert_eq!(fixture.manifest_bytes(), before);
    assert!(lookup_edit_commit(&fixture.workspace, "busy-req")
        .await
        .expect("lookup")
        .is_none());
    drop(guard);
}

#[tokio::test]
async fn replay_skips_transcription_and_preparation_failure_writes_nothing() {
    let fixture = Fixture::new("B01 准备隔离", false).await;
    let engines = Engines::from_env();
    let provider = Provider::from_env().expect("default provider");
    fixture.seed_v1(&engines, &provider).await;

    // Pre-seed a C01 verified transcript cache (schema 3, identity-bound) so
    // the first auto-caption edit hits the trusted cache without invoking a
    // local backend. C01's transcribe path resolves a local backend identity
    // before reading the cache, so point it at a deterministic fixture backend
    // (cache hit means the backend executable is never run).
    let missing_python = fixture._temp.path().join("missing-python");
    let missing_whisper_cli = fixture._temp.path().join("missing-whisper-cli");
    let model_path = fixture._temp.path().join("fixture-whisper-model.bin");
    fs::write(&model_path, b"fixture model bytes").expect("write fixture model");
    let _env = EnvRestore::set(&[
        ("CUTLINE_PYTHON", missing_python.clone().into_os_string()),
        (
            "CUTLINE_WHISPER_CLI",
            missing_whisper_cli.clone().into_os_string(),
        ),
        (
            "CUTLINE_WHISPER_MODEL",
            model_path.clone().into_os_string(),
        ),
        (
            "CUTLINE_WHISPER_MODEL_VERSION",
            OsString::from("b01-fixture-model-v1"),
        ),
    ]);
    let fixture_config = LocalBackendConfig {
        python: None,
        whisper_cpp: Some(missing_whisper_cli.clone()),
        openai_whisper: None,
        whisper_model: Some(model_path.to_string_lossy().into_owned()),
        model_version_override: Some("b01-fixture-model-v1".into()),
        params: BTreeMap::new(),
    };
    let source_path = fixture.workspace.source_path(&fixture.workspace.snapshot().await.assets[0]);
    let binding = SourceBindingInput::for_asset(fixture.asset_id);
    let cancel = CancellationToken::new();
    let identity = TranscriptIdentity::resolve(
        &source_path,
        Rate { num: 25, den: 1 },
        25,
        None,
        &binding,
        &TranscribePolicy::local_only(),
        &fixture_config,
        Some(&provider),
        &cancel,
    )
    .await
    .expect("resolve C01 transcript identity");
    let transcript = Transcript {
        engine: identity.key().engine.clone(),
        language: Some("zh".into()),
        duration_ms: 1000,
        segments: vec![TranscriptSegment {
            id: 1,
            start_ms: 0,
            end_ms: 1000,
            start_frame: 0,
            end_frame: 25,
            text: "测试字幕".into(),
            words: Vec::new(),
        }],
    };
    let cache_path = fixture.workspace.asset_transcript_path(fixture.asset_id);
    write_verified_transcript(&cache_path, identity.key(), &transcript)
        .await
        .expect("write C01 verified transcript cache");
    assert_eq!(
        identity
            .load_verified(&cache_path)
            .await
            .expect("verified cache must load"),
        transcript
    );

    let input = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "auto-caption-req",
        "expected_revision": "v1",
        "operations": [],
        "auto_captions": {"mode": "merge"},
        "proof": "none",
        "compact": true,
    });
    let first = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("auto-caption edit using verified cached transcript");
    assert_eq!(first.commit.revision_number, 2);
    assert_eq!(first.revision.captions.len(), 1);
    assert_eq!(first.revision.captions[0].text, "测试字幕");
    let v2_id = first.commit.revision_id;
    drop(_env);

    // Remove both transcript cache and source media (and restored env no
    // longer points at a fixture backend). A replay must be answered from the
    // ledger without touching preparation/transcription.
    fs::remove_file(&cache_path).expect("remove transcript cache");
    fs::remove_file(fixture.workspace.source_path(
        &fixture.workspace.snapshot().await.assets[0],
    ))
    .expect("remove source");
    let manifest_before = fixture.manifest_bytes();
    let replay = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("replay must not transcribe or read media");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, v2_id);
    assert!(!cache_path.exists(), "replay must not regenerate transcript cache");
    assert_eq!(fixture.manifest_bytes(), manifest_before);
    assert_eq!(replay.project.turns.len(), 0);

    // A genuinely failing preparation (no-change edit / invalid range) rejects
    // before commit with zero manifest/ledger changes.
    let no_change = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "no-change-req",
        "expected_revision": "v2",
        "operations": [{"op": "remove_range", "start_frame": 15, "end_frame": 40}],
        "proof": "none",
        "compact": true,
    });
    let before_failure = fixture.manifest_bytes();
    let error = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &no_change,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect_err("out-of-range edit must fail during planning");
    assert_eq!(error.code, "invalid_edit");
    assert!(error.commit.is_none());
    assert_eq!(fixture.manifest_bytes(), before_failure);
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 2);
    assert!(lookup_edit_commit(&fixture.workspace, "no-change-req")
        .await
        .expect("lookup")
        .is_none());
}

#[tokio::test]
async fn commit_and_preview_are_separate_and_preview_failure_keeps_credential() {
    let fixture = Fixture::new("B01 预览分离", true).await;
    let engines = Engines::from_env();
    let provider = Provider::from_env().expect("default provider");

    // Default path commits v1 and produces a playable preview for that UUID.
    let input = json!({
        "project_id": fixture.project_id.to_string(),
        "request_id": "real-v1",
        "expected_revision": null,
        "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 25}],
        "proof": "none",
        "compact": true,
    });
    let outcome = submit_edit(&fixture.workspace, &engines, &provider, &input)
        .await
        .expect("v1 with playable preview");
    let v1_id = outcome.commit.revision_id;
    assert_eq!(outcome.commit.revision_number, 1);
    assert!(!outcome.commit.replayed);
    assert_eq!(outcome.commit.preview_state, PreviewState::Playable);
    assert!(outcome.commit.preview_error.is_none());
    let preview_path = fixture.workspace.revision_dir(v1_id).join("preview.mp4");
    assert!(preview_path.is_file(), "preview file must exist");
    assert_eq!(
        fixture.workspace.preview_status(v1_id).await.unwrap().state,
        PreviewState::Playable
    );
    assert_eq!(outcome.project.revisions.len(), 1);
    assert_eq!(outcome.project.turns.len(), 0);

    // Replay with default preview flag must not re-render or rewrite project.
    let manifest_before = fixture.manifest_bytes();
    let preview_bytes_before = fs::read(&preview_path).expect("preview bytes");
    let replay = submit_edit(&fixture.workspace, &engines, &provider, &input)
        .await
        .expect("replay playable");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, v1_id);
    assert_eq!(replay.commit.preview_state, PreviewState::Playable);
    assert_eq!(fs::read(&preview_path).unwrap(), preview_bytes_before);
    assert_eq!(fixture.manifest_bytes(), manifest_before);

    // Commit-only mode leaves v2 in `saved` state without creating preview media.
    let v2_input = fixed_remove_input(fixture.project_id, json!("v1"), "commit-only-v2", 10);
    let v2 = submit_edit_with_options(
        &fixture.workspace,
        &engines,
        &provider,
        &v2_input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("commit-only v2");
    let v2_id = v2.commit.revision_id;
    assert_eq!(v2.commit.preview_state, PreviewState::Saved);
    assert!(!fixture.workspace.revision_dir(v2_id).join("preview.mp4").exists());

    // Break the source media: commit must still succeed, preview must fail while
    // returning a queryable durable commit credential and leaving a failed state.
    let source = fixture.workspace.source_path(&fixture.workspace.snapshot().await.assets[0]);
    fs::remove_file(&source).expect("remove source media");
    let v3_input = fixed_remove_input(
        fixture.project_id,
        json!(v2_id.to_string()),
        "preview-fail-v3",
        10,
    );
    let error = submit_edit(&fixture.workspace, &engines, &provider, &v3_input)
        .await
        .expect_err("preview must fail after commit");
    assert_eq!(error.code, "preview_failed");
    assert!(error.retryable);
    let commit = error.commit.clone().expect("failed preview must keep commit credential");
    assert!(commit.committed);
    assert!(!commit.replayed);
    assert_eq!(commit.request_id.as_deref(), Some("preview-fail-v3"));
    assert_eq!(commit.revision_number, 3);
    assert_eq!(commit.preview_state, PreviewState::Failed);
    let v3_id = commit.revision_id;
    assert!(commit.preview_error.is_some());
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.current, Some(v3_id));
    assert_eq!(snapshot.revisions.len(), 3);
    let status = fixture.workspace.preview_status(v3_id).await.unwrap();
    assert_eq!(status.state, PreviewState::Failed);
    assert!(status.error.is_some());
    assert!(!fixture.workspace.revision_dir(v3_id).join("preview.mp4").exists());

    // Credential can be queried by request_id; same-ID replay returns the same
    // failed preview state and does not render (even after media is restored).
    let queried = lookup_edit_commit(&fixture.workspace, "preview-fail-v3")
        .await
        .expect("lookup")
        .expect("credential present");
    assert_eq!(queried.revision_id, v3_id);
    assert_eq!(queried.preview_state, PreviewState::Failed);
    assert!(queried.replayed);
    assert!(queried.committed);
    let fixture = fixture.reopen().await;
    let replay = submit_edit(&fixture.workspace, &engines, &provider, &v3_input)
        .await
        .expect("replay failed-preview request");
    assert!(replay.commit.replayed);
    assert_eq!(replay.commit.revision_id, v3_id);
    assert_eq!(replay.commit.preview_state, PreviewState::Failed);
    assert!(!fixture.workspace.revision_dir(v3_id).join("preview.mp4").exists());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 3);
}

#[tokio::test]
async fn legacy_pi_apply_edit_still_uses_publish_and_compact_current_default() {
    let fixture = Fixture::new("B01 旧入口", true).await;
    let engines = Engines::from_env();
    let provider = Provider::from_env().expect("default provider");
    let turn = Turn::new(
        "旧入口剪辑".into(),
        None,
        Some("mock-model".into()),
    );
    let turn_id = turn.id;
    fixture
        .workspace
        .begin(turn, CancellationToken::new())
        .await
        .expect("begin turn");
    let result = agent::use_tool(
        "apply_edit",
        json!({
            "compact": true,
            "operations": [{"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 25}],
            "proof": "none"
        }),
        &provider,
        &engines,
        &fixture.workspace,
        turn_id,
    )
    .await
    .expect("legacy apply_edit creates v1");
    let (_, content) = result.into_pi();
    assert_eq!(content.len(), 1);
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 1);
    let v1 = snapshot.current.expect("current v1");
    assert_eq!(snapshot.revision(v1).unwrap().frames, 25);
    assert_eq!(
        snapshot.turns.last().unwrap().revision,
        Some(v1),
        "legacy publish links turn revision"
    );
    assert!(fixture.workspace.revision_dir(v1).join("preview.mp4").is_file());

    // Omitting expected_revision with compact=true still resolves current for Pi.
    let result = agent::use_tool(
        "apply_edit",
        json!({
            "compact": true,
            "operations": [{"op": "remove_range", "start_frame": 5, "end_frame": 10}],
            "proof": "none"
        }),
        &provider,
        &engines,
        &fixture.workspace,
        turn_id,
    )
    .await
    .expect("legacy compact current edit creates v2");
    let (_, _) = result.into_pi();
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 2);
    assert_eq!(snapshot.revisions[1].frames, 20);
    assert_eq!(snapshot.turns.last().unwrap().revision, Some(snapshot.revisions[1].id));

    fixture
        .workspace
        .finish(turn_id, Status::Done, None)
        .await;
}
