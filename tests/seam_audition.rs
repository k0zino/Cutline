//! C05 seam audition acceptance tests.
//!
//! Uses isolated tempdir Store/Workspace with real FFmpeg-generated synthetic
//! media and real FFmpeg/FFprobe assertions. No network, no external models,
//! no real user media. Covers A/B same-seam/version/fingerprint, real ~6s
//! extraction and start/end true trimming, decodable audio/mix/cut marker,
//! cache key invalidation (mix/boundary/adjacent), cache hit/rebuild on
//! missing/corrupt artifacts and temporary-file cleanup, no-audio/missing-media
//! explicit failures, and C04 natural-pause seam bridging.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use cutline::{
    agent::Provider,
    application::{
        edit::{submit_edit_with_options, EditExecutionOptions},
        speech::{
            index::{
                build_speech_index_from_revision, register_built_speech_index,
                SpeechIndexBuildRequest, SpeechIndexClipDocument, SpeechIndexDocument,
                SpeechIndexGap,
            },
            natural::{
                analyze_natural_speech, apply_pause_candidate, list_natural_analyses,
                natural_analysis_path, NaturalAdoptedWordCandidate, NaturalAnalysisRecord,
                NaturalAnalysisRequest, NaturalAudioSourceSummary, NaturalEvidenceGap,
                NaturalPauseCandidate, PauseCandidateApplyRequest,
            },
            parse_speech_index_registration_body,
            protection::{self, ProtectionLockRequest, ProtectionObjectInput},
            register_speech_index, submit_speech_edit_value, SpeechSubmitOutcome,
        },
    },
    audio::{
        windows::{
            plan_windows, AnalysisWindow, EventKind, SourceSpan, WindowEvent, WindowPlanRequest,
            WindowWord, WindowedTranscriptInput, AUDIO_WINDOWS_SCHEMA_VERSION,
        },
        Mix,
    },
    media::Engines,
    project::{Asset, Caption, Clip, PreviewState, Revision},
    review::{
        build_revision_seam_review, ensure_seam_audition, load_seam_audition_audio,
        revision_content_fingerprint, run_safe_correction_trial, MissingInputCode,
        ReviewErrorCode, SafeCorrectionCandidate, SafeCorrectionCandidateKind,
        SafeCorrectionOutcomeKind, SafeCorrectionScope, SafeCorrectionTrialRequest,
        SeamAuditionCacheMiss,
        SeamAuditionRole, SeamAuditionSideLabel, SeamFrameRange, SeamKind,
        SeamPriorReviewInput, SeamReviewOptions,
    },
    speech::{
        SpeechCandidateReport, SpeechRhythmMode, SpeechRhythmPlan, SpeechRhythmPolicy,
        SpeechSpeakerProfile,
    },
    store::{Store, Workspace},
    time::Rate,
    transcribe::{
        write_verified_transcript, LocalBackendConfig, SourceBindingInput, TranscribePolicy,
        Transcript, TranscriptIdentity, TranscriptSegment, TranscriptWord,
    },
};
use serde::Serialize;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn rate25() -> Rate {
    Rate { num: 25, den: 1 }
}

fn make_source_media(path: &Path, seconds: u32, with_audio: bool) {
    let duration = format!("{seconds}");
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-v".into(),
        "error".into(),
        "-y".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!("testsrc2=size=160x90:rate=25:duration={duration}"),
    ];
    if with_audio {
        args.extend([
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            format!("sine=frequency=440:duration={duration}"),
        ]);
    }
    args.extend(["-c:v".into(), "libx264".into(), "-pix_fmt".into(), "yuv420p".into()]);
    if with_audio {
        args.extend(["-c:a".into(), "aac".into(), "-shortest".into()]);
    } else {
        args.push("-an".into());
    }
    args.push(path.to_string_lossy().into_owned());
    let output = Command::new("ffmpeg")
        .args(&args)
        .output()
        .expect("spawn ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg source failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn probe_audio(path: &Path) -> (String, u32, u32, f64) {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=codec_name,sample_rate,channels:format=duration",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .expect("spawn ffprobe");
    assert!(
        output.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("ffprobe json");
    let stream = value["streams"]
        .as_array()
        .and_then(|items| items.first())
        .expect("audio stream");
    let codec = stream["codec_name"].as_str().unwrap_or("").to_owned();
    let sample_rate = stream["sample_rate"]
        .as_str()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0);
    let channels = stream["channels"].as_u64().unwrap_or(0) as u32;
    let duration = value["format"]["duration"]
        .as_str()
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(0.0);
    (codec, sample_rate, channels, duration)
}

fn decode_audio(path: &Path) {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-v", "error", "-xerror", "-nostdin", "-i"])
        .arg(path)
        .args(["-map", "0:a:0", "-f", "null", "-"])
        .output()
        .expect("spawn ffmpeg decode");
    assert!(
        output.status.success(),
        "audio is not decodable: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct Fx {
    _temp: TempDir,
    data_dir: PathBuf,
    _store: Option<Store>,
    workspace: Arc<Workspace>,
    engines: Engines,
    project_id: Uuid,
    asset_id: Uuid,
    base_revision_id: Uuid,
}

impl Fx {
    async fn new(name: &str, words: &[(i64, i64)]) -> Self {
        Self::new_with_audio(name, words, true).await
    }

    async fn new_with_audio(name: &str, words: &[(i64, i64)], has_audio: bool) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_dir = temp.path().join("data");
        let store = Store::open(&data_dir).expect("open store");
        let created = store.create(name.into()).await.expect("create project");
        let project_id = created.id;
        let workspace = store.get(project_id).await.expect("workspace");
        let asset_id = Uuid::new_v4();
        let media_dir = workspace.dir.join("media");
        fs::create_dir_all(&media_dir).expect("media dir");
        let source = temp.path().join("source.mp4");
        make_source_media(&source, 8, has_audio);
        fs::copy(&source, media_dir.join(format!("{asset_id}.mp4"))).expect("copy media");
        let asset = Asset {
            id: asset_id,
            name: "clip.mp4".into(),
            extension: "mp4".into(),
            width: 160,
            height: 90,
            frames: 200,
            has_audio,
            cuts: Vec::new(),
            samples: Vec::new(),
            external_path: None,
            workspace_rel: None,
        };
        let clip_id = Uuid::new_v4();
        let v1 = Uuid::new_v4();
        let revision = Revision {
            id: v1,
            number: 1,
            parent: None,
            actor: "test".into(),
            turn_id: Uuid::new_v4(),
            clips: vec![Clip {
                id: clip_id,
                asset_id,
                in_frame: 0,
                out_frame: 200,
                start_frame: 0,
                scale: 1.0,
                focus_x: 50,
                focus_y: 50,
                speed: 1.0,
                gain_db: 0.0,
                transition_in: None,
            }],
            rate: rate25(),
            width: 160,
            height: 90,
            frames: 200,
            focus_frame: 0,
            mix: Mix::default(),
            overlays: Vec::new(),
            captions: Vec::new(),
        };
        workspace
            .update(|project| {
                project.rate = Some(rate25());
                project.assets = vec![asset];
                project.revisions = vec![revision];
                project.current = Some(v1);
                Ok(())
            })
            .await
            .expect("seed project");
        let pid = project_id.to_string();
        let snapshot_clips = vec![serde_json::json!({
            "id": "c1",
            "sentences": [{
                "id": "s1",
                "words": words.iter().enumerate().map(|(index, _)| {
                    serde_json::json!({"id": format!("w{}", index + 1)})
                }).collect::<Vec<_>>()
            }]
        })];
        let timing_clips = vec![serde_json::json!({
            "id": "c1",
            "source_id": "assetA",
            "source_in_frame": 0,
            "source_out_frame": 200,
            "speed": 1.0,
            "timeline_start_frame": 0,
            "timeline_end_frame": 200,
            "sentences": [{
                "id": "s1",
                "words": words.iter().enumerate().map(|(index, (start, end))| {
                    serde_json::json!({
                        "id": format!("w{}", index + 1),
                        "source_start_frame": start,
                        "source_end_frame": end,
                        "timeline_start_frame": start,
                        "timeline_end_frame": end,
                    })
                }).collect::<Vec<_>>()
            }]
        })];
        let registration = serde_json::json!({
            "snapshot": {
                "snapshot_id": "idx-v1",
                "project_id": pid,
                "revision_id": "v1",
                "clips": snapshot_clips,
                "joins": [],
                "shots": []
            },
            "timing": {
                "snapshot_id": "idx-v1",
                "project_id": pid,
                "revision_id": "v1",
                "current_revision_id": "v1",
                "rate": {"num": 25, "den": 1},
                "clips": timing_clips,
                "joins": [],
                "shots": []
            },
            "asset_map": {"assetA": asset_id}
        });
        let registration = parse_speech_index_registration_body(
            &serde_json::to_vec(&registration).expect("registration json"),
        )
        .expect("parse registration");
        let current = workspace.snapshot().await;
        register_speech_index(&workspace, &current, registration).expect("register index");
        Self {
            _temp: temp,
            data_dir,
            _store: Some(store),
            workspace,
            engines: Engines::from_env(),
            project_id,
            asset_id,
            base_revision_id: v1,
        }
    }

    async fn reopen(&mut self) {
        self._store = None;
        let store = Store::open(&self.data_dir).expect("reopen store");
        self.workspace = store.get(self.project_id).await.expect("workspace after reopen");
        self._store = Some(store);
    }

    async fn remove_word(&self, request_id: &str, word: &str) -> SpeechSubmitOutcome {
        let request = serde_json::json!({
            "schema": "cutline.speech.v1",
            "project_id": self.project_id.to_string(),
            "expected_revision": "v1",
            "index_snapshot": "idx-v1",
            "request_id": request_id,
            "edits": [{"op": "remove_words", "clip": "c1", "first": word, "last_inclusive": word}],
        });
        submit_speech_edit_value(&self.workspace, &request)
            .await
            .unwrap_or_else(|error| panic!("submit: {error}"))
    }

    async fn first_seam_id(&self, revision_id: Uuid) -> String {
        let project = self.workspace.snapshot().await;
        let view = build_revision_seam_review(
            &self.workspace,
            &project,
            revision_id,
            &SeamReviewOptions::default(),
            0,
            3,
        )
        .expect("seam review");
        view.automatic_detection
            .ordered_seam_ids
            .first()
            .cloned()
            .expect("seam id")
    }

    async fn version_count(&self) -> usize {
        self.workspace.snapshot().await.revisions.len()
    }

    async fn project_bytes(&self) -> Vec<u8> {
        fs::read(self.workspace.dir.join("project.json")).expect("project.json")
    }
}

fn cache_root(workspace: &Workspace) -> PathBuf {
    workspace.dir.join("review").join("auditions")
}

fn assert_no_cache_temps(workspace: &Workspace) {
    let root = cache_root(workspace);
    if !root.exists() {
        return;
    }
    for entry in fs::read_dir(&root).unwrap().filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".tmp-") && !name.starts_with(".audition-stage-"),
            "temporary audition entry not cleaned: {name}"
        );
        if entry.path().is_dir() {
            for child in fs::read_dir(entry.path()).unwrap().filter_map(Result::ok) {
                let child_name = child.file_name().to_string_lossy().into_owned();
                assert!(
                    !child_name.starts_with(".tmp-"),
                    "temporary file not cleaned: {child_name}"
                );
            }
        }
    }
}

#[tokio::test]
async fn ab_audition_real_ffmpeg_same_seam_versions_windows_cut_marker_and_cache_reuse() {
    let fx = Fx::new("C05 A/B", &[(80, 100)]).await;
    let submitted = fx.remove_word("req-ab-base", "w1").await;
    let v2 = submitted.revision_id;
    let seam_id = fx.first_seam_id(v2).await;
    let bytes_before_preview = fx.project_bytes().await;
    let outcome = ensure_seam_audition(
        &fx.engines,
        &fx.workspace,
        v2,
        &seam_id,
        None,
    )
    .await
    .expect("ensure audition");
    let manifest = &outcome.manifest;
    assert_eq!(manifest.schema_version, "cutline.seam_audition.v1");
    assert_eq!(manifest.project_id, fx.project_id);
    assert_eq!(manifest.seam_id, seam_id);
    assert_eq!(manifest.seam_kind, SeamKind::RemoveWords);
    assert_eq!(manifest.parent_revision_id, fx.base_revision_id);
    assert_eq!(manifest.child_revision_id, v2);
    assert_eq!(manifest.parent_revision_number, 1);
    assert_eq!(manifest.child_revision_number, 2);
    assert_eq!(manifest.seam_fingerprint, manifest.seam_fingerprint);
    assert_eq!(manifest.input_fingerprint, manifest.cache_key);
    assert!(!manifest.boundary_fingerprint.is_empty());
    assert!(!manifest.adjacent_content_fingerprint.is_empty());
    assert!(!manifest.mix_fingerprint.is_empty());
    assert_eq!(manifest.context_ms, 3000);
    assert_eq!(manifest.approval.confirmed_by_human, false);
    assert_eq!(manifest.approval.listened, false);
    assert_eq!(manifest.approval.auto_marked, false);
    assert!(!outcome.cache.hit);
    assert!(outcome.cache.rebuilt);
    assert_eq!(outcome.cache.miss_reason, Some(SeamAuditionCacheMiss::Missing));
    assert_no_cache_temps(&fx.workspace);

    // A = pre-cut parent (v1), B = post-cut reviewed revision (v2); same seam
    // identity and shared input fingerprint, distinct revision fingerprints.
    assert_eq!(manifest.a.side, SeamAuditionSideLabel::A);
    assert_eq!(manifest.b.side, SeamAuditionSideLabel::B);
    assert_eq!(manifest.a.role, SeamAuditionRole::Pre);
    assert_eq!(manifest.b.role, SeamAuditionRole::Post);
    assert_eq!(manifest.a.revision_id, fx.base_revision_id);
    assert_eq!(manifest.b.revision_id, v2);
    assert_eq!(manifest.a.revision_number, 1);
    assert_eq!(manifest.b.revision_number, 2);
    assert_ne!(manifest.a.revision_fingerprint, manifest.b.revision_fingerprint);
    assert_eq!(
        manifest.a.revision_fingerprint,
        revision_content_fingerprint(&fx.workspace.snapshot().await.revision(fx.base_revision_id).unwrap())
    );
    assert_eq!(manifest.a.source_kind, "revision_preview_mix");
    assert_eq!(manifest.b.source_kind, "revision_preview_mix");
    assert!(manifest.a.audio_url.starts_with('/'));
    assert!(manifest.b.audio_url.starts_with('/'));
    assert!(manifest.a.audio_url.ends_with("/audition/a"));
    assert!(manifest.b.audio_url.ends_with("/audition/b"));
    assert_eq!(manifest.a.window_start_ms, 200);
    assert_eq!(manifest.a.window_end_ms, 6200);
    assert_eq!(manifest.a.window_duration_ms, 6000);
    assert_eq!(manifest.b.window_start_ms, 200);
    assert_eq!(manifest.b.window_end_ms, 6200);
    assert_eq!(manifest.b.window_duration_ms, 6000);
    assert!(!manifest.a.truncated_start);
    assert!(!manifest.a.truncated_end);
    assert!(!manifest.b.truncated_start);
    assert!(!manifest.b.truncated_end);
    assert_eq!(manifest.a.seam_timeline_frame, 80);
    assert_eq!(manifest.b.seam_timeline_frame, 80);
    assert_eq!(manifest.a.seam_marker_ms, 3200);
    assert_eq!(manifest.b.seam_marker_ms, 3200);
    assert_eq!(manifest.a.cut_marker_ms, 3000);
    assert_eq!(manifest.b.cut_marker_ms, 3000);
    assert_eq!(manifest.cut_identity.parent_seam_frame, 80);
    assert_eq!(manifest.cut_identity.child_seam_frame, 80);
    assert!(manifest.a.duration_ms >= 5850 && manifest.a.duration_ms <= 6150, "a duration {}", manifest.a.duration_ms);
    assert!(manifest.b.duration_ms >= 5850 && manifest.b.duration_ms <= 6150, "b duration {}", manifest.b.duration_ms);
    assert_eq!(manifest.a.codec, "aac");
    assert_eq!(manifest.a.sample_rate, 48000);
    assert_eq!(manifest.a.channels, 2);
    assert_eq!(manifest.b.codec, "aac");
    assert_eq!(manifest.b.sample_rate, 48000);
    assert_eq!(manifest.b.channels, 2);
    assert!(manifest.a.cut_marker_ms < manifest.a.duration_ms);
    assert!(manifest.b.cut_marker_ms < manifest.b.duration_ms);

    // Read actual A/B bytes; verify hash, metadata, real decode and duration.
    let (_out_a, audio_a) = load_seam_audition_audio(
        &fx.engines,
        &fx.workspace,
        v2,
        &seam_id,
        SeamAuditionSideLabel::A,
        None,
    )
    .await
    .expect("load A");
    let (_out_b, audio_b) = load_seam_audition_audio(
        &fx.engines,
        &fx.workspace,
        v2,
        &seam_id,
        SeamAuditionSideLabel::B,
        None,
    )
    .await
    .expect("load B");
    assert_eq!(audio_a.side, SeamAuditionSideLabel::A);
    assert_eq!(audio_b.side, SeamAuditionSideLabel::B);
    assert_eq!(audio_a.revision_id, fx.base_revision_id);
    assert_eq!(audio_b.revision_id, v2);
    assert_eq!(audio_a.seam_id, seam_id);
    assert_eq!(audio_a.input_fingerprint, manifest.input_fingerprint);
    assert_eq!(audio_b.input_fingerprint, manifest.input_fingerprint);
    assert_eq!(audio_a.bytes.len() as u64, manifest.a.size_bytes);
    assert_eq!(audio_b.bytes.len() as u64, manifest.b.size_bytes);
    assert_ne!(audio_a.bytes, audio_b.bytes);
    let tmp = tempfile::tempdir().unwrap();
    let a_path = tmp.path().join("a.m4a");
    let b_path = tmp.path().join("b.m4a");
    fs::write(&a_path, &audio_a.bytes).unwrap();
    fs::write(&b_path, &audio_b.bytes).unwrap();
    decode_audio(&a_path);
    decode_audio(&b_path);
    for (path, expected) in [(&a_path, manifest.a.duration_ms), (&b_path, manifest.b.duration_ms)] {
        let (codec, rate, channels, duration) = probe_audio(path);
        assert_eq!(codec, "aac");
        assert_eq!(rate, 48000);
        assert_eq!(channels, 2);
        let duration_ms = (duration * 1000.0).round() as u32;
        assert!(
            duration_ms.abs_diff(expected) <= 120,
            "probed {duration_ms}ms vs manifest {expected}ms"
        );
    }

    // Cache hit: second call performs no write and returns identical manifest.
    let project_bytes_after_first = fx.project_bytes().await;
    let cached = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("cached audition");
    assert!(cached.cache.hit);
    assert!(!cached.cache.rebuilt);
    assert_eq!(cached.cache.miss_reason, None);
    assert_eq!(cached.manifest, outcome.manifest);
    let entry_dir = cache_root(&fx.workspace).join(&manifest.cache_key);
    let b_file = entry_dir.join("b.m4a");
    let metadata_before = fs::metadata(&b_file).unwrap();
    let cache_bytes_before = fs::read(&b_file).unwrap();
    let _third = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("third cached audition");
    let metadata_after = fs::metadata(&b_file).unwrap();
    assert_eq!(metadata_before.len(), metadata_after.len());
    assert_eq!(metadata_before.modified().unwrap(), metadata_after.modified().unwrap());
    assert_eq!(fs::read(&b_file).unwrap(), cache_bytes_before);
    assert_eq!(fx.project_bytes().await, project_bytes_after_first);
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.workspace.snapshot().await.current, Some(v2));
    assert_eq!(fx.workspace.snapshot().await.turns.len(), 0);
    let _ = bytes_before_preview;

    // Missing artifact rebuilds.
    fs::remove_file(&b_file).unwrap();
    let rebuilt_missing = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("rebuild missing");
    assert!(!rebuilt_missing.cache.hit);
    assert!(rebuilt_missing.cache.rebuilt);
    assert_eq!(
        rebuilt_missing.cache.miss_reason,
        Some(SeamAuditionCacheMiss::ArtifactMissing)
    );
    assert!(b_file.is_file());
    assert_eq!(rebuilt_missing.manifest.b.artifact_sha256, manifest.b.artifact_sha256);
    assert_no_cache_temps(&fx.workspace);

    // Corrupt manifest rebuilds.
    fs::write(entry_dir.join("manifest.json"), b"not json").unwrap();
    let rebuilt_manifest = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("rebuild corrupt manifest");
    assert!(rebuilt_manifest.cache.rebuilt);
    assert_eq!(
        rebuilt_manifest.cache.miss_reason,
        Some(SeamAuditionCacheMiss::ManifestCorrupt)
    );
    assert_no_cache_temps(&fx.workspace);

    // Valid JSON manifest with a tampered checksum is rejected and rebuilt.
    let manifest_path = entry_dir.join("manifest.json");
    let mut manifest_value: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest_value["checksum"] = serde_json::json!("0".repeat(64));
    fs::write(&manifest_path, serde_json::to_vec(&manifest_value).unwrap()).unwrap();
    let rebuilt_checksum = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("rebuild tampered checksum");
    assert!(rebuilt_checksum.cache.rebuilt);
    assert_eq!(
        rebuilt_checksum.cache.miss_reason,
        Some(SeamAuditionCacheMiss::ManifestChecksumMismatch)
    );
    assert_no_cache_temps(&fx.workspace);

    // Corrupt same-size artifact fails hash check and rebuilds.
    let mut corrupted = fs::read(&b_file).unwrap();
    let len = corrupted.len();
    corrupted[0] ^= 0xFF;
    corrupted[len / 2] ^= 0xFF;
    fs::write(&b_file, &corrupted).unwrap();
    let rebuilt_artifact = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("rebuild corrupt artifact");
    assert!(rebuilt_artifact.cache.rebuilt);
    assert_eq!(
        rebuilt_artifact.cache.miss_reason,
        Some(SeamAuditionCacheMiss::ArtifactCorrupt)
    );
    let repaired = fs::read(&b_file).unwrap();
    decode_audio(&b_file);
    assert_eq!(
        cutline::session::publish::sha256_hex(&repaired),
        rebuilt_artifact.manifest.b.artifact_sha256
    );
    assert_no_cache_temps(&fx.workspace);

    // Delete the whole entry directory: rebuilt from empty cache root.
    fs::remove_dir_all(&entry_dir).unwrap();
    let rebuilt_dir = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("rebuild missing entry");
    assert!(rebuilt_dir.cache.rebuilt);
    assert_eq!(
        rebuilt_dir.cache.miss_reason,
        Some(SeamAuditionCacheMiss::Missing)
    );
    assert_no_cache_temps(&fx.workspace);
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.workspace.snapshot().await.revisions.len(), 2);
    let _ = &fx.asset_id;
}

#[tokio::test]
async fn boundary_windows_are_really_trimmed_at_start_and_end() {
    // Seam at frame 5 (200ms): there is not 3s before it; extend only up to
    // 3s after the seam, never pad or shift to fake a full 6s clip.
    let fx_start = Fx::new("C05 开头截短", &[(5, 20)]).await;
    let submitted = fx_start.remove_word("req-start-trim", "w1").await;
    let v2_start = submitted.revision_id;
    let seam_start = fx_start.first_seam_id(v2_start).await;
    let outcome_start = ensure_seam_audition(
        &fx_start.engines,
        &fx_start.workspace,
        v2_start,
        &seam_start,
        None,
    )
    .await
    .expect("start boundary audition");
    assert_eq!(outcome_start.manifest.a.window_start_ms, 0);
    assert_eq!(outcome_start.manifest.a.window_end_ms, 3200);
    assert_eq!(outcome_start.manifest.a.window_duration_ms, 3200);
    assert_eq!(outcome_start.manifest.a.cut_marker_ms, 200);
    assert_eq!(outcome_start.manifest.a.seam_marker_ms, 200);
    assert!(outcome_start.manifest.a.truncated_start);
    assert!(!outcome_start.manifest.a.truncated_end);
    assert_eq!(outcome_start.manifest.b.window_start_ms, 0);
    assert_eq!(outcome_start.manifest.b.window_end_ms, 3200);
    assert_eq!(outcome_start.manifest.b.window_duration_ms, 3200);
    assert_eq!(outcome_start.manifest.b.cut_marker_ms, 200);
    assert!(outcome_start.manifest.b.truncated_start);
    assert!(!outcome_start.manifest.b.truncated_end);
    assert!(outcome_start.manifest.a.duration_ms >= 3050 && outcome_start.manifest.a.duration_ms <= 3350);
    assert!(outcome_start.manifest.b.duration_ms >= 3050 && outcome_start.manifest.b.duration_ms <= 3350);
    let (_, bytes_a) = load_seam_audition_audio(
        &fx_start.engines,
        &fx_start.workspace,
        v2_start,
        &seam_start,
        SeamAuditionSideLabel::A,
        None,
    )
    .await
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let a_path = tmp.path().join("start-a.m4a");
    fs::write(&a_path, &bytes_a.bytes).unwrap();
    decode_audio(&a_path);
    let (_, _, _, duration) = probe_audio(&a_path);
    assert!((duration - 3.2).abs() <= 0.15, "start A duration {duration}");

    // Seam near the end (frame 170 = 6800ms): no 3s after; trim real end.
    let fx_end = Fx::new("C05 结尾截短", &[(170, 190)]).await;
    let submitted = fx_end.remove_word("req-end-trim", "w1").await;
    let v2_end = submitted.revision_id;
    let seam_end = fx_end.first_seam_id(v2_end).await;
    let outcome_end = ensure_seam_audition(
        &fx_end.engines,
        &fx_end.workspace,
        v2_end,
        &seam_end,
        None,
    )
    .await
    .expect("end boundary audition");
    assert_eq!(outcome_end.manifest.a.window_start_ms, 3800);
    assert_eq!(outcome_end.manifest.a.window_end_ms, 8000);
    assert_eq!(outcome_end.manifest.a.window_duration_ms, 4200);
    assert_eq!(outcome_end.manifest.a.cut_marker_ms, 3000);
    assert!(!outcome_end.manifest.a.truncated_start);
    assert!(outcome_end.manifest.a.truncated_end);
    assert_eq!(outcome_end.manifest.b.window_start_ms, 3800);
    assert_eq!(outcome_end.manifest.b.window_end_ms, 7200);
    assert_eq!(outcome_end.manifest.b.window_duration_ms, 3400);
    assert_eq!(outcome_end.manifest.b.cut_marker_ms, 3000);
    assert!(!outcome_end.manifest.b.truncated_start);
    assert!(outcome_end.manifest.b.truncated_end);
    assert!(outcome_end.manifest.a.window_duration_ms < 6000);
    assert!(outcome_end.manifest.b.window_duration_ms < 6000);
    let (_, bytes_b) = load_seam_audition_audio(
        &fx_end.engines,
        &fx_end.workspace,
        v2_end,
        &seam_end,
        SeamAuditionSideLabel::B,
        None,
    )
    .await
    .unwrap();
    let b_path = tmp.path().join("end-b.m4a");
    fs::write(&b_path, &bytes_b.bytes).unwrap();
    decode_audio(&b_path);
    let (_, _, _, duration_b) = probe_audio(&b_path);
    assert!((duration_b - 3.4).abs() <= 0.15, "end B duration {duration_b}");
    assert_eq!(fx_end.version_count().await, 2);
}

#[tokio::test]
async fn cache_key_invalidates_on_mix_boundary_and_adjacent_content_changes() {
    let fx = Fx::new("C05 缓存失效", &[(80, 100)]).await;
    let submitted = fx.remove_word("req-cache-base", "w1").await;
    let v2 = submitted.revision_id;
    let seam_id = fx.first_seam_id(v2).await;
    let first = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("first audition");
    let key0 = first.manifest.cache_key.clone();
    let old_b_hash = first.manifest.b.artifact_sha256.clone();
    let old_a_hash = first.manifest.a.artifact_sha256.clone();

    // 1) Mix change: parent A unchanged, child B mix changes -> new cache key,
    // new mix fingerprint and newly rendered B audio.
    let preview_b = fx.workspace.revision_dir(v2).join("preview.mp4");
    fx.workspace
        .update(|project| {
            let revision = project
                .revisions
                .iter_mut()
                .find(|revision| revision.id == v2)
                .expect("v2");
            revision.mix.source_gain_db = -9.0;
            project.set_preview_state(v2, PreviewState::Saved)?;
            Ok(())
        })
        .await
        .expect("mutate mix");
    if preview_b.exists() {
        fs::remove_file(&preview_b).unwrap();
    }
    let mixed = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("mixed audition");
    let key1 = mixed.manifest.cache_key.clone();
    assert_ne!(key1, key0);
    assert_ne!(mixed.manifest.mix_fingerprint, first.manifest.mix_fingerprint);
    assert_eq!(mixed.manifest.a.mix_fingerprint, first.manifest.a.mix_fingerprint);
    assert_ne!(mixed.manifest.b.mix_fingerprint, first.manifest.b.mix_fingerprint);
    assert_ne!(mixed.manifest.b.artifact_sha256, old_b_hash);
    assert_eq!(mixed.manifest.a.artifact_sha256, old_a_hash);
    assert!(mixed.cache.rebuilt);
    let mixed_tmp = tempfile::tempdir().unwrap();
    let mixed_b = mixed_tmp.path().join("mix-b.m4a");
    let (_, audio_mixed_b) = load_seam_audition_audio(
        &fx.engines,
        &fx.workspace,
        v2,
        &seam_id,
        SeamAuditionSideLabel::B,
        None,
    )
    .await
    .unwrap();
    fs::write(&mixed_b, &audio_mixed_b.bytes).unwrap();
    decode_audio(&mixed_b);
    assert_no_cache_temps(&fx.workspace);

    // 2) Boundary change: shift child seam boundary/timeline and total frames.
    fx.workspace
        .update(|project| {
            let revision = project
                .revisions
                .iter_mut()
                .find(|revision| revision.id == v2)
                .expect("v2");
            let left_out = revision.clips[0].out_frame;
            assert_eq!(left_out, 80);
            revision.clips[0].out_frame = 70;
            revision.clips[1].start_frame = 70;
            revision.frames = 170;
            project.set_preview_state(v2, PreviewState::Saved)?;
            Ok(())
        })
        .await
        .expect("mutate boundary");
    if preview_b.exists() {
        fs::remove_file(&preview_b).unwrap();
    }
    let boundary = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("boundary audition");
    let key2 = boundary.manifest.cache_key.clone();
    assert_ne!(key2, key1);
    assert_ne!(boundary.manifest.boundary_fingerprint, mixed.manifest.boundary_fingerprint);
    assert_eq!(boundary.manifest.b.seam_timeline_frame, 70);
    assert_eq!(boundary.manifest.b.seam_marker_ms, 2800);
    assert_eq!(boundary.manifest.b.window_start_ms, 0);
    assert_eq!(boundary.manifest.b.window_end_ms, 5800);
    assert_eq!(boundary.manifest.b.window_duration_ms, 5800);
    assert_eq!(boundary.manifest.b.cut_marker_ms, 2800);
    assert!(boundary.cache.rebuilt);
    assert_no_cache_temps(&fx.workspace);

    // 3) Adjacent content change (same seam source gap, same child seam frame):
    // changing neighboring clip properties still invalidates the key/cache and
    // re-renders through the preview worker.
    fx.workspace
        .update(|project| {
            let revision = project
                .revisions
                .iter_mut()
                .find(|revision| revision.id == v2)
                .expect("v2");
            revision.clips[0].scale = 1.25;
            project.set_preview_state(v2, PreviewState::Saved)?;
            Ok(())
        })
        .await
        .expect("mutate adjacent clip");
    if preview_b.exists() {
        fs::remove_file(&preview_b).unwrap();
    }
    let adjacent = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("adjacent audition");
    assert_ne!(adjacent.manifest.cache_key, key2);
    assert_ne!(
        adjacent.manifest.adjacent_content_fingerprint,
        boundary.manifest.adjacent_content_fingerprint
    );
    assert_eq!(
        adjacent.manifest.b.seam_timeline_frame,
        boundary.manifest.b.seam_timeline_frame
    );
    assert!(adjacent.cache.rebuilt);
    assert_no_cache_temps(&fx.workspace);
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.workspace.snapshot().await.current, Some(v2));
}

#[tokio::test]
async fn no_audio_and_missing_media_fail_explicitly_without_fake_files_or_temp_leaks() {
    let fx_no_audio = Fx::new_with_audio("C05 无音频试听", &[(80, 100)], false).await;
    let submitted = fx_no_audio.remove_word("req-noaudio", "w1").await;
    let v2 = submitted.revision_id;
    let seam_id = fx_no_audio.first_seam_id(v2).await;
    let error = ensure_seam_audition(
        &fx_no_audio.engines,
        &fx_no_audio.workspace,
        v2,
        &seam_id,
        None,
    )
    .await
    .expect_err("no audio must fail");
    assert_eq!(error.code, ReviewErrorCode::NoAudio);
    assert_eq!(error.context["reason"], "audition_no_audio");
    assert_eq!(error.context["side"], "a");
    let root = cache_root(&fx_no_audio.workspace);
    let mut audio_files = 0usize;
    if root.exists() {
        for entry in fs::read_dir(&root).unwrap().filter_map(Result::ok) {
            if entry.path().is_file() && entry.file_name().to_string_lossy().ends_with(".m4a") {
                audio_files += 1;
            }
            if entry.path().is_dir() {
                for child in fs::read_dir(entry.path()).unwrap().filter_map(Result::ok) {
                    if child.file_name().to_string_lossy().ends_with(".m4a") {
                        audio_files += 1;
                    }
                }
            }
        }
    }
    assert_eq!(audio_files, 0, "no fake audio file may be produced");
    assert_no_cache_temps(&fx_no_audio.workspace);

    let project = fx_no_audio.workspace.snapshot().await;
    let view = build_revision_seam_review(
        &fx_no_audio.workspace,
        &project,
        v2,
        &SeamReviewOptions::default(),
        0,
        3,
    )
    .expect("text report");
    assert!(view.missing_inputs.iter().any(|item| item.code == MissingInputCode::AudioUnavailable));
    assert!(view.text_evidence.contains("top_risks"));
    assert!(!view.manual_judgment.confirmed_by_human);
    assert_eq!(view.automatic_detection.summary.total_seams, 1);

    // Missing source media before preview exists: explicit structured failure.
    let fx_missing = Fx::new("C05 缺媒体试听", &[(80, 100)]).await;
    let submitted = fx_missing.remove_word("req-missing", "w1").await;
    let v2_missing = submitted.revision_id;
    let seam_missing = fx_missing.first_seam_id(v2_missing).await;
    let source_path = fx_missing
        .workspace
        .source_path(&fx_missing.workspace.snapshot().await.asset(fx_missing.asset_id).unwrap().clone());
    fs::remove_file(&source_path).unwrap();
    let error = ensure_seam_audition(
        &fx_missing.engines,
        &fx_missing.workspace,
        v2_missing,
        &seam_missing,
        None,
    )
    .await
    .expect_err("missing media must fail");
    assert!(
        matches!(error.code, ReviewErrorCode::MediaMissing | ReviewErrorCode::PreviewFailed),
        "unexpected error: {error:?}"
    );
    assert!(
        error.context["reason"] == "audition_media_missing"
            || error.context["reason"] == "audition_preview_failed",
        "{error:?}"
    );
    let root = cache_root(&fx_missing.workspace);
    if root.exists() {
        for entry in fs::read_dir(&root).unwrap().filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(".audition-stage-"), "stage temp leaked: {name}");
            if entry.path().is_dir() {
                assert!(!entry.path().join("a.m4a").exists());
                assert!(!entry.path().join("b.m4a").exists());
                assert!(!entry.path().join("manifest.json").exists());
            }
        }
    }
    assert_no_cache_temps(&fx_missing.workspace);
    assert_eq!(fx_missing.version_count().await, 2);
    assert_eq!(fx_missing.workspace.snapshot().await.current, Some(v2_missing));
    assert_eq!(fx_no_audio.version_count().await, 2);
}

// ---------------------------------------------------------------------------
// C04 natural pause seam bridge
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct AudioWordSpec {
    text: String,
    start_frame: i64,
    end_frame: i64,
    confidence: f32,
}

#[derive(Clone)]
struct AudioPauseSpec {
    start_frame: i64,
    end_frame: i64,
    confidence: f32,
}

fn frame_ms(frame: i64, rate: Rate) -> u32 {
    ((frame as f64) * 1000.0 * f64::from(rate.den) / f64::from(rate.num)).round() as u32
}

fn boundary_ms(target_frame: i64, rate: Rate, total_frames: i64) -> u32 {
    if target_frame <= 0 {
        return 0;
    }
    if target_frame >= total_frames {
        return ((total_frames as f64 / rate.native_fps()) * 1000.0).round() as u32;
    }
    let center = ((target_frame as f64) * 1000.0 * f64::from(rate.den) / f64::from(rate.num))
        .round() as i64;
    for delta in -4..=4 {
        let candidate = center + delta;
        if candidate <= 0 {
            continue;
        }
        let ms = candidate as u32;
        let frame = ((f64::from(ms) / 1000.0) * rate.native_fps()).round() as i64;
        if frame.clamp(0, total_frames) == target_frame {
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

fn clip_to_window(window: SourceSpan, span: SourceSpan) -> Option<SourceSpan> {
    let start_ms = window.start_ms.max(span.start_ms);
    let end_ms = window.end_ms.min(span.end_ms);
    (start_ms < end_ms).then(|| SourceSpan::new(start_ms, end_ms))
}

#[allow(clippy::too_many_arguments)]
fn build_audio_windows(
    source_id: &str,
    rate: Rate,
    total_frames: i64,
    window_ms: u32,
    overlap_ms: u32,
    words: &[AudioWordSpec],
    pauses: &[AudioPauseSpec],
) -> WindowedTranscriptInput {
    let duration_ms = frame_ms(total_frames, rate).max(1);
    let plan = plan_windows(&WindowPlanRequest {
        duration_ms,
        window_ms,
        overlap_ms,
    })
    .expect("audio window plan");
    let mut windows = Vec::new();
    for planned in &plan.windows {
        let mut window = AnalysisWindow {
            window_id: planned.window_id.clone(),
            span: planned.span,
            engine: Some("fixture-asr".into()),
            model: Some("zh-align-v1".into()),
            language: Some("zh".into()),
            words: Vec::new(),
            segments: Vec::new(),
            events: Vec::new(),
        };
        for word in words {
            let start_ms = frame_ms(word.start_frame, rate);
            let end_ms = frame_ms(word.end_frame, rate).max(start_ms + 1).min(duration_ms);
            let span = SourceSpan::new(start_ms, end_ms);
            if let Some(clipped) = clip_to_window(planned.span, span) {
                window.words.push(WindowWord {
                    text: word.text.clone(),
                    span: clipped,
                    confidence: Some(word.confidence),
                });
            }
        }
        for pause in pauses {
            let start_ms = frame_ms(pause.start_frame, rate);
            let end_ms = frame_ms(pause.end_frame, rate).max(start_ms + 1).min(duration_ms);
            let span = SourceSpan::new(start_ms, end_ms);
            if let Some(clipped) = clip_to_window(planned.span, span) {
                window.events.push(WindowEvent {
                    kind: EventKind::Pause,
                    span: clipped,
                    confidence: Some(pause.confidence),
                });
            }
        }
        windows.push(window);
    }
    WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: source_id.to_string(),
        duration_ms,
        windows,
    }
}

async fn write_verified_cache(
    workspace: &Workspace,
    asset: &Asset,
    rate: Rate,
    config: &LocalBackendConfig,
    transcript: &Transcript,
) {
    let binding = SourceBindingInput::for_asset(asset.id);
    let identity = TranscriptIdentity::resolve(
        &workspace.source_path(asset),
        rate,
        asset.frames,
        Some("zh"),
        &binding,
        &TranscribePolicy::local_only(),
        config,
        None,
        &CancellationToken::new(),
    )
    .await
    .expect("resolve transcript identity");
    write_verified_transcript(
        &workspace.asset_transcript_path(asset.id),
        identity.key(),
        transcript,
    )
    .await
    .expect("write verified transcript");
}

#[tokio::test]
async fn c04_natural_pause_seam_is_reported_and_auditioned_with_real_media() {
    let temp = tempfile::tempdir().unwrap();
    let data_dir = temp.path().join("data");
    let store = Store::open(&data_dir).unwrap();
    let created = store.create("C05 C04 停顿接缝".into()).await.unwrap();
    let project_id = created.id;
    let workspace = store.get(project_id).await.unwrap();
    let rate = rate25();
    let asset_id = Uuid::new_v4();
    let media_dir = workspace.dir.join("media");
    fs::create_dir_all(&media_dir).unwrap();
    let source_media = temp.path().join("source24.mp4");
    make_source_media(&source_media, 24, true);
    fs::copy(&source_media, media_dir.join(format!("{asset_id}.mp4"))).unwrap();
    let asset = Asset {
        id: asset_id,
        name: "clip24.mp4".into(),
        extension: "mp4".into(),
        width: 160,
        height: 90,
        frames: 600,
        has_audio: true,
        cuts: Vec::new(),
        samples: Vec::new(),
        external_path: None,
        workspace_rel: None,
    };
    let clip_id = Uuid::new_v4();
    let v1 = Uuid::new_v4();
    let revision = Revision {
        id: v1,
        number: 1,
        parent: None,
        actor: "test".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![Clip {
            id: clip_id,
            asset_id,
            in_frame: 0,
            out_frame: 600,
            start_frame: 0,
            scale: 1.0,
            focus_x: 50,
            focus_y: 50,
            speed: 1.0,
            gain_db: 0.0,
            transition_in: None,
        }],
        rate,
        width: 160,
        height: 90,
        frames: 600,
        focus_frame: 0,
        mix: Mix::default(),
        overlays: Vec::new(),
        captions: Vec::new(),
    };
    workspace
        .update(|project| {
            project.rate = Some(rate);
            project.assets = vec![asset.clone()];
            project.revisions = vec![revision];
            project.current = Some(v1);
            Ok(())
        })
        .await
        .unwrap();

    let model = temp.path().join("fake-model.bin");
    fs::write(&model, b"model-v1").unwrap();
    let config = LocalBackendConfig {
        python: None,
        whisper_cpp: Some(PathBuf::from("/nonexistent/fake-whisper-cli")),
        openai_whisper: None,
        whisper_model: Some(model.to_string_lossy().into_owned()),
        model_version_override: Some("fake-model-v1".into()),
        params: BTreeMap::new(),
    };
    let s1 = segment_spec(
        rate,
        600,
        1,
        20,
        60,
        "开场",
        &[(20, 40, "开场"), (40, 60, "白")],
    );
    let s2 = segment_spec(
        rate,
        600,
        2,
        200,
        260,
        "这个功能这个功能好",
        &[
            (200, 212, "这个"),
            (212, 224, "功能"),
            (224, 236, "这个"),
            (236, 248, "功能"),
            (248, 260, "好"),
        ],
    );
    let s3 = segment_spec(
        rate,
        600,
        3,
        400,
        468,
        "结束语",
        &[(400, 420, "结束"), (420, 468, "语")],
    );
    let transcript = Transcript {
        engine: "whisper-cli".into(),
        language: Some("zh".into()),
        duration_ms: 24_000,
        segments: vec![s1.clone(), s2.clone(), s3.clone()],
    };
    write_verified_cache(&workspace, &asset, rate, &config, &transcript).await;
    let build_request = SpeechIndexBuildRequest {
        snapshot_id: "idx-natural-v1".into(),
        project_id,
        revision: "v1".into(),
        language: Some("zh".into()),
        policy: TranscribePolicy::local_only(),
        backend: config.clone(),
    };
    let built = build_speech_index_from_revision(
        &workspace,
        &build_request,
        None,
        &CancellationToken::new(),
    )
    .await
    .expect("build index");
    register_built_speech_index(&workspace, built.clone()).expect("register built index");
    let mut audio_words = Vec::new();
    for segment in [&s1, &s2, &s3] {
        for word in &segment.words {
            audio_words.push(AudioWordSpec {
                text: word.word.clone(),
                start_frame: word.start_frame,
                end_frame: word.end_frame,
                confidence: 0.96,
            });
        }
    }
    let audio_windows = build_audio_windows(
        &asset_id.to_string(),
        rate,
        600,
        5_000,
        1_000,
        &audio_words,
        &[
            AudioPauseSpec {
                start_frame: 80,
                end_frame: 140,
                confidence: 0.96,
            },
            AudioPauseSpec {
                start_frame: 320,
                end_frame: 372,
                confidence: 0.96,
            },
        ],
    );
    let mut sentence_ids = Vec::new();
    for clip in &built.snapshot.clips {
        for sentence in &clip.sentences {
            sentence_ids.push(sentence.id.clone());
        }
    }
    let request = NaturalAnalysisRequest {
        project_id,
        expected_revision: "v1".into(),
        index_snapshot: "idx-natural-v1".into(),
        mode: SpeechRhythmMode::Natural,
        audio_windows: vec![audio_windows],
        recording_demo_ranges: Vec::new(),
        protected_ranges: Vec::new(),
        speaker_profiles: vec![SpeechSpeakerProfile {
            speaker_id: "speaker-main".into(),
            sentence_ids,
            median_pause_frames: 12,
            p90_pause_frames: 20,
            min_breath_frames: Some(5),
            natural_keep_ratio: None,
            tight_keep_ratio: None,
            preserve_keep_ratio: None,
            confidence: Some(0.98),
        }],
        pause_contexts: Vec::new(),
        policy: SpeechRhythmPolicy::default(),
    };
    let analysis = analyze_natural_speech(&workspace, request)
        .await
        .expect("natural analysis");
    let pause = analysis
        .record
        .adopted_pause_candidates
        .iter()
        .find(|candidate| candidate.pause_id.contains("-80-140"))
        .expect("pause candidate")
        .clone();
    let applied = apply_pause_candidate(
        &workspace,
        PauseCandidateApplyRequest {
            project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-natural-v1".into(),
            request_id: "req-natural-pause".into(),
            candidate_id: pause.candidate_id.clone(),
        },
    )
    .await
    .expect("apply pause candidate");
    let v2 = applied.revision_id;
    let seam = applied.pause_seam.expect("pause seam");
    let project = workspace.snapshot().await;
    let view = build_revision_seam_review(
        &workspace,
        &project,
        v2,
        &SeamReviewOptions::default(),
        0,
        3,
    )
    .expect("natural seam report");
    assert_eq!(view.automatic_detection.summary.total_seams, 1);
    let seam_id = view.automatic_detection.ordered_seam_ids[0].clone();
    assert_eq!(view.automatic_detection.seams[0].kind, SeamKind::PauseTrim);
    assert_eq!(
        view.automatic_detection.seams[0].evidence.removed_source_range,
        Some(SeamFrameRange::new(
            seam.removed_source_range.start_frame,
            seam.removed_source_range.end_frame
        ))
    );
    assert!(!view.manual_judgment.confirmed_by_human);
    let engines = Engines::from_env();
    let outcome = ensure_seam_audition(&engines, &workspace, v2, &seam_id, None)
        .await
        .expect("natural seam audition");
    assert_eq!(outcome.manifest.seam_kind, SeamKind::PauseTrim);
    assert_eq!(outcome.manifest.parent_revision_id, v1);
    assert_eq!(outcome.manifest.child_revision_id, v2);
    assert_eq!(outcome.manifest.a.revision_id, v1);
    assert_eq!(outcome.manifest.b.revision_id, v2);
    assert!(outcome.manifest.a.window_duration_ms > 0);
    assert!(outcome.manifest.b.window_duration_ms > 0);
    assert!(outcome.manifest.b.duration_ms > 0);
    let tmp = tempfile::tempdir().unwrap();
    let b_path = tmp.path().join("natural-b.m4a");
    let (_, audio_b) = load_seam_audition_audio(
        &engines,
        &workspace,
        v2,
        &seam_id,
        SeamAuditionSideLabel::B,
        None,
    )
    .await
    .expect("natural B audio");
    fs::write(&b_path, &audio_b.bytes).unwrap();
    decode_audio(&b_path);
    let (codec, rate_hz, channels, _) = probe_audio(&b_path);
    assert_eq!(codec, "aac");
    assert_eq!(rate_hz, 48000);
    assert_eq!(channels, 2);

    // Round 3: an unrelated ordinary split before the natural-pause seam must
    // project the same PauseTrim seam with updated instance geometry.
    let v3 = ordinary_remove_range(
        &workspace,
        &engines,
        project_id,
        "req-natural-drift",
        &v2.to_string(),
        10,
        20,
    )
    .await;
    let project_v3 = workspace.snapshot().await;
    let v3_view = build_revision_seam_review(
        &workspace,
        &project_v3,
        v3,
        &SeamReviewOptions::default(),
        0,
        3,
    )
    .expect("projected natural report");
    assert_eq!(v3_view.automatic_detection.summary.total_seams, 1);
    let initial_frame = view.automatic_detection.seams[0].timeline_frame;
    let removed_start = seam.removed_source_range.start_frame;
    let v3_seam = &v3_view.automatic_detection.seams[0];
    assert_eq!(v3_seam.seam_id, seam_id);
    assert_eq!(v3_seam.kind, SeamKind::PauseTrim);
    assert_eq!(v3_seam.timeline_frame, initial_frame - 10);
    assert_eq!(
        v3_seam.evidence.removed_source_range,
        Some(SeamFrameRange::new(
            seam.removed_source_range.start_frame,
            seam.removed_source_range.end_frame
        ))
    );
    let v3_rev = project_v3.revision(v3).unwrap();
    let v3_left = v3_rev
        .clips
        .iter()
        .find(|clip| Some(clip.id.to_string().as_str()) == v3_seam.left_clip.as_deref())
        .expect("projected natural left clip");
    assert_eq!((v3_left.in_frame, v3_left.out_frame), (20, removed_start));
    assert_eq!(v3_left.start_frame + v3_left.duration(), initial_frame - 10);

    // Round 3: index document actual content (not just snapshot_id) is part of
    // the review content fingerprint. Mutate the valid document body and
    // recompute its checksum while keeping the same snapshot_id.
    let v1_report0 = build_revision_seam_review(
        &workspace,
        &project_v3,
        v1,
        &SeamReviewOptions::default(),
        0,
        3,
    )
    .expect("v1 report before doc mutation");
    assert_eq!(v1_report0.snapshot_id.as_deref(), Some("idx-natural-v1"));
    let fp0 = v1_report0.content_fingerprint.clone();
    let prior_options = |fp: &str| SeamReviewOptions {
        audio: None,
        prior_review: Some(SeamPriorReviewInput {
            confirmed_by_human: true,
            human_verified: true,
            listened: true,
            real_vote_count: 1,
            reviewed_revision: Some(v1.to_string()),
            reviewer: None,
            notes: None,
        }),
        prior_review_fingerprint: Some(fp.to_owned()),
        generated_for: None,
    };
    let matched = build_revision_seam_review(&workspace, &project_v3, v1, &prior_options(&fp0), 0, 3)
        .expect("matched v1 prior");
    assert!(matched.manual_judgment.confirmed_by_human);
    rewrite_speech_document_text(&workspace, "idx-natural-v1", "第3轮文稿内容变更");
    let v1_report1 = build_revision_seam_review(
        &workspace,
        &project_v3,
        v1,
        &SeamReviewOptions::default(),
        0,
        3,
    )
    .expect("v1 report after doc mutation");
    assert_eq!(v1_report1.snapshot_id.as_deref(), Some("idx-natural-v1"));
    assert_ne!(v1_report1.content_fingerprint, fp0);
    let stale = build_revision_seam_review(&workspace, &project_v3, v1, &prior_options(&fp0), 0, 3)
        .expect("stale v1 prior after doc mutation");
    assert!(!stale.manual_judgment.confirmed_by_human);
    assert!(stale.manual_judgment.stale);
    assert_eq!(stale.manual_judgment.fingerprint_status, "fingerprint_mismatch");
    let fresh_fp = v1_report1.content_fingerprint.clone();
    let fresh = build_revision_seam_review(
        &workspace,
        &project_v3,
        v1,
        &prior_options(&fresh_fp),
        0,
        3,
    )
    .expect("fresh v1 prior after doc mutation");
    assert!(fresh.manual_judgment.confirmed_by_human);
    assert!(!fresh.manual_judgment.stale);

    // Round 4: matching natural-analysis sidecar actual content is part of the
    // review content fingerprint as well.
    let analysis_id = rewrite_natural_analysis_digest(&workspace, "natural-digest-r4-changed");
    assert!(!analysis_id.is_empty());
    let v1_report2 = build_revision_seam_review(
        &workspace,
        &project_v3,
        v1,
        &SeamReviewOptions::default(),
        0,
        3,
    )
    .expect("v1 report after natural analysis mutation");
    assert_ne!(v1_report2.content_fingerprint, fresh_fp);
    let stale_analysis = build_revision_seam_review(
        &workspace,
        &project_v3,
        v1,
        &prior_options(&fresh_fp),
        0,
        3,
    )
    .expect("stale prior after natural analysis mutation");
    assert!(!stale_analysis.manual_judgment.confirmed_by_human);
    assert!(stale_analysis.manual_judgment.stale);
    assert_eq!(
        stale_analysis.manual_judgment.fingerprint_status,
        "fingerprint_mismatch"
    );
    let fresh_analysis_fp = v1_report2.content_fingerprint.clone();
    let fresh_analysis = build_revision_seam_review(
        &workspace,
        &project_v3,
        v1,
        &prior_options(&fresh_analysis_fp),
        0,
        3,
    )
    .expect("fresh prior after natural analysis mutation");
    assert!(fresh_analysis.manual_judgment.confirmed_by_human);
    let _ = (&workspace, &store, &project_id);
}

// ---------------------------------------------------------------------------
// C05 第 2 轮返工回归：多实例、内容绑定、残余缺口、别名、恢复、清单完整性
// ---------------------------------------------------------------------------

fn trial_request(
    fx: &Fx,
    seam_id: &str,
    request_id: &str,
    source_range: Option<(i64, i64)>,
) -> SafeCorrectionTrialRequest {
    SafeCorrectionTrialRequest {
        project_id: fx.project_id,
        expected_revision: "v2".into(),
        seam_id: seam_id.to_owned(),
        request_id: request_id.to_owned(),
        candidate: SafeCorrectionCandidate {
            candidate_id: "restore-1".into(),
            kind: SafeCorrectionCandidateKind::RestoreRemovedRange,
            source_range: source_range.map(|(start, end)| SeamFrameRange::new(start, end)),
        },
        scope: SafeCorrectionScope {
            approved: true,
            allowed_candidate_ids: vec!["restore-1".into()],
            max_attempts: 1,
            max_changed_frames: 100,
        },
        audio: None,
    }
}

fn trial_request_at(
    fx: &Fx,
    seam_id: &str,
    request_id: &str,
    expected_revision: &str,
    source_range: Option<(i64, i64)>,
) -> SafeCorrectionTrialRequest {
    SafeCorrectionTrialRequest {
        project_id: fx.project_id,
        expected_revision: expected_revision.to_owned(),
        seam_id: seam_id.to_owned(),
        request_id: request_id.to_owned(),
        candidate: SafeCorrectionCandidate {
            candidate_id: "restore-1".into(),
            kind: SafeCorrectionCandidateKind::RestoreRemovedRange,
            source_range: source_range.map(|(start, end)| SeamFrameRange::new(start, end)),
        },
        scope: SafeCorrectionScope {
            approved: true,
            allowed_candidate_ids: vec!["restore-1".into()],
            max_attempts: 1,
            max_changed_frames: 100,
        },
        audio: None,
    }
}

async fn ordinary_remove_range(
    workspace: &Workspace,
    engines: &Engines,
    project_id: Uuid,
    request_id: &str,
    expected_revision: &str,
    start_frame: i64,
    end_frame: i64,
) -> Uuid {
    let provider = Provider::from_env().expect("default provider");
    let input = json!({
        "project_id": project_id.to_string(),
        "request_id": request_id,
        "expected_revision": expected_revision,
        "operations": [{
            "op": "remove_range",
            "start_frame": start_frame,
            "end_frame": end_frame
        }],
        "proof": "none",
        "compact": true,
    });
    let outcome = submit_edit_with_options(
        workspace,
        engines,
        &provider,
        &input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .unwrap_or_else(|error| panic!("ordinary remove_range failed: {error:?}"));
    assert!(outcome.commit.committed);
    outcome.commit.revision_id
}

fn prior_review(v2: Uuid, revision: &str) -> SeamPriorReviewInput {
    let _ = v2;
    SeamPriorReviewInput {
        confirmed_by_human: true,
        human_verified: true,
        listened: true,
        real_vote_count: 1,
        reviewed_revision: Some(revision.to_owned()),
        reviewer: None,
        notes: None,
    }
}

#[tokio::test]
async fn prior_review_binds_content_fingerprint_and_normalizes_fixed_alias() {
    let fx = Fx::new("C05 反馈失效", &[(80, 100)]).await;
    let v2 = fx.remove_word("req-prior-base", "w1").await.revision_id;
    let project = fx.workspace.snapshot().await;
    let plain_options = SeamReviewOptions::default();
    let initial = build_revision_seam_review(
        &fx.workspace,
        &project,
        v2,
        &plain_options,
        0,
        3,
    )
    .expect("initial report");
    let fp0 = initial.content_fingerprint.clone();
    assert!(!fp0.is_empty());
    assert_eq!(initial.manual_judgment.fingerprint_status, "no_prior_review");
    assert!(!initial.manual_judgment.fingerprint_bound);

    // Missing content fingerprint => stale/unconfirmed even for matching UUID.
    let missing_fp_options = SeamReviewOptions {
        prior_review: Some(prior_review(v2, &v2.to_string())),
        ..Default::default()
    };
    let missing_fp = build_revision_seam_review(
        &fx.workspace,
        &project,
        v2,
        &missing_fp_options,
        0,
        3,
    )
    .expect("missing fp report");
    assert!(!missing_fp.manual_judgment.confirmed_by_human);
    assert!(missing_fp.manual_judgment.stale);
    assert_eq!(missing_fp.manual_judgment.fingerprint_status, "missing_fingerprint");

    // Matching UUID + fingerprint confirms.
    let matched_options = SeamReviewOptions {
        prior_review: Some(prior_review(v2, &v2.to_string())),
        prior_review_fingerprint: Some(fp0.clone()),
        ..Default::default()
    };
    let matched = build_revision_seam_review(
        &fx.workspace,
        &project,
        v2,
        &matched_options,
        0,
        3,
    )
    .expect("matched report");
    assert!(matched.manual_judgment.confirmed_by_human);
    assert!(matched.manual_judgment.human_verified);
    assert!(!matched.manual_judgment.stale);
    assert_eq!(matched.manual_judgment.fingerprint_status, "matched");
    assert!(matched.manual_judgment.fingerprint_bound);

    // Fixed alias "v2" is normalized to the same UUID and confirms with same fp.
    let alias_options = SeamReviewOptions {
        prior_review: Some(prior_review(v2, "v2")),
        prior_review_fingerprint: Some(fp0.clone()),
        ..Default::default()
    };
    let alias_report = build_revision_seam_review(
        &fx.workspace,
        &project,
        v2,
        &alias_options,
        0,
        3,
    )
    .expect("alias report");
    assert!(alias_report.manual_judgment.confirmed_by_human);
    assert!(!alias_report.manual_judgment.stale);
    assert_eq!(alias_report.manual_judgment.fingerprint_status, "matched");
    assert_eq!(alias_report.content_fingerprint, fp0);

    // Alias without fingerprint stays stale/unconfirmed.
    let alias_no_fp = SeamReviewOptions {
        prior_review: Some(prior_review(v2, "v2")),
        ..Default::default()
    };
    let alias_no_fp_report = build_revision_seam_review(
        &fx.workspace,
        &project,
        v2,
        &alias_no_fp,
        0,
        3,
    )
    .expect("alias no fp report");
    assert!(!alias_no_fp_report.manual_judgment.confirmed_by_human);
    assert!(alias_no_fp_report.manual_judgment.stale);

    // Different reviewed revision or wrong fingerprint is stale/unconfirmed.
    let other_revision_options = SeamReviewOptions {
        prior_review: Some(prior_review(v2, &fx.base_revision_id.to_string())),
        prior_review_fingerprint: Some(fp0.clone()),
        ..Default::default()
    };
    let other_revision = build_revision_seam_review(
        &fx.workspace,
        &project,
        v2,
        &other_revision_options,
        0,
        3,
    )
    .expect("other revision report");
    assert!(!other_revision.manual_judgment.confirmed_by_human);
    assert!(other_revision.manual_judgment.stale);
    assert_eq!(other_revision.manual_judgment.fingerprint_status, "revision_mismatch");

    let wrong_fp_options = SeamReviewOptions {
        prior_review: Some(prior_review(v2, &v2.to_string())),
        prior_review_fingerprint: Some("0".repeat(64)),
        ..Default::default()
    };
    let wrong_fp = build_revision_seam_review(
        &fx.workspace,
        &project,
        v2,
        &wrong_fp_options,
        0,
        3,
    )
    .expect("wrong fp report");
    assert!(!wrong_fp.manual_judgment.confirmed_by_human);
    assert!(wrong_fp.manual_judgment.stale);
    assert_eq!(wrong_fp.manual_judgment.fingerprint_status, "fingerprint_mismatch");

    // Same revision UUID but content changes (mix, adjacent clip, boundary)
    // must invalidate the old fingerprint; a fresh fingerprint can bind again.
    let mutations: Vec<Box<dyn Fn(&mut Revision)>> = vec![
        Box::new(|revision| {
            revision.mix.source_gain_db = -9.0;
        }),
        Box::new(|revision| {
            revision.clips[0].scale = 1.25;
        }),
        Box::new(|revision| {
            revision.clips[0].out_frame = 70;
            revision.clips[1].start_frame = 70;
            revision.frames = 170;
        }),
    ];
    let mut last_fp = fp0;
    for (index, mutate) in mutations.iter().enumerate() {
        fx.workspace
            .update(|project| {
                let revision = project
                    .revisions
                    .iter_mut()
                    .find(|revision| revision.id == v2)
                    .expect("v2");
                mutate(revision);
                Ok(())
            })
            .await
            .expect("mutate content");
        let changed_project = fx.workspace.snapshot().await;
        let stale = build_revision_seam_review(
            &fx.workspace,
            &changed_project,
            v2,
            &matched_options,
            0,
            3,
        )
        .expect("stale report");
        assert_ne!(stale.content_fingerprint, last_fp, "mutation {index} must change content fingerprint");
        assert!(!stale.manual_judgment.confirmed_by_human, "mutation {index}");
        assert!(stale.manual_judgment.stale, "mutation {index}");
        assert_eq!(stale.manual_judgment.fingerprint_status, "fingerprint_mismatch");
        let new_fp = stale.content_fingerprint.clone();
        let fresh_options = SeamReviewOptions {
            prior_review: Some(prior_review(v2, "v2")),
            prior_review_fingerprint: Some(new_fp.clone()),
            ..Default::default()
        };
        let fresh = build_revision_seam_review(
            &fx.workspace,
            &changed_project,
            v2,
            &fresh_options,
            0,
            3,
        )
        .expect("fresh report");
        assert!(fresh.manual_judgment.confirmed_by_human, "fresh mutation {index}");
        assert!(!fresh.manual_judgment.stale);
        last_fp = new_fp;
    }
}

async fn assert_partial_restore_rejected(
    prefix: &str,
    words: &[(i64, i64)],
    candidate: Option<(i64, i64)>,
) -> Fx {
    let fx = Fx::new(prefix, words).await;
    let v2 = fx.remove_word(&format!("{prefix}-base"), "w1").await.revision_id;
    let seam_id = fx.first_seam_id(v2).await;
    let bytes_before = fx.project_bytes().await;
    let outcome = run_safe_correction_trial(
        &fx.workspace,
        trial_request(&fx, &seam_id, &format!("{prefix}-partial"), candidate),
    )
    .await
    .expect("partial restore returns outcome");
    assert_eq!(outcome.outcome, SafeCorrectionOutcomeKind::RejectedNoImprovement);
    assert!(!outcome.committed);
    assert!(!outcome.new_version);
    assert!(outcome.child_revision_id.is_none());
    assert!(outcome.before.target_seam_present);
    assert!(
        outcome.after.target_seam_present,
        "partial restore must still expose the residual seam: {:?}",
        outcome.after
    );
    assert_eq!(outcome.version_count, 2);
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.workspace.snapshot().await.current, Some(v2));
    assert_eq!(fx.project_bytes().await, bytes_before);
    fx
}

async fn assert_full_restore_applied(
    prefix: &str,
    words: &[(i64, i64)],
    expected_ranges: &[(i64, i64)],
) {
    let fx = Fx::new(prefix, words).await;
    let v2 = fx.remove_word(&format!("{prefix}-base"), "w1").await.revision_id;
    let seam_id = fx.first_seam_id(v2).await;
    let outcome = run_safe_correction_trial(
        &fx.workspace,
        trial_request(&fx, &seam_id, &format!("{prefix}-full"), None),
    )
    .await
    .expect("full restore trial");
    assert_eq!(outcome.outcome, SafeCorrectionOutcomeKind::AppliedImproved, "{prefix}");
    assert!(outcome.committed);
    assert!(outcome.new_version);
    assert!(!outcome.after.target_seam_present);
    assert_eq!(outcome.after.high_risk_count, 0);
    let child = outcome.child_revision_id.expect("child revision");
    assert_eq!(outcome.current_revision_id, Some(child));
    let project = fx.workspace.snapshot().await;
    assert_eq!(project.revisions.len(), 3);
    assert!(project.revisions.iter().any(|revision| revision.id == v2));
    let child_revision = project.revision(child).expect("child revision");
    let ranges: Vec<(i64, i64)> = child_revision
        .clips
        .iter()
        .map(|clip| (clip.in_frame, clip.out_frame))
        .collect();
    assert_eq!(ranges, expected_ranges, "{prefix}");
    let after = build_revision_seam_review(
        &fx.workspace,
        &project,
        child,
        &SeamReviewOptions::default(),
        0,
        3,
    )
    .expect("after report");
    assert_eq!(after.automatic_detection.summary.total_seams, 0);
}

#[tokio::test]
async fn trial_residual_gap_partial_restores_are_rejected_and_full_restores_apply() {
    // Tail seam [190,200): partial [190,195) leaves [195,200).
    let tail_partial = assert_partial_restore_rejected(
        "C05 尾段部分",
        &[(190, 200)],
        Some((190, 195)),
    )
    .await;
    assert_eq!(
        tail_partial
            .workspace
            .snapshot()
            .await
            .revisions
            .len(),
        2
    );
    assert_partial_restore_rejected("C05 中段部分", &[(80, 100)], Some((80, 90))).await;
    assert_partial_restore_rejected("C05 中段内部部分", &[(80, 100)], Some((85, 90))).await;
    assert_partial_restore_rejected("C05 头段部分", &[(0, 10)], Some((0, 5))).await;
    assert_full_restore_applied(
        "C05 尾段完整",
        &[(190, 200)],
        &[(0, 190), (190, 200)],
    )
    .await;
    assert_full_restore_applied(
        "C05 中段完整",
        &[(80, 100)],
        &[(0, 80), (80, 100), (100, 200)],
    )
    .await;
    assert_full_restore_applied(
        "C05 头段完整",
        &[(0, 10)],
        &[(0, 10), (10, 200)],
    )
    .await;
}

#[tokio::test]
async fn trial_alias_replay_is_idempotent_and_conflicts_only_on_real_content_change() {
    let fx = Fx::new("C05 试验别名", &[(80, 100)]).await;
    let v2 = fx.remove_word("req-alias-base", "w1").await.revision_id;
    let seam_id = fx.first_seam_id(v2).await;
    let first = run_safe_correction_trial(
        &fx.workspace,
        trial_request(&fx, &seam_id, "trial-alias-1", None),
    )
    .await
    .expect("first trial");
    assert!(first.new_version);
    let child = first.child_revision_id.expect("child");
    let mut replay = trial_request(&fx, &seam_id, "trial-alias-1", None);
    replay.expected_revision = v2.to_string();
    let replay_outcome = run_safe_correction_trial(&fx.workspace, replay)
        .await
        .expect("canonical UUID replay");
    assert!(replay_outcome.replayed);
    assert_eq!(replay_outcome.child_revision_id, Some(child));
    assert_eq!(fx.version_count().await, 3);
    // Reordered JSON body (HTTP/JSON key order irrelevant) with alias again.
    let mut alias_replay = trial_request(&fx, &seam_id, "trial-alias-1", None);
    alias_replay.expected_revision = "v2".into();
    let alias_outcome = run_safe_correction_trial(&fx.workspace, alias_replay)
        .await
        .expect("alias replay");
    assert!(alias_outcome.replayed);
    assert_eq!(alias_outcome.child_revision_id, Some(child));
    assert_eq!(fx.version_count().await, 3);

    // Same request id with truly different content still conflicts zero-write.
    let project_bytes = fx.project_bytes().await;
    let mut conflict = trial_request(&fx, &seam_id, "trial-alias-1", Some((80, 90)));
    conflict.expected_revision = v2.to_string();
    let error = run_safe_correction_trial(&fx.workspace, conflict)
        .await
        .expect_err("different candidate range must conflict");
    assert_eq!(error.code, ReviewErrorCode::RequestConflict);
    assert_eq!(fx.project_bytes().await, project_bytes);
    assert_eq!(fx.version_count().await, 3);
}

#[tokio::test]
async fn trial_record_write_failure_is_recoverable_by_ledger_after_permission_restore_restart_and_concurrency() {
    let mut fx = Fx::new("C05 试验记录恢复", &[(80, 100)]).await;
    let v2 = fx.remove_word("req-record-base", "w1").await.revision_id;
    let seam_id = fx.first_seam_id(v2).await;
    let request = trial_request(&fx, &seam_id, "trial-record-recover-1", None);
    let trials_dir = fx.workspace.dir.join("review").join("trials");
    fs::create_dir_all(&trials_dir).unwrap();
    #[cfg(unix)]
    let child = {
        let original = fs::metadata(&trials_dir).unwrap().permissions();
        fs::set_permissions(&trials_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let first = run_safe_correction_trial(&fx.workspace, request.clone()).await;
        fs::set_permissions(&trials_dir, original).unwrap();
        let error = first.expect_err("read-only trials dir must fail record write");
        assert_eq!(error.code, ReviewErrorCode::Storage);
        assert!(error.retryable);
        assert_eq!(error.context["committed"], true);
        assert_eq!(error.context["retryable"], true);
        Uuid::parse_str(error.context["child_revision_id"].as_str().unwrap()).unwrap()
    };
    #[cfg(not(unix))]
    let child = {
        // Windows ignores the read-only attribute on directories. Recreate
        // the same committed revision with a missing trial record.
        let first = run_safe_correction_trial(&fx.workspace, request.clone()).await.unwrap();
        assert!(first.committed);
        let records: Vec<_> = fs::read_dir(&trials_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        assert_eq!(records.len(), 1);
        fs::remove_file(&records[0]).unwrap();
        first.child_revision_id.unwrap()
    };
    let project = fx.workspace.snapshot().await;
    assert_eq!(project.revisions.len(), 3);
    assert_eq!(project.current, Some(child));
    let record_count = |dir: &Path| {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
                    .count()
            })
            .unwrap_or(0)
    };
    assert_eq!(record_count(&trials_dir), 0);

    // Retry same request while current is already the committed child: must
    // recover via deterministic T07 execution id and rebuild the sidecar.
    let retry = run_safe_correction_trial(&fx.workspace, request.clone())
        .await
        .expect("retry recovers committed trial");
    assert!(retry.replayed);
    assert_eq!(retry.child_revision_id, Some(child));
    assert_eq!(retry.version_count, 3);
    assert_eq!(fx.version_count().await, 3);
    assert_eq!(record_count(&trials_dir), 1);
    let record_path = fs::read_dir(&trials_dir)
        .unwrap()
        .filter_map(Result::ok)
        .find(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
        .unwrap()
        .path();

    // Delete record, restart Store, retry again: ledger still repairs record.
    fs::remove_file(&record_path).unwrap();
    assert_eq!(record_count(&trials_dir), 0);
    fx.reopen().await;
    let after_restart = run_safe_correction_trial(&fx.workspace, request.clone())
        .await
        .expect("restart retry recovers record");
    assert!(after_restart.replayed);
    assert_eq!(after_restart.child_revision_id, Some(child));
    assert_eq!(fx.version_count().await, 3);
    assert_eq!(record_count(&trials_dir), 1);

    // Corrupt trial record fails closed and is not overwritten.
    let record_path = fs::read_dir(&trials_dir)
        .unwrap()
        .filter_map(Result::ok)
        .find(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
        .unwrap()
        .path();
    let corrupt_bytes = b"not valid trial json".to_vec();
    fs::write(&record_path, &corrupt_bytes).unwrap();
    let corrupt = run_safe_correction_trial(&fx.workspace, request.clone())
        .await
        .expect_err("corrupt record must fail closed");
    assert_eq!(corrupt.code, ReviewErrorCode::CorruptRecord);
    assert_eq!(fs::read(&record_path).unwrap(), corrupt_bytes);
    assert_eq!(fx.version_count().await, 3);

    // Remove corrupt record and run two concurrent replays: both return the
    // same committed child and exactly one repaired record remains.
    fs::remove_file(&record_path).unwrap();
    let (left, right) = tokio::join!(
        run_safe_correction_trial(&fx.workspace, request.clone()),
        run_safe_correction_trial(&fx.workspace, request.clone()),
    );
    let left = left.expect("concurrent replay left");
    let right = right.expect("concurrent replay right");
    assert_eq!(left.child_revision_id, Some(child));
    assert_eq!(right.child_revision_id, Some(child));
    assert!(left.replayed && right.replayed);
    assert_eq!(fx.version_count().await, 3);
    assert_eq!(record_count(&trials_dir), 1);
}

#[tokio::test]
async fn reused_source_instances_keep_distinct_seam_geometry_audition_and_trial_target() {
    let fx = Fx::new("C05 同源双实例", &[]).await;
    let v1 = fx.base_revision_id;
    let asset_id = fx.asset_id;
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    fx.workspace
        .update(|project| {
            let revision = project.revisions.iter_mut().find(|r| r.id == v1).unwrap();
            revision.clips = vec![
                Clip {
                    id: c1,
                    asset_id,
                    in_frame: 0,
                    out_frame: 200,
                    start_frame: 0,
                    scale: 1.0,
                    focus_x: 50,
                    focus_y: 50,
                    speed: 1.0,
                    gain_db: 0.0,
                    transition_in: None,
                },
                Clip {
                    id: c2,
                    asset_id,
                    in_frame: 0,
                    out_frame: 200,
                    start_frame: 200,
                    scale: 1.0,
                    focus_x: 50,
                    focus_y: 50,
                    speed: 1.0,
                    gain_db: 0.0,
                    transition_in: None,
                },
            ];
            revision.frames = 400;
            Ok(())
        })
        .await
        .expect("mutate v1 to two reused clips");
    let pid = fx.project_id.to_string();
    let registration = serde_json::json!({
        "snapshot": {
            "snapshot_id": "idx-multi-v1",
            "project_id": pid,
            "revision_id": "v1",
            "clips": [
                {"id": "c1", "sentences": [{"id": "s1", "words": [{"id": "w11"}]}]},
                {"id": "c2", "sentences": [{"id": "s2", "words": [{"id": "w21"}]}]}
            ],
            "joins": [],
            "shots": []
        },
        "timing": {
            "snapshot_id": "idx-multi-v1",
            "project_id": pid,
            "revision_id": "v1",
            "current_revision_id": "v1",
            "rate": {"num": 25, "den": 1},
            "clips": [
                {
                    "id": "c1",
                    "source_id": "assetA",
                    "source_in_frame": 0,
                    "source_out_frame": 200,
                    "speed": 1.0,
                    "timeline_start_frame": 0,
                    "timeline_end_frame": 200,
                    "sentences": [{"id": "s1", "words": [{
                        "id": "w11",
                        "source_start_frame": 80,
                        "source_end_frame": 100,
                        "timeline_start_frame": 80,
                        "timeline_end_frame": 100
                    }]}]
                },
                {
                    "id": "c2",
                    "source_id": "assetA",
                    "source_in_frame": 0,
                    "source_out_frame": 200,
                    "speed": 1.0,
                    "timeline_start_frame": 200,
                    "timeline_end_frame": 400,
                    "sentences": [{"id": "s2", "words": [{
                        "id": "w21",
                        "source_start_frame": 80,
                        "source_end_frame": 100,
                        "timeline_start_frame": 280,
                        "timeline_end_frame": 300
                    }]}]
                }
            ],
            "joins": [],
            "shots": []
        },
        "asset_map": {"assetA": asset_id}
    });
    let registration = parse_speech_index_registration_body(
        &serde_json::to_vec(&registration).unwrap(),
    )
    .expect("parse multi registration");
    let current = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &current, registration).expect("register multi index");
    let request = serde_json::json!({
        "schema": "cutline.speech.v1",
        "project_id": pid,
        "expected_revision": "v1",
        "index_snapshot": "idx-multi-v1",
        "request_id": "req-multi-remove",
        "edits": [
            {"op": "remove_words", "clip": "c1", "first": "w11", "last_inclusive": "w11"},
            {"op": "remove_words", "clip": "c2", "first": "w21", "last_inclusive": "w21"}
        ]
    });
    let submitted = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect("multi remove words");
    let v2 = submitted.revision_id;
    assert_eq!(submitted.seam_records.len(), 2);
    assert_eq!(fx.workspace.snapshot().await.revision(v2).unwrap().frames, 360);
    let project = fx.workspace.snapshot().await;
    let view = build_revision_seam_review(
        &fx.workspace,
        &project,
        v2,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("multi seam report");
    assert_eq!(view.automatic_detection.summary.total_seams, 2);
    let mut seams = view.automatic_detection.seams.clone();
    seams.sort_by_key(|seam| seam.timeline_frame);
    assert_eq!(seams[0].timeline_frame, 80);
    assert_eq!(seams[1].timeline_frame, 260);
    assert_ne!(seams[0].seam_id, seams[1].seam_id);
    assert!(seams[0].left_clip.is_some() && seams[0].right_clip.is_some());
    assert!(seams[1].left_clip.is_some() && seams[1].right_clip.is_some());
    assert_ne!(seams[0].left_clip, seams[1].left_clip);
    assert_ne!(seams[0].right_clip, seams[1].right_clip);
    // Verify instance positions directly against v2 clips.
    let v2_rev = project.revision(v2).unwrap();
    let clip_at = |frame: i64, start: bool| -> Uuid {
        v2_rev
            .clips
            .iter()
            .find(|clip| {
                if start {
                    clip.start_frame == frame
                } else {
                    clip.start_frame + clip.duration() == frame
                }
            })
            .expect("clip at seam boundary")
            .id
    };
    assert_eq!(seams[0].left_clip.as_deref(), Some(clip_at(80, false).to_string().as_str()));
    assert_eq!(seams[0].right_clip.as_deref(), Some(clip_at(80, true).to_string().as_str()));
    assert_eq!(seams[1].left_clip.as_deref(), Some(clip_at(260, false).to_string().as_str()));
    assert_eq!(seams[1].right_clip.as_deref(), Some(clip_at(260, true).to_string().as_str()));
    // Both report the same source interval but distinct instance geometry.
    assert_eq!(seams[0].evidence.removed_source_range, Some(SeamFrameRange::new(80, 100)));
    assert_eq!(seams[1].evidence.removed_source_range, Some(SeamFrameRange::new(80, 100)));

    // A/B manifests for the two seams point to their own physical parent/child
    // cut frames (80/80 and 280/260), never to the first instance twice.
    let first_audition = ensure_seam_audition(
        &fx.engines,
        &fx.workspace,
        v2,
        &seams[0].seam_id,
        None,
    )
    .await
    .expect("first instance audition");
    assert_eq!(first_audition.manifest.parent_revision_id, v1);
    assert_eq!(first_audition.manifest.child_revision_id, v2);
    assert_eq!(first_audition.manifest.cut_identity.parent_seam_frame, 80);
    assert_eq!(first_audition.manifest.cut_identity.child_seam_frame, 80);
    assert_eq!(first_audition.manifest.a.seam_timeline_frame, 80);
    assert_eq!(first_audition.manifest.b.seam_timeline_frame, 80);
    let second_audition = ensure_seam_audition(
        &fx.engines,
        &fx.workspace,
        v2,
        &seams[1].seam_id,
        None,
    )
    .await
    .expect("second instance audition");
    assert_eq!(second_audition.manifest.parent_revision_id, v1);
    assert_eq!(second_audition.manifest.child_revision_id, v2);
    assert_eq!(second_audition.manifest.cut_identity.parent_seam_frame, 280);
    assert_eq!(second_audition.manifest.cut_identity.child_seam_frame, 260);
    assert_eq!(second_audition.manifest.a.seam_timeline_frame, 280);
    assert_eq!(second_audition.manifest.b.seam_timeline_frame, 260);
    assert_ne!(first_audition.manifest.a.adjacent_clip_ids, second_audition.manifest.a.adjacent_clip_ids);
    assert_ne!(first_audition.manifest.b.adjacent_clip_ids, second_audition.manifest.b.adjacent_clip_ids);

    // Trial on the second instance restores only that instance's gap and leaves
    // the first instance's gap intact.
    let outcome = run_safe_correction_trial(
        &fx.workspace,
        trial_request(&fx, &seams[1].seam_id, "trial-multi-second", None),
    )
    .await
    .expect("restore second instance");
    assert_eq!(outcome.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
    assert!(outcome.committed);
    let child = outcome.child_revision_id.expect("child");
    let project_after = fx.workspace.snapshot().await;
    let child_rev = project_after.revision(child).unwrap();
    let ranges: Vec<(i64, i64)> = child_rev
        .clips
        .iter()
        .map(|clip| (clip.in_frame, clip.out_frame))
        .collect();
    assert_eq!(
        ranges,
        vec![(0, 80), (100, 200), (0, 80), (80, 100), (100, 200)]
    );
    let after_view = build_revision_seam_review(
        &fx.workspace,
        &project_after,
        child,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("after multi report");
    assert_eq!(after_view.automatic_detection.summary.total_seams, 1);
    assert_eq!(after_view.automatic_detection.seams[0].timeline_frame, 80);
    // Old v2 report remains stable and still has both seams after v3 exists.
    let old_view = build_revision_seam_review(
        &fx.workspace,
        &project_after,
        v2,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("old v2 report");
    let mut old_frames: Vec<i64> = old_view
        .automatic_detection
        .seams
        .iter()
        .map(|seam| seam.timeline_frame)
        .collect();
    old_frames.sort();
    assert_eq!(old_frames, vec![80, 260]);

    // Round 3: after restoring the second instance, an unrelated ordinary
    // split before the remaining first seam must still project only that
    // first instance (new adjacent UUID, same seam id, frame 70).
    let v4 = ordinary_remove_range(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "req-multi-drift",
        &child.to_string(),
        10,
        20,
    )
    .await;
    let project_v4 = fx.workspace.snapshot().await;
    let v4_rev = project_v4.revision(v4).unwrap();
    let v4_view = build_revision_seam_review(
        &fx.workspace,
        &project_v4,
        v4,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("multi projected report");
    assert_eq!(v4_view.automatic_detection.summary.total_seams, 1);
    let v4_seam = &v4_view.automatic_detection.seams[0];
    assert_eq!(v4_seam.seam_id, seams[0].seam_id);
    assert_eq!(v4_seam.timeline_frame, 70);
    assert_eq!(
        v4_seam.evidence.removed_source_range,
        Some(SeamFrameRange::new(80, 100))
    );
    let v4_left = v4_rev
        .clips
        .iter()
        .find(|clip| Some(clip.id.to_string().as_str()) == v4_seam.left_clip.as_deref())
        .expect("v4 left clip");
    let v4_right = v4_rev
        .clips
        .iter()
        .find(|clip| Some(clip.id.to_string().as_str()) == v4_seam.right_clip.as_deref())
        .expect("v4 right clip");
    assert_eq!((v4_left.in_frame, v4_left.out_frame), (20, 80));
    assert_eq!((v4_right.in_frame, v4_right.out_frame), (100, 200));
    assert_eq!(v4_left.start_frame + v4_left.duration(), 70);
    assert_eq!(v4_right.start_frame, 70);
    let old_v2_still = build_revision_seam_review(
        &fx.workspace,
        &project_v4,
        v2,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("old v2 after later splits");
    let mut old_still_frames: Vec<i64> = old_v2_still
        .automatic_detection
        .seams
        .iter()
        .map(|seam| seam.timeline_frame)
        .collect();
    old_still_frames.sort();
    assert_eq!(old_still_frames, vec![80, 260]);
}

fn local_canonical_json(value: &serde_json::Value) -> Vec<u8> {
    fn walk(value: &serde_json::Value, out: &mut String) {
        match value {
            serde_json::Value::Null => out.push_str("null"),
            serde_json::Value::Bool(v) => out.push_str(if *v { "true" } else { "false" }),
            serde_json::Value::Number(v) => out.push_str(&v.to_string()),
            serde_json::Value::String(v) => out.push_str(&serde_json::to_string(v).unwrap_or_default()),
            serde_json::Value::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    walk(item, out);
                }
                out.push(']');
            }
            serde_json::Value::Object(map) => {
                out.push('{');
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for (index, key) in keys.into_iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(key).unwrap_or_default());
                    out.push(':');
                    walk(&map[key], out);
                }
                out.push('}');
            }
        }
    }
    let mut out = String::new();
    walk(value, &mut out);
    out.into_bytes()
}

fn rewrite_manifest_and_integrity(
    entry_dir: &Path,
    manifest: &mut serde_json::Value,
    sync_artifact_fields_to_integrity: bool,
) {
    let mut unsigned = manifest.clone();
    unsigned.as_object_mut().unwrap().remove("checksum");
    let checksum = cutline::session::publish::sha256_hex(&local_canonical_json(&unsigned));
    manifest["checksum"] = serde_json::json!(checksum);
    let integrity_path = entry_dir.join("integrity.json");
    let mut integrity: serde_json::Value =
        serde_json::from_slice(&fs::read(&integrity_path).unwrap()).unwrap();
    integrity["manifest_checksum"] = serde_json::json!(checksum);
    if sync_artifact_fields_to_integrity {
        integrity["a_sha256"] = manifest["a"]["artifact_sha256"].clone();
        integrity["a_size_bytes"] = manifest["a"]["size_bytes"].clone();
        integrity["b_sha256"] = manifest["b"]["artifact_sha256"].clone();
        integrity["b_size_bytes"] = manifest["b"]["size_bytes"].clone();
    }
    fs::write(entry_dir.join("manifest.json"), serde_json::to_vec(manifest).unwrap()).unwrap();
    fs::write(&integrity_path, serde_json::to_vec(&integrity).unwrap()).unwrap();
}

#[tokio::test]
async fn audition_manifest_derived_field_and_file_tamper_with_recomputed_checksum_never_hits() {
    let fx = Fx::new("C05 清单篡改", &[(80, 100)]).await;
    let v2 = fx.remove_word("req-manifest-tamper", "w1").await.revision_id;
    let seam_id = fx.first_seam_id(v2).await;
    let baseline = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("baseline audition");
    let entry_dir = cache_root(&fx.workspace).join(&baseline.manifest.cache_key);
    let manifest_path = entry_dir.join("manifest.json");
    assert_eq!(baseline.manifest.a.cut_marker_ms, 3000);
    assert!(!baseline.cache.hit);

    let hit = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("cache hit");
    assert!(hit.cache.hit);
    assert!(!hit.cache.rebuilt);
    assert_eq!(hit.manifest, baseline.manifest);

    // Exact review probe shape: tamper marker and recompute only manifest
    // checksum, leaving integrity.json untouched; must not hit.
    {
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        manifest["a"]["cut_marker_ms"] = serde_json::json!(1);
        let mut unsigned = manifest.clone();
        unsigned.as_object_mut().unwrap().remove("checksum");
        let checksum = cutline::session::publish::sha256_hex(&local_canonical_json(&unsigned));
        manifest["checksum"] = serde_json::json!(checksum);
        fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let rebuilt = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
            .await
            .expect("rebuild checksum-only tamper");
        assert!(!rebuilt.cache.hit);
        assert!(rebuilt.cache.rebuilt);
        assert_eq!(rebuilt.manifest.a.cut_marker_ms, 3000);
    }

    let cases: Vec<(&str, Box<dyn Fn(&mut serde_json::Value)>, bool)> = vec![
        (
            "cut_marker",
            Box::new(|manifest| {
                manifest["a"]["cut_marker_ms"] = serde_json::json!(1);
            }),
            false,
        ),
        (
            "window_start",
            Box::new(|manifest| {
                manifest["a"]["window_start_ms"] = serde_json::json!(1);
            }),
            false,
        ),
        (
            "window_duration",
            Box::new(|manifest| {
                manifest["b"]["window_duration_ms"] = serde_json::json!(1234);
            }),
            false,
        ),
        (
            "seam_marker",
            Box::new(|manifest| {
                manifest["b"]["seam_marker_ms"] = serde_json::json!(1);
            }),
            false,
        ),
        (
            "audio_url",
            Box::new(|manifest| {
                manifest["a"]["audio_url"] = serde_json::json!("/wrong/path");
            }),
            false,
        ),
        (
            "source_fingerprint",
            Box::new(|manifest| {
                manifest["input_fingerprint"] = serde_json::json!("f".repeat(64));
            }),
            false,
        ),
        (
            "boundary_fingerprint",
            Box::new(|manifest| {
                manifest["boundary_fingerprint"] = serde_json::json!("e".repeat(64));
            }),
            false,
        ),
        (
            "channels",
            Box::new(|manifest| {
                manifest["a"]["channels"] = serde_json::json!(1);
            }),
            false,
        ),
        (
            "artifact_sha",
            Box::new(|manifest| {
                manifest["a"]["artifact_sha256"] = serde_json::json!("0".repeat(64));
            }),
            true,
        ),
    ];
    for (label, mutate, sync_artifacts) in cases {
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
        mutate(&mut manifest);
        rewrite_manifest_and_integrity(&entry_dir, &mut manifest, sync_artifacts);
        let rebuilt = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
            .await
            .unwrap_or_else(|error| panic!("{label}: unexpected error {error:?}"));
        assert!(!rebuilt.cache.hit, "{label}: tampered manifest must not hit");
        assert!(rebuilt.cache.rebuilt, "{label}");
        assert_eq!(rebuilt.manifest.a.cut_marker_ms, 3000, "{label}");
        assert_eq!(rebuilt.manifest.a.window_start_ms, 200, "{label}");
        assert_eq!(rebuilt.manifest.b.window_duration_ms, 6000, "{label}");
        assert_eq!(rebuilt.manifest.b.seam_marker_ms, 3200, "{label}");
        assert_eq!(rebuilt.manifest.a.audio_url, baseline.manifest.a.audio_url);
        assert_no_cache_temps(&fx.workspace);
    }

    // Stronger tamper: replace b.m4a with a different valid AAC file, then
    // rewrite b.artifact_sha256/size, manifest checksum and integrity fields
    // as a local attacker could. The workspace-bound keyed MAC still rejects
    // the forged cache and rebuilds the original audio/manifest.
    let b_path = entry_dir.join("b.m4a");
    let original_b_bytes = fs::read(&b_path).unwrap();
    let alt_dir = tempfile::tempdir().unwrap();
    let alt_b_path = alt_dir.path().join("alternate-b.m4a");
    let alt_status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-y",
            "-i",
        ])
        .arg(&b_path)
        .args([
            "-map",
            "0:a:0",
            "-af",
            "volume=0.5",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-movflags",
            "+faststart",
        ])
        .arg(&alt_b_path)
        .output()
        .expect("spawn ffmpeg alternate audio");
    assert!(
        alt_status.status.success(),
        "alternate audio encode failed: {}",
        String::from_utf8_lossy(&alt_status.stderr)
    );
    decode_audio(&alt_b_path);
    let alt_b_bytes = fs::read(&alt_b_path).unwrap();
    assert_ne!(alt_b_bytes, original_b_bytes);
    fs::write(&b_path, &alt_b_bytes).unwrap();
    let mut forged_manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    forged_manifest["b"]["artifact_sha256"] =
        serde_json::json!(cutline::session::publish::sha256_hex(&alt_b_bytes));
    forged_manifest["b"]["size_bytes"] = serde_json::json!(alt_b_bytes.len() as u64);
    rewrite_manifest_and_integrity(&entry_dir, &mut forged_manifest, true);
    let rebuilt_forged = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("rebuild forged audio + metadata + unkeyed checksum");
    assert!(!rebuilt_forged.cache.hit);
    assert!(rebuilt_forged.cache.rebuilt);
    assert_eq!(
        rebuilt_forged.cache.miss_reason,
        Some(SeamAuditionCacheMiss::ManifestChecksumMismatch)
    );
    assert_eq!(
        rebuilt_forged.manifest.b.artifact_sha256,
        baseline.manifest.b.artifact_sha256
    );
    decode_audio(&b_path);
    assert_eq!(fs::read(&b_path).unwrap(), original_b_bytes);

    // Same-size audio byte corruption is detected by digest validation.
    let b_path = entry_dir.join("b.m4a");
    let mut corrupted = fs::read(&b_path).unwrap();
    let half = corrupted.len() / 2;
    corrupted[2] ^= 0xFF;
    corrupted[half] ^= 0xFF;
    fs::write(&b_path, &corrupted).unwrap();
    let rebuilt_file = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("rebuild corrupted audio byte");
    assert!(!rebuilt_file.cache.hit);
    assert!(rebuilt_file.cache.rebuilt);
    assert_eq!(rebuilt_file.cache.miss_reason, Some(SeamAuditionCacheMiss::ArtifactCorrupt));
    assert_eq!(rebuilt_file.manifest.a.cut_marker_ms, 3000);
    decode_audio(&b_path);

    // Renamed artifact filename is missing and rebuilt.
    fs::rename(&b_path, entry_dir.join("renamed.m4a")).unwrap();
    let rebuilt_name = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("rebuild missing artifact filename");
    assert!(!rebuilt_name.cache.hit);
    assert!(rebuilt_name.cache.rebuilt);
    assert_eq!(rebuilt_name.cache.miss_reason, Some(SeamAuditionCacheMiss::ArtifactMissing));
    assert_eq!(rebuilt_name.manifest.a.cut_marker_ms, 3000);
    assert!(!entry_dir.join("renamed.m4a").exists());
    assert_no_cache_temps(&fx.workspace);
}


// ---------------------------------------------------------------------------
// C05 第 3 轮返工回归：后续普通剪辑后的接缝重投影、保护/文稿指纹、安全加固
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct SpeechDocumentChecksumView<'a> {
    schema_version: u32,
    snapshot_id: &'a str,
    project_id: Uuid,
    revision_id: &'a str,
    resolved_revision_id: Uuid,
    rate: Rate,
    binding_fingerprint: &'a str,
    clips: &'a [SpeechIndexClipDocument],
    gaps: &'a [SpeechIndexGap],
}

fn rewrite_speech_document_text(workspace: &Workspace, snapshot_id: &str, new_text: &str) {
    let path = workspace
        .dir
        .join("speech")
        .join("documents")
        .join(format!(
            "{}.json",
            cutline::session::publish::sha256_hex(snapshot_id.as_bytes())
        ));
    let mut document: SpeechIndexDocument =
        serde_json::from_slice(&fs::read(&path).expect("read index document")).expect("doc json");
    document.clips[0].sentences[0].body_text = new_text.to_owned();
    document.clips[0].sentences[0].display_text = new_text.to_owned();
    document.clips[0].sentences[0].words[0].text = new_text.to_owned();
    let view = SpeechDocumentChecksumView {
        schema_version: document.schema_version,
        snapshot_id: &document.snapshot_id,
        project_id: document.project_id,
        revision_id: &document.revision_id,
        resolved_revision_id: document.resolved_revision_id,
        rate: document.rate,
        binding_fingerprint: &document.binding_fingerprint,
        clips: &document.clips,
        gaps: &document.gaps,
    };
    let checksum = cutline::session::publish::sha256_hex(
        &serde_json::to_vec(&view).expect("checksum view serialize"),
    );
    document.checksum = checksum;
    fs::write(&path, serde_json::to_vec(&document).expect("doc serialize")).expect("write doc");
}


#[derive(Serialize)]
struct NaturalAnalysisChecksumView<'a> {
    schema_version: u32,
    analysis_id: &'a str,
    request: &'a NaturalAnalysisRequest,
    project_id: Uuid,
    revision_id: Uuid,
    snapshot_id: &'a str,
    binding_fingerprint: &'a str,
    protection_fingerprint: &'a str,
    audio_evidence_digest: &'a str,
    mode: SpeechRhythmMode,
    planning_only: bool,
    candidate_report: &'a SpeechCandidateReport,
    rhythm_plan: &'a SpeechRhythmPlan,
    adopted_word_candidates: &'a [NaturalAdoptedWordCandidate],
    adopted_pause_candidates: &'a [NaturalPauseCandidate],
    audio_sources: &'a [NaturalAudioSourceSummary],
    evidence_gaps: &'a [NaturalEvidenceGap],
    execution_performed: bool,
}

fn rewrite_natural_analysis_digest(workspace: &Workspace, new_digest: &str) -> String {
    let analyses = list_natural_analyses(workspace).expect("list analyses");
    let analysis_id = analyses
        .first()
        .expect("natural analysis record")
        .analysis_id
        .clone();
    let path = natural_analysis_path(workspace, &analysis_id);
    let mut record: NaturalAnalysisRecord =
        serde_json::from_slice(&fs::read(&path).expect("read analysis")).expect("analysis json");
    record.audio_evidence_digest = new_digest.to_owned();
    let view = NaturalAnalysisChecksumView {
        schema_version: record.schema_version,
        analysis_id: &record.analysis_id,
        request: &record.request,
        project_id: record.project_id,
        revision_id: record.revision_id,
        snapshot_id: &record.snapshot_id,
        binding_fingerprint: &record.binding_fingerprint,
        protection_fingerprint: &record.protection_fingerprint,
        audio_evidence_digest: &record.audio_evidence_digest,
        mode: record.mode,
        planning_only: record.planning_only,
        candidate_report: &record.candidate_report,
        rhythm_plan: &record.rhythm_plan,
        adopted_word_candidates: &record.adopted_word_candidates,
        adopted_pause_candidates: &record.adopted_pause_candidates,
        audio_sources: &record.audio_sources,
        evidence_gaps: &record.evidence_gaps,
        execution_performed: record.execution_performed,
    };
    let checksum = cutline::session::publish::sha256_hex(
        &serde_json::to_vec(&view).expect("analysis checksum view"),
    );
    record.checksum = checksum;
    fs::write(&path, serde_json::to_vec(&record).expect("analysis serialize"))
        .expect("write analysis");
    analysis_id
}

#[tokio::test]
async fn ordinary_remove_range_before_and_inside_left_clip_projects_seam_to_report_audition_and_trial() {
    let fx = Fx::new("C05 后续普通拆分", &[(80, 100)]).await;
    let v2 = fx.remove_word("req-split-base", "w1").await.revision_id;
    let seam_id = fx.first_seam_id(v2).await;
    let project = fx.workspace.snapshot().await;
    let v2_report = build_revision_seam_review(
        &fx.workspace,
        &project,
        v2,
        &SeamReviewOptions::default(),
        0,
        3,
    )
    .expect("v2 report");
    assert_eq!(v2_report.automatic_detection.summary.total_seams, 1);
    assert_eq!(v2_report.automatic_detection.seams[0].timeline_frame, 80);
    let v2_left_id = Uuid::parse_str(
        v2_report.automatic_detection.seams[0]
            .left_clip
            .as_deref()
            .expect("v2 left"),
    )
    .unwrap();
    let v2_right_id = Uuid::parse_str(
        v2_report.automatic_detection.seams[0]
            .right_clip
            .as_deref()
            .expect("v2 right"),
    )
    .unwrap();

    // Ordinary edit in v2 timeline [10,20): keeps the original left UUID on
    // the front fragment [0,10), creates a new UUID for [20,80) adjacent to
    // the still-missing source gap [80,100).
    let v3 = ordinary_remove_range(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "req-split-ordinary-1",
        &v2.to_string(),
        10,
        20,
    )
    .await;
    let project = fx.workspace.snapshot().await;
    let v3_rev = project.revision(v3).expect("v3");
    assert_eq!(v3_rev.frames, 170);
    let source_ranges: Vec<(i64, i64)> = v3_rev
        .clips
        .iter()
        .map(|clip| (clip.in_frame, clip.out_frame))
        .collect();
    assert_eq!(source_ranges, vec![(0, 10), (20, 80), (100, 200)]);
    assert_eq!(v3_rev.clips[0].id, v2_left_id);
    assert_ne!(v3_rev.clips[1].id, v2_left_id);
    assert_eq!(v3_rev.clips[2].id, v2_right_id);
    assert_eq!(
        (v3_rev.clips[0].start_frame, v3_rev.clips[1].start_frame, v3_rev.clips[2].start_frame),
        (0, 10, 70)
    );

    let v3_report = build_revision_seam_review(
        &fx.workspace,
        &project,
        v3,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("v3 report");
    assert_eq!(v3_report.automatic_detection.summary.total_seams, 1);
    let v3_seam = &v3_report.automatic_detection.seams[0];
    assert_eq!(v3_seam.seam_id, seam_id);
    assert_eq!(v3_seam.timeline_frame, 70);
    assert_eq!(v3_seam.risk_level.as_str(), "high");
    assert_eq!(
        v3_seam.evidence.removed_source_range,
        Some(SeamFrameRange::new(80, 100))
    );
    assert_eq!(v3_seam.left_clip.as_deref(), Some(v3_rev.clips[1].id.to_string().as_str()));
    assert_eq!(v3_seam.right_clip.as_deref(), Some(v3_rev.clips[2].id.to_string().as_str()));

    // Old v2 report remains byte-stable in geometry/instance meaning.
    let old_v2_report = build_revision_seam_review(
        &fx.workspace,
        &project,
        v2,
        &SeamReviewOptions::default(),
        0,
        3,
    )
    .expect("old v2 report");
    assert_eq!(old_v2_report.automatic_detection.seams[0].timeline_frame, 80);
    assert_eq!(
        old_v2_report.automatic_detection.seams[0].left_clip.as_deref(),
        Some(v2_left_id.to_string().as_str())
    );

    // Audition A (v1 parent) and B (v3 child) target the same physical source
    // gap: parent frame 80 / child frame 70, both cut markers at 3000ms.
    let audition = ensure_seam_audition(&fx.engines, &fx.workspace, v3, &seam_id, None)
        .await
        .expect("projected audition");
    assert_eq!(audition.manifest.parent_revision_id, fx.base_revision_id);
    assert_eq!(audition.manifest.child_revision_id, v3);
    assert_eq!(audition.manifest.cut_identity.parent_seam_frame, 80);
    assert_eq!(audition.manifest.cut_identity.child_seam_frame, 70);
    assert_eq!(audition.manifest.a.seam_timeline_frame, 80);
    assert_eq!(audition.manifest.b.seam_timeline_frame, 70);
    assert_eq!(audition.manifest.a.cut_marker_ms, 3000);
    assert_eq!(audition.manifest.b.cut_marker_ms, 2800);
    assert_eq!(audition.manifest.a.window_start_ms, 200);
    assert_eq!(audition.manifest.b.window_start_ms, 0);
    let tmp = tempfile::tempdir().unwrap();
    let (_, audio_b) = load_seam_audition_audio(
        &fx.engines,
        &fx.workspace,
        v3,
        &seam_id,
        SeamAuditionSideLabel::B,
        None,
    )
    .await
    .expect("projected B audio");
    let b_path = tmp.path().join("projected-b.m4a");
    fs::write(&b_path, &audio_b.bytes).unwrap();
    decode_audio(&b_path);

    // Safe trial locates the same projected seam, inserts restored source at
    // v3 timeline 70, and clears the target seam without altering old v2.
    let outcome = run_safe_correction_trial(
        &fx.workspace,
        trial_request_at(&fx, &seam_id, "trial-project-v3", &v3.to_string(), None),
    )
    .await
    .expect("trial projected seam");
    assert_eq!(outcome.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
    assert!(outcome.committed);
    assert!(!outcome.after.target_seam_present);
    let child = outcome.child_revision_id.expect("child");
    let project_after = fx.workspace.snapshot().await;
    let child_rev = project_after.revision(child).expect("child revision");
    assert_eq!(child_rev.frames, 190);
    let ranges: Vec<(i64, i64)> = child_rev
        .clips
        .iter()
        .map(|clip| (clip.in_frame, clip.out_frame))
        .collect();
    assert_eq!(ranges, vec![(0, 10), (20, 80), (80, 100), (100, 200)]);
    let child_report = build_revision_seam_review(
        &fx.workspace,
        &project_after,
        child,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("child report");
    assert_eq!(child_report.automatic_detection.summary.total_seams, 0);
    let old_v2_after = build_revision_seam_review(
        &fx.workspace,
        &project_after,
        v2,
        &SeamReviewOptions::default(),
        0,
        3,
    )
    .expect("old v2 after project descendant");
    assert_eq!(old_v2_after.automatic_detection.seams[0].timeline_frame, 80);
    assert_eq!(fx.version_count().await, 4);
}

#[tokio::test]
async fn repeated_prefix_splits_and_adjacent_trim_reproject_and_update_seam_geometry() {
    let fx = Fx::new("C05 重复拆分漂移", &[(80, 100)]).await;
    let v2 = fx.remove_word("req-drift-base", "w1").await.revision_id;
    let seam_id = fx.first_seam_id(v2).await;

    let v3 = ordinary_remove_range(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "req-drift-1",
        &v2.to_string(),
        10,
        20,
    )
    .await;
    let project = fx.workspace.snapshot().await;
    let r3 = build_revision_seam_review(&fx.workspace, &project, v3, &SeamReviewOptions::default(), 0, 3).unwrap();
    assert_eq!(r3.automatic_detection.seams[0].timeline_frame, 70);

    // Split inside the new adjacent left fragment [20,80] at timeline [20,30):
    // removes source [30,40), so the fragment nearest the gap is [40,80].
    let v4 = ordinary_remove_range(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "req-drift-2",
        &v3.to_string(),
        20,
        30,
    )
    .await;
    let project = fx.workspace.snapshot().await;
    let v4_rev = project.revision(v4).unwrap();
    let ranges4: Vec<(i64, i64)> = v4_rev.clips.iter().map(|c| (c.in_frame, c.out_frame)).collect();
    assert_eq!(ranges4, vec![(0, 10), (20, 30), (40, 80), (100, 200)]);
    let r4 = build_revision_seam_review(&fx.workspace, &project, v4, &SeamReviewOptions::default(), 0, 3).unwrap();
    assert_eq!(r4.automatic_detection.summary.total_seams, 1);
    let s4 = &r4.automatic_detection.seams[0];
    assert_eq!(s4.seam_id, seam_id);
    assert_eq!(s4.timeline_frame, 60);
    assert_eq!(s4.evidence.removed_source_range, Some(SeamFrameRange::new(80, 100)));
    assert_eq!(s4.left_clip.as_deref(), Some(v4_rev.clips[2].id.to_string().as_str()));
    assert_eq!(s4.right_clip.as_deref(), Some(v4_rev.clips[3].id.to_string().as_str()));

    // Remove a prefix before every prior split: global timeline drift must not
    // change the physical seam identity or lose it.
    let v5 = ordinary_remove_range(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "req-drift-3",
        &v4.to_string(),
        0,
        5,
    )
    .await;
    let project = fx.workspace.snapshot().await;
    let r5 = build_revision_seam_review(&fx.workspace, &project, v5, &SeamReviewOptions::default(), 0, 3).unwrap();
    assert_eq!(r5.automatic_detection.summary.total_seams, 1);
    let s5 = &r5.automatic_detection.seams[0];
    assert_eq!(s5.seam_id, seam_id);
    assert_eq!(s5.timeline_frame, 55);
    assert_eq!(s5.evidence.removed_source_range, Some(SeamFrameRange::new(80, 100)));

    // Trim five source frames from the right clip immediately after the gap:
    // the gap physically grows to [80,105) and report geometry updates rather
    // than keeping stale [80,100).
    let v6 = ordinary_remove_range(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "req-drift-4",
        &v5.to_string(),
        55,
        60,
    )
    .await;
    let project = fx.workspace.snapshot().await;
    let v6_rev = project.revision(v6).unwrap();
    let r6 = build_revision_seam_review(&fx.workspace, &project, v6, &SeamReviewOptions::default(), 0, 3).unwrap();
    assert_eq!(r6.automatic_detection.summary.total_seams, 1);
    let s6 = &r6.automatic_detection.seams[0];
    assert_eq!(s6.seam_id, seam_id);
    assert_eq!(s6.timeline_frame, 55);
    assert_eq!(s6.evidence.removed_source_range, Some(SeamFrameRange::new(80, 105)));
    let left_clip = v6_rev
        .clips
        .iter()
        .find(|clip| Some(clip.id.to_string().as_str()) == s6.left_clip.as_deref())
        .expect("left clip");
    let right_clip = v6_rev
        .clips
        .iter()
        .find(|clip| Some(clip.id.to_string().as_str()) == s6.right_clip.as_deref())
        .expect("right clip");
    assert_eq!((left_clip.in_frame, left_clip.out_frame), (40, 80));
    assert_eq!(right_clip.in_frame, 105);
    assert_eq!(left_clip.start_frame + left_clip.duration(), right_clip.start_frame);

    // Ordinary remove_range crossing the seam boundary cuts five frames from
    // both sides; the reported source gap must expand to the full physical
    // missing range [75,110) and the seam frame moves to the new boundary 50.
    let v7 = ordinary_remove_range(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "req-drift-5",
        &v6.to_string(),
        50,
        60,
    )
    .await;
    let project = fx.workspace.snapshot().await;
    let v7_rev = project.revision(v7).unwrap();
    let r7 = build_revision_seam_review(&fx.workspace, &project, v7, &SeamReviewOptions::default(), 0, 3).unwrap();
    assert_eq!(r7.automatic_detection.summary.total_seams, 1);
    let s7 = &r7.automatic_detection.seams[0];
    assert_eq!(s7.seam_id, seam_id);
    assert_eq!(s7.timeline_frame, 50);
    assert_eq!(s7.evidence.removed_source_range, Some(SeamFrameRange::new(75, 110)));
    let left7 = v7_rev
        .clips
        .iter()
        .find(|clip| Some(clip.id.to_string().as_str()) == s7.left_clip.as_deref())
        .expect("cross-cut left clip");
    let right7 = v7_rev
        .clips
        .iter()
        .find(|clip| Some(clip.id.to_string().as_str()) == s7.right_clip.as_deref())
        .expect("cross-cut right clip");
    assert_eq!((left7.in_frame, left7.out_frame), (40, 75));
    assert_eq!((right7.in_frame, right7.out_frame), (110, 200));
    assert_eq!(left7.start_frame + left7.duration(), 50);
    assert_eq!(right7.start_frame, 50);

    // Trying to restore only the original [80,100) no longer eliminates the
    // expanded residual gap [75,110), so the trial rejects without a version.
    let rejected = run_safe_correction_trial(
        &fx.workspace,
        trial_request_at(&fx, &seam_id, "trial-crosscut-residual", &v7.to_string(), Some((80, 100))),
    )
    .await
    .expect("cross-cut partial restore outcome");
    assert_eq!(rejected.outcome, SafeCorrectionOutcomeKind::RejectedNoImprovement);
    assert!(!rejected.new_version);
    assert_eq!(fx.version_count().await, 7);
}

#[tokio::test]
async fn prior_review_content_fingerprint_tracks_locks_unlock_and_caption_content() {
    let fx = Fx::new("C05 保护指纹", &[(80, 100)]).await;
    let v2 = fx.remove_word("req-protect-base", "w1").await.revision_id;
    let project = fx.workspace.snapshot().await;
    let initial = build_revision_seam_review(
        &fx.workspace,
        &project,
        v2,
        &SeamReviewOptions::default(),
        0,
        3,
    )
    .expect("initial report");
    let fp0 = initial.content_fingerprint.clone();
    let options = |fp: &str| SeamReviewOptions {
        audio: None,
        prior_review: Some(prior_review(v2, "v2")),
        prior_review_fingerprint: Some(fp.to_owned()),
        generated_for: None,
    };
    let matched = build_revision_seam_review(&fx.workspace, &project, v2, &options(&fp0), 0, 3).unwrap();
    assert!(matched.manual_judgment.confirmed_by_human);
    assert_eq!(matched.manual_judgment.fingerprint_status, "matched");

    // Add C03 lock covering timeline [80,90): report becomes protected and old
    // confirmation must no longer match.
    protection::lock_protection(
        &fx.workspace,
        ProtectionLockRequest {
            project_id: fx.project_id,
            expected_revision: v2.to_string(),
            request_id: "req-review-lock-1".into(),
            object: ProtectionObjectInput::TimelineRange {
                start_frame: 80,
                end_frame: 90,
            },
        },
    )
    .await
    .expect("lock seam");
    let locked_report = build_revision_seam_review(&fx.workspace, &project, v2, &options(&fp0), 0, 3).unwrap();
    assert!(locked_report.automatic_detection.seams[0].protected_or_locked.protected);
    assert_ne!(locked_report.content_fingerprint, fp0);
    assert!(!locked_report.manual_judgment.confirmed_by_human);
    assert!(locked_report.manual_judgment.stale);
    assert_eq!(locked_report.manual_judgment.fingerprint_status, "fingerprint_mismatch");
    let fp_locked = locked_report.content_fingerprint.clone();
    let matched_locked =
        build_revision_seam_review(&fx.workspace, &project, v2, &options(&fp_locked), 0, 3).unwrap();
    assert!(matched_locked.manual_judgment.confirmed_by_human);

    // Unlock: the protection state changes again, so the lock-era fingerprint
    // and the original fingerprint both cannot be silently reused.
    protection::unlock_protection(
        &fx.workspace,
        ProtectionLockRequest {
            project_id: fx.project_id,
            expected_revision: v2.to_string(),
            request_id: "req-review-unlock-1".into(),
            object: ProtectionObjectInput::TimelineRange {
                start_frame: 80,
                end_frame: 90,
            },
        },
    )
    .await
    .expect("unlock seam");
    let unlocked_report_lock_fp =
        build_revision_seam_review(&fx.workspace, &project, v2, &options(&fp_locked), 0, 3).unwrap();
    assert!(!unlocked_report_lock_fp.automatic_detection.seams[0].protected_or_locked.protected);
    assert_ne!(unlocked_report_lock_fp.content_fingerprint, fp_locked);
    assert_ne!(unlocked_report_lock_fp.content_fingerprint, fp0);
    assert!(!unlocked_report_lock_fp.manual_judgment.confirmed_by_human);
    assert!(unlocked_report_lock_fp.manual_judgment.stale);
    let fp_unlocked = unlocked_report_lock_fp.content_fingerprint.clone();
    let matched_unlocked =
        build_revision_seam_review(&fx.workspace, &project, v2, &options(&fp_unlocked), 0, 3).unwrap();
    assert!(matched_unlocked.manual_judgment.confirmed_by_human);

    // Same-revision caption content mutation (文稿/字幕内容) changes the
    // content fingerprint and invalidates the old confirmation; a fresh
    // fingerprint binds again.
    fx.workspace
        .update(|project| {
            let revision = project.revisions.iter_mut().find(|r| r.id == v2).unwrap();
            revision.captions.push(Caption {
                transcript_asset: None,
                id: Uuid::new_v4(),
                start_frame: 0,
                end_frame: 20,
                text: "人工改字".into(),
                style: Default::default(),
                position: Default::default(),
                color: Default::default(),
                size: 100,
                highlight: None,
            });
            Ok(())
        })
        .await
        .expect("mutate caption content");
    let changed_project = fx.workspace.snapshot().await;
    let caption_report =
        build_revision_seam_review(&fx.workspace, &changed_project, v2, &options(&fp_unlocked), 0, 3)
            .unwrap();
    assert_ne!(caption_report.content_fingerprint, fp_unlocked);
    assert!(!caption_report.manual_judgment.confirmed_by_human);
    assert!(caption_report.manual_judgment.stale);
    let fp_caption = caption_report.content_fingerprint.clone();
    let matched_caption =
        build_revision_seam_review(&fx.workspace, &changed_project, v2, &options(&fp_caption), 0, 3)
            .unwrap();
    assert!(matched_caption.manual_judgment.confirmed_by_human);
}

#[tokio::test]
async fn audition_key_permissions_integrity_size_and_symlink_fail_closed() {
    let fx = Fx::new("C05 密钥与清单加固", &[(80, 100)]).await;
    let v2 = fx.remove_word("req-key-hardening", "w1").await.revision_id;
    let seam_id = fx.first_seam_id(v2).await;
    let baseline = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("baseline audition");
    let key_path = fx.workspace.dir.join("review").join("audition-integrity.key");
    let key_metadata = fs::symlink_metadata(&key_path).expect("key metadata");
    #[cfg(unix)]
    assert_eq!(key_metadata.permissions().mode() & 0o777, 0o600);
    assert_eq!(key_metadata.len(), 64);
    let entry_dir = cache_root(&fx.workspace).join(&baseline.manifest.cache_key);
    let integrity_path = entry_dir.join("integrity.json");
    let baseline_integrity = fs::read(&integrity_path).unwrap();

    #[cfg(unix)]
    {
        // Reject broad permissions without rewriting the cache.
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
        let error = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
            .await
            .expect_err("0644 key must fail closed");
        assert_eq!(error.code, ReviewErrorCode::Storage);
        assert_eq!(error.context["reason"], "audition_integrity_key_corrupt");
        assert_eq!(fs::read(&integrity_path).unwrap(), baseline_integrity);
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();
        let recovered = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
            .await
            .expect("restored key hits");
        assert!(recovered.cache.hit);

        // Symlink key is rejected and victim is untouched.
        let victim = tempfile::NamedTempFile::new().unwrap();
        fs::write(victim.path(), b"a".repeat(64)).unwrap();
        let real_key = fs::read(&key_path).unwrap();
        fs::remove_file(&key_path).unwrap();
        std::os::unix::fs::symlink(victim.path(), &key_path).unwrap();
        let symlink_error = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
            .await
            .expect_err("symlink key must fail closed");
        assert_eq!(symlink_error.code, ReviewErrorCode::Storage);
        assert_eq!(fs::read(victim.path()).unwrap(), b"a".repeat(64));
        assert!(fs::symlink_metadata(&key_path).unwrap().file_type().is_symlink());
        fs::remove_file(&key_path).unwrap();
        fs::write(&key_path, &real_key).unwrap();
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    // Oversized integrity.json is rejected by explicit size bound and rebuilt.
    let mut oversized = baseline_integrity.clone();
    oversized.extend(std::iter::repeat_n(b' ', 64 * 1024 + 1));
    fs::write(&integrity_path, &oversized).unwrap();
    let rebuilt_integrity = ensure_seam_audition(&fx.engines, &fx.workspace, v2, &seam_id, None)
        .await
        .expect("oversized integrity rebuild");
    assert!(!rebuilt_integrity.cache.hit);
    assert!(rebuilt_integrity.cache.rebuilt);
    assert_eq!(
        rebuilt_integrity.cache.miss_reason,
        Some(SeamAuditionCacheMiss::ManifestCorrupt)
    );
    assert_eq!(rebuilt_integrity.manifest, baseline.manifest);
    assert_no_cache_temps(&fx.workspace);
}

#[tokio::test]
async fn prior_review_after_manual_caption_edit_invalidates_old_feedback_and_keeps_projected_seam() {
    let fx = Fx::new("C05 人工改字反馈", &[(80, 100)]).await;
    let caption_id = Uuid::new_v4();
    let caption_id_2 = Uuid::new_v4();
    fx.workspace
        .update(|project| {
            let revision = project
                .revisions
                .iter_mut()
                .find(|revision| revision.id == fx.base_revision_id)
                .expect("v1");
            for (id, start_frame, end_frame, text) in [
                (caption_id, 0, 20, "原始字幕"),
                (caption_id_2, 30, 40, "第二字幕"),
            ] {
                revision.captions.push(Caption {
                    transcript_asset: None,
                    id,
                    start_frame,
                    end_frame,
                    text: text.into(),
                    style: Default::default(),
                    position: Default::default(),
                    color: Default::default(),
                    size: 100,
                    highlight: None,
                });
            }
            Ok(())
        })
        .await
        .expect("seed caption");
    let v2 = fx.remove_word("req-caption-base", "w1").await.revision_id;
    let seam_id = fx.first_seam_id(v2).await;
    let project = fx.workspace.snapshot().await;
    let v2_report = build_revision_seam_review(
        &fx.workspace,
        &project,
        v2,
        &SeamReviewOptions::default(),
        0,
        3,
    )
    .expect("v2 report");
    let fp_v2 = v2_report.content_fingerprint.clone();
    let provider = Provider::from_env().expect("provider");
    let caption_payload = |request_id: &str, expected: Uuid, caption: Uuid, text: &str| {
        json!({
            "project_id": fx.project_id.to_string(),
            "request_id": request_id,
            "expected_revision": expected.to_string(),
            "caption_ops": [{
                "op": "patch",
                "id": caption.to_string(),
                "text": text
            }],
            "proof": "none",
            "compact": true,
        })
    };
    let v3_outcome = submit_edit_with_options(
        &fx.workspace,
        &fx.engines,
        &provider,
        &caption_payload("req-caption-edit-1", v2, caption_id, "人工改字一"),
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("manual caption edit");
    let v3 = v3_outcome.commit.revision_id;
    assert_eq!(v3_outcome.revision.captions[0].text, "人工改字一");
    let state_v3 = protection::protection_state_for_revision(&fx.workspace, v3)
        .expect("state")
        .expect("protection state");
    assert_eq!(state_v3.manual_caption_edits.len(), 1);
    assert_eq!(state_v3.manual_caption_edits[0].text, "人工改字一");
    let project = fx.workspace.snapshot().await;
    let v3_default = build_revision_seam_review(
        &fx.workspace,
        &project,
        v3,
        &SeamReviewOptions::default(),
        0,
        3,
    )
    .expect("v3 report");
    assert_eq!(v3_default.automatic_detection.summary.total_seams, 1);
    assert_eq!(v3_default.automatic_detection.seams[0].seam_id, seam_id);
    assert_eq!(v3_default.automatic_detection.seams[0].timeline_frame, 80);
    let fp_v3 = v3_default.content_fingerprint.clone();
    let matched_v3_options = SeamReviewOptions {
        audio: None,
        prior_review: Some(prior_review(v3, &v3.to_string())),
        prior_review_fingerprint: Some(fp_v3.clone()),
        generated_for: None,
    };
    let matched_v3 =
        build_revision_seam_review(&fx.workspace, &project, v3, &matched_v3_options, 0, 3)
            .expect("matched v3");
    assert!(matched_v3.manual_judgment.confirmed_by_human);

    // Second manual caption edit: old v3 fingerprint must not be reusable even
    // when supplied with the new fixed revision v4 identity.
    let v4_outcome = submit_edit_with_options(
        &fx.workspace,
        &fx.engines,
        &provider,
        &caption_payload("req-caption-edit-2", v3, caption_id_2, "人工改字二"),
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("second manual caption edit");
    let v4 = v4_outcome.commit.revision_id;
    let state_v4 = protection::protection_state_for_revision(&fx.workspace, v4)
        .expect("state")
        .expect("v4 protection state");
    assert_eq!(state_v4.manual_caption_edits.len(), 2);
    let project = fx.workspace.snapshot().await;
    let stale_v4 = build_revision_seam_review(
        &fx.workspace,
        &project,
        v4,
        &SeamReviewOptions {
            audio: None,
            prior_review: Some(prior_review(v4, "v4")),
            prior_review_fingerprint: Some(fp_v3.clone()),
            generated_for: None,
        },
        0,
        3,
    )
    .expect("stale v4 report");
    assert_ne!(stale_v4.content_fingerprint, fp_v3);
    assert!(!stale_v4.manual_judgment.confirmed_by_human);
    assert!(stale_v4.manual_judgment.stale);
    assert_eq!(stale_v4.manual_judgment.fingerprint_status, "fingerprint_mismatch");
    assert_eq!(stale_v4.automatic_detection.seams[0].timeline_frame, 80);
    let fp_v4 = stale_v4.content_fingerprint.clone();
    let fresh_v4 = build_revision_seam_review(
        &fx.workspace,
        &project,
        v4,
        &SeamReviewOptions {
            audio: None,
            prior_review: Some(prior_review(v4, "v4")),
            prior_review_fingerprint: Some(fp_v4),
            generated_for: None,
        },
        0,
        3,
    )
    .expect("fresh v4");
    assert!(fresh_v4.manual_judgment.confirmed_by_human);
    assert_eq!(v2_report.content_fingerprint, fp_v2);
}

#[cfg(unix)]
#[tokio::test]
async fn trial_sidecar_process_lock_is_private_and_rejects_tampered_permissions() {
    let fx = Fx::new("C05 试验跨进程锁", &[(80, 100)]).await;
    let v2 = fx.remove_word("req-trial-lock-base", "w1").await.revision_id;
    let seam_id = fx.first_seam_id(v2).await;
    let first = run_safe_correction_trial(
        &fx.workspace,
        trial_request(&fx, &seam_id, "trial-lock-base", Some((80, 81))),
    )
    .await
    .expect("partial trial writes rejected record");
    assert_eq!(first.outcome, SafeCorrectionOutcomeKind::RejectedNoImprovement);
    let lock_path = fx.workspace.dir.join("review").join(".trial-operation.lock");
    let metadata = fs::symlink_metadata(&lock_path).expect("trial lock file");
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o644)).unwrap();
    let error = run_safe_correction_trial(
        &fx.workspace,
        trial_request(&fx, &seam_id, "trial-lock-next", Some((80, 82))),
    )
    .await
    .expect_err("broad trial lock permissions must fail closed");
    assert_eq!(error.code, ReviewErrorCode::CorruptRecord);
    assert_eq!(error.context["reason"], "trial_lock_untrusted");
    assert_eq!(fx.version_count().await, 2);
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600)).unwrap();
    let budget = run_safe_correction_trial(
        &fx.workspace,
        trial_request(&fx, &seam_id, "trial-lock-after", Some((80, 82))),
    )
    .await
    .expect_err("restored lock must release into budget check");
    assert_eq!(budget.code, ReviewErrorCode::TrialBudgetExhausted);

    // Missing lock path replaced by a symlink must fail closed without
    // following it or changing the victim file/mode.
    let victim_dir = tempfile::tempdir().unwrap();
    let victim = victim_dir.path().join("victim.bin");
    fs::write(&victim, b"victim-lock-target").unwrap();
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).unwrap();
    fs::remove_file(&lock_path).unwrap();
    std::os::unix::fs::symlink(&victim, &lock_path).unwrap();
    let symlink_error = run_safe_correction_trial(
        &fx.workspace,
        trial_request(&fx, &seam_id, "trial-lock-symlink", Some((80, 82))),
    )
    .await
    .expect_err("symlink lock must fail closed");
    assert_eq!(symlink_error.code, ReviewErrorCode::CorruptRecord);
    assert_eq!(symlink_error.context["reason"], "trial_lock_untrusted");
    assert_eq!(fs::read(&victim).unwrap(), b"victim-lock-target");
    assert_eq!(
        fs::symlink_metadata(&victim).unwrap().permissions().mode() & 0o777,
        0o644
    );
    assert!(fs::symlink_metadata(&lock_path).unwrap().file_type().is_symlink());
    assert_eq!(fx.version_count().await, 2);
    fs::remove_file(&lock_path).unwrap();
    let after_symlink = run_safe_correction_trial(
        &fx.workspace,
        trial_request(&fx, &seam_id, "trial-lock-after-symlink", Some((80, 82))),
    )
    .await
    .expect_err("recreated lock proceeds to existing budget");
    assert_eq!(after_symlink.code, ReviewErrorCode::TrialBudgetExhausted);
    assert_eq!(
        fs::symlink_metadata(&lock_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[tokio::test]
async fn trial_lock_wait_reloads_snapshot_and_rejects_stale_revision_change() {
    let fx = Fx::new("C05 R4 等待锁后快照", &[(80, 100)]).await;
    let v2 = fx.remove_word("r4-wait-base", "w1").await.revision_id;
    let seam_id = fx.first_seam_id(v2).await;
    let review_dir = fx.workspace.dir.join("review");
    fs::create_dir_all(&review_dir).unwrap();
    let lock_path = review_dir.join(".trial-operation.lock");
    fs::write(&lock_path, b"").unwrap();
    #[cfg(unix)]
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600)).unwrap();
    let external_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    external_lock.lock().unwrap();

    let workspace = fx.workspace.clone();
    let request = trial_request_at(&fx, &seam_id, "r4-wait-trial", &v2.to_string(), None);
    let trial_task = tokio::spawn(async move {
        run_safe_correction_trial(&workspace, request).await
    });
    // Let the spawned task reach the process-lock wait; correctness does not
    // depend on scheduling because the external lock is held across the edit.
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    let v3 = ordinary_remove_range(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "r4-wait-ordinary-edit",
        &v2.to_string(),
        10,
        20,
    )
    .await;
    assert_eq!(fx.workspace.snapshot().await.current, Some(v3));
    drop(external_lock);
    let error = trial_task
        .await
        .expect("join trial task")
        .expect_err("trial must re-read snapshot after lock and reject stale parent");
    assert_eq!(error.code, ReviewErrorCode::StaleRevision);
    assert_eq!(error.context["reason"], "parent_conflict");
    assert_eq!(fx.version_count().await, 3);
    assert_eq!(fx.workspace.snapshot().await.current, Some(v3));
    let trial_dir = fx.workspace.dir.join("review").join("trials");
    let no_records = !trial_dir.exists()
        || fs::read_dir(&trial_dir)
            .unwrap()
            .filter_map(Result::ok)
            .all(|entry| !entry.file_name().to_string_lossy().ends_with(".json"));
    assert!(no_records);
}


#[tokio::test]
async fn speed_change_before_seam_refreshes_timeline_frame_and_audition() {
    let fx = Fx::new("C05 变速重投影", &[(80, 100)]).await;
    let v2 = fx.remove_word("req-speed-base", "w1").await.revision_id;
    let seam_id = fx.first_seam_id(v2).await;
    let project = fx.workspace.snapshot().await;
    let left_id = project.revision(v2).unwrap().clips[0].id;
    let right_id = project.revision(v2).unwrap().clips[1].id;
    let provider = Provider::from_env().expect("provider");
    let input = json!({
        "project_id": fx.project_id.to_string(),
        "request_id": "req-speed-left",
        "expected_revision": v2.to_string(),
        "operations": [{
            "op": "set_clip",
            "clip_id": left_id.to_string(),
            "speed": 2.0
        }],
        "proof": "none",
        "compact": true,
    });
    let edited = submit_edit_with_options(
        &fx.workspace,
        &fx.engines,
        &provider,
        &input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("speed change edit");
    let v3 = edited.commit.revision_id;
    let project = fx.workspace.snapshot().await;
    let rev3 = project.revision(v3).unwrap();
    assert_eq!(rev3.frames, 140);
    assert_eq!(rev3.clips[0].speed, 2.0);
    assert_eq!(rev3.clips[0].duration(), 40);
    assert_eq!(rev3.clips[1].start_frame, 40);
    let report = build_revision_seam_review(
        &fx.workspace,
        &project,
        v3,
        &SeamReviewOptions::default(),
        0,
        3,
    )
    .expect("speed-projected report");
    assert_eq!(report.automatic_detection.summary.total_seams, 1);
    let seam = &report.automatic_detection.seams[0];
    assert_eq!(seam.seam_id, seam_id);
    assert_eq!(seam.timeline_frame, 40);
    assert_eq!(seam.evidence.removed_source_range, Some(SeamFrameRange::new(80, 100)));
    assert_eq!(seam.left_clip.as_deref(), Some(left_id.to_string().as_str()));
    assert_eq!(seam.right_clip.as_deref(), Some(right_id.to_string().as_str()));
    let audition = ensure_seam_audition(&fx.engines, &fx.workspace, v3, &seam_id, None)
        .await
        .expect("speed-projected audition");
    assert_eq!(audition.manifest.cut_identity.parent_seam_frame, 80);
    assert_eq!(audition.manifest.cut_identity.child_seam_frame, 40);
    assert_eq!(audition.manifest.a.seam_timeline_frame, 80);
    assert_eq!(audition.manifest.b.seam_timeline_frame, 40);
    assert_eq!(audition.manifest.a.cut_marker_ms, 3000);
    assert_eq!(audition.manifest.b.cut_marker_ms, 1600);
}

// ---------------------------------------------------------------------------
// C05 第 4 轮返工回归：多实例块边缘缺口、跨实例误绑、多残余缺口与预算、安全加固
// ---------------------------------------------------------------------------

async fn multi_instance_fx(
    name: &str,
    c1_words: &[(&str, i64, i64)],
    c2_words: &[(&str, i64, i64)],
) -> Fx {
    let fx = Fx::new(name, &[]).await;
    let v1 = fx.base_revision_id;
    let asset_id = fx.asset_id;
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    fx.workspace
        .update(|project| {
            let revision = project.revisions.iter_mut().find(|r| r.id == v1).unwrap();
            revision.clips = vec![
                Clip {
                    id: c1,
                    asset_id,
                    in_frame: 0,
                    out_frame: 200,
                    start_frame: 0,
                    scale: 1.0,
                    focus_x: 50,
                    focus_y: 50,
                    speed: 1.0,
                    gain_db: 0.0,
                    transition_in: None,
                },
                Clip {
                    id: c2,
                    asset_id,
                    in_frame: 0,
                    out_frame: 200,
                    start_frame: 200,
                    scale: 1.0,
                    focus_x: 50,
                    focus_y: 50,
                    speed: 1.0,
                    gain_db: 0.0,
                    transition_in: None,
                },
            ];
            revision.frames = 400;
            Ok(())
        })
        .await
        .expect("two reused clip instances");
    let pid = fx.project_id.to_string();
    let snapshot_words = |words: &[(&str, i64, i64)]| -> Vec<Value> {
        words.iter().map(|(id, _, _)| json!({"id": id})).collect()
    };
    let timing_words = |words: &[(&str, i64, i64)], base: i64| -> Vec<Value> {
        words
            .iter()
            .map(|(id, start, end)| {
                json!({
                    "id": id,
                    "source_start_frame": start,
                    "source_end_frame": end,
                    "timeline_start_frame": base + start,
                    "timeline_end_frame": base + end
                })
            })
            .collect()
    };
    let registration = json!({
        "snapshot": {
            "snapshot_id": "idx-multi-r4",
            "project_id": pid,
            "revision_id": "v1",
            "clips": [
                {"id": "c1", "sentences": [{"id": "s1", "words": snapshot_words(c1_words)}]},
                {"id": "c2", "sentences": [{"id": "s2", "words": snapshot_words(c2_words)}]}
            ],
            "joins": [],
            "shots": []
        },
        "timing": {
            "snapshot_id": "idx-multi-r4",
            "project_id": pid,
            "revision_id": "v1",
            "current_revision_id": "v1",
            "rate": {"num": 25, "den": 1},
            "clips": [
                {
                    "id": "c1",
                    "source_id": "assetA",
                    "source_in_frame": 0,
                    "source_out_frame": 200,
                    "speed": 1.0,
                    "timeline_start_frame": 0,
                    "timeline_end_frame": 200,
                    "sentences": [{"id": "s1", "words": timing_words(c1_words, 0)}]
                },
                {
                    "id": "c2",
                    "source_id": "assetA",
                    "source_in_frame": 0,
                    "source_out_frame": 200,
                    "speed": 1.0,
                    "timeline_start_frame": 200,
                    "timeline_end_frame": 400,
                    "sentences": [{"id": "s2", "words": timing_words(c2_words, 200)}]
                }
            ],
            "joins": [],
            "shots": []
        },
        "asset_map": {"assetA": asset_id}
    });
    let registration = parse_speech_index_registration_body(
        &serde_json::to_vec(&registration).unwrap(),
    )
    .expect("parse multi registration");
    let current = fx.workspace.snapshot().await;
    register_speech_index(&fx.workspace, &current, registration).expect("register multi index");
    fx
}

async fn ordinary_insert_source(
    workspace: &Workspace,
    engines: &Engines,
    project_id: Uuid,
    request_id: &str,
    expected_revision: &str,
    asset_id: Uuid,
    in_frame: i64,
    out_frame: i64,
    timeline_frame: i64,
) -> Uuid {
    let provider = Provider::from_env().expect("default provider");
    let input = json!({
        "project_id": project_id.to_string(),
        "request_id": request_id,
        "expected_revision": expected_revision,
        "operations": [{
            "op": "insert_source",
            "asset_id": asset_id.to_string(),
            "in_frame": in_frame,
            "out_frame": out_frame,
            "timeline_frame": timeline_frame
        }],
        "proof": "none",
        "compact": true,
    });
    let outcome = submit_edit_with_options(
        workspace,
        engines,
        &provider,
        &input,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .unwrap_or_else(|error| panic!("ordinary insert_source failed: {error:?}"));
    outcome.commit.revision_id
}

#[tokio::test]
async fn multi_instance_prefix_and_suffix_edge_gaps_are_isolated_per_instance_block() {
    // Prefix removal in the second reused instance: first instance must not be
    // mistaken for a left anchor and the report must not fail globally.
    let fx = multi_instance_fx(
        "C05 R4 多实例子重实例前缀",
        &[("w1", 180, 200)],
        &[("w2", 0, 20)],
    )
    .await;
    let request = json!({
        "schema": "cutline.speech.v1",
        "project_id": fx.project_id.to_string(),
        "expected_revision": "v1",
        "index_snapshot": "idx-multi-r4",
        "request_id": "r4-prefix-second",
        "edits": [{"op": "remove_words", "clip": "c2", "first": "w2", "last_inclusive": "w2"}]
    });
    let v2 = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect("prefix second instance")
        .revision_id;
    let project = fx.workspace.snapshot().await;
    let report = build_revision_seam_review(&fx.workspace, &project, v2, &SeamReviewOptions::default(), 0, 10)
        .expect("prefix report");
    assert_eq!(report.automatic_detection.summary.total_seams, 1);
    let seam = &report.automatic_detection.seams[0];
    assert_eq!(seam.timeline_frame, 200);
    assert_eq!(seam.evidence.removed_source_range, Some(SeamFrameRange::new(0, 20)));
    assert_eq!(seam.left_clip, None);
    let rev2 = project.revision(v2).unwrap();
    assert_eq!(seam.right_clip.as_deref(), Some(rev2.clips[1].id.to_string().as_str()));
    let restored = run_safe_correction_trial(
        &fx.workspace,
        trial_request_at(&fx, &seam.seam_id, "r4-prefix-restore", &v2.to_string(), None),
    )
    .await
    .expect("restore prefix residual");
    assert_eq!(restored.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
    assert!(restored.committed);
    assert_eq!(restored.after.high_risk_count, 0);

    // Suffix removal in the first reused instance: second instance must not be
    // treated as a right anchor.
    let fx_suffix = multi_instance_fx(
        "C05 R4 多实例子首实例尾段",
        &[("w1", 180, 200)],
        &[("w2", 0, 20)],
    )
    .await;
    let request = json!({
        "schema": "cutline.speech.v1",
        "project_id": fx_suffix.project_id.to_string(),
        "expected_revision": "v1",
        "index_snapshot": "idx-multi-r4",
        "request_id": "r4-suffix-first",
        "edits": [{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]
    });
    let v2_suffix = submit_speech_edit_value(&fx_suffix.workspace, &request)
        .await
        .expect("suffix first instance")
        .revision_id;
    let project = fx_suffix.workspace.snapshot().await;
    let report = build_revision_seam_review(
        &fx_suffix.workspace,
        &project,
        v2_suffix,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("suffix report");
    assert_eq!(report.automatic_detection.summary.total_seams, 1);
    let seam = &report.automatic_detection.seams[0];
    assert_eq!(seam.timeline_frame, 180);
    assert_eq!(seam.evidence.removed_source_range, Some(SeamFrameRange::new(180, 200)));
    assert_eq!(seam.right_clip, None);
    let rev2 = project.revision(v2_suffix).unwrap();
    assert_eq!(seam.left_clip.as_deref(), Some(rev2.clips[0].id.to_string().as_str()));
    let restored = run_safe_correction_trial(
        &fx_suffix.workspace,
        trial_request_at(
            &fx_suffix,
            &seam.seam_id,
            "r4-suffix-restore",
            &v2_suffix.to_string(),
            None,
        ),
    )
    .await
    .expect("restore suffix residual");
    assert_eq!(restored.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
    assert!(restored.committed);

    // Both instances have prefix residuals in one speech request: two seams
    // remain independent, with separate blocks/IDs/frames.
    let fx_both = multi_instance_fx(
        "C05 R4 多实例子双前缀",
        &[("w1", 0, 20)],
        &[("w2", 0, 20)],
    )
    .await;
    let request = json!({
        "schema": "cutline.speech.v1",
        "project_id": fx_both.project_id.to_string(),
        "expected_revision": "v1",
        "index_snapshot": "idx-multi-r4",
        "request_id": "r4-both-prefix",
        "edits": [
            {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"},
            {"op": "remove_words", "clip": "c2", "first": "w2", "last_inclusive": "w2"}
        ]
    });
    let v2_both = submit_speech_edit_value(&fx_both.workspace, &request)
        .await
        .expect("both prefix")
        .revision_id;
    let project = fx_both.workspace.snapshot().await;
    let report = build_revision_seam_review(
        &fx_both.workspace,
        &project,
        v2_both,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("both prefix report");
    assert_eq!(report.automatic_detection.summary.total_seams, 2);
    let mut seams: Vec<_> = report.automatic_detection.seams.iter().collect();
    seams.sort_by_key(|seam| seam.timeline_frame);
    assert_eq!(seams[0].timeline_frame, 0);
    assert_eq!(seams[1].timeline_frame, 180);
    assert_ne!(seams[0].seam_id, seams[1].seam_id);
    assert_eq!(seams[0].evidence.removed_source_range, Some(SeamFrameRange::new(0, 20)));
    assert_eq!(seams[1].evidence.removed_source_range, Some(SeamFrameRange::new(0, 20)));
}

#[tokio::test]
async fn deleted_instance_record_does_not_jump_to_new_cut_in_remaining_instance() {
    let fx = multi_instance_fx(
        "C05 R4 跨实例不误绑",
        &[("w1", 80, 100)],
        &[("w2", 80, 100)],
    )
    .await;
    let request = json!({
        "schema": "cutline.speech.v1",
        "project_id": fx.project_id.to_string(),
        "expected_revision": "v1",
        "index_snapshot": "idx-multi-r4",
        "request_id": "r4-jump-c1",
        "edits": [{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]
    });
    let v2 = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect("remove c1 word")
        .revision_id;
    let project = fx.workspace.snapshot().await;
    let view2 = build_revision_seam_review(
        &fx.workspace,
        &project,
        v2,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("v2 report");
    assert_eq!(view2.automatic_detection.summary.total_seams, 1);
    let old_seam_id = view2.automatic_detection.seams[0].seam_id.clone();
    assert_eq!(view2.automatic_detection.seams[0].timeline_frame, 80);

    let v3 = ordinary_remove_range(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "r4-jump-delete-instance1",
        &v2.to_string(),
        0,
        180,
    )
    .await;
    let project = fx.workspace.snapshot().await;
    assert_eq!(project.revision(v3).unwrap().clips.len(), 1);
    let view3 = build_revision_seam_review(
        &fx.workspace,
        &project,
        v3,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("v3 report");
    assert_eq!(view3.automatic_detection.summary.total_seams, 0);

    let v4 = ordinary_remove_range(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "r4-jump-new-cut-instance2",
        &v3.to_string(),
        80,
        100,
    )
    .await;
    let project = fx.workspace.snapshot().await;
    let view4 = build_revision_seam_review(
        &fx.workspace,
        &project,
        v4,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("v4 report");
    assert_eq!(
        view4.automatic_detection.summary.total_seams, 0,
        "old record must retire after its instance disappears"
    );
    assert!(!view4.automatic_detection.ordered_seam_ids.contains(&old_seam_id));
    let missing = ensure_seam_audition(&fx.engines, &fx.workspace, v4, &old_seam_id, None)
        .await
        .expect_err("old seam id must not resolve in v4");
    assert_eq!(missing.code, ReviewErrorCode::SeamNotFound);

    // Adjacent new ordinary cut also does not revive the retired record.
    let v5 = ordinary_remove_range(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "r4-jump-adjacent-cut",
        &v4.to_string(),
        79,
        101,
    )
    .await;
    let project = fx.workspace.snapshot().await;
    let view5 = build_revision_seam_review(
        &fx.workspace,
        &project,
        v5,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("v5 report");
    assert_eq!(view5.automatic_detection.summary.total_seams, 0);
}

#[tokio::test]
async fn middle_insert_reports_all_residual_gaps_with_trials_and_budget_isolation() {
    // Fixture A: rejected head residual must not block the tail residual.
    let fx = Fx::new("C05 R4 双残余缺口预算A", &[(80, 100)]).await;
    let v2 = fx.remove_word("r4-middle-base-a", "w1").await.revision_id;
    let base_id = fx.first_seam_id(v2).await;
    let v3 = ordinary_insert_source(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "r4-middle-insert-a",
        &v2.to_string(),
        fx.asset_id,
        85,
        95,
        80,
    )
    .await;
    let project = fx.workspace.snapshot().await;
    let rev3 = project.revision(v3).unwrap();
    assert_eq!(rev3.frames, 190);
    let view3 = build_revision_seam_review(
        &fx.workspace,
        &project,
        v3,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("middle insert report");
    assert_eq!(view3.automatic_detection.summary.total_seams, 2);
    let mut seams: Vec<_> = view3.automatic_detection.seams.iter().collect();
    seams.sort_by_key(|seam| seam.timeline_frame);
    assert_eq!(seams[0].seam_id, base_id);
    assert_eq!(seams[0].timeline_frame, 80);
    assert_eq!(seams[0].evidence.removed_source_range, Some(SeamFrameRange::new(80, 85)));
    assert_eq!(seams[1].seam_id, format!("{base_id}-tail"));
    assert_eq!(seams[1].timeline_frame, 90);
    assert_eq!(seams[1].evidence.removed_source_range, Some(SeamFrameRange::new(95, 100)));
    assert_ne!(seams[0].seam_id, seams[1].seam_id);

    // Repeated report is deterministic and both gap IDs can be queried/auditioned.
    let view3_again = build_revision_seam_review(
        &fx.workspace,
        &project,
        v3,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .unwrap();
    assert_eq!(view3_again.automatic_detection.ordered_seam_ids, view3.automatic_detection.ordered_seam_ids);
    for (seam, expected_child_frame) in seams.iter().zip([80, 90]) {
        let audition = ensure_seam_audition(&fx.engines, &fx.workspace, v3, &seam.seam_id, None)
            .await
            .expect("residual audition");
        assert_eq!(audition.manifest.cut_identity.child_seam_frame, expected_child_frame);
        assert_eq!(audition.manifest.b.seam_timeline_frame, expected_child_frame);
    }

    let rejected = run_safe_correction_trial(
        &fx.workspace,
        trial_request_at(&fx, &base_id, "r4-reject-head", &v3.to_string(), Some((80, 81))),
    )
    .await
    .expect("partial head rejected");
    assert_eq!(rejected.outcome, SafeCorrectionOutcomeKind::RejectedNoImprovement);
    assert!(!rejected.new_version);

    let tail_id = format!("{base_id}-tail");
    let tail_trial = run_safe_correction_trial(
        &fx.workspace,
        trial_request_at(&fx, &tail_id, "r4-tail-after-head-reject", &v3.to_string(), None),
    )
    .await
    .expect("tail residual allowed after different-gap rejection");
    assert_eq!(tail_trial.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
    assert_eq!(tail_trial.before.target_seam_present, true);
    assert!(!tail_trial.after.target_seam_present);
    let v4 = tail_trial.child_revision_id.expect("v4");
    let project4 = fx.workspace.snapshot().await;
    let view4 = build_revision_seam_review(
        &fx.workspace,
        &project4,
        v4,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("after tail restored");
    assert_eq!(view4.automatic_detection.summary.total_seams, 1);
    assert_eq!(view4.automatic_detection.seams[0].seam_id, base_id);
    assert_eq!(view4.automatic_detection.seams[0].evidence.removed_source_range, Some(SeamFrameRange::new(80, 85)));
    // The previously rejected head gap remains budget-blocked, not silently retried.
    let blocked = run_safe_correction_trial(
        &fx.workspace,
        trial_request_at(&fx, &base_id, "r4-head-retry-blocked", &v4.to_string(), None),
    )
    .await
    .expect_err("rejected same gap still consumes that gap attempt");
    assert_eq!(blocked.code, ReviewErrorCode::TrialBudgetExhausted);

    // Fixture B: successful head restoration keeps the tail seam ID stable,
    // then tail restoration succeeds and the used head budget cannot be reset.
    let fx_success = Fx::new("C05 R4 双残余缺口预算B", &[(80, 100)]).await;
    let v2_success = fx_success.remove_word("r4-middle-base-b", "w1").await.revision_id;
    let base_id_success = fx_success.first_seam_id(v2_success).await;
    let v3_success = ordinary_insert_source(
        &fx_success.workspace,
        &fx_success.engines,
        fx_success.project_id,
        "r4-middle-insert-b",
        &v2_success.to_string(),
        fx_success.asset_id,
        85,
        95,
        80,
    )
    .await;
    let head_trial = run_safe_correction_trial(
        &fx_success.workspace,
        trial_request_at(
            &fx_success,
            &base_id_success,
            "r4-head-success",
            &v3_success.to_string(),
            None,
        ),
    )
    .await
    .expect("restore head residual");
    assert_eq!(head_trial.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
    let v4_success = head_trial.child_revision_id.expect("v4 success");
    let project4 = fx_success.workspace.snapshot().await;
    let view4 = build_revision_seam_review(
        &fx_success.workspace,
        &project4,
        v4_success,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("tail remains after head");
    assert_eq!(view4.automatic_detection.summary.total_seams, 1);
    let tail_id_success = format!("{base_id_success}-tail");
    assert_eq!(view4.automatic_detection.seams[0].seam_id, tail_id_success);
    assert_eq!(view4.automatic_detection.seams[0].timeline_frame, 95);
    assert_eq!(
        view4.automatic_detection.seams[0].evidence.removed_source_range,
        Some(SeamFrameRange::new(95, 100))
    );
    let tail_trial = run_safe_correction_trial(
        &fx_success.workspace,
        trial_request_at(
            &fx_success,
            &tail_id_success,
            "r4-tail-success",
            &v4_success.to_string(),
            None,
        ),
    )
    .await
    .expect("restore tail residual");
    assert_eq!(tail_trial.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
    let v5 = tail_trial.child_revision_id.expect("v5");
    let project5 = fx_success.workspace.snapshot().await;
    let view5 = build_revision_seam_review(
        &fx_success.workspace,
        &project5,
        v5,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .unwrap();
    assert_eq!(view5.automatic_detection.summary.total_seams, 0);
    // A later ordinary cut creating a gap inside the already fully-restored
    // original range must not resurrect the retired speech seam/budget.
    let v6 = ordinary_remove_range(
        &fx_success.workspace,
        &fx_success.engines,
        fx_success.project_id,
        "r4-new-cut-after-full-restore",
        &v5.to_string(),
        80,
        85,
    )
    .await;
    let project6 = fx_success.workspace.snapshot().await;
    let view6 = build_revision_seam_review(
        &fx_success.workspace,
        &project6,
        v6,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("retired seam must not resurrect");
    assert_eq!(view6.automatic_detection.summary.total_seams, 0);
    let missing = run_safe_correction_trial(
        &fx_success.workspace,
        trial_request_at(
            &fx_success,
            &base_id_success,
            "r4-head-budget-replay-blocked",
            &v6.to_string(),
            None,
        ),
    )
    .await
    .expect_err("retired seam id is not resolvable");
    assert_eq!(missing.code, ReviewErrorCode::SeamNotFound);
    assert_eq!(fx_success.version_count().await, 6);
}

#[tokio::test]
async fn head_and_tail_insertion_single_residual_gaps_are_reported_and_restorable() {
    // Insert at head of removed range: only residual [85,100) remains.
    let fx_head = Fx::new("C05 R4 头部插入", &[(80, 100)]).await;
    let v2_head = fx_head.remove_word("r4-head-insert-base", "w1").await.revision_id;
    let base_head = fx_head.first_seam_id(v2_head).await;
    let v3_head = ordinary_insert_source(
        &fx_head.workspace,
        &fx_head.engines,
        fx_head.project_id,
        "r4-head-insert",
        &v2_head.to_string(),
        fx_head.asset_id,
        80,
        85,
        80,
    )
    .await;
    let project = fx_head.workspace.snapshot().await;
    let view = build_revision_seam_review(&fx_head.workspace, &project, v3_head, &SeamReviewOptions::default(), 0, 10)
        .expect("head insertion report");
    assert_eq!(view.automatic_detection.summary.total_seams, 1);
    let seam = &view.automatic_detection.seams[0];
    assert_eq!(seam.seam_id, format!("{base_head}-tail"));
    assert_eq!(seam.timeline_frame, 85);
    assert_eq!(seam.evidence.removed_source_range, Some(SeamFrameRange::new(85, 100)));
    let trial = run_safe_correction_trial(
        &fx_head.workspace,
        trial_request_at(&fx_head, &seam.seam_id, "r4-head-insert-restore", &v3_head.to_string(), None),
    )
    .await
    .expect("restore head insertion residual");
    assert_eq!(trial.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
    let after = build_revision_seam_review(
        &fx_head.workspace,
        &fx_head.workspace.snapshot().await,
        trial.child_revision_id.unwrap(),
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .unwrap();
    assert_eq!(after.automatic_detection.summary.total_seams, 0);

    // Insert at tail of removed range: only residual [80,95) remains.
    let fx_tail = Fx::new("C05 R4 尾部插入", &[(80, 100)]).await;
    let v2_tail = fx_tail.remove_word("r4-tail-insert-base", "w1").await.revision_id;
    let base_tail = fx_tail.first_seam_id(v2_tail).await;
    let v3_tail = ordinary_insert_source(
        &fx_tail.workspace,
        &fx_tail.engines,
        fx_tail.project_id,
        "r4-tail-insert",
        &v2_tail.to_string(),
        fx_tail.asset_id,
        95,
        100,
        80,
    )
    .await;
    let project = fx_tail.workspace.snapshot().await;
    let view = build_revision_seam_review(&fx_tail.workspace, &project, v3_tail, &SeamReviewOptions::default(), 0, 10)
        .expect("tail insertion report");
    assert_eq!(view.automatic_detection.summary.total_seams, 1);
    let seam = &view.automatic_detection.seams[0];
    assert_eq!(seam.seam_id, base_tail);
    assert_eq!(seam.timeline_frame, 80);
    assert_eq!(seam.evidence.removed_source_range, Some(SeamFrameRange::new(80, 95)));
    let trial = run_safe_correction_trial(
        &fx_tail.workspace,
        trial_request_at(&fx_tail, &seam.seam_id, "r4-tail-insert-restore", &v3_tail.to_string(), None),
    )
    .await
    .expect("restore tail insertion residual");
    assert_eq!(trial.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
}

// ---------------------------------------------------------------------------
// C05 第 5 轮返工回归：不同素材插入原删区/多段/部分恢复/多实例真实残余
// ---------------------------------------------------------------------------

async fn add_broll_asset(fx: &Fx) -> Uuid {
    let b_id = Uuid::new_v4();
    let project = fx.workspace.snapshot().await;
    let source_asset = project.asset(fx.asset_id).expect("source asset");
    let source_path = fx.workspace.source_path(source_asset);
    let destination = fx.workspace.dir.join("media").join(format!("{b_id}.mp4"));
    fs::create_dir_all(destination.parent().unwrap()).unwrap();
    fs::copy(&source_path, &destination).expect("copy b-roll media");
    fx.workspace
        .update(|project| {
            project.assets.push(Asset {
                id: b_id,
                name: "broll.mp4".into(),
                extension: "mp4".into(),
                width: 160,
                height: 90,
                frames: 200,
                has_audio: true,
                cuts: Vec::new(),
                samples: Vec::new(),
                external_path: None,
                workspace_rel: None,
            });
            Ok(())
        })
        .await
        .expect("add b-roll asset");
    b_id
}

fn trial_record_json_count(workspace: &Workspace) -> usize {
    let trials = workspace.dir.join("review").join("trials");
    if !trials.exists() {
        return 0;
    }
    fs::read_dir(trials)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
        .count()
}

#[tokio::test]
async fn different_asset_inserted_into_removed_gap_is_single_seam_and_recovers_after_removal() {
    let fx = Fx::new("C05 R5 B-roll 单缝", &[(80, 100)]).await;
    let v2 = fx.remove_word("r5-broll-base", "w1").await.revision_id;
    let base_id = fx.first_seam_id(v2).await;
    let b_id = add_broll_asset(&fx).await;
    let v3 = ordinary_insert_source(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "r5-broll-insert",
        &v2.to_string(),
        b_id,
        0,
        10,
        80,
    )
    .await;
    let project = fx.workspace.snapshot().await;
    let rev3 = project.revision(v3).unwrap();
    assert_eq!(rev3.clips.len(), 3);
    assert_eq!(rev3.clips[1].asset_id, b_id);
    assert_eq!((rev3.clips[0].in_frame, rev3.clips[0].out_frame), (0, 80));
    assert_eq!((rev3.clips[2].in_frame, rev3.clips[2].out_frame), (100, 200));
    assert_eq!(rev3.clips[2].start_frame, 90);

    let view3 = build_revision_seam_review(
        &fx.workspace,
        &project,
        v3,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("b-roll report");
    assert_eq!(view3.automatic_detection.summary.total_seams, 1);
    let seam = &view3.automatic_detection.seams[0];
    assert_eq!(seam.seam_id, base_id);
    assert_eq!(seam.timeline_frame, 80);
    assert_eq!(seam.evidence.removed_source_range, Some(SeamFrameRange::new(80, 100)));
    assert_eq!(seam.left_clip.as_deref(), Some(rev3.clips[0].id.to_string().as_str()));
    assert_eq!(seam.right_clip.as_deref(), Some(rev3.clips[2].id.to_string().as_str()));

    // A/B audition points at one physical seam (both child/parent frame 80).
    let audition = ensure_seam_audition(&fx.engines, &fx.workspace, v3, &base_id, None)
        .await
        .expect("b-roll audition");
    assert_eq!(audition.manifest.seam_id, base_id);
    assert_eq!(audition.manifest.cut_identity.parent_seam_frame, 80);
    assert_eq!(audition.manifest.cut_identity.child_seam_frame, 80);
    assert_eq!(audition.manifest.a.seam_timeline_frame, 80);
    assert_eq!(audition.manifest.b.seam_timeline_frame, 80);

    // Non-flush A-A anchors are explicitly non-restorable; no trial record or
    // budget is consumed by the failed precheck.
    let error = run_safe_correction_trial(
        &fx.workspace,
        trial_request_at(&fx, &base_id, "r5-broll-trial-blocked", &v3.to_string(), None),
    )
    .await
    .expect_err("b-roll between A anchors blocks restore");
    assert_eq!(error.code, ReviewErrorCode::TrialNotRestorable);
    assert_eq!(error.context["reason"], "adjacent_clips_not_flush");
    assert_eq!(fx.version_count().await, 3);
    assert_eq!(trial_record_json_count(&fx.workspace), 0);

    // Removing the B-roll obstacle restores A-A timeline flush and the same
    // seam id becomes solvable; the failed precheck did not consume budget.
    let v4 = ordinary_remove_range(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "r5-broll-remove-obstacle",
        &v3.to_string(),
        80,
        90,
    )
    .await;
    let project4 = fx.workspace.snapshot().await;
    let view4 = build_revision_seam_review(
        &fx.workspace,
        &project4,
        v4,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("after obstacle removal report");
    assert_eq!(view4.automatic_detection.summary.total_seams, 1);
    assert_eq!(view4.automatic_detection.seams[0].seam_id, base_id);
    assert_eq!(view4.automatic_detection.seams[0].timeline_frame, 80);
    let restored = run_safe_correction_trial(
        &fx.workspace,
        trial_request_at(&fx, &base_id, "r5-broll-trial-restored", &v4.to_string(), None),
    )
    .await
    .expect("trial after obstacle removal");
    assert_eq!(restored.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
    assert!(restored.new_version);
    let v5 = restored.child_revision_id.expect("v5");
    let project5 = fx.workspace.snapshot().await;
    let view5 = build_revision_seam_review(
        &fx.workspace,
        &project5,
        v5,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("final report");
    assert_eq!(view5.automatic_detection.summary.total_seams, 0);
    assert_eq!(trial_record_json_count(&fx.workspace), 1);
}

#[tokio::test]
async fn multiple_different_asset_segments_inside_gap_do_not_duplicate_seams() {
    let fx = Fx::new("C05 R5 B-roll 多段", &[(80, 100)]).await;
    let v2 = fx.remove_word("r5-broll-multi-base", "w1").await.revision_id;
    let base_id = fx.first_seam_id(v2).await;
    let b_id = add_broll_asset(&fx).await;
    let v3 = ordinary_insert_source(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "r5-broll-multi-1",
        &v2.to_string(),
        b_id,
        0,
        5,
        80,
    )
    .await;
    let v4 = ordinary_insert_source(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "r5-broll-multi-2",
        &v3.to_string(),
        b_id,
        5,
        10,
        85,
    )
    .await;
    let project = fx.workspace.snapshot().await;
    let rev4 = project.revision(v4).unwrap();
    assert_eq!(rev4.clips.len(), 4);
    let view = build_revision_seam_review(
        &fx.workspace,
        &project,
        v4,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("multi b-roll report");
    assert_eq!(view.automatic_detection.summary.total_seams, 1);
    assert_eq!(view.automatic_detection.seams[0].seam_id, base_id);
    assert_eq!(view.automatic_detection.seams[0].timeline_frame, 80);
    assert_eq!(
        view.automatic_detection.seams[0].evidence.removed_source_range,
        Some(SeamFrameRange::new(80, 100))
    );
    let error = run_safe_correction_trial(
        &fx.workspace,
        trial_request_at(&fx, &base_id, "r5-broll-multi-trial", &v4.to_string(), None),
    )
    .await
    .expect_err("multi b-roll still blocks restore");
    assert_eq!(error.code, ReviewErrorCode::TrialNotRestorable);
    assert_eq!(trial_record_json_count(&fx.workspace), 0);
}

#[tokio::test]
async fn different_asset_before_prefix_or_after_suffix_keeps_single_restorable_seam() {
    // Prefix gap with B-roll occupying timeline before A.
    let fx_prefix = Fx::new("C05 R5 B-roll 前缀", &[(0, 10)]).await;
    let v2_prefix = fx_prefix.remove_word("r5-prefix-broll-base", "w1").await.revision_id;
    let base_prefix = fx_prefix.first_seam_id(v2_prefix).await;
    let b_prefix = add_broll_asset(&fx_prefix).await;
    let v3_prefix = ordinary_insert_source(
        &fx_prefix.workspace,
        &fx_prefix.engines,
        fx_prefix.project_id,
        "r5-prefix-broll-insert",
        &v2_prefix.to_string(),
        b_prefix,
        0,
        5,
        0,
    )
    .await;
    let project = fx_prefix.workspace.snapshot().await;
    let view = build_revision_seam_review(
        &fx_prefix.workspace,
        &project,
        v3_prefix,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("prefix b-roll report");
    assert_eq!(view.automatic_detection.summary.total_seams, 1);
    assert_eq!(view.automatic_detection.seams[0].seam_id, base_prefix);
    assert_eq!(view.automatic_detection.seams[0].timeline_frame, 5);
    assert_eq!(
        view.automatic_detection.seams[0].evidence.removed_source_range,
        Some(SeamFrameRange::new(0, 10))
    );
    assert_eq!(view.automatic_detection.seams[0].left_clip, None);
    let restored = run_safe_correction_trial(
        &fx_prefix.workspace,
        trial_request_at(
            &fx_prefix,
            &base_prefix,
            "r5-prefix-broll-restore",
            &v3_prefix.to_string(),
            None,
        ),
    )
    .await
    .expect("prefix b-roll restore");
    assert_eq!(restored.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
    let after = build_revision_seam_review(
        &fx_prefix.workspace,
        &fx_prefix.workspace.snapshot().await,
        restored.child_revision_id.unwrap(),
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .unwrap();
    assert_eq!(after.automatic_detection.summary.total_seams, 0);

    // Suffix gap with B-roll appended after A.
    let fx_suffix = Fx::new("C05 R5 B-roll 后缀", &[(190, 200)]).await;
    let v2_suffix = fx_suffix.remove_word("r5-suffix-broll-base", "w1").await.revision_id;
    let base_suffix = fx_suffix.first_seam_id(v2_suffix).await;
    let b_suffix = add_broll_asset(&fx_suffix).await;
    let v3_suffix = ordinary_insert_source(
        &fx_suffix.workspace,
        &fx_suffix.engines,
        fx_suffix.project_id,
        "r5-suffix-broll-insert",
        &v2_suffix.to_string(),
        b_suffix,
        0,
        5,
        190,
    )
    .await;
    let project = fx_suffix.workspace.snapshot().await;
    let view = build_revision_seam_review(
        &fx_suffix.workspace,
        &project,
        v3_suffix,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("suffix b-roll report");
    assert_eq!(view.automatic_detection.summary.total_seams, 1);
    assert_eq!(view.automatic_detection.seams[0].seam_id, base_suffix);
    assert_eq!(view.automatic_detection.seams[0].timeline_frame, 190);
    assert_eq!(
        view.automatic_detection.seams[0].evidence.removed_source_range,
        Some(SeamFrameRange::new(190, 200))
    );
    assert_eq!(view.automatic_detection.seams[0].right_clip, None);
    let restored = run_safe_correction_trial(
        &fx_suffix.workspace,
        trial_request_at(
            &fx_suffix,
            &base_suffix,
            "r5-suffix-broll-restore",
            &v3_suffix.to_string(),
            None,
        ),
    )
    .await
    .expect("suffix b-roll restore");
    assert_eq!(restored.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
    let after = build_revision_seam_review(
        &fx_suffix.workspace,
        &fx_suffix.workspace.snapshot().await,
        restored.child_revision_id.unwrap(),
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .unwrap();
    assert_eq!(after.automatic_detection.summary.total_seams, 0);
}

#[tokio::test]
async fn partial_restore_plus_different_asset_keeps_two_real_gaps_and_only_recoverable_tail_commits() {
    let fx = Fx::new("C05 R5 B-roll 部分恢复", &[(80, 100)]).await;
    let v2 = fx.remove_word("r5-mixed-base", "w1").await.revision_id;
    let base_id = fx.first_seam_id(v2).await;
    let v3 = ordinary_insert_source(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "r5-mixed-insert-a-piece",
        &v2.to_string(),
        fx.asset_id,
        85,
        95,
        80,
    )
    .await;
    let b_id = add_broll_asset(&fx).await;
    let v4 = ordinary_insert_source(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "r5-mixed-insert-broll",
        &v3.to_string(),
        b_id,
        0,
        3,
        80,
    )
    .await;
    let project = fx.workspace.snapshot().await;
    let rev4 = project.revision(v4).unwrap();
    let a_clips: Vec<_> = rev4.clips.iter().filter(|clip| clip.asset_id == fx.asset_id).collect();
    assert_eq!(a_clips.len(), 3);
    assert_eq!(a_clips[1].start_frame, 83);
    assert_eq!(a_clips[2].start_frame, 93);
    let view = build_revision_seam_review(
        &fx.workspace,
        &project,
        v4,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("mixed report");
    assert_eq!(view.automatic_detection.summary.total_seams, 2);
    let mut seams: Vec<_> = view.automatic_detection.seams.iter().collect();
    seams.sort_by_key(|seam| seam.timeline_frame);
    assert_eq!(seams[0].seam_id, base_id);
    assert_eq!(seams[0].timeline_frame, 80);
    assert_eq!(seams[0].evidence.removed_source_range, Some(SeamFrameRange::new(80, 85)));
    assert_eq!(seams[1].seam_id, format!("{base_id}-tail"));
    assert_eq!(seams[1].timeline_frame, 93);
    assert_eq!(seams[1].evidence.removed_source_range, Some(SeamFrameRange::new(95, 100)));

    // Head gap is blocked by the B-roll between A anchors.
    let blocked = run_safe_correction_trial(
        &fx.workspace,
        trial_request_at(&fx, &base_id, "r5-mixed-head-blocked", &v4.to_string(), None),
    )
    .await
    .expect_err("obstructed head gap is not restorable");
    assert_eq!(blocked.code, ReviewErrorCode::TrialNotRestorable);
    assert_eq!(trial_record_json_count(&fx.workspace), 0);

    // Tail gap is flush and independently recoverable.
    let tail_id = format!("{base_id}-tail");
    let tail_restored = run_safe_correction_trial(
        &fx.workspace,
        trial_request_at(&fx, &tail_id, "r5-mixed-tail-restored", &v4.to_string(), None),
    )
    .await
    .expect("tail gap restores");
    assert_eq!(tail_restored.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
    let v5 = tail_restored.child_revision_id.expect("v5");
    let project5 = fx.workspace.snapshot().await;
    let view5 = build_revision_seam_review(
        &fx.workspace,
        &project5,
        v5,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .unwrap();
    assert_eq!(view5.automatic_detection.summary.total_seams, 1);
    assert_eq!(view5.automatic_detection.seams[0].seam_id, base_id);
    assert_eq!(
        view5.automatic_detection.seams[0].evidence.removed_source_range,
        Some(SeamFrameRange::new(80, 85))
    );

    // Remove B-roll: head gap becomes flush and can still use the same base ID
    // (blocked precheck consumed no budget).
    let v6 = ordinary_remove_range(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "r5-mixed-remove-broll",
        &v5.to_string(),
        80,
        83,
    )
    .await;
    let project6 = fx.workspace.snapshot().await;
    let view6 = build_revision_seam_review(
        &fx.workspace,
        &project6,
        v6,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .unwrap();
    assert_eq!(view6.automatic_detection.summary.total_seams, 1);
    assert_eq!(view6.automatic_detection.seams[0].seam_id, base_id);
    let head_restored = run_safe_correction_trial(
        &fx.workspace,
        trial_request_at(&fx, &base_id, "r5-mixed-head-restored", &v6.to_string(), None),
    )
    .await
    .expect("head gap restores after obstacle removal");
    assert_eq!(head_restored.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
    let after = build_revision_seam_review(
        &fx.workspace,
        &fx.workspace.snapshot().await,
        head_restored.child_revision_id.unwrap(),
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .unwrap();
    assert_eq!(after.automatic_detection.summary.total_seams, 0);
    assert_eq!(trial_record_json_count(&fx.workspace), 2);
}

#[tokio::test]
async fn different_asset_in_one_gap_of_two_same_source_instances_stays_instance_scoped() {
    let fx = multi_instance_fx(
        "C05 R5 多实例 B-roll",
        &[("w1", 80, 100)],
        &[("w2", 80, 100)],
    )
    .await;
    let request = json!({
        "schema": "cutline.speech.v1",
        "project_id": fx.project_id.to_string(),
        "expected_revision": "v1",
        "index_snapshot": "idx-multi-r4",
        "request_id": "r5-multi-broll-base",
        "edits": [
            {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"},
            {"op": "remove_words", "clip": "c2", "first": "w2", "last_inclusive": "w2"}
        ]
    });
    let v2 = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect("two seams")
        .revision_id;
    let project2 = fx.workspace.snapshot().await;
    let view2 = build_revision_seam_review(
        &fx.workspace,
        &project2,
        v2,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .unwrap();
    assert_eq!(view2.automatic_detection.summary.total_seams, 2);
    let b_id = add_broll_asset(&fx).await;
    let v3 = ordinary_insert_source(
        &fx.workspace,
        &fx.engines,
        fx.project_id,
        "r5-multi-broll-insert",
        &v2.to_string(),
        b_id,
        0,
        10,
        80,
    )
    .await;
    let project3 = fx.workspace.snapshot().await;
    let view3 = build_revision_seam_review(
        &fx.workspace,
        &project3,
        v3,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .expect("multi instance b-roll report");
    assert_eq!(view3.automatic_detection.summary.total_seams, 2);
    let mut seams: Vec<_> = view3.automatic_detection.seams.iter().collect();
    seams.sort_by_key(|seam| seam.timeline_frame);
    assert_eq!(seams[0].timeline_frame, 80);
    assert_eq!(seams[1].timeline_frame, 270);
    assert_ne!(seams[0].seam_id, seams[1].seam_id);
    assert_ne!(seams[0].left_clip, seams[1].left_clip);
    assert_ne!(seams[0].right_clip, seams[1].right_clip);
    assert_eq!(seams[0].evidence.removed_source_range, Some(SeamFrameRange::new(80, 100)));
    assert_eq!(seams[1].evidence.removed_source_range, Some(SeamFrameRange::new(80, 100)));

    let first_blocked = run_safe_correction_trial(
        &fx.workspace,
        trial_request_at(
            &fx,
            &seams[0].seam_id,
            "r5-multi-broll-first",
            &v3.to_string(),
            None,
        ),
    )
    .await
    .expect_err("obstructed first instance gap cannot restore");
    assert_eq!(first_blocked.code, ReviewErrorCode::TrialNotRestorable);
    let second_restored = run_safe_correction_trial(
        &fx.workspace,
        trial_request_at(
            &fx,
            &seams[1].seam_id,
            "r5-multi-broll-second",
            &v3.to_string(),
            None,
        ),
    )
    .await
    .expect("flush second instance gap restores");
    assert_eq!(second_restored.outcome, SafeCorrectionOutcomeKind::AppliedImproved);
    let v4 = second_restored.child_revision_id.expect("v4");
    let project4 = fx.workspace.snapshot().await;
    let view4 = build_revision_seam_review(
        &fx.workspace,
        &project4,
        v4,
        &SeamReviewOptions::default(),
        0,
        10,
    )
    .unwrap();
    assert_eq!(view4.automatic_detection.summary.total_seams, 1);
    assert_eq!(view4.automatic_detection.seams[0].seam_id, seams[0].seam_id);
}
