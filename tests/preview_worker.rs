//! B02: preview worker acceptance matrix over committed revisions.
//!
//! Covers real FFmpeg generation (video+audio), cache hits, explicit
//! failure/retry without new revisions, cancellation, process-exit recovery,
//! stale generation rejection, late v1 completion after v2, current/revision
//! isolation, parent reuse/original stem assumptions, and pure project exports
//! that must never invoke the worker.

use std::{
    fs::{self, OpenOptions},
    future,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use cutline::{
    audio::Mix,
    media::Engines,
    preview_tasks::{
        PreviewReconcileReport, PreviewTaskCoordinator, PreviewTaskOutcome, PreviewTaskState,
        worker::{
            PREVIEW_CANCELLED_CODE, PREVIEW_RENDER_FAILED_CODE, PreviewReport,
            PreviewRunOutcome, PreviewWorker, audition_audio_source_for_revision,
            ensure_preview, generate_preview, inspect_preview, recover_abandoned_previews,
            retry_preview, stage_view,
        },
    },
    project::{
        Asset, Clip, PreviewError, PreviewState, PreviewStatus, Revision, Status, Turn,
    },
    store::{Store, Workspace},
    time::Rate,
};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const HELPER_ENV: &str = "CUTLINE_B02_WORKER_HELPER";
const HELPER_MODE: &str = "hold_generation";
const HELPER_TEST: &str = "b02_preview_worker_child_helper";
const HELPER_DATA: &str = "CUTLINE_B02_DATA";
const HELPER_PROJECT: &str = "CUTLINE_B02_PROJECT";
const HELPER_REVISION: &str = "CUTLINE_B02_REVISION";
const HELPER_READY: &str = "CUTLINE_B02_READY";

fn make_source_video(path: &Path) {
    let output = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=25:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(path)
        .output()
        .expect("spawn ffmpeg to create synthetic source");
    assert!(
        output.status.success(),
        "ffmpeg failed to create source: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn probe_decodable(path: &Path) -> (i64, String) {
    let video = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-count_frames",
            "-show_entries",
            "stream=nb_read_frames",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(path)
        .output()
        .expect("spawn ffprobe video");
    assert!(
        video.status.success(),
        "ffprobe video failed: {}",
        String::from_utf8_lossy(&video.stderr)
    );
    let frames: i64 = String::from_utf8_lossy(&video.stdout)
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("bad frame count: {:?}", String::from_utf8_lossy(&video.stdout)));
    let audio = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(path)
        .output()
        .expect("spawn ffprobe audio");
    assert!(
        audio.status.success(),
        "ffprobe audio failed: {}",
        String::from_utf8_lossy(&audio.stderr)
    );
    let codec = String::from_utf8_lossy(&audio.stdout).trim().to_string();
    assert!(!codec.is_empty(), "preview has no audio stream");
    let decode = Command::new("ffmpeg")
        .args(["-hide_banner", "-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("spawn ffmpeg decode check");
    assert!(
        decode.status.success(),
        "ffmpeg full decode failed: {}",
        String::from_utf8_lossy(&decode.stderr)
    );
    (frames, codec)
}

struct Fixture {
    temp: tempfile::TempDir,
    data_dir: PathBuf,
    store: Store,
    workspace: Arc<Workspace>,
    project_id: Uuid,
    asset_id: Uuid,
    source_bytes: Vec<u8>,
}

/// A child process forked by a parallel test briefly inherits CLOEXEC store
/// lock descriptors until exec closes them; retry the test-only reopen window
/// while a real held lock would persist past this short deadline.
fn open_store_eventually(data_dir: &Path) -> Store {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match Store::open(data_dir) {
            Ok(store) => return store,
            Err(error) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
                let _ = error;
            }
            Err(error) => panic!("reopen store: {error:#}"),
        }
    }
}

impl Fixture {
    async fn new(name: &str) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let source = temp.path().join("source.mp4");
        make_source_video(&source);
        let source_bytes = fs::read(&source).expect("read synthetic source");
        let data_dir = temp.path().join("data");
        let store = Store::open(&data_dir).expect("open store");
        let created = store.create(name.into()).await.expect("create project");
        let project_id = created.id;
        let workspace = store.get(project_id).await.expect("workspace");
        let asset_id = Uuid::new_v4();
        let media_dir = workspace.dir.join("media");
        fs::create_dir_all(&media_dir).expect("media dir");
        fs::copy(&source, media_dir.join(format!("{asset_id}.mp4"))).expect("copy source");
        let asset = Asset {
            id: asset_id,
            name: "clip.mp4".into(),
            extension: "mp4".into(),
            width: 160,
            height: 90,
            frames: 50,
            has_audio: true,
            cuts: vec![],
            samples: vec![],
            external_path: None,
            workspace_rel: None,
        };
        workspace
            .update(|project| {
                project.rate = Some(Rate { num: 25, den: 1 });
                project.assets.push(asset.clone());
                Ok(())
            })
            .await
            .expect("register source asset");
        Self {
            temp,
            data_dir,
            store,
            workspace,
            project_id,
            asset_id,
            source_bytes,
        }
    }

    fn clip(&self, in_frame: i64, out_frame: i64, start_frame: i64) -> Clip {
        Clip {
            id: Uuid::new_v4(),
            asset_id: self.asset_id,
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

    async fn save_revision(
        &self,
        number: usize,
        parent: Option<Uuid>,
        clips: Vec<Clip>,
        mix: Mix,
    ) -> Uuid {
        let turn = Turn::new(format!("保存 v{number}"), None, None);
        self.workspace
            .begin(turn.clone(), CancellationToken::new())
            .await
            .expect("begin turn");
        let frames: i64 = clips.iter().map(|clip| clip.out_frame - clip.in_frame).sum();
        let revision = Revision {
            id: Uuid::new_v4(),
            number,
            parent,
            actor: "preview-worker-test".into(),
            turn_id: turn.id,
            clips,
            rate: Rate { num: 25, den: 1 },
            width: 160,
            height: 90,
            frames,
            focus_frame: 0,
            mix,
            overlays: vec![],
            captions: vec![],
        };
        let id = revision.id;
        self.workspace
            .save_revision_only(revision)
            .await
            .expect("save revision without preview");
        self.workspace.finish(turn.id, Status::Done, None).await;
        id
    }

    fn preview_path(&self, revision_id: Uuid) -> PathBuf {
        self.workspace.revision_dir(revision_id).join("preview.mp4")
    }

    fn poster_path(&self, revision_id: Uuid) -> PathBuf {
        self.workspace.revision_dir(revision_id).join("poster.jpg")
    }

    fn check_source_intact(&self) {
        assert_eq!(
            fs::read(self.workspace.dir.join("media").join(format!("{}.mp4", self.asset_id)))
                .expect("read workspace source"),
            self.source_bytes,
            "worker must never modify source media"
        );
    }

    async fn reopen(self) -> Self {
        let Self {
            temp,
            data_dir,
            store,
            workspace,
            project_id,
            asset_id,
            source_bytes,
        } = self;
        drop(workspace);
        drop(store);
        let store = open_store_eventually(&data_dir);
        let workspace = store.get(project_id).await.expect("workspace after reopen");
        Self {
            temp,
            data_dir,
            store,
            workspace,
            project_id,
            asset_id,
            source_bytes,
        }
    }
}

async fn begin_generating_task(workspace: &Arc<Workspace>, revision_id: Uuid) -> (Uuid, u64) {
    let coordinator = PreviewTaskCoordinator::new(workspace.clone());
    let task = coordinator.submit(revision_id).await.expect("submit");
    assert_eq!(
        coordinator.start(task.handle()).await.expect("start"),
        PreviewTaskOutcome::Applied
    );
    (task.task_id, task.generation)
}

fn swap_marker_path(workspace: &Workspace, revision_id: Uuid) -> PathBuf {
    workspace
        .dir
        .join("revisions")
        .join(format!(".preview-swap-{revision_id}.json"))
}

fn swap_backup_path(workspace: &Workspace, revision_id: Uuid) -> PathBuf {
    workspace
        .dir
        .join("revisions")
        .join(format!(".preview-backup-{revision_id}"))
}

fn write_swap_marker(
    workspace: &Workspace,
    revision_id: Uuid,
    task_id: Uuid,
    generation: u64,
    destination_existed: bool,
) {
    let path = swap_marker_path(workspace, revision_id);
    let marker = json!({
        "revision_id": revision_id.to_string(),
        "task_id": task_id.to_string(),
        "generation": generation,
        "destination_existed": destination_existed,
    });
    fs::write(path, serde_json::to_vec(&marker).expect("serialize marker")).expect("write marker");
}

fn revision_swap_leftovers(workspace: &Workspace, revision_id: Uuid) -> Vec<String> {
    let root = workspace.dir.join("revisions");
    let prefixes = [
        format!(".preview-backup-{revision_id}"),
        format!(".preview-swap-{revision_id}"),
        format!(".preview-install-{revision_id}-"),
        format!(".preview-marker-{revision_id}-"),
    ];
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| prefixes.iter().any(|prefix| name.starts_with(prefix)))
        .collect();
    names.sort();
    names
}

fn seed_old_preview(fixture: &Fixture, revision_id: Uuid) {
    let dir = fixture.workspace.revision_dir(revision_id);
    fs::create_dir_all(&dir).expect("old revision dir");
    fs::write(dir.join("preview.mp4"), b"old-playable-movie").expect("old movie");
    fs::write(dir.join("poster.jpg"), b"old-playable-poster").expect("old poster");
    fs::write(dir.join("transcript.json"), b"old-transcript").expect("old transcript");
}

async fn generate_controlled_playable(
    fixture: &Fixture,
    revision_id: Uuid,
    movie: &'static [u8],
    poster: &'static [u8],
) -> PreviewReport {
    let workspace = fixture.workspace.clone();
    PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(revision_id, CancellationToken::new(), move |_| {
            let workspace = workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", movie), ("poster.jpg", poster)],
                ))
            }
        })
        .await
        .expect("controlled playable preview")
}

fn stage_files(workspace: &Workspace, files: &[(&str, &[u8])]) -> tempfile::TempDir {
    let revisions_dir = workspace.dir.join("revisions");
    fs::create_dir_all(&revisions_dir).expect("revisions dir");
    let staged = tempfile::Builder::new()
        .prefix(".b02-stage-")
        .tempdir_in(&revisions_dir)
        .expect("staged preview dir");
    for (name, bytes) in files {
        fs::write(staged.path().join(name), bytes).expect("write staged file");
    }
    staged
}

fn manifest(data_dir: &Path, project_id: Uuid) -> Value {
    let path = data_dir
        .join("projects")
        .join(project_id.to_string())
        .join("project.json");
    serde_json::from_slice(&fs::read(&path).expect("read project.json")).expect("parse project.json")
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if path.is_file() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {}", path.display());
}

fn state_name(state: PreviewState) -> &'static str {
    match state {
        PreviewState::Saved => "saved",
        PreviewState::Pending => "pending",
        PreviewState::Generating => "generating",
        PreviewState::Playable => "playable",
        PreviewState::Failed => "failed",
    }
}

#[allow(dead_code)]
fn assert_report_schema(report: &PreviewReport) {
    let value = serde_json::to_value(report).expect("serialize report");
    assert!(value.get("revision_id").is_some());
    assert!(value.get("state").and_then(Value::as_str).is_some());
    assert!(value.get("outcome").and_then(Value::as_str).is_some());
    assert!(state_name(report.state).len() > 0);
}

// ---------------------------------------------------------------------------
// Real FFmpeg generation + cache hit
// ---------------------------------------------------------------------------

#[tokio::test]
async fn real_ffmpeg_generates_decodable_av_preview_for_saved_revision_and_cache_hits() {
    let fixture = Fixture::new("worker-real-ffmpeg").await;
    let v1 = fixture
        .save_revision(
            1,
            None,
            vec![fixture.clip(0, 50, 0)],
            Mix::default(),
        )
        .await;
    let rev_dir = fixture.workspace.revision_dir(v1);
    fs::create_dir_all(&rev_dir).expect("revision dir");
    fs::write(rev_dir.join("transcript.json"), b"keep-transcript").expect("transcript");
    fs::write(rev_dir.join("unrelated.bin"), b"keep-unrelated").expect("unrelated");

    assert_eq!(
        fixture.workspace.preview_status(v1).await.expect("status before"),
        PreviewStatus::saved()
    );
    assert!(!fixture.preview_path(v1).exists());
    let before = manifest(&fixture.data_dir, fixture.project_id);
    assert_eq!(before["revisions"].as_array().map(Vec::len), Some(1));
    assert_eq!(before["turns"].as_array().map(Vec::len), Some(1));
    assert_eq!(before["current"], json!(v1.to_string()));

    let engines = Engines::from_env();
    let report = generate_preview(&engines, fixture.workspace.clone(), v1)
        .await
        .expect("generate v1 preview with real FFmpeg");
    assert_eq!(report.revision_id, v1);
    assert_eq!(report.revision_number, 1);
    assert_eq!(report.state, PreviewState::Playable);
    assert_eq!(report.outcome, PreviewRunOutcome::Generated);
    assert!(report.error.is_none());
    assert_eq!(report.generation, Some(1));
    assert!(report.task_id.is_some());
    assert!(report.preview_elapsed_ms.is_some());
    assert!(report.commit_elapsed_ms.is_some());
    assert_eq!(report.video_path.as_deref(), Some(fixture.preview_path(v1).as_path()));
    let meta = fs::metadata(fixture.preview_path(v1)).expect("preview metadata");
    assert!(meta.len() > 0);
    assert_eq!(report.size_bytes, Some(meta.len()));
    assert!(report.is_playable());
    assert!(fixture.poster_path(v1).is_file());
    assert_eq!(fs::read(rev_dir.join("transcript.json")).expect("transcript"), b"keep-transcript");
    assert_eq!(fs::read(rev_dir.join("unrelated.bin")).expect("unrelated"), b"keep-unrelated");

    let (frames, audio_codec) = probe_decodable(&fixture.preview_path(v1));
    assert_eq!(frames, 50, "preview must contain exact revision frames");
    assert_eq!(audio_codec, "aac", "preview must contain decodable original audio");
    assert_eq!(
        audition_audio_source_for_revision(&fixture.workspace, v1).await.expect("audition source"),
        Some(fixture.preview_path(v1)),
        "default mix audition reuses the playable preview audio"
    );
    fixture.check_source_intact();

    let after = manifest(&fixture.data_dir, fixture.project_id);
    assert_eq!(after["revisions"].as_array().map(Vec::len), Some(1), "worker must not create a version");
    assert_eq!(after["turns"].as_array().map(Vec::len), Some(1), "worker must not create a turn");
    assert_eq!(after["current"], json!(v1.to_string()));
    let key = v1.to_string();
    assert_eq!(after["preview_tasks"][key.as_str()]["state"], "playable");
    assert_eq!(after["preview_tasks"][key.as_str()]["generation"], 1);
    assert_eq!(after["previews"][key.as_str()]["state"], "playable");
    assert!(after["timings"][key.as_str()]["commit_elapsed_ms"].is_number());
    assert!(after["timings"][key.as_str()]["preview_elapsed_ms"].is_number());

    // Second call is a cache hit: no new generation, no FFmpeg work, same bytes/timing.
    let bytes_before = fs::read(fixture.preview_path(v1)).expect("preview bytes");
    let modified_before = meta.modified().ok();
    let cached = ensure_preview(&engines, fixture.workspace.clone(), v1)
        .await
        .expect("cached ensure/generate");
    assert_eq!(cached.revision_id, v1);
    assert_eq!(cached.state, PreviewState::Playable);
    assert_eq!(cached.outcome, PreviewRunOutcome::Cached);
    assert_eq!(cached.task_id, report.task_id);
    assert_eq!(cached.generation, Some(1));
    assert_eq!(cached.preview_elapsed_ms, report.preview_elapsed_ms);
    assert_eq!(cached.size_bytes, report.size_bytes);
    assert_eq!(fs::read(fixture.preview_path(v1)).expect("preview bytes"), bytes_before);
    assert_eq!(fs::metadata(fixture.preview_path(v1)).expect("meta").modified().ok(), modified_before);
    let cached_manifest = manifest(&fixture.data_dir, fixture.project_id);
    assert_eq!(cached_manifest["revisions"].as_array().map(Vec::len), Some(1));
    assert_eq!(cached_manifest["preview_tasks"][key.as_str()]["generation"], 1);
    assert_eq!(cached_manifest["turns"].as_array().map(Vec::len), Some(1));
}

// ---------------------------------------------------------------------------
// Pure project export must not invoke the worker
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pure_project_export_does_not_create_preview_tasks_or_files() {
    let fixture = Fixture::new("worker-pure-export").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let project = fixture.workspace.snapshot().await;
    let revision = project.revision(v1).expect("revision");
    let fcpxml = cutline::render::export_fcpxml(&fixture.workspace, &project, revision);
    assert!(fcpxml.contains("<fcpxml"), "unexpected fcpxml: {}", &fcpxml[..fcpxml.len().min(200)]);
    let srt = cutline::render::export_srt(revision);
    assert!(srt.is_empty(), "empty project has no captions");

    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 1);
    assert_eq!(snapshot.turns.len(), 1);
    assert_eq!(snapshot.current, Some(v1));
    assert!(snapshot.preview_tasks.is_empty(), "pure export must not queue preview tasks");
    assert_eq!(snapshot.previews.get(&v1), Some(&PreviewStatus::saved()));
    assert!(!fixture.workspace.revision_dir(v1).exists());
    assert!(!fixture.workspace.dir.join(".preview-leases").exists());
    let inspected = inspect_preview(&fixture.workspace, v1).await.expect("inspect");
    assert_eq!(inspected.state, PreviewState::Saved);
    assert_eq!(inspected.outcome, PreviewRunOutcome::Observed);
    assert!(inspected.task_id.is_none());
    assert!(inspected.video_path.is_none());
    fixture.check_source_intact();
}

// ---------------------------------------------------------------------------
// Controlled generator: v1 finishes after v2; old results only update v1
// ---------------------------------------------------------------------------

#[tokio::test]
async fn controlled_v1_completes_after_v2_and_only_updates_v1_while_current_changes() {
    let fixture = Fixture::new("worker-late-v1").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 25, 0)], Mix::default())
        .await;

    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let gate_workspace = fixture.workspace.clone();
    let worker_v1 = PreviewWorker::new(fixture.workspace.clone());
    let v1_future = tokio::spawn(async move {
        worker_v1
            .generate_with_generator(v1, CancellationToken::new(), move |handle| {
                assert_eq!(handle.revision_id, v1);
                let workspace = gate_workspace.clone();
                async move {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    Ok(stage_files(
                        &workspace,
                        &[
                            ("preview.mp4", b"v1-late-movie"),
                            ("poster.jpg", b"v1-late-poster"),
                        ],
                    ))
                }
            })
            .await
    });
    started_rx.await.expect("v1 generator started");
    let coordinator = PreviewTaskCoordinator::new(fixture.workspace.clone());
    let v1_task = coordinator.task(v1).await.expect("v1 task");
    assert_eq!(v1_task.state, PreviewTaskState::Generating);
    assert_eq!(v1_task.generation, 1);

    // Current cursor moves while v1 is still generating; v2 completes first.
    let v2 = fixture
        .save_revision(
            2,
            Some(v1),
            vec![fixture.clip(0, 50, 0)],
            Mix::default(),
        )
        .await;
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2));
    let v2_workspace = fixture.workspace.clone();
    let v2_report = PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v2, CancellationToken::new(), move |handle| {
            assert_eq!(handle.revision_id, v2);
            let workspace = v2_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[
                        ("preview.mp4", b"v2-good-movie"),
                        ("poster.jpg", b"v2-good-poster"),
                    ],
                ))
            }
        })
        .await
        .expect("v2 generation");
    assert_eq!(v2_report.revision_id, v2);
    assert_eq!(v2_report.state, PreviewState::Playable);
    assert_eq!(v2_report.outcome, PreviewRunOutcome::Generated);
    assert_eq!(coordinator.task(v1).await.expect("v1 still active").state, PreviewTaskState::Generating);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2));

    release_tx.send(()).expect("release v1");
    let v1_report = v1_future.await.expect("v1 join").expect("v1 generation");
    assert_eq!(v1_report.revision_id, v1);
    assert_eq!(v1_report.state, PreviewState::Playable);
    assert_eq!(v1_report.outcome, PreviewRunOutcome::Generated);
    assert_eq!(v1_report.generation, Some(1));
    assert_eq!(fs::read(fixture.preview_path(v1)).expect("v1 movie"), b"v1-late-movie");
    assert_eq!(fs::read(fixture.preview_path(v2)).expect("v2 movie"), b"v2-good-movie");
    assert_eq!(fs::read(fixture.poster_path(v2)).expect("v2 poster"), b"v2-good-poster");
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 2);
    assert_eq!(snapshot.current, Some(v2), "late v1 must not move current");
    assert_eq!(fixture.workspace.preview_status(v1).await.unwrap(), PreviewStatus::playable());
    assert_eq!(fixture.workspace.preview_status(v2).await.unwrap(), PreviewStatus::playable());

    // Old/stale results after completion cannot overwrite either revision.
    let stale = stage_files(
        &fixture.workspace,
        &[("preview.mp4", b"stale-overwrite"), ("poster.jpg", b"stale-poster")],
    );
    assert_eq!(
        coordinator.complete(v1_task.handle(), stale).await.expect("stale complete"),
        PreviewTaskOutcome::Stale
    );
    assert_eq!(
        coordinator.fail(v1_task.handle(), PreviewError::new("late_failure", "晚到失败")).await.expect("stale fail"),
        PreviewTaskOutcome::Stale
    );
    assert_eq!(fs::read(fixture.preview_path(v1)).expect("v1 unchanged"), b"v1-late-movie");
    assert_eq!(fs::read(fixture.preview_path(v2)).expect("v2 unchanged"), b"v2-good-movie");
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2));
    fixture.check_source_intact();
}

// ---------------------------------------------------------------------------
// Active owner cannot be duplicated/stolen; live lease blocks recovery
// ---------------------------------------------------------------------------

#[tokio::test]
async fn live_owner_blocks_duplicate_worker_stale_handle_and_recovery() {
    let fixture = Fixture::new("worker-live-owner").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let gate_workspace = fixture.workspace.clone();
    let worker_a = PreviewWorker::new(fixture.workspace.clone());
    let future = tokio::spawn(async move {
        worker_a
            .generate_with_generator(v1, CancellationToken::new(), move |_| {
                let workspace = gate_workspace.clone();
                async move {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    Ok(stage_files(
                        &workspace,
                        &[("preview.mp4", b"owner-movie"), ("poster.jpg", b"owner-poster")],
                    ))
                }
            })
            .await
    });
    started_rx.await.expect("owner started");
    let coordinator = PreviewTaskCoordinator::new(fixture.workspace.clone());
    let active = coordinator.task(v1).await.expect("active task");
    assert_eq!(active.state, PreviewTaskState::Generating);

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_generate = calls.clone();
    let worker_b = PreviewWorker::new(fixture.workspace.clone());
    let duplicate = worker_b
        .generate_with_generator(v1, CancellationToken::new(), move |_| {
            let calls = calls_generate.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(PreviewError::new("must_not_run", "duplicate generator must not run"))
            }
        })
        .await
        .expect("blocked duplicate returns status");
    assert_eq!(duplicate.revision_id, v1);
    assert_eq!(duplicate.outcome, PreviewRunOutcome::Active);
    assert_eq!(duplicate.state, PreviewState::Generating);
    assert_eq!(duplicate.task_id, Some(active.task_id));
    assert_eq!(duplicate.generation, Some(active.generation));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let calls_retry = calls.clone();
    let retried_while_live = worker_b
        .retry_with_generator(v1, CancellationToken::new(), move |_| {
            let calls = calls_retry.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(PreviewError::new("must_not_run", "retry must not run"))
            }
        })
        .await
        .expect("blocked retry returns status");
    assert_eq!(retried_while_live.outcome, PreviewRunOutcome::Active);
    assert_eq!(retried_while_live.revision_id, v1);
    assert_eq!(retried_while_live.task_id, Some(active.task_id));
    assert_eq!(retried_while_live.generation, Some(active.generation));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Recovery must not steal an active task while its owner lease is live.
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover while owner live");
    assert!(recovered.is_empty(), "live owner task must not be reclaimed");
    assert_eq!(coordinator.task(v1).await.expect("still active").task_id, active.task_id);
    assert_eq!(fixture.workspace.preview_status(v1).await.unwrap(), PreviewStatus::generating());

    // Starting the already-generating generation again is stale/no-op.
    assert_eq!(
        coordinator.start(active.handle()).await.expect("duplicate start"),
        PreviewTaskOutcome::Stale
    );
    assert!(!fixture.preview_path(v1).exists());

    release_tx.send(()).expect("release owner");
    let report = future.await.expect("owner join").expect("owner outcome");
    assert_eq!(report.state, PreviewState::Playable);
    assert_eq!(report.outcome, PreviewRunOutcome::Generated);
    assert_eq!(report.generation, Some(1));
    assert_eq!(fs::read(fixture.preview_path(v1)).expect("owner movie"), b"owner-movie");

    // Old handle from the active generation cannot overwrite the completed task.
    let stale = stage_files(
        &fixture.workspace,
        &[("preview.mp4", b"stale-overwrite"), ("poster.jpg", b"stale-poster")],
    );
    assert_eq!(
        coordinator.complete(active.handle(), stale).await.expect("late complete"),
        PreviewTaskOutcome::Stale
    );
    assert_eq!(
        coordinator.fail(active.handle(), PreviewError::new("late_failure", "晚到失败")).await.expect("late fail"),
        PreviewTaskOutcome::Stale
    );
    assert_eq!(fs::read(fixture.preview_path(v1)).expect("movie preserved"), b"owner-movie");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
}

// ---------------------------------------------------------------------------
// Concurrent workers queue only one generation for the same revision
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrent_workers_enqueue_only_one_generation_for_same_revision() {
    let fixture = Fixture::new("worker-concurrent").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_a = calls.clone();
    let calls_b = calls.clone();
    let ws_a = fixture.workspace.clone();
    let ws_b = fixture.workspace.clone();
    let stage_a_ws = fixture.workspace.clone();
    let stage_b_ws = fixture.workspace.clone();
    let run_a = async move {
        PreviewWorker::new(ws_a)
            .generate_with_generator(v1, CancellationToken::new(), move |_| {
                let calls = calls_a.clone();
                let workspace = stage_a_ws.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok(stage_files(
                        &workspace,
                        &[("preview.mp4", b"race-movie-a"), ("poster.jpg", b"race-poster-a")],
                    ))
                }
            })
            .await
    };
    let run_b = async move {
        PreviewWorker::new(ws_b)
            .generate_with_generator(v1, CancellationToken::new(), move |_| {
                let calls = calls_b.clone();
                let workspace = stage_b_ws.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok(stage_files(
                        &workspace,
                        &[("preview.mp4", b"race-movie-b"), ("poster.jpg", b"race-poster-b")],
                    ))
                }
            })
            .await
    };
    let (report_a, report_b) = tokio::join!(run_a, run_b);
    let report_a = report_a.expect("worker a report");
    let report_b = report_b.expect("worker b report");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "only one generator may run");
    let outcomes = [report_a.outcome, report_b.outcome];
    assert_eq!(
        outcomes.iter().filter(|outcome| **outcome == PreviewRunOutcome::Generated).count(),
        1,
        "exactly one worker generates: {outcomes:?}"
    );
    assert_eq!(
        outcomes.iter().filter(|outcome| **outcome == PreviewRunOutcome::Active).count(),
        1,
        "the other worker observes the active task: {outcomes:?}"
    );
    for report in [&report_a, &report_b] {
        match report.outcome {
            PreviewRunOutcome::Generated => assert_eq!(report.state, PreviewState::Playable),
            PreviewRunOutcome::Active => assert!(
                matches!(report.state, PreviewState::Pending | PreviewState::Generating),
                "Active report must carry an active state, got {:?}",
                report.state
            ),
            other => panic!("unexpected concurrent outcome: {other:?}"),
        }
        assert_eq!(report.revision_id, v1);
    }
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 1);
    assert_eq!(snapshot.current, Some(v1));
    let task = snapshot.preview_tasks.get(&v1).expect("one task");
    assert_eq!(task.generation, 1);
    assert_eq!(task.state, PreviewTaskState::Playable);
    assert_eq!(snapshot.turns.len(), 1);
    let movie = fs::read(fixture.preview_path(v1)).expect("race movie");
    assert!(movie == b"race-movie-a" || movie == b"race-movie-b", "unexpected movie bytes");
    assert_eq!(fixture.workspace.preview_status(v1).await.unwrap(), PreviewStatus::playable());
}

// ---------------------------------------------------------------------------
// Failure, missing output, retry, and old playable revision protection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn failure_missing_output_and_retry_keep_revision_count_and_old_playable() {
    let fixture = Fixture::new("worker-failure-retry").await;
    let engines = Engines::from_env();
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let v1_report = generate_preview(&engines, fixture.workspace.clone(), v1)
        .await
        .expect("v1 real preview");
    assert_eq!(v1_report.state, PreviewState::Playable);
    let v1_bytes = fs::read(fixture.preview_path(v1)).expect("v1 bytes");
    let (frames, _) = probe_decodable(&fixture.preview_path(v1));
    assert_eq!(frames, 50);

    let v2 = fixture
        .save_revision(2, Some(v1), vec![fixture.clip(0, 45, 0)], Mix::default())
        .await;
    let worker = PreviewWorker::new(fixture.workspace.clone());

    // Injected generator failure.
    let failed = worker
        .generate_with_generator(v2, CancellationToken::new(), |_| async {
            Err(PreviewError::new(
                PREVIEW_RENDER_FAILED_CODE,
                "模拟编码失败",
            ))
        })
        .await
        .expect("failure is a structured report");
    assert_eq!(failed.revision_id, v2);
    assert_eq!(failed.revision_number, 2);
    assert_eq!(failed.state, PreviewState::Failed);
    assert_eq!(failed.outcome, PreviewRunOutcome::Failed);
    assert_eq!(failed.error.as_ref().map(|e| e.code.as_str()), Some("render_failed"));
    assert_eq!(failed.generation, Some(1));
    assert!(failed.video_path.is_none());
    assert!(failed.preview_elapsed_ms.is_some());
    let first_task = worker.inspect(v2).await.expect("inspect failed");
    assert_eq!(first_task.task_id, failed.task_id);
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 2);
    assert!(!fixture.workspace.revision_dir(v2).exists());
    assert_eq!(fixture.workspace.preview_status(v1).await.unwrap(), PreviewStatus::playable());
    assert_eq!(fs::read(fixture.preview_path(v1)).expect("v1 bytes"), v1_bytes);

    // Explicit generate on an already-failed task reports Failed without auto-retry.
    let no_auto_retry = generate_preview(&engines, fixture.workspace.clone(), v2)
        .await
        .expect("failed report without auto-retry");
    assert_eq!(no_auto_retry.revision_id, v2);
    assert_eq!(no_auto_retry.state, PreviewState::Failed);
    assert_eq!(no_auto_retry.outcome, PreviewRunOutcome::Failed);
    assert_eq!(no_auto_retry.generation, Some(1));
    let still_task = worker.inspect(v2).await.expect("inspect after generate");
    assert_eq!(still_task.generation, Some(1));
    assert_eq!(still_task.state, PreviewState::Failed);

    // Retry whose staged result is missing preview.mp4 marks failed, preserves version/v1.
    let retry_missing = worker
        .retry_with_generator(v2, CancellationToken::new(), |_| async {
            Ok(stage_files(&fixture.workspace, &[("poster.jpg", b"only-poster")]))
        })
        .await
        .expect("missing output retry report");
    assert_eq!(retry_missing.state, PreviewState::Failed);
    assert_eq!(retry_missing.outcome, PreviewRunOutcome::Failed);
    assert_eq!(
        retry_missing.error.as_ref().map(|e| e.code.as_str()),
        Some("preview_output_missing")
    );
    assert_eq!(retry_missing.generation, Some(2));
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 2);
    assert!(!fixture.workspace.revision_dir(v2).exists());
    assert_eq!(fs::read(fixture.preview_path(v1)).expect("v1 bytes"), v1_bytes);

    // Good retry reuses the same revision UUID; only preview files are added.
    let good_workspace = fixture.workspace.clone();
    let recovered = worker
        .retry_with_generator(v2, CancellationToken::new(), move |_| {
            let workspace = good_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[
                        ("preview.mp4", b"v2-recovered-movie"),
                        ("poster.jpg", b"v2-recovered-poster"),
                    ],
                ))
            }
        })
        .await
        .expect("successful retry");
    assert_eq!(recovered.revision_id, v2);
    assert_eq!(recovered.revision_number, 2);
    assert_eq!(recovered.state, PreviewState::Playable);
    assert_eq!(recovered.outcome, PreviewRunOutcome::Retried);
    assert!(recovered.error.is_none());
    assert_eq!(recovered.generation, Some(3));
    assert!(recovered.preview_elapsed_ms.is_some());
    assert_eq!(fs::read(fixture.preview_path(v2)).expect("v2 movie"), b"v2-recovered-movie");
    assert_eq!(fs::read(fixture.poster_path(v2)).expect("v2 poster"), b"v2-recovered-poster");
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 2, "retry must not add a version");
    assert_eq!(snapshot.current, Some(v2));
    assert_eq!(snapshot.revisions[1].id, v2, "revision UUID stays unchanged");
    assert_eq!(fixture.workspace.preview_status(v1).await.unwrap(), PreviewStatus::playable());
    assert_eq!(fs::read(fixture.preview_path(v1)).expect("v1 bytes preserved"), v1_bytes);
    fixture.check_source_intact();
}

#[tokio::test]
async fn installation_failure_rolls_back_and_preserves_existing_preview_bytes() {
    let fixture = Fixture::new("worker-install-failure").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let dir = fixture.workspace.revision_dir(v1);
    fs::create_dir_all(&dir).expect("revision dir");
    fs::write(dir.join("preview.mp4"), b"old-preview-bytes").expect("old preview");
    fs::write(dir.join("poster.jpg"), b"old-poster-bytes").expect("old poster");
    fs::write(dir.join("transcript.json"), b"old-transcript-bytes").expect("old transcript");
    fs::create_dir_all(dir.join("blocked.bin")).expect("blocked dir");
    fs::write(dir.join("blocked.bin").join("keep"), b"blocked-keep").expect("blocked keep");

    // Create a prior Failed task while the old files are still on disk.
    let coordinator = PreviewTaskCoordinator::new(fixture.workspace.clone());
    let task = coordinator.submit(v1).await.expect("submit");
    assert_eq!(coordinator.start(task.handle()).await.unwrap(), PreviewTaskOutcome::Applied);
    assert_eq!(
        coordinator
            .fail(task.handle(), PreviewError::new("prior_failure", "先前的失败"))
            .await
            .unwrap(),
        PreviewTaskOutcome::Applied
    );
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("old preview"), b"old-preview-bytes");

    let conflict_workspace = fixture.workspace.clone();
    let report = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = conflict_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[
                        ("preview.mp4", b"new-preview"),
                        ("poster.jpg", b"new-poster"),
                        ("blocked.bin", b"new-blocked-file"),
                    ],
                ))
            }
        })
        .await
        .expect("install failure report");
    assert_eq!(report.state, PreviewState::Failed);
    assert_eq!(report.outcome, PreviewRunOutcome::Failed);
    assert_eq!(
        report.error.as_ref().map(|error| error.code.as_str()),
        Some("preview_install_failed")
    );
    assert_eq!(report.generation, Some(2));
    assert!(report.video_path.is_none());
    assert_eq!(report.size_bytes, None);
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("old preview"), b"old-preview-bytes");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("old poster"), b"old-poster-bytes");
    assert_eq!(fs::read(dir.join("transcript.json")).expect("old transcript"), b"old-transcript-bytes");
    assert_eq!(fs::read(dir.join("blocked.bin").join("keep")).expect("blocked keep"), b"blocked-keep");
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 1);
    assert_eq!(snapshot.current, Some(v1));
    assert_eq!(fixture.workspace.preview_status(v1).await.unwrap().state, PreviewState::Failed);

    // Resolving the conflict allows retry to install while preserving unrelated files.
    fs::remove_dir_all(dir.join("blocked.bin")).expect("resolve conflict");
    let retry_workspace = fixture.workspace.clone();
    let recovered = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = retry_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", b"new-preview-ok"), ("poster.jpg", b"new-poster-ok")],
                ))
            }
        })
        .await
        .expect("retry after install failure");
    assert_eq!(recovered.state, PreviewState::Playable);
    assert_eq!(recovered.outcome, PreviewRunOutcome::Retried);
    assert_eq!(recovered.generation, Some(3));
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("new preview"), b"new-preview-ok");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("new poster"), b"new-poster-ok");
    assert_eq!(fs::read(dir.join("transcript.json")).expect("transcript kept"), b"old-transcript-bytes");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
}

// ---------------------------------------------------------------------------
// Cancellation and pre-cancelled requests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cancellation_marks_failed_without_new_revision_and_allows_retry() {
    let fixture = Fixture::new("worker-cancel").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let (started_tx, started_rx) = oneshot::channel();
    let wait_workspace = fixture.workspace.clone();
    let worker = PreviewWorker::new(fixture.workspace.clone());
    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let future = tokio::spawn(async move {
        worker
            .generate_with_generator(v1, cancel_clone, move |_| async move {
                let _ = started_tx.send(());
                let _workspace = wait_workspace;
                future::pending::<Result<tempfile::TempDir, PreviewError>>().await
            })
            .await
    });
    started_rx.await.expect("generator started");
    cancel.cancel();
    let cancelled = future.await.expect("cancel join").expect("cancel report");
    assert_eq!(cancelled.revision_id, v1);
    assert_eq!(cancelled.state, PreviewState::Failed);
    assert_eq!(cancelled.outcome, PreviewRunOutcome::Cancelled);
    assert_eq!(
        cancelled.error.as_ref().map(|e| e.code.as_str()),
        Some(PREVIEW_CANCELLED_CODE)
    );
    assert_eq!(cancelled.generation, Some(1));
    assert!(!fixture.preview_path(v1).exists());
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 1);
    assert_eq!(snapshot.current, Some(v1));
    assert_eq!(snapshot.turns.len(), 1);

    let recovery_workspace = fixture.workspace.clone();
    let retried = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = recovery_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", b"after-cancel-movie"), ("poster.jpg", b"poster")],
                ))
            }
        })
        .await
        .expect("retry after cancel");
    assert_eq!(retried.state, PreviewState::Playable, "unexpected retry report: {retried:?}");
    assert_eq!(retried.outcome, PreviewRunOutcome::Retried, "unexpected retry report: {retried:?}");
    assert_eq!(retried.generation, Some(2));
    assert_eq!(fs::read(fixture.preview_path(v1)).expect("movie"), b"after-cancel-movie");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);

    // Pre-cancelled request creates no task or files at all.
    let v2 = fixture
        .save_revision(2, Some(v1), vec![fixture.clip(0, 25, 0)], Mix::default())
        .await;
    let cancelled_before = CancellationToken::new();
    cancelled_before.cancel();
    let error = PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v2, cancelled_before, |_| async {
            panic!("pre-cancelled generator must not run")
        })
        .await
        .expect_err("pre-cancelled request rejected");
    assert!(format!("{error:#}").contains("已取消"), "{error:#}");
    let snapshot = fixture.workspace.snapshot().await;
    assert!(!snapshot.preview_tasks.contains_key(&v2));
    assert_eq!(snapshot.previews.get(&v2), Some(&PreviewStatus::saved()));
    assert!(!fixture.workspace.revision_dir(v2).exists());
    assert_eq!(snapshot.revisions.len(), 2);
}

// ---------------------------------------------------------------------------
// Completed file missing recovery + five-state inspection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_completed_preview_file_is_recoverable_and_reports_five_states() {
    let fixture = Fixture::new("worker-missing-file").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let worker = PreviewWorker::new(fixture.workspace.clone());

    let saved = worker.inspect(v1).await.expect("saved inspect");
    assert_eq!(saved.revision_id, v1);
    assert_eq!(saved.revision_number, 1);
    assert_eq!(saved.state, PreviewState::Saved);
    assert_eq!(saved.outcome, PreviewRunOutcome::Observed);
    assert!(saved.task_id.is_none());
    assert!(saved.generation.is_none());
    assert!(saved.video_path.is_none());
    assert!(saved.preview_elapsed_ms.is_none());
    assert!(saved.commit_elapsed_ms.is_some());

    let coordinator = PreviewTaskCoordinator::new(fixture.workspace.clone());
    let task = coordinator.submit(v1).await.expect("submit v1");
    let pending = worker.inspect(v1).await.expect("pending inspect");
    assert_eq!(pending.state, PreviewState::Pending);
    assert_eq!(pending.task_id, Some(task.task_id));
    assert_eq!(pending.generation, Some(1));
    assert_eq!(coordinator.start(task.handle()).await.unwrap(), PreviewTaskOutcome::Applied);
    let generating = worker.inspect(v1).await.expect("generating inspect");
    assert_eq!(generating.state, PreviewState::Generating);
    assert_eq!(generating.task_id, Some(task.task_id));
    let first = stage_files(
        &fixture.workspace,
        &[("preview.mp4", b"first-movie"), ("poster.jpg", b"first-poster")],
    );
    assert_eq!(coordinator.complete(task.handle(), first).await.unwrap(), PreviewTaskOutcome::Applied);
    let playable = inspect_preview(&fixture.workspace, v1).await.expect("playable inspect");
    assert_eq!(playable.state, PreviewState::Playable);
    assert_eq!(playable.video_path.as_deref(), Some(fixture.preview_path(v1).as_path()));
    assert_eq!(playable.size_bytes, Some(b"first-movie".len() as u64));
    assert!(playable.preview_elapsed_ms.is_some());
    assert_eq!(playable.generation, Some(1));

    // Remove completed preview file: status derives preview_missing/failed.
    fs::remove_file(fixture.preview_path(v1)).expect("remove preview");
    let missing = worker.inspect(v1).await.expect("missing inspect");
    assert_eq!(missing.state, PreviewState::Failed);
    assert_eq!(missing.error.as_ref().map(|e| e.code.as_str()), Some("preview_missing"));
    assert!(missing.video_path.is_none());
    assert!(missing.size_bytes.is_none());
    assert_eq!(missing.generation, Some(1));
    assert_eq!(missing.outcome, PreviewRunOutcome::Observed);
    assert_eq!(coordinator.task(v1).await.expect("stored task").state, PreviewTaskState::Playable);

    // Worker generate recovers missing playable file via retry, same revision id.
    let repair_workspace = fixture.workspace.clone();
    let repaired = worker
        .generate_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = repair_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", b"repaired-movie"), ("poster.jpg", b"repaired-poster")],
                ))
            }
        })
        .await
        .expect("recover missing preview");
    assert_eq!(repaired.revision_id, v1);
    assert_eq!(repaired.state, PreviewState::Playable);
    assert_eq!(repaired.outcome, PreviewRunOutcome::Retried);
    assert_eq!(repaired.generation, Some(2));
    assert_eq!(fs::read(fixture.preview_path(v1)).expect("repaired movie"), b"repaired-movie");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));

    // A second revision failed through preview state also reports Failed.
    let v2 = fixture
        .save_revision(2, Some(v1), vec![fixture.clip(0, 25, 0)], Mix::default())
        .await;
    let failed = worker
        .generate_with_generator(v2, CancellationToken::new(), |_| async {
            Err(PreviewError::new("render_failed", "模拟失败"))
        })
        .await
        .expect("failed report");
    assert_eq!(failed.state, PreviewState::Failed);
    assert_eq!(failed.error.as_ref().map(|e| e.code.as_str()), Some("render_failed"));
    let inspected_failed = worker.inspect(v2).await.expect("failed inspect");
    assert_eq!(inspected_failed.state, PreviewState::Failed);
    assert_eq!(inspected_failed.error.as_ref().map(|e| e.code.as_str()), Some("render_failed"));
    assert!(inspected_failed.video_path.is_none());
    assert_report_schema(&failed);
    assert_eq!(state_name(saved.state), "saved");
    assert_eq!(state_name(pending.state), "pending");
    assert_eq!(state_name(generating.state), "generating");
    assert_eq!(state_name(playable.state), "playable");
    assert_eq!(state_name(inspected_failed.state), "failed");
}

// ---------------------------------------------------------------------------
// Process-exit recovery with real child process holding lease; explicit
// recover_abandoned also works for ownerless persisted active task.
// ---------------------------------------------------------------------------

#[test]
#[ignore]
fn b02_preview_worker_child_helper() {
    let Ok(mode) = std::env::var(HELPER_ENV) else {
        return;
    };
    assert_eq!(mode, HELPER_MODE);
    let data_dir = PathBuf::from(std::env::var(HELPER_DATA).expect("helper data"));
    let project_id: Uuid = std::env::var(HELPER_PROJECT)
        .expect("helper project")
        .parse()
        .expect("project uuid");
    let revision_id: Uuid = std::env::var(HELPER_REVISION)
        .expect("helper revision")
        .parse()
        .expect("revision uuid");
    let ready = PathBuf::from(std::env::var(HELPER_READY).expect("helper ready"));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("helper runtime");
    runtime.block_on(async move {
        let store = Store::open(&data_dir).expect("helper open store");
        let workspace = store.get(project_id).await.expect("helper workspace");
        let worker = PreviewWorker::new(workspace);
        let _hold_store = store;
        let _result = worker
            .generate_with_generator(revision_id, CancellationToken::new(), move |handle| {
                let ready = ready.clone();
                async move {
                    let marker = json!({
                        "pid": std::process::id(),
                        "task_id": handle.task_id.to_string(),
                        "generation": handle.generation,
                    });
                    fs::write(&ready, marker.to_string()).expect("write helper ready marker");
                    future::pending::<Result<tempfile::TempDir, PreviewError>>().await
                }
            })
            .await;
    });
}

fn spawn_holding_child(
    data_dir: &Path,
    project_id: Uuid,
    revision_id: Uuid,
    ready: &Path,
) -> Child {
    Command::new(std::env::current_exe().expect("current test exe"))
        .args(["--exact", HELPER_TEST, "--ignored", "--nocapture"])
        .env(HELPER_ENV, HELPER_MODE)
        .env(HELPER_DATA, data_dir)
        .env(HELPER_PROJECT, project_id.to_string())
        .env(HELPER_REVISION, revision_id.to_string())
        .env(HELPER_READY, ready)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn holding child")
}

#[tokio::test]
async fn exited_process_holding_generating_lease_is_recovered_without_stealing_live_tasks() {
    let fixture = Fixture::new("worker-process-exit").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let Fixture { temp, data_dir, store, workspace, project_id, .. } = fixture;
    drop(workspace);
    drop(store);

    let ready = temp.path().join("child-ready.json");
    let mut child = spawn_holding_child(&data_dir, project_id, v1, &ready);
    wait_for_file(&ready, Duration::from_secs(20));
    let marker: Value =
        serde_json::from_slice(&fs::read(&ready).expect("read ready marker")).expect("parse marker");
    assert_eq!(marker["pid"].as_u64(), Some(u64::from(child.id())));
    let stale_task_id = Uuid::parse_str(marker["task_id"].as_str().expect("task id")).expect("uuid");
    assert_eq!(marker["generation"], 1);

    // Child is still alive and really owns the revision lease.
    assert!(child.try_wait().expect("poll child").is_none());
    let lease_path = data_dir
        .join("projects")
        .join(project_id.to_string())
        .join(".preview-leases")
        .join(format!("{v1}.lock"));
    assert!(lease_path.is_file(), "worker lease file must exist while generating");
    let probe = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lease_path)
        .expect("open lease probe");
    assert!(
        matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
        "live child must hold the OS lease lock"
    );
    let persisted = manifest(&data_dir, project_id);
    assert_eq!(persisted["revisions"].as_array().map(Vec::len), Some(1));
    assert_eq!(persisted["preview_tasks"][v1.to_string().as_str()]["state"], "generating");
    assert_eq!(
        persisted["preview_tasks"][v1.to_string().as_str()]["task_id"],
        json!(stale_task_id.to_string())
    );
    assert!(!workspace_revision_dir(&data_dir, project_id, v1).exists());

    // Terminate the owning process; OS releases its lock, persisted task stays active.
    child.kill().expect("kill child");
    let status = child.wait().expect("reap child");
    assert!(!status.success());
    drop(probe);

    let store = open_store_eventually(&data_dir);
    let workspace = store.get(project_id).await.expect("workspace after reopen");
    let coordinator = PreviewTaskCoordinator::new(workspace.clone());
    let crashed = coordinator.task(v1).await.expect("persisted crashed task");
    assert_eq!(crashed.task_id, stale_task_id);
    assert_eq!(crashed.generation, 1);
    assert_eq!(crashed.state, PreviewTaskState::Generating);
    assert_eq!(workspace.preview_status(v1).await.unwrap(), PreviewStatus::generating());
    assert!(!workspace.revision_dir(v1).exists());
    assert_eq!(workspace.snapshot().await.current, Some(v1));

    // Next worker call finds the free lease (ownerless evidence), fails the
    // orphan as preview_worker_terminated, and creates generation 2 in place.
    let repair_workspace = workspace.clone();
    let report = PreviewWorker::new(workspace.clone())
        .generate_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = repair_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[
                        ("preview.mp4", b"recovered-after-process-exit"),
                        ("poster.jpg", b"recovered-poster"),
                    ],
                ))
            }
        })
        .await
        .expect("recover ownerless generating task");
    assert_eq!(report.revision_id, v1);
    assert_eq!(report.state, PreviewState::Playable);
    assert_eq!(report.outcome, PreviewRunOutcome::Retried);
    assert_eq!(report.generation, Some(2));
    assert_ne!(report.task_id, Some(stale_task_id));
    assert_eq!(report.preview_elapsed_ms.is_some(), true);
    assert_eq!(
        fs::read(workspace.revision_dir(v1).join("preview.mp4")).expect("recovered movie"),
        b"recovered-after-process-exit"
    );
    let snapshot = workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 1);
    assert_eq!(snapshot.current, Some(v1));
    assert_eq!(snapshot.turns.len(), 1);
    assert_eq!(snapshot.preview_tasks.get(&v1).expect("final task").generation, 2);
    assert_eq!(snapshot.preview_tasks.get(&v1).expect("final task").state, PreviewTaskState::Playable);

    // Late results from the killed process's generation are stale and inert.
    let stale_stage = stage_files(
        &workspace,
        &[("preview.mp4", b"killed-late-overwrite"), ("poster.jpg", b"late-poster")],
    );
    assert_eq!(
        coordinator.complete(crashed.handle(), stale_stage).await.expect("late crashed complete"),
        PreviewTaskOutcome::Stale
    );
    assert_eq!(
        coordinator.fail(crashed.handle(), PreviewError::new("late_failure", "晚到失败")).await.expect("late crashed fail"),
        PreviewTaskOutcome::Stale
    );
    assert_eq!(
        fs::read(workspace.revision_dir(v1).join("preview.mp4")).expect("movie preserved"),
        b"recovered-after-process-exit"
    );
    assert_eq!(workspace.preview_status(v1).await.unwrap(), PreviewStatus::playable());
}

fn workspace_revision_dir(data_dir: &Path, project_id: Uuid, revision_id: Uuid) -> PathBuf {
    data_dir
        .join("projects")
        .join(project_id.to_string())
        .join("revisions")
        .join(revision_id.to_string())
}

#[tokio::test]
async fn explicit_recover_abandoned_marks_ownerless_active_task_failed_and_retry_works() {
    let fixture = Fixture::new("worker-recover-explicit").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    // Simulate a persisted active task with no worker lease (old/crashed writer
    // or low-level direct PreviewTaskCoordinator use, which is outside the
    // worker lease guarantee; production B03/C05 entries must use the worker).
    let coordinator = PreviewTaskCoordinator::new(fixture.workspace.clone());
    let task = coordinator.submit(v1).await.expect("submit");
    assert_eq!(coordinator.start(task.handle()).await.unwrap(), PreviewTaskOutcome::Applied);
    assert_eq!(coordinator.task(v1).await.expect("task").state, PreviewTaskState::Generating);
    assert!(!fixture.workspace.dir.join(".preview-leases").exists());

    let recovered = PreviewWorker::new(fixture.workspace.clone())
        .recover_abandoned()
        .await
        .expect("recover abandoned");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].revision_id, v1);
    assert_eq!(recovered[0].task_id, task.task_id);
    assert_eq!(recovered[0].generation, 1);
    assert_eq!(recovered[0].state, PreviewTaskState::Failed);
    assert_eq!(
        recovered[0].error.as_ref().map(|e| e.code.as_str()),
        Some("preview_worker_terminated")
    );
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 1);
    assert_eq!(snapshot.current, Some(v1));
    assert!(!fixture.workspace.revision_dir(v1).exists());
    assert_eq!(fixture.workspace.preview_status(v1).await.unwrap().state, PreviewState::Failed);

    // Second recovery is a no-op; retry then creates generation 2 and playable.
    assert!(PreviewWorker::new(fixture.workspace.clone()).recover_abandoned().await.unwrap().is_empty());
    let retry_workspace = fixture.workspace.clone();
    let report = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = retry_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", b"retry-after-recover"), ("poster.jpg", b"poster")],
                ))
            }
        })
        .await
        .expect("retry after recovery");
    assert_eq!(report.state, PreviewState::Playable);
    assert_eq!(report.outcome, PreviewRunOutcome::Retried);
    assert_eq!(report.generation, Some(2));
    assert_eq!(fs::read(fixture.preview_path(v1)).expect("movie"), b"retry-after-recover");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
}

// ---------------------------------------------------------------------------
// Preview swap crash windows: attribution, restart recovery, failed retry
// ---------------------------------------------------------------------------

#[tokio::test]
async fn crash_between_preview_swap_renames_restores_attributed_backup_on_restart() {
    let fixture = Fixture::new("worker-swap-between-renames").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    seed_old_preview(&fixture, v1);
    let (task_id, generation) = begin_generating_task(&fixture.workspace, v1).await;
    let root = fixture.workspace.dir.join("revisions");
    write_swap_marker(&fixture.workspace, v1, task_id, generation, true);
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::rename(fixture.workspace.revision_dir(v1), &backup).expect("backup old directory");
    let stale_install = root.join(format!(".preview-install-{v1}-crashed"));
    fs::create_dir_all(&stale_install).expect("stale install");
    fs::write(stale_install.join("preview.mp4"), b"partial-new").expect("partial new");
    let stale_marker_temp = root.join(format!(".preview-marker-{v1}-crashed.tmp"));
    fs::write(&stale_marker_temp, b"partial-marker").expect("stale marker temp");
    assert!(!fixture.workspace.revision_dir(v1).exists());

    let fixture = fixture.reopen().await;
    assert_eq!(
        fixture.workspace.preview_status(v1).await.expect("status after restart"),
        PreviewStatus::generating()
    );
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover abandoned");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].revision_id, v1);
    assert_eq!(recovered[0].task_id, task_id);
    assert_eq!(recovered[0].generation, generation);
    assert_eq!(recovered[0].state, PreviewTaskState::Failed);
    assert_eq!(
        recovered[0].error.as_ref().map(|error| error.code.as_str()),
        Some("preview_worker_terminated")
    );

    let dir = fixture.workspace.revision_dir(v1);
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("restored movie"), b"old-playable-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("restored poster"), b"old-playable-poster");
    assert_eq!(fs::read(dir.join("transcript.json")).expect("restored transcript"), b"old-transcript");
    assert!(!backup.exists());
    assert!(!swap_marker_path(&fixture.workspace, v1).exists());
    assert!(!stale_install.exists());
    assert!(!stale_marker_temp.exists());
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 1);
    assert_eq!(snapshot.current, Some(v1));
    assert_eq!(snapshot.turns.len(), 1);

    // A failing retry must not overwrite or hide the restored old preview bytes
    // or leave an unplayable directory/backup marker behind.
    let failed = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), |_| async {
            Err(PreviewError::new("render_failed", "失败重试"))
        })
        .await
        .expect("failed retry report");
    assert_eq!(failed.state, PreviewState::Failed);
    assert_eq!(failed.outcome, PreviewRunOutcome::Failed);
    assert_eq!(failed.error.as_ref().map(|error| error.code.as_str()), Some("render_failed"));
    assert_eq!(failed.generation, Some(2));
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("old movie after failed retry"), b"old-playable-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("old poster after failed retry"), b"old-playable-poster");
    assert_eq!(fs::read(dir.join("transcript.json")).expect("transcript after failed retry"), b"old-transcript");
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));

    // A later successful retry still reuses the same revision and preserves
    // unrelated content in the directory.
    let retry_workspace = fixture.workspace.clone();
    let good = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = retry_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", b"new-good-movie"), ("poster.jpg", b"new-good-poster")],
                ))
            }
        })
        .await
        .expect("successful retry");
    assert_eq!(good.state, PreviewState::Playable, "unexpected report: {good:?}");
    assert_eq!(good.outcome, PreviewRunOutcome::Retried, "unexpected report: {good:?}");
    assert_eq!(good.generation, Some(3));
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("new movie"), b"new-good-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("new poster"), b"new-good-poster");
    assert_eq!(fs::read(dir.join("transcript.json")).expect("transcript preserved"), b"old-transcript");
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));
}

#[tokio::test]
async fn crash_after_preview_swap_install_rename_rolls_back_uncommitted_destination() {
    let fixture = Fixture::new("worker-swap-after-rename").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    seed_old_preview(&fixture, v1);
    let (task_id, generation) = begin_generating_task(&fixture.workspace, v1).await;
    write_swap_marker(&fixture.workspace, v1, task_id, generation, true);
    let dir = fixture.workspace.revision_dir(v1);
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::rename(&dir, &backup).expect("backup old directory");
    fs::create_dir_all(&dir).expect("uncommitted destination");
    fs::write(dir.join("preview.mp4"), b"new-uncommitted-movie").expect("new movie");
    fs::write(dir.join("poster.jpg"), b"new-uncommitted-poster").expect("new poster");
    fs::write(dir.join("transcript.json"), b"old-transcript").expect("transcript");

    let fixture = fixture.reopen().await;
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover abandoned");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].state, PreviewTaskState::Failed);
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("rolled back movie"), b"old-playable-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("rolled back poster"), b"old-playable-poster");
    assert_eq!(fs::read(dir.join("transcript.json")).expect("transcript"), b"old-transcript");
    assert!(!backup.exists());
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());

    let failed = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), |_| async {
            Err(PreviewError::new("render_failed", "失败重试"))
        })
        .await
        .expect("failed retry report");
    assert_eq!(failed.state, PreviewState::Failed);
    assert_eq!(failed.generation, Some(2));
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("old after failed retry"), b"old-playable-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("old poster after failed retry"), b"old-playable-poster");
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));
}

#[tokio::test]
async fn crash_after_first_install_without_old_destination_discards_uncommitted_preview() {
    let fixture = Fixture::new("worker-swap-first-install").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let (task_id, generation) = begin_generating_task(&fixture.workspace, v1).await;
    write_swap_marker(&fixture.workspace, v1, task_id, generation, false);
    let dir = fixture.workspace.revision_dir(v1);
    fs::create_dir_all(&dir).expect("uncommitted first destination");
    fs::write(dir.join("preview.mp4"), b"uncommitted-first-movie").expect("new movie");
    fs::write(dir.join("poster.jpg"), b"uncommitted-first-poster").expect("new poster");
    let stale_install = fixture
        .workspace
        .dir
        .join("revisions")
        .join(format!(".preview-install-{v1}-crashed"));
    fs::create_dir_all(&stale_install).expect("stale install");

    let fixture = fixture.reopen().await;
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover abandoned");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].state, PreviewTaskState::Failed);
    assert!(!dir.exists(), "uncommitted first preview directory must be discarded");
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());

    let failed = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), |_| async {
            Err(PreviewError::new("render_failed", "失败重试"))
        })
        .await
        .expect("failed retry report");
    assert_eq!(failed.state, PreviewState::Failed);
    assert_eq!(failed.generation, Some(2));
    assert!(!dir.exists(), "failed retry must not leave an unplayable preview directory");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));

    let retry_workspace = fixture.workspace.clone();
    let good = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = retry_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", b"first-good-movie"), ("poster.jpg", b"first-good-poster")],
                ))
            }
        })
        .await
        .expect("successful retry");
    assert_eq!(good.state, PreviewState::Playable, "unexpected report: {good:?}");
    assert_eq!(good.generation, Some(3), "unexpected report: {good:?}");
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("good movie"), b"first-good-movie");
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
}

#[tokio::test]
async fn legacy_unattributed_backup_from_review_probe_is_restored_for_single_revision() {
    let fixture = Fixture::new("worker-legacy-backup").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    seed_old_preview(&fixture, v1);
    let _ = begin_generating_task(&fixture.workspace, v1).await;
    let legacy_backup = fixture
        .workspace
        .dir
        .join("revisions")
        .join(".preview-backup-probe");
    fs::rename(fixture.workspace.revision_dir(v1), &legacy_backup).expect("legacy backup rename");

    let fixture = fixture.reopen().await;
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover abandoned");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].state, PreviewTaskState::Failed);
    let dir = fixture.workspace.revision_dir(v1);
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("restored movie"), b"old-playable-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("restored poster"), b"old-playable-poster");
    assert_eq!(fs::read(dir.join("transcript.json")).expect("restored transcript"), b"old-transcript");
    assert!(!legacy_backup.exists(), "attributed legacy backup must be moved back, not left orphaned");

    let failed = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), |_| async {
            Err(PreviewError::new("render_failed", "失败重试"))
        })
        .await
        .expect("failed retry report");
    assert_eq!(failed.state, PreviewState::Failed);
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("old after failed retry"), b"old-playable-movie");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
}

#[tokio::test]
async fn ambiguous_legacy_backup_is_not_stolen_when_multiple_tasks_are_active() {
    let fixture = Fixture::new("worker-ambiguous-backup").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let v2 = fixture
        .save_revision(2, Some(v1), vec![fixture.clip(0, 25, 0)], Mix::default())
        .await;
    seed_old_preview(&fixture, v1);
    let _ = begin_generating_task(&fixture.workspace, v1).await;
    let _ = begin_generating_task(&fixture.workspace, v2).await;
    let legacy_backup = fixture
        .workspace
        .dir
        .join("revisions")
        .join(".preview-backup-probe");
    fs::rename(fixture.workspace.revision_dir(v1), &legacy_backup).expect("legacy backup rename");

    let fixture = fixture.reopen().await;
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover abandoned");
    assert_eq!(recovered.len(), 2);
    assert!(recovered.iter().all(|task| task.state == PreviewTaskState::Failed));
    assert!(legacy_backup.is_dir(), "ambiguous legacy backup must not be deleted");
    assert_eq!(
        fs::read(legacy_backup.join("preview.mp4")).expect("legacy movie bytes"),
        b"old-playable-movie"
    );
    assert!(!fixture.workspace.revision_dir(v1).exists());
    assert!(!fixture.workspace.revision_dir(v2).exists());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 2);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2));
}

#[tokio::test]
async fn committed_swap_leftovers_are_cleaned_without_rolling_back_new_preview() {
    let fixture = Fixture::new("worker-committed-swap-cleanup").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    seed_old_preview(&fixture, v1);
    let coordinator = PreviewTaskCoordinator::new(fixture.workspace.clone());
    let task = coordinator.submit(v1).await.expect("submit");
    assert_eq!(coordinator.start(task.handle()).await.unwrap(), PreviewTaskOutcome::Applied);
    let staged = stage_files(
        &fixture.workspace,
        &[("preview.mp4", b"committed-new-movie"), ("poster.jpg", b"committed-new-poster")],
    );
    assert_eq!(coordinator.complete(task.handle(), staged).await.unwrap(), PreviewTaskOutcome::Applied);
    let dir = fixture.workspace.revision_dir(v1);
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("committed movie"), b"committed-new-movie");

    // Simulate a crash after project.json persisted Playable but before the
    // backup/marker cleanup ran.
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::create_dir_all(&backup).expect("old backup dir");
    fs::write(backup.join("preview.mp4"), b"stale-old-movie").expect("old backup movie");
    write_swap_marker(&fixture.workspace, v1, task.task_id, task.generation, true);
    let stale_install = fixture
        .workspace
        .dir
        .join("revisions")
        .join(format!(".preview-install-{v1}-committed"));
    fs::create_dir_all(&stale_install).expect("stale committed install");
    drop(coordinator);

    let fixture = fixture.reopen().await;
    // Generate cache-hit path reconciles committed leftovers without FFmpeg
    // or rolling back the committed destination.
    let cached = PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v1, CancellationToken::new(), |_| async {
            panic!("committed cache hit must not invoke generator")
        })
        .await
        .expect("cached generate cleanup");
    assert_eq!(cached.state, PreviewState::Playable);
    assert_eq!(cached.outcome, PreviewRunOutcome::Cached);
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("cleanup committed leftovers");
    assert!(recovered.is_empty(), "no task should be failed for a committed preview");
    assert_eq!(
        fs::read(dir.join("preview.mp4")).expect("committed movie kept"),
        b"committed-new-movie"
    );
    assert_eq!(fixture.workspace.preview_status(v1).await.unwrap(), PreviewStatus::playable());
    assert!(!backup.exists());
    assert!(!swap_marker_path(&fixture.workspace, v1).exists());
    assert!(!stale_install.exists());
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));
}

#[tokio::test]
async fn retry_entry_reconciles_swap_crash_before_marking_old_generation_failed() {
    let fixture = Fixture::new("worker-retry-entry-swap").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    seed_old_preview(&fixture, v1);
    let (task_id, generation) = begin_generating_task(&fixture.workspace, v1).await;
    write_swap_marker(&fixture.workspace, v1, task_id, generation, true);
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::rename(fixture.workspace.revision_dir(v1), &backup).expect("backup old directory");

    let fixture = fixture.reopen().await;
    let failed = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), |_| async {
            Err(PreviewError::new("render_failed", "失败重试"))
        })
        .await
        .expect("retry entry handles crash and returns failure report");
    assert_eq!(failed.state, PreviewState::Failed);
    assert_eq!(failed.outcome, PreviewRunOutcome::Failed);
    assert_eq!(failed.error.as_ref().map(|e| e.code.as_str()), Some("render_failed"));
    assert_eq!(failed.generation, Some(2));
    let dir = fixture.workspace.revision_dir(v1);
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("old restored before failed retry"), b"old-playable-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("old poster restored"), b"old-playable-poster");
    assert!(!backup.exists());
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));
}

#[tokio::test]
async fn generate_entry_reconciles_swap_crash_and_recovers_same_revision() {
    let fixture = Fixture::new("worker-generate-entry-swap").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    seed_old_preview(&fixture, v1);
    let (task_id, generation) = begin_generating_task(&fixture.workspace, v1).await;
    write_swap_marker(&fixture.workspace, v1, task_id, generation, true);
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::rename(fixture.workspace.revision_dir(v1), &backup).expect("backup old directory");

    let fixture = fixture.reopen().await;
    let retry_workspace = fixture.workspace.clone();
    let report = PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = retry_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", b"generated-after-crash"), ("poster.jpg", b"poster-after-crash")],
                ))
            }
        })
        .await
        .expect("generate entry handles crash");
    assert_eq!(report.revision_id, v1);
    assert_eq!(report.state, PreviewState::Playable, "unexpected report: {report:?}");
    assert_eq!(report.generation, Some(2), "unexpected report: {report:?}");
    assert_eq!(report.outcome, PreviewRunOutcome::Retried, "unexpected report: {report:?}");
    let dir = fixture.workspace.revision_dir(v1);
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("movie"), b"generated-after-crash");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("poster"), b"poster-after-crash");
    assert_eq!(fs::read(dir.join("transcript.json")).expect("transcript preserved"), b"old-transcript");
    assert!(!backup.exists());
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));
}

#[tokio::test]
async fn held_lease_before_task_submission_never_reports_active_with_saved_state() {
    let fixture = Fixture::new("worker-lease-saved-window").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let lease_dir = fixture.workspace.dir.join(".preview-leases");
    fs::create_dir_all(&lease_dir).expect("lease dir");
    let lease_path = lease_dir.join(format!("{v1}.lock"));
    let holder = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lease_path)
        .expect("lease file");
    holder.try_lock().expect("hold lease before task exists");

    let result = PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v1, CancellationToken::new(), |_| async {
            panic!("generator must not run while lease is held")
        })
        .await;
    let error = result.expect_err("saved state with busy lease must not return Active report");
    let message = format!("{error:#}");
    assert!(
        message.contains("占用") || message.contains("尚未出现"),
        "unexpected error while lease held without task: {message}"
    );
    let snapshot = fixture.workspace.snapshot().await;
    assert!(!snapshot.preview_tasks.contains_key(&v1));
    assert_eq!(snapshot.previews.get(&v1), Some(&PreviewStatus::saved()));
    assert!(!fixture.workspace.revision_dir(v1).exists());
    drop(holder);

    let workspace_for_generator = fixture.workspace.clone();
    let recovered = PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = workspace_for_generator.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", b"after-lease-release"), ("poster.jpg", b"poster")],
                ))
            }
        })
        .await
        .expect("generate works after lease release");
    assert_eq!(recovered.state, PreviewState::Playable);
    assert_eq!(recovered.outcome, PreviewRunOutcome::Generated);
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
}

#[tokio::test]
async fn legacy_unattributed_backup_with_uncommitted_destination_restores_old_bytes() {
    let fixture = Fixture::new("worker-legacy-with-destination").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    seed_old_preview(&fixture, v1);
    let _ = begin_generating_task(&fixture.workspace, v1).await;
    let dir = fixture.workspace.revision_dir(v1);
    let legacy_backup = fixture
        .workspace
        .dir
        .join("revisions")
        .join(".preview-backup-probe");
    fs::rename(&dir, &legacy_backup).expect("legacy backup rename");
    fs::create_dir_all(&dir).expect("uncommitted destination");
    fs::write(dir.join("preview.mp4"), b"new-uncommitted-movie").expect("new movie");
    fs::write(dir.join("poster.jpg"), b"new-uncommitted-poster").expect("new poster");

    let fixture = fixture.reopen().await;
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover abandoned");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].state, PreviewTaskState::Failed);
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("restored old movie"), b"old-playable-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("restored old poster"), b"old-playable-poster");
    assert_eq!(fs::read(dir.join("transcript.json")).expect("restored transcript"), b"old-transcript");
    assert!(!legacy_backup.exists(), "unambiguous legacy backup must be moved back");
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());

    let failed = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), |_| async {
            Err(PreviewError::new("render_failed", "失败重试"))
        })
        .await
        .expect("failed retry report");
    assert_eq!(failed.state, PreviewState::Failed);
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("old after failed retry"), b"old-playable-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("old poster after failed retry"), b"old-playable-poster");
    assert!(!legacy_backup.exists());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));
}

#[tokio::test]
async fn committed_playable_cleans_unambiguous_legacy_backup() {
    let fixture = Fixture::new("worker-committed-legacy-cleanup").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let good_workspace = fixture.workspace.clone();
    let playable = PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = good_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", b"committed-movie"), ("poster.jpg", b"committed-poster")],
                ))
            }
        })
        .await
        .expect("generate playable");
    assert_eq!(playable.state, PreviewState::Playable);
    let legacy_backup = fixture
        .workspace
        .dir
        .join("revisions")
        .join(".preview-backup-probe");
    fs::create_dir_all(&legacy_backup).expect("legacy backup dir");
    fs::write(legacy_backup.join("preview.mp4"), b"orphan-old-movie").expect("old movie");
    fs::write(legacy_backup.join("poster.jpg"), b"orphan-old-poster").expect("old poster");

    let fixture = fixture.reopen().await;
    let cached = PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v1, CancellationToken::new(), |_| async {
            panic!("committed cache hit must not invoke generator")
        })
        .await
        .expect("cached generate cleanup");
    assert_eq!(cached.state, PreviewState::Playable);
    assert_eq!(cached.outcome, PreviewRunOutcome::Cached);
    assert_eq!(
        fs::read(fixture.preview_path(v1)).expect("committed movie kept"),
        b"committed-movie"
    );
    assert!(!legacy_backup.exists(), "unambiguous legacy backup must be cleaned when committed");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));

    // Startup recovery with no active task also cleans an unambiguous legacy
    // backup for the committed single revision without touching the preview.
    fs::create_dir_all(&legacy_backup).expect("second legacy backup dir");
    fs::write(legacy_backup.join("preview.mp4"), b"orphan-old-movie-2").expect("old movie 2");
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover cleanup committed legacy");
    assert!(recovered.is_empty());
    assert!(!legacy_backup.exists(), "startup reconcile cleans unambiguous committed legacy backup");
    assert_eq!(
        fs::read(fixture.preview_path(v1)).expect("committed movie kept after recover"),
        b"committed-movie"
    );
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));
}

#[tokio::test]
async fn regular_file_target_backup_does_not_break_committed_cache_hit() {
    let fixture = Fixture::new("worker-regular-file-cache").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let good_workspace = fixture.workspace.clone();
    PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = good_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", b"good-movie"), ("poster.jpg", b"good-poster")],
                ))
            }
        })
        .await
        .expect("generate playable");
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::write(&backup, b"foreign-regular-file").expect("malformed regular backup");

    let cached = PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v1, CancellationToken::new(), |_| async {
            panic!("cache hit must not invoke generator")
        })
        .await
        .expect("cache hit must ignore/clean malformed regular backup safely");
    assert_eq!(cached.state, PreviewState::Playable);
    assert_eq!(cached.outcome, PreviewRunOutcome::Cached);
    assert_eq!(fs::read(fixture.preview_path(v1)).expect("good movie kept"), b"good-movie");
    assert!(fs::symlink_metadata(&backup).is_err(), "malformed regular backup cleaned safely");
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
}

#[tokio::test]
async fn regular_file_target_backup_is_not_adopted_as_revision_directory() {
    let fixture = Fixture::new("worker-regular-file-restore").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let _ = begin_generating_task(&fixture.workspace, v1).await;
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::write(&backup, b"not-a-directory").expect("malformed regular backup");
    assert!(!fixture.workspace.revision_dir(v1).exists());

    let fixture = fixture.reopen().await;
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover abandoned");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].state, PreviewTaskState::Failed);
    assert!(fs::symlink_metadata(fixture.workspace.revision_dir(v1)).is_err());
    assert!(fs::symlink_metadata(&backup).is_err(), "malformed regular backup removed safely");
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());

    let failed = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), |_| async {
            Err(PreviewError::new("render_failed", "失败重试"))
        })
        .await
        .expect("failed retry report");
    assert_eq!(failed.state, PreviewState::Failed);
    assert!(fs::symlink_metadata(fixture.workspace.revision_dir(v1)).is_err());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_target_and_legacy_backups_do_not_cross_link_revisions() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new("worker-symlink-backups").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let v2 = fixture
        .save_revision(2, Some(v1), vec![fixture.clip(0, 25, 0)], Mix::default())
        .await;
    let v2_dir = fixture.workspace.revision_dir(v2);
    fs::create_dir_all(&v2_dir).expect("v2 dir");
    fs::write(v2_dir.join("preview.mp4"), b"v2-movie").expect("v2 movie");
    fs::write(v2_dir.join("poster.jpg"), b"v2-poster").expect("v2 poster");
    let _ = begin_generating_task(&fixture.workspace, v1).await;

    let root = fixture.workspace.dir.join("revisions");
    let target_backup = swap_backup_path(&fixture.workspace, v1);
    let legacy_link = root.join(".preview-backup-probe");
    let legacy_file = root.join(".preview-backup-foreign");
    symlink(&v2_dir, &target_backup).expect("target symlink backup");
    symlink(&v2_dir, &legacy_link).expect("legacy symlink backup");
    fs::write(&legacy_file, b"foreign-legacy-file").expect("legacy regular file");

    let fixture = fixture.reopen().await;
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover abandoned");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].state, PreviewTaskState::Failed);
    assert!(fs::symlink_metadata(fixture.workspace.revision_dir(v1)).is_err());
    assert!(fs::symlink_metadata(&target_backup).is_err(), "target symlink backup removed, not adopted");
    assert_eq!(
        fs::symlink_metadata(&legacy_link).expect("legacy symlink kept").file_type().is_symlink(),
        true
    );
    assert_eq!(fs::read(&legacy_file).expect("legacy regular file kept"), b"foreign-legacy-file");
    assert_eq!(fs::read(v2_dir.join("preview.mp4")).expect("v2 movie intact"), b"v2-movie");
    assert_eq!(fs::read(v2_dir.join("poster.jpg")).expect("v2 poster intact"), b"v2-poster");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 2);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2));
}

#[tokio::test]
async fn marker_directory_is_rejected_and_cleaned_without_marking_preview_playable() {
    let fixture = Fixture::new("worker-marker-directory").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let dir = fixture.workspace.revision_dir(v1);
    fs::create_dir_all(&dir).expect("uncommitted destination");
    fs::write(dir.join("preview.mp4"), b"uncommitted-movie").expect("uncommitted movie");
    fs::write(dir.join("poster.jpg"), b"uncommitted-poster").expect("uncommitted poster");
    let _ = begin_generating_task(&fixture.workspace, v1).await;
    let marker_path = swap_marker_path(&fixture.workspace, v1);
    fs::create_dir_all(&marker_path).expect("marker directory");
    fs::write(marker_path.join("junk"), b"not-marker-json").expect("marker dir junk");

    let fixture = fixture.reopen().await;
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover abandoned");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].state, PreviewTaskState::Failed);
    assert!(fs::symlink_metadata(&marker_path).is_err(), "malformed marker directory cleaned safely");
    let status = fixture.workspace.preview_status(v1).await.expect("status");
    assert_ne!(status.state, PreviewState::Playable);
    assert_eq!(status.state, PreviewState::Failed);
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("uncommitted bytes untouched"), b"uncommitted-movie");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
}

#[tokio::test]
async fn wrong_revision_marker_does_not_delete_existing_preview_bytes() {
    let fixture = Fixture::new("worker-wrong-marker").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    seed_old_preview(&fixture, v1);
    let (task_id, generation) = begin_generating_task(&fixture.workspace, v1).await;
    let marker_path = swap_marker_path(&fixture.workspace, v1);
    let wrong = json!({
        "revision_id": Uuid::new_v4().to_string(),
        "task_id": task_id.to_string(),
        "generation": generation,
        "destination_existed": false,
    });
    fs::write(&marker_path, serde_json::to_vec(&wrong).expect("serialize wrong marker"))
        .expect("write wrong marker");

    let fixture = fixture.reopen().await;
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover abandoned");
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].state, PreviewTaskState::Failed);
    let dir = fixture.workspace.revision_dir(v1);
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("old movie preserved"), b"old-playable-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("old poster preserved"), b"old-playable-poster");
    assert!(fs::symlink_metadata(&marker_path).is_err(), "wrong-revision marker cleaned safely");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));
}

#[cfg(unix)]
#[tokio::test]
async fn complete_rejects_symlink_destination_without_following_other_revision() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new("worker-symlink-destination").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let v2 = fixture
        .save_revision(2, Some(v1), vec![fixture.clip(0, 25, 0)], Mix::default())
        .await;
    let v2_dir = fixture.workspace.revision_dir(v2);
    fs::create_dir_all(&v2_dir).expect("v2 dir");
    fs::write(v2_dir.join("preview.mp4"), b"v2-safe-movie").expect("v2 movie");
    fs::write(v2_dir.join("poster.jpg"), b"v2-safe-poster").expect("v2 poster");
    let v1_dir = fixture.workspace.revision_dir(v1);
    symlink(&v2_dir, &v1_dir).expect("symlink destination");

    let coordinator = PreviewTaskCoordinator::new(fixture.workspace.clone());
    let task = coordinator.submit(v1).await.expect("submit v1");
    assert_eq!(coordinator.start(task.handle()).await.unwrap(), PreviewTaskOutcome::Applied);
    let staged = stage_files(
        &fixture.workspace,
        &[("preview.mp4", b"new-v1-movie"), ("poster.jpg", b"new-v1-poster")],
    );
    assert!(coordinator.complete(task.handle(), staged).await.is_err());
    let failed = coordinator.task(v1).await.expect("failed task");
    assert_eq!(failed.state, PreviewTaskState::Failed);
    assert_eq!(
        failed.error.as_ref().map(|error| error.code.as_str()),
        Some("preview_install_failed")
    );
    assert_eq!(fs::read(v2_dir.join("preview.mp4")).expect("v2 movie intact"), b"v2-safe-movie");
    assert_eq!(fs::read(v2_dir.join("poster.jpg")).expect("v2 poster intact"), b"v2-safe-poster");
    assert_eq!(
        fs::symlink_metadata(&v1_dir).expect("v1 symlink kept").file_type().is_symlink(),
        true
    );
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 2);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2));
}

#[test]
fn preview_reconcile_report_deserializes_old_json_with_defaults() {
    let report: PreviewReconcileReport =
        serde_json::from_str("{}").expect("empty legacy report object deserializes");
    assert_eq!(report, PreviewReconcileReport::default());
}

#[tokio::test]
async fn committed_backup_leftover_with_only_preview_deleted_regenerates_new_generation() {
    let fixture = Fixture::new("worker-committed-backup-file-missing").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let initial_workspace = fixture.workspace.clone();
    let initial = PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = initial_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[
                        ("preview.mp4", b"new-committed-movie"),
                        ("poster.jpg", b"committed-poster"),
                        ("transcript.json", b"keep-transcript"),
                    ],
                ))
            }
        })
        .await
        .expect("initial committed preview");
    assert_eq!(initial.state, PreviewState::Playable);
    assert_eq!(initial.generation, Some(1));
    let task_id = initial.task_id.expect("task id");
    let generation = initial.generation.expect("generation");
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::create_dir_all(&backup).expect("stale committed backup dir");
    fs::write(backup.join("preview.mp4"), b"stale-old-backup-movie").expect("stale old movie");
    fs::write(backup.join("poster.jpg"), b"stale-old-backup-poster").expect("stale old poster");
    write_swap_marker(&fixture.workspace, v1, task_id, generation, true);
    let dir = fixture.workspace.revision_dir(v1);
    fs::remove_file(dir.join("preview.mp4")).expect("delete completed preview file");

    let fixture = fixture.reopen().await;
    let inspected = inspect_preview(&fixture.workspace, v1).await.expect("inspect missing");
    assert_eq!(inspected.state, PreviewState::Failed);
    assert_eq!(
        inspected.error.as_ref().map(|error| error.code.as_str()),
        Some("preview_missing")
    );
    assert!(inspected.video_path.is_none());

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_generator = calls.clone();
    let regenerate_workspace = fixture.workspace.clone();
    let regenerated = PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v1, CancellationToken::new(), move |_| {
            let calls = calls_generator.clone();
            let workspace = regenerate_workspace.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(stage_files(
                    &workspace,
                    &[
                        ("preview.mp4", b"regenerated-movie"),
                        ("poster.jpg", b"regenerated-poster"),
                    ],
                ))
            }
        })
        .await
        .expect("regenerate missing committed preview");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "generator must run for missing committed file");
    assert_eq!(regenerated.revision_id, v1);
    assert_eq!(regenerated.state, PreviewState::Playable);
    assert_eq!(regenerated.outcome, PreviewRunOutcome::Retried);
    assert_eq!(regenerated.generation, Some(2));
    assert_ne!(regenerated.task_id, Some(task_id));
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("new movie"), b"regenerated-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("new poster"), b"regenerated-poster");
    assert_eq!(fs::read(dir.join("transcript.json")).expect("transcript kept"), b"keep-transcript");
    assert!(!backup.exists(), "stale committed backup must be cleaned, not restored");
    assert!(!swap_marker_path(&fixture.workspace, v1).exists());
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));
}

#[tokio::test]
async fn committed_backup_leftover_with_whole_revision_dir_deleted_is_not_resurrected() {
    let fixture = Fixture::new("worker-committed-backup-dir-missing").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let initial_workspace = fixture.workspace.clone();
    let initial = PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = initial_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", b"new-committed-movie"), ("poster.jpg", b"committed-poster")],
                ))
            }
        })
        .await
        .expect("initial committed preview");
    assert_eq!(initial.state, PreviewState::Playable);
    let task_id = initial.task_id.expect("task id");
    let generation = initial.generation.expect("generation");
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::create_dir_all(&backup).expect("stale committed backup dir");
    fs::write(backup.join("preview.mp4"), b"stale-old-backup-movie").expect("stale old movie");
    fs::write(backup.join("poster.jpg"), b"stale-old-backup-poster").expect("stale old poster");
    write_swap_marker(&fixture.workspace, v1, task_id, generation, true);
    let dir = fixture.workspace.revision_dir(v1);
    fs::remove_dir_all(&dir).expect("delete completed revision directory");
    assert!(!dir.exists());

    let fixture = fixture.reopen().await;
    let inspected = inspect_preview(&fixture.workspace, v1).await.expect("inspect missing dir");
    assert_eq!(inspected.state, PreviewState::Failed);
    assert_eq!(
        inspected.error.as_ref().map(|error| error.code.as_str()),
        Some("preview_missing")
    );
    assert!(inspected.video_path.is_none());

    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover cleanup committed leftovers");
    assert!(recovered.is_empty(), "committed state must not be failed/reclaimed as uncommitted");
    assert!(!dir.exists(), "stale backup must not resurrect the deleted revision directory");
    assert!(!backup.exists());
    assert!(!swap_marker_path(&fixture.workspace, v1).exists());
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());
    let still_missing = inspect_preview(&fixture.workspace, v1).await.expect("inspect still missing");
    assert_eq!(still_missing.state, PreviewState::Failed);
    assert_eq!(
        still_missing.error.as_ref().map(|error| error.code.as_str()),
        Some("preview_missing")
    );

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_generator = calls.clone();
    let regenerate_workspace = fixture.workspace.clone();
    let regenerated = PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v1, CancellationToken::new(), move |_| {
            let calls = calls_generator.clone();
            let workspace = regenerate_workspace.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", b"regenerated-dir-movie"), ("poster.jpg", b"regenerated-dir-poster")],
                ))
            }
        })
        .await
        .expect("regenerate whole missing version directory");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(regenerated.state, PreviewState::Playable);
    assert_eq!(regenerated.outcome, PreviewRunOutcome::Retried);
    assert_eq!(regenerated.generation, Some(2));
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("new movie"), b"regenerated-dir-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("new poster"), b"regenerated-dir-poster");
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));
}

#[tokio::test]
async fn other_revision_attributed_backup_is_not_treated_as_current_revision_residue() {
    let fixture = Fixture::new("worker-other-revision-backup").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let v1_dir = fixture.workspace.revision_dir(v1);
    fs::create_dir_all(&v1_dir).expect("v1 dir");
    fs::write(v1_dir.join("transcript.json"), b"v1-transcript").expect("v1 transcript");
    let v2 = fixture
        .save_revision(2, Some(v1), vec![fixture.clip(0, 25, 0)], Mix::default())
        .await;
    let v2_backup = swap_backup_path(&fixture.workspace, v2);
    fs::create_dir_all(&v2_backup).expect("v2 attributed backup dir");
    fs::write(v2_backup.join("preview.mp4"), b"v2-old-backup-movie").expect("v2 old backup");

    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover scan");
    assert!(recovered.is_empty());
    assert!(
        !fixture
            .workspace
            .dir
            .join(".preview-leases")
            .join(format!("{v1}.lock"))
            .exists(),
        "v1 must not be reconciled for v2's attributed backup"
    );
    assert_eq!(fs::read(v1_dir.join("transcript.json")).expect("v1 untouched"), b"v1-transcript");
    assert!(!v2_backup.exists(), "v2's own target backup is cleaned only by v2 reconciliation");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 2);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2));
}

#[tokio::test]
async fn failed_record_with_window1_swap_backup_restores_old_bytes_and_stays_failed() {
    let fixture = Fixture::new("worker-failed-window1").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let initial = generate_controlled_playable(
        &fixture,
        v1,
        b"old-playable-movie",
        b"old-poster",
    )
    .await;
    assert_eq!(initial.state, PreviewState::Playable);
    assert_eq!(initial.generation, Some(1));
    let coordinator = PreviewTaskCoordinator::new(fixture.workspace.clone());
    let gen2 = coordinator.submit(v1).await.expect("submit gen2");
    assert_eq!(
        coordinator.start(gen2.handle()).await.expect("start gen2"),
        PreviewTaskOutcome::Applied
    );
    write_swap_marker(&fixture.workspace, v1, gen2.task_id, gen2.generation, true);
    let dir = fixture.workspace.revision_dir(v1);
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::rename(&dir, &backup).expect("backup old playable dir");
    assert!(!dir.exists());
    assert_eq!(
        coordinator
            .fail(gen2.handle(), PreviewError::new("manual_failure", "显式失败恢复"))
            .await
            .expect("explicit fail"),
        PreviewTaskOutcome::Applied
    );
    drop(coordinator);

    let fixture = fixture.reopen().await;
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover failed swapped task");
    assert!(recovered.is_empty(), "already Failed task is not reclaimed as active");
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("restored old movie"), b"old-playable-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("restored old poster"), b"old-poster");
    assert!(!backup.exists());
    assert!(!swap_marker_path(&fixture.workspace, v1).exists());
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());
    let inspected = inspect_preview(&fixture.workspace, v1).await.expect("inspect failed");
    assert_eq!(inspected.state, PreviewState::Failed);
    assert_eq!(
        inspected.error.as_ref().map(|error| error.code.as_str()),
        Some("manual_failure")
    );
    assert!(inspected.video_path.is_none(), "Failed state must not present playable video");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));

    let failed_retry = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), |_| async {
            Err(PreviewError::new("render_failed", "失败重试"))
        })
        .await
        .expect("failed retry report");
    assert_eq!(failed_retry.state, PreviewState::Failed);
    assert_eq!(failed_retry.generation, Some(3));
    assert_eq!(
        fs::read(dir.join("preview.mp4")).expect("old movie kept after failed retry"),
        b"old-playable-movie"
    );
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("old poster kept"), b"old-poster");
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());

    let good_workspace = fixture.workspace.clone();
    let good = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = good_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", b"new-final-movie"), ("poster.jpg", b"new-final-poster")],
                ))
            }
        })
        .await
        .expect("successful retry after Failed swap restore");
    assert_eq!(good.state, PreviewState::Playable);
    assert_eq!(good.generation, Some(4));
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("new movie"), b"new-final-movie");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));
}

#[tokio::test]
async fn failed_record_with_window2_swap_backup_restores_old_bytes_over_uncommitted_destination() {
    let fixture = Fixture::new("worker-failed-window2").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let initial = generate_controlled_playable(
        &fixture,
        v1,
        b"old-playable-movie",
        b"old-poster",
    )
    .await;
    assert_eq!(initial.state, PreviewState::Playable);
    let coordinator = PreviewTaskCoordinator::new(fixture.workspace.clone());
    let gen2 = coordinator.submit(v1).await.expect("submit gen2");
    assert_eq!(coordinator.start(gen2.handle()).await.unwrap(), PreviewTaskOutcome::Applied);
    write_swap_marker(&fixture.workspace, v1, gen2.task_id, gen2.generation, true);
    let dir = fixture.workspace.revision_dir(v1);
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::rename(&dir, &backup).expect("backup old playable dir");
    fs::create_dir_all(&dir).expect("uncommitted destination");
    fs::write(dir.join("preview.mp4"), b"new-uncommitted-movie").expect("new movie");
    fs::write(dir.join("poster.jpg"), b"new-uncommitted-poster").expect("new poster");
    assert_eq!(
        coordinator
            .fail(gen2.handle(), PreviewError::new("manual_failure", "显式失败恢复"))
            .await
            .expect("explicit fail"),
        PreviewTaskOutcome::Applied
    );
    drop(coordinator);

    let fixture = fixture.reopen().await;
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover failed swapped task");
    assert!(recovered.is_empty());
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("old movie restored"), b"old-playable-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("old poster restored"), b"old-poster");
    assert!(!backup.exists());
    assert!(!swap_marker_path(&fixture.workspace, v1).exists());
    let inspected = inspect_preview(&fixture.workspace, v1).await.expect("inspect failed");
    assert_eq!(inspected.state, PreviewState::Failed);
    assert!(inspected.video_path.is_none());

    let failed_retry = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), |_| async {
            Err(PreviewError::new("render_failed", "失败重试"))
        })
        .await
        .expect("failed retry report");
    assert_eq!(failed_retry.state, PreviewState::Failed);
    assert_eq!(failed_retry.generation, Some(3));
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("old movie kept"), b"old-playable-movie");
    assert_eq!(fs::read(dir.join("poster.jpg")).expect("old poster kept"), b"old-poster");
    assert!(revision_swap_leftovers(&fixture.workspace, v1).is_empty());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v1));
}

#[tokio::test]
async fn failed_record_without_marker_restores_or_preserves_backup_without_playable() {
    // Variant A: no marker, destination missing -> restore old bytes, stay Failed.
    let fixture = Fixture::new("worker-failed-no-marker-missing").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    generate_controlled_playable(&fixture, v1, b"old-playable-movie", b"old-poster").await;
    let coordinator = PreviewTaskCoordinator::new(fixture.workspace.clone());
    let gen2 = coordinator.submit(v1).await.expect("submit gen2");
    assert_eq!(coordinator.start(gen2.handle()).await.unwrap(), PreviewTaskOutcome::Applied);
    let dir = fixture.workspace.revision_dir(v1);
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::rename(&dir, &backup).expect("backup old dir without marker");
    assert_eq!(
        coordinator
            .fail(gen2.handle(), PreviewError::new("manual_failure", "显式失败恢复"))
            .await
            .unwrap(),
        PreviewTaskOutcome::Applied
    );
    drop(coordinator);
    let fixture = fixture.reopen().await;
    recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover");
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("old restored"), b"old-playable-movie");
    assert!(!backup.exists());
    assert_eq!(
        inspect_preview(&fixture.workspace, v1).await.expect("inspect").state,
        PreviewState::Failed
    );
    drop(fixture);

    // Variant B: corrupt marker, destination missing -> restore old bytes safely.
    let fixture = Fixture::new("worker-failed-corrupt-marker").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    generate_controlled_playable(&fixture, v1, b"old-playable-movie", b"old-poster").await;
    let coordinator = PreviewTaskCoordinator::new(fixture.workspace.clone());
    let gen2 = coordinator.submit(v1).await.expect("submit gen2");
    assert_eq!(coordinator.start(gen2.handle()).await.unwrap(), PreviewTaskOutcome::Applied);
    let dir = fixture.workspace.revision_dir(v1);
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::rename(&dir, &backup).expect("backup old dir");
    fs::write(swap_marker_path(&fixture.workspace, v1), b"{corrupt-json").expect("corrupt marker");
    assert_eq!(
        coordinator
            .fail(gen2.handle(), PreviewError::new("manual_failure", "显式失败恢复"))
            .await
            .unwrap(),
        PreviewTaskOutcome::Applied
    );
    drop(coordinator);
    let fixture = fixture.reopen().await;
    recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover corrupt marker");
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("old restored"), b"old-playable-movie");
    assert!(!backup.exists());
    assert!(!swap_marker_path(&fixture.workspace, v1).exists());
    assert_eq!(
        inspect_preview(&fixture.workspace, v1).await.expect("inspect").state,
        PreviewState::Failed
    );
    drop(fixture);

    // Variant C: no marker, uncommitted destination exists -> attributable
    // target backup still restores old bytes over the uncommitted directory,
    // keeping Failed and never marking playable.
    let fixture = Fixture::new("worker-failed-no-marker-destination").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    generate_controlled_playable(&fixture, v1, b"old-playable-movie", b"old-poster").await;
    let coordinator = PreviewTaskCoordinator::new(fixture.workspace.clone());
    let gen2 = coordinator.submit(v1).await.expect("submit gen2");
    assert_eq!(coordinator.start(gen2.handle()).await.unwrap(), PreviewTaskOutcome::Applied);
    let dir = fixture.workspace.revision_dir(v1);
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::rename(&dir, &backup).expect("backup old dir without marker");
    fs::create_dir_all(&dir).expect("uncommitted destination");
    fs::write(dir.join("preview.mp4"), b"new-uncommitted-movie").expect("new movie");
    assert_eq!(
        coordinator
            .fail(gen2.handle(), PreviewError::new("manual_failure", "显式失败恢复"))
            .await
            .unwrap(),
        PreviewTaskOutcome::Applied
    );
    drop(coordinator);
    let fixture = fixture.reopen().await;
    recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover no marker destination exists");
    assert_eq!(fs::read(dir.join("preview.mp4")).expect("old restored"), b"old-playable-movie");
    assert!(!backup.exists());
    assert_eq!(
        inspect_preview(&fixture.workspace, v1).await.expect("inspect").state,
        PreviewState::Failed
    );
}

#[tokio::test]
async fn saved_record_cleans_backup_without_restoring_or_marking_playable() {
    let fixture = Fixture::new("worker-saved-backup-cleanup").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    let backup = swap_backup_path(&fixture.workspace, v1);
    fs::create_dir_all(&backup).expect("stale saved backup dir");
    fs::write(backup.join("preview.mp4"), b"stale-old-movie").expect("stale old movie");
    write_swap_marker(&fixture.workspace, v1, Uuid::new_v4(), 1, true);

    let fixture = fixture.reopen().await;
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover saved cleanup");
    assert!(recovered.is_empty());
    assert!(!backup.exists());
    assert!(!swap_marker_path(&fixture.workspace, v1).exists());
    assert!(!fixture.workspace.revision_dir(v1).exists());
    let inspected = inspect_preview(&fixture.workspace, v1).await.expect("inspect saved");
    assert_eq!(inspected.state, PreviewState::Saved);
    assert!(inspected.video_path.is_none());
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 1);
}

#[tokio::test]
async fn failed_record_multi_revision_keeps_ambiguous_legacy_and_other_revision_bytes() {
    let fixture = Fixture::new("worker-failed-multi-ambiguous").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    generate_controlled_playable(&fixture, v1, b"old-v1-movie", b"old-v1-poster").await;
    let v2 = fixture
        .save_revision(2, Some(v1), vec![fixture.clip(0, 25, 0)], Mix::default())
        .await;
    let v2_dir = fixture.workspace.revision_dir(v2);
    fs::create_dir_all(&v2_dir).expect("v2 dir");
    fs::write(v2_dir.join("preview.mp4"), b"v2-movie").expect("v2 movie");
    fs::write(v2_dir.join("poster.jpg"), b"v2-poster").expect("v2 poster");
    let coordinator = PreviewTaskCoordinator::new(fixture.workspace.clone());
    let gen2 = coordinator.submit(v1).await.expect("submit v1 gen2");
    assert_eq!(coordinator.start(gen2.handle()).await.unwrap(), PreviewTaskOutcome::Applied);
    let v1_dir = fixture.workspace.revision_dir(v1);
    let legacy = fixture
        .workspace
        .dir
        .join("revisions")
        .join(".preview-backup-probe");
    fs::rename(&v1_dir, &legacy).expect("move v1 to ambiguous legacy backup");
    assert_eq!(
        coordinator
            .fail(gen2.handle(), PreviewError::new("manual_failure", "显式失败恢复"))
            .await
            .unwrap(),
        PreviewTaskOutcome::Applied
    );
    drop(coordinator);

    let fixture = fixture.reopen().await;
    let recovered = recover_abandoned_previews(fixture.workspace.clone())
        .await
        .expect("recover multi");
    assert!(recovered.is_empty());
    assert!(legacy.is_dir(), "multi-revision legacy backup must not be deleted or guessed");
    assert_eq!(
        fs::read(legacy.join("preview.mp4")).expect("legacy bytes preserved"),
        b"old-v1-movie"
    );
    assert!(!v1_dir.exists(), "ambiguous legacy backup must not be moved into v1");
    assert_eq!(fs::read(v2_dir.join("preview.mp4")).expect("v2 movie intact"), b"v2-movie");
    assert_eq!(fs::read(v2_dir.join("poster.jpg")).expect("v2 poster intact"), b"v2-poster");
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), 2);
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v2));
}

// ---------------------------------------------------------------------------
// Stage view assumptions: current cursor, unrelated versions, parent reuse,
// original audio stem, missing parent poster fallback.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stage_view_reads_only_target_and_parent_and_checks_parent_remix_prerequisites() {
    let fixture = Fixture::new("worker-stage-view").await;
    let clips_a = vec![fixture.clip(0, 50, 0)];
    let clips_b = vec![fixture.clip(0, 25, 0)];
    let v1 = fixture.save_revision(1, None, clips_a.clone(), Mix::default()).await;
    // Make v1 playable with the real worker (poster + preview + timing).
    let engines = Engines::from_env();
    let v1_report = generate_preview(&engines, fixture.workspace.clone(), v1)
        .await
        .expect("v1 preview");
    assert_eq!(v1_report.state, PreviewState::Playable);
    // v2 is visually identical to playable parent v1 (candidate for remix reuse).
    let v2 = fixture.save_revision(2, Some(v1), clips_a.clone(), Mix::default()).await;
    // v3 changes visuals and v4 returns to A while current is v4.
    let v3 = fixture.save_revision(3, Some(v2), clips_b.clone(), Mix::default()).await;
    let v4 = fixture.save_revision(4, Some(v3), clips_a.clone(), Mix::default()).await;
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v4));

    let project = fixture.workspace.snapshot().await;

    // v1's live current is v4 (different revision); stage view sees only v1.
    let view_v1 = stage_view(&fixture.workspace, &project, v1).expect("v1 stage view");
    assert_eq!(
        view_v1.revisions.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![v1],
        "only the target revision is visible when it has no parent"
    );
    assert_eq!(view_v1.current, None, "live current v4 must not be followed");
    assert_eq!(view_v1.assets.len(), 1);
    assert_eq!(view_v1.assets[0].id, fixture.asset_id);

    // v2 parent v1 is playable, visually equal and has preview/poster: remix pinned.
    let view_v2 = stage_view(&fixture.workspace, &project, v2).expect("v2 stage view");
    assert_eq!(
        view_v2.revisions.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![v1, v2]
    );
    assert_eq!(view_v2.current, Some(v1), "live current v4 ignored; parent v1 pinned");

    // v3 parent v2 is not playable and visuals differ: no remix parent; only v2/v3 visible.
    let view_v3 = stage_view(&fixture.workspace, &project, v3).expect("v3 stage view");
    assert_eq!(
        view_v3.revisions.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![v2, v3]
    );
    assert_eq!(view_v3.current, None);

    // v4 has visually equal v1 in the project, but v1 is not its parent and must not appear.
    let view_v4 = stage_view(&fixture.workspace, &project, v4).expect("v4 stage view");
    assert_eq!(
        view_v4.revisions.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![v3, v4]
    );
    assert_eq!(view_v4.current, None);

    // Missing parent poster disables the remix path rather than causing a failing copy.
    fs::remove_file(fixture.poster_path(v1)).expect("remove v1 poster");
    let v2_again = stage_view(&fixture.workspace, &project, v2).expect("v2 view after poster removal");
    assert_eq!(v2_again.current, None);
}

#[tokio::test]
async fn parent_remix_uses_fixed_parent_and_writes_original_stem_while_current_is_other_revision() {
    let fixture = Fixture::new("worker-parent-remix").await;
    let engines = Engines::from_env();
    let clips_a = vec![fixture.clip(0, 50, 0)];
    let v1 = fixture.save_revision(1, None, clips_a.clone(), Mix::default()).await;
    let v1_report = generate_preview(&engines, fixture.workspace.clone(), v1)
        .await
        .expect("v1 real preview");
    assert_eq!(v1_report.state, PreviewState::Playable);
    let v1_bytes = fs::read(fixture.preview_path(v1)).expect("v1 bytes");
    assert!(fixture.poster_path(v1).is_file());

    let changed_mix = Mix {
        source_gain_db: -6.0,
        duck_music: false,
        cues: vec![],
    };
    let v2 = fixture.save_revision(2, Some(v1), clips_a.clone(), changed_mix).await;
    // Move the live current cursor to v3 before generating v2.
    let v3 = fixture.save_revision(3, Some(v2), clips_a.clone(), Mix::default()).await;
    assert_eq!(fixture.workspace.snapshot().await.current, Some(v3));

    let project = fixture.workspace.snapshot().await;
    let view_v2 = stage_view(&fixture.workspace, &project, v2).expect("v2 stage view");
    assert_eq!(
        view_v2.revisions.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![v1, v2]
    );
    assert_eq!(view_v2.current, Some(v1), "remix pins current to the actual playable parent");

    let report = generate_preview(&engines, fixture.workspace.clone(), v2)
        .await
        .expect("v2 parent-remix preview");
    assert_eq!(report.revision_id, v2);
    assert_eq!(report.state, PreviewState::Playable);
    assert_eq!(report.outcome, PreviewRunOutcome::Generated);
    assert_eq!(report.generation, Some(1));
    assert!(report.preview_elapsed_ms.is_some());
    let (frames, audio_codec) = probe_decodable(&fixture.preview_path(v2));
    assert_eq!(frames, 50);
    assert_eq!(audio_codec, "aac");
    let v2_dir = fixture.workspace.revision_dir(v2);
    assert!(v2_dir.join("original.m4a").is_file(), "non-default mix must preserve original stem");
    assert!(v2_dir.join("poster.jpg").is_file());
    assert_eq!(
        audition_audio_source_for_revision(&fixture.workspace, v2).await.expect("audition source"),
        Some(v2_dir.join("original.m4a")),
        "non-default mix audition reuses the preserved original stem"
    );
    assert_eq!(fs::read(fixture.preview_path(v1)).expect("v1 bytes unchanged"), v1_bytes);
    let snapshot = fixture.workspace.snapshot().await;
    assert_eq!(snapshot.revisions.len(), 3);
    assert_eq!(snapshot.current, Some(v3), "generating v2 must not change current");
    assert_eq!(snapshot.preview_tasks.get(&v2).expect("v2 task").state, PreviewTaskState::Playable);
    assert_eq!(fixture.workspace.preview_status(v1).await.unwrap(), PreviewStatus::playable());
    assert!(!fixture.workspace.revision_dir(v3).exists());
    fixture.check_source_intact();
}

// ---------------------------------------------------------------------------
// Downstream helper smoke checks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn retry_entry_and_inspection_reject_invalid_or_playable_cases_without_mutation() {
    let fixture = Fixture::new("worker-entry-guards").await;
    let v1 = fixture
        .save_revision(1, None, vec![fixture.clip(0, 50, 0)], Mix::default())
        .await;
    assert!(inspect_preview(&fixture.workspace, Uuid::new_v4()).await.is_err());

    let prep_workspace = fixture.workspace.clone();
    let report = PreviewWorker::new(fixture.workspace.clone())
        .generate_with_generator(v1, CancellationToken::new(), move |_| {
            let workspace = prep_workspace.clone();
            async move {
                Ok(stage_files(
                    &workspace,
                    &[("preview.mp4", b"movie"), ("poster.jpg", b"poster")],
                ))
            }
        })
        .await
        .expect("first generate");
    assert_eq!(report.state, PreviewState::Playable);

    // Retrying a playable revision with its file present is rejected, byte-for-byte unchanged.
    let before = fixture.workspace.snapshot().await;
    let error = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v1, CancellationToken::new(), |_| async {
            panic!("retry on playable file must not run generator")
        })
        .await
        .expect_err("playable retry rejected");
    assert!(format!("{error:#}").contains("已可播放"), "{error:#}");
    let after = fixture.workspace.snapshot().await;
    assert_eq!(after.revisions.len(), before.revisions.len());
    assert_eq!(after.preview_tasks.get(&v1).expect("task").generation, 1);
    assert_eq!(fs::read(fixture.preview_path(v1)).expect("movie"), b"movie");

    // Retrying a fresh Saved revision (no failure record) is rejected too.
    let v2 = fixture
        .save_revision(2, Some(v1), vec![fixture.clip(0, 25, 0)], Mix::default())
        .await;
    let error = PreviewWorker::new(fixture.workspace.clone())
        .retry_with_generator(v2, CancellationToken::new(), |_| async {
            panic!("retry on saved revision must not run generator")
        })
        .await
        .expect_err("saved retry rejected");
    assert!(format!("{error:#}").contains("只有失败的预览任务可以重试"), "{error:#}");
    let snapshot = fixture.workspace.snapshot().await;
    assert!(!snapshot.preview_tasks.contains_key(&v2));
    assert_eq!(snapshot.previews.get(&v2), Some(&PreviewStatus::saved()));
    assert!(!fixture.workspace.revision_dir(v2).exists());
    // Unknown revision cannot be generated.
    let engines = Engines::from_env();
    assert!(generate_preview(&engines, fixture.workspace.clone(), Uuid::new_v4()).await.is_err());
    assert!(retry_preview(&engines, fixture.workspace.clone(), Uuid::new_v4()).await.is_err());
}
