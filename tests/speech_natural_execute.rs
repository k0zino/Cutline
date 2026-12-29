//! C04：自然模式实际执行、纯停顿缩短/恢复、保护与重放离线测试。
//!
//! 全部使用隔离 tempdir Store/Workspace、合成源字节、已验证转写缓存与显式
//! 重叠音频窗口；不调用真实模型、FFmpeg、网络或真实人声。真实听感/声学效果
//! 留后续授权评测。

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use cutline::{
    agent::Provider,
    application::{
        edit::{EditExecutionOptions, submit_edit_with_options},
        speech::{
            load_speech_index,
            natural::{
                NaturalAnalysisOutcome, NaturalAnalysisRequest,
                NaturalExecutionKind, NaturalPauseCandidate,
                NaturalSemanticExecuteRequest, PauseCandidateApplyRequest,
                analyze_natural_speech, apply_pause_candidate, build_and_register_natural_index,
                execute_natural_semantic_edit, list_natural_pause_records,
                load_natural_analysis_record, load_natural_execution_record,
                natural_analysis_path, natural_execution_path, natural_remove_words_request,
                verify_natural_projection, verify_natural_projection_with_expectation,
                NaturalExpectedInsertion, NaturalExpectedRemoval,
                NaturalProjectionExpectation,
            },
            protection::{
                self, ProtectionLockRequest, ProtectionObjectInput,
            },
            submit_speech_edit_value, SpeechApplicationError, SpeechApplicationErrorCode,
        },
    },
    audio::{
        Analysis, Cue, Mix, Sound,
        windows::{
            AUDIO_WINDOWS_SCHEMA_VERSION, AnalysisWindow, EventKind, SourceSpan,
            WindowEvent, WindowPlanRequest, WindowWord, WindowedTranscriptInput,
            build_overlap_index, plan_windows, summarize_index, TranscriptSummaryLimits,
        },
    },
    media::Engines,
    project::{
        Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, Overlay, OverlayMode,
        OverlaySource, Revision, Transition, TransitionKind,
    },
    speech::{
        SPEECH_EDIT_SCHEMA_V1, SpeechFrameRange, SpeechProtectedRange, SpeechRhythmMode,
        SpeechRhythmPolicy, SpeechSpeakerProfile,
    },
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

fn clip(
    id: Uuid,
    asset_id: Uuid,
    start_frame: i64,
    in_frame: i64,
    out_frame: i64,
    speed: f32,
) -> Clip {
    Clip {
        id,
        asset_id,
        in_frame,
        out_frame,
        start_frame,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed,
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

fn sound(id: Uuid, name: &str) -> Sound {
    Sound {
        id,
        turn_id: None,
        name: name.into(),
        credit: None,
        synth: None,
        analysis: Analysis {
            duration_ms: 60_000,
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

fn cue(sound_id: Uuid, role: &str, at_ms: u32) -> Cue {
    Cue::from_parts(sound_id, role, at_ms, 0, 0, 3_000, -12.0, 0, 0).expect("cue")
}

struct Fx {
    _temp: TempDir,
    data_dir: PathBuf,
    store: Option<Store>,
    workspace: Arc<Workspace>,
    project_id: Uuid,
    model: PathBuf,
}

impl Fx {
    async fn open(name: &str) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_dir = temp.path().join("data");
        let store = open_store_retry(&data_dir).await;
        let created = store.create(name.into()).await.expect("create project");
        let workspace = store.get(created.id).await.expect("workspace");
        let model = temp.path().join("fake-model.bin");
        fs::write(&model, b"model-v1").expect("write model");
        Self {
            _temp: temp,
            data_dir,
            store: Some(store),
            workspace,
            project_id: created.id,
            model,
        }
    }

    async fn reopen(mut self) -> Self {
        drop(self.store.take());
        let store = open_store_retry(&self.data_dir).await;
        self.workspace = store
            .get(self.project_id)
            .await
            .expect("workspace after reopen");
        self.store = Some(store);
        self
    }

    fn config(&self, version: &str) -> LocalBackendConfig {
        LocalBackendConfig {
            python: None,
            whisper_cpp: Some(PathBuf::from("/nonexistent/fake-whisper-cli")),
            openai_whisper: None,
            whisper_model: Some(self.model.to_string_lossy().into_owned()),
            model_version_override: Some(version.to_owned()),
            params: BTreeMap::new(),
        }
    }

    async fn seed(
        &self,
        rate: Rate,
        assets: Vec<Asset>,
        sounds: Vec<Sound>,
        revision: Revision,
    ) {
        fs::create_dir_all(self.workspace.dir.join("media")).expect("media dir");
        for asset in &assets {
            fs::write(
                self.workspace.dir.join("media").join(format!("{}.mp4", asset.id)),
                format!("synthetic-source-{}", asset.id),
            )
            .expect("write source media");
        }
        let revision_id = revision.id;
        self.workspace
            .update(|project| {
                project.rate = Some(rate);
                project.assets = assets;
                project.sounds = sounds;
                project.revisions = vec![revision];
                project.current = Some(revision_id);
                Ok(())
            })
            .await
            .expect("seed project");
    }

    async fn project_bytes(&self) -> Vec<u8> {
        fs::read(self.workspace.dir.join("project.json")).expect("project.json")
    }

    async fn version_count(&self) -> usize {
        self.workspace.snapshot().await.revisions.len()
    }

    async fn build_index(
        &self,
        snapshot_id: &str,
        revision: &str,
        language: Option<&str>,
        config: &LocalBackendConfig,
    ) -> cutline::application::speech::index::BuiltSpeechIndex {
        let request = cutline::application::speech::index::SpeechIndexBuildRequest {
            snapshot_id: snapshot_id.to_owned(),
            project_id: self.project_id,
            revision: revision.to_owned(),
            language: language.map(str::to_owned),
            policy: TranscribePolicy::local_only(),
            backend: config.clone(),
        };
        let built = cutline::application::speech::index::build_speech_index_from_revision(
            &self.workspace,
            &request,
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap_or_else(|error| panic!("build index {snapshot_id}: {error}"));
        cutline::application::speech::index::register_built_speech_index(
            &self.workspace,
            built.clone(),
        )
        .unwrap_or_else(|error| panic!("register index {snapshot_id}: {error}"));
        built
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
    panic!("store stayed locked: {}", last.unwrap_or_default());
}

fn duration_ms_for(rate: Rate, total_frames: i64) -> u32 {
    ((total_frames as f64 / rate.native_fps()) * 1000.0).round() as u32
}

fn frame_ms(frame: i64, rate: Rate) -> u32 {
    ((frame as f64) * 1000.0 * f64::from(rate.den) / f64::from(rate.num)).round() as u32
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
    let center = ((target_frame as f64) * 1000.0 * f64::from(rate.den) / f64::from(rate.num))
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
    panic!("no ms boundary maps to frame {target_frame} at {rate:?}");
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

fn transcript(
    rate: Rate,
    total_frames: i64,
    language: &str,
    segments: Vec<TranscriptSegment>,
) -> Transcript {
    Transcript {
        engine: "whisper-cli".into(),
        language: Some(language.into()),
        duration_ms: duration_ms_for(rate, total_frames),
        segments,
    }
}

async fn write_cache(
    fx: &Fx,
    rate: Rate,
    asset: &Asset,
    language: Option<&str>,
    config: &LocalBackendConfig,
    transcript: &Transcript,
) {
    let binding = SourceBindingInput::for_asset(asset.id);
    let identity = TranscriptIdentity::resolve(
        &fx.workspace.source_path(asset),
        rate,
        asset.frames,
        language,
        &binding,
        &TranscribePolicy::local_only(),
        config,
        None,
        &CancellationToken::new(),
    )
    .await
    .expect("resolve identity");
    write_verified_transcript(
        &fx.workspace.asset_transcript_path(asset.id),
        identity.key(),
        transcript,
    )
    .await
    .expect("write verified transcript");
}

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

fn audio_words_from_segment(
    rate: Rate,
    total_frames: i64,
    segment: &TranscriptSegment,
    confidence: f32,
) -> Vec<AudioWordSpec> {
    let _ = rate;
    let _ = total_frames;
    segment
        .words
        .iter()
        .map(|word| AudioWordSpec {
            text: word.word.clone(),
            start_frame: word.start_frame,
            end_frame: word.end_frame,
            confidence,
        })
        .collect()
}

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

fn clip_to_window(window: SourceSpan, span: SourceSpan) -> Option<SourceSpan> {
    let start_ms = window.start_ms.max(span.start_ms);
    let end_ms = window.end_ms.min(span.end_ms);
    (start_ms < end_ms).then(|| SourceSpan::new(start_ms, end_ms))
}

fn speaker_profile(
    built: &cutline::application::speech::index::BuiltSpeechIndex,
    median: i64,
    p90: i64,
    min_breath: i64,
) -> SpeechSpeakerProfile {
    let mut sentence_ids = Vec::new();
    for clip in &built.snapshot.clips {
        for sentence in &clip.sentences {
            sentence_ids.push(sentence.id.clone());
        }
    }
    SpeechSpeakerProfile {
        speaker_id: "speaker-main".into(),
        sentence_ids,
        median_pause_frames: median,
        p90_pause_frames: p90,
        min_breath_frames: Some(min_breath),
        natural_keep_ratio: None,
        tight_keep_ratio: None,
        preserve_keep_ratio: None,
        confidence: Some(0.98),
    }
}

fn base_request(
    fx: &Fx,
    snapshot_id: &str,
    expected_revision: &str,
    mode: SpeechRhythmMode,
    audio_windows: Vec<WindowedTranscriptInput>,
) -> NaturalAnalysisRequest {
    NaturalAnalysisRequest {
        project_id: fx.project_id,
        expected_revision: expected_revision.to_string(),
        index_snapshot: snapshot_id.to_string(),
        mode,
        audio_windows,
        recording_demo_ranges: Vec::new(),
        protected_ranges: Vec::new(),
        speaker_profiles: Vec::new(),
        pause_contexts: Vec::new(),
        policy: SpeechRhythmPolicy::default(),
    }
}

async fn analyze(
    fx: &Fx,
    request: NaturalAnalysisRequest,
) -> Result<NaturalAnalysisOutcome, SpeechApplicationError> {
    analyze_natural_speech(&fx.workspace, request).await
}

fn revision(
    id: Uuid,
    clips: Vec<Clip>,
    frames: i64,
    mix: Mix,
    overlays: Vec<Overlay>,
    captions: Vec<Caption>,
) -> Revision {
    Revision {
        id,
        number: 1,
        parent: None,
        actor: "test".into(),
        turn_id: Uuid::new_v4(),
        clips,
        rate: rate25(),
        width: 1280,
        height: 720,
        frames,
        focus_frame: 0,
        mix,
        overlays,
        captions,
    }
}

// ---------------------------------------------------------------------------
// S01: natural semantic deletion
// ---------------------------------------------------------------------------

struct S01Fixture {
    fx: Fx,
    asset: Asset,
    v1: Uuid,
    c1: Uuid,
    c2: Uuid,
    c3: Uuid,
    c4: Uuid,
    cap1: Uuid,
    audio: WindowedTranscriptInput,
    config: LocalBackendConfig,
    profile: SpeechSpeakerProfile,
}

async fn s01_fixture(name: &str, old_word_confidence: f32) -> S01Fixture {
    let fx = Fx::open(name).await;
    let rate = rate25();
    let asset = asset(Uuid::new_v4(), 700);
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let c3 = Uuid::new_v4();
    let c4 = Uuid::new_v4();
    let cap1 = Uuid::new_v4();
    let v1 = Uuid::new_v4();
    let rev = revision(
        v1,
        vec![
            clip(c1, asset.id, 0, 0, 140, 1.0),
            clip(c2, asset.id, 140, 150, 340, 1.0),
            clip(c3, asset.id, 330, 350, 500, 1.0),
            clip(c4, asset.id, 480, 0, 140, 1.0),
        ],
        620,
        Mix::default(),
        Vec::new(),
        vec![caption(cap1, 40, 110, "原字幕")],
    );
    fx.seed(rate, vec![asset.clone()], Vec::new(), rev).await;
    let config = fx.config("fake-model-v1");
    let s1 = segment_spec(
        rate,
        asset.frames,
        1,
        10,
        100,
        "我们今天 我们今天讲三个问题",
        &[
            (10, 22, "我们"),
            (22, 34, "今天"),
            (34, 46, "我们"),
            (46, 58, "今天"),
            (58, 70, "讲"),
            (70, 82, "三个"),
            (82, 94, "问题"),
        ],
    );
    let s2 = segment_spec(
        rate,
        asset.frames,
        2,
        160,
        245,
        "这个功能真的 真的很重要",
        &[
            (160, 175, "这个"),
            (175, 190, "功能"),
            (190, 205, "真的"),
            (205, 220, "真的"),
            (220, 230, "很"),
            (230, 245, "重要"),
        ],
    );
    let s3 = segment_spec(
        rate,
        asset.frames,
        3,
        360,
        464,
        "原价三百不对是三千元不要删除",
        &[
            (360, 375, "原价"),
            (375, 390, "三百"),
            (390, 404, "不对"),
            (404, 416, "是"),
            (416, 432, "三千元"),
            (432, 448, "不要"),
            (448, 464, "删除"),
        ],
    );
    let tr = transcript(rate, asset.frames, "zh", vec![s1.clone(), s2.clone(), s3.clone()]);
    write_cache(&fx, rate, &asset, Some("zh"), &config, &tr).await;
    let built = fx.build_index("idx-s01-v1", "v1", Some("zh"), &config).await;
    let mut audio_words = Vec::new();
    for word in &s1.words {
        let confidence = if word.start_frame >= 10 && word.end_frame <= 34 {
            old_word_confidence
        } else {
            0.96
        };
        audio_words.push(AudioWordSpec {
            text: word.word.clone(),
            start_frame: word.start_frame,
            end_frame: word.end_frame,
            confidence,
        });
    }
    audio_words.extend(audio_words_from_segment(rate, asset.frames, &s2, 0.96));
    audio_words.extend(audio_words_from_segment(rate, asset.frames, &s3, 0.96));
    let audio = build_audio_windows(
        &asset.id.to_string(),
        rate,
        asset.frames,
        10_000,
        2_000,
        &audio_words,
        &[AudioPauseSpec {
            start_frame: 250,
            end_frame: 285,
            confidence: 0.96,
        }],
    );
    let profile = speaker_profile(&built, 12, 20, 5);
    S01Fixture {
        fx,
        asset,
        v1,
        c1,
        c2,
        c3,
        c4,
        cap1,
        audio,
        config,
        profile,
    }
}

#[tokio::test]
async fn s01_semantic_retake_executes_strict_v1_and_preserves_protected_cases() {
    let fx = s01_fixture("C04 S01 semantic", 0.96).await;
    let mut request = base_request(
        &fx.fx,
        "idx-s01-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    request.speaker_profiles = vec![fx.profile.clone()];
    request.recording_demo_ranges = vec![speech_demo_range(235, 280, "demo")];
    let outcome = analyze(&fx.fx, request).await.expect("natural analysis");
    assert!(!outcome.replayed);
    assert!(!outcome.record.execution_performed);
    assert!(!outcome.record.planning_only);

    let adopted_c4: Vec<_> = outcome
        .record
        .adopted_word_candidates
        .iter()
        .filter(|candidate| candidate.clip_id == "c4")
        .collect();
    assert_eq!(adopted_c4.len(), 1, "c4 unfinished retake adopted");
    let c4_candidate = adopted_c4[0].clone();
    assert_eq!(c4_candidate.first_word_id, "w21");
    assert_eq!(c4_candidate.last_word_id, "w22");
    assert_eq!(c4_candidate.safe_window.source_range, SpeechFrameRange::new(10, 34));
    // c1/c2/c3 protected semantics are not adopted for deletion.
    assert!(
        outcome
            .record
            .adopted_word_candidates
            .iter()
            .all(|candidate| candidate.clip_id != "c2" && candidate.clip_id != "c3")
    );
    // Demo pause is protected and never adopted.
    assert!(outcome.record.adopted_pause_candidates.is_empty());
    let demo_pause = outcome
        .record
        .candidate_report
        .candidates
        .iter()
        .find(|candidate| {
            candidate.pause_id.is_some()
                && candidate
                    .protection
                    .as_ref()
                    .is_some_and(|protection| {
                        protection.reason
                            == cutline::speech::SpeechProtectionReason::DemoPause
                    })
        })
        .expect("demo pause candidate");
    assert_eq!(demo_pause.decision, cutline::speech::SpeechCandidateDecision::Keep);
    // Semantic protections appear in candidate report: emphasis repeat, negation,
    // number/correction protected.
    let reason_set: std::collections::BTreeSet<_> = outcome
        .record
        .candidate_report
        .candidates
        .iter()
        .flat_map(|candidate| candidate.reason_codes.iter().copied())
        .collect();
    assert!(reason_set.contains(&cutline::speech::SpeechReasonCode::EmphasisRepeat));
    assert!(reason_set.contains(&cutline::speech::SpeechReasonCode::NegationProtected));
    assert!(reason_set.contains(&cutline::speech::SpeechReasonCode::NumberProtected));
    assert!(reason_set.iter().any(|reason| {
        matches!(
            reason,
            cutline::speech::SpeechReasonCode::CorrectedAmountProtected
                | cutline::speech::SpeechReasonCode::CorrectionMarkerProtected
                | cutline::speech::SpeechReasonCode::CorrectionRelationProtected
        )
    }));
    // Analysis replay is deterministic and does not create a version.
    let replay = analyze(&fx.fx, base_request(
        &fx.fx,
        "idx-s01-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    )).await;
    // Different request (no profile/demo) has its own deterministic analysis id.
    let _ = replay;
    assert_eq!(fx.fx.version_count().await, 1);

    // Lock c1 (opening/reused instance) after analysis; the c4 edit is later and
    // must still be allowed, while executing c1's adopted candidate is rejected.
    let c1_candidate = outcome
        .record
        .adopted_word_candidates
        .iter()
        .find(|candidate| candidate.clip_id == "c1")
        .expect("c1 retake candidate");
    let lock = protection::lock_protection(
        &fx.fx.workspace,
        ProtectionLockRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            request_id: "lock-s01-c1".into(),
            object: ProtectionObjectInput::Clip {
                clip: fx.c1.to_string(),
            },
        },
    )
    .await
    .expect("lock c1");
    let baseline_project = fx.fx.project_bytes().await;
    let error = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "req-locked-c1".into(),
            candidate_ids: vec![c1_candidate.candidate_id.clone()],
        },
    )
    .await
    .expect_err("locked candidate rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::LockedRegion, "{error:?}");
    assert_eq!(fx.fx.version_count().await, 1);
    assert_eq!(fx.fx.project_bytes().await, baseline_project);

    // Execute c4 only.
    let execute = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "req-natural-retake-c4".into(),
            candidate_ids: vec![c4_candidate.candidate_id.clone()],
        },
    )
    .await
    .expect("execute c4 retake");
    assert!(!execute.replayed);
    assert_eq!(execute.kind, NaturalExecutionKind::RemoveWords);
    assert_eq!(execute.revision_number, 2);
    assert_eq!(execute.version_count, 2);
    let typed = execute
        .record
        .semantic_request
        .as_ref()
        .expect("strict v1 request recorded");
    assert_eq!(typed.schema, SPEECH_EDIT_SCHEMA_V1);
    assert_eq!(typed.edits.len(), 1);
    match &typed.edits[0] {
        cutline::speech::SpeechEdit::RemoveWords {
            clip,
            first,
            last_inclusive,
        } => {
            assert_eq!(clip, "c4");
            assert_eq!(first, "w21");
            assert_eq!(last_inclusive, "w22");
        }
        other => panic!("unexpected semantic edit: {other:?}"),
    }
    let project = fx.fx.workspace.snapshot().await;
    let v2 = project.current().expect("current v2");
    assert_eq!(v2.number, 2);
    assert_eq!(v2.frames, 620 - 24);
    let c1_clip = v2.clips.iter().find(|clip| clip.id == fx.c1).expect("c1 preserved");
    assert_eq!((c1_clip.in_frame, c1_clip.out_frame), (0, 140));
    let c2_clip = v2.clips.iter().find(|clip| clip.id == fx.c2).expect("c2 preserved");
    assert_eq!((c2_clip.in_frame, c2_clip.out_frame), (150, 340));
    let c3_clip = v2.clips.iter().find(|clip| clip.id == fx.c3).expect("c3 preserved");
    assert_eq!((c3_clip.in_frame, c3_clip.out_frame), (350, 500));
    // c4 split around removed unfinished retake; complete second occurrence kept.
    let c4_left = v2.clips.iter().find(|clip| clip.id == fx.c4).expect("c4 left");
    assert_eq!((c4_left.in_frame, c4_left.out_frame), (0, 10));
    let c4_right = v2
        .clips
        .iter()
        .find(|clip| clip.in_frame == 34 && clip.out_frame == 140)
        .expect("c4 right keeps complete second occurrence");
    assert_ne!(c4_right.id, fx.c4);
    // Lock preserved after unrelated natural semantic edit.
    assert!(protection::protection_state_for_revision(&fx.fx.workspace, v2.id)
        .expect("state")
        .expect("state exists")
        .locks
        .iter()
        .any(|item| item.lock_id == lock.lock_id));

    // Rebuild child index with C02: deleted old retake gone from c4, final
    // complete restatement and protected meanings remain; c1 instance intact.
    let built_v2 = fx
        .fx
        .build_index("idx-s01-v2", &v2.id.to_string(), Some("zh"), &fx.config)
        .await;
    let child_texts: Vec<String> = built_v2
        .document
        .clips
        .iter()
        .flat_map(|clip| clip.sentences.iter())
        .map(|sentence| sentence.body_text.clone())
        .collect();
    assert!(child_texts.iter().any(|text| text.contains("真的")));
    assert!(child_texts.iter().any(|text| text.contains("三千元")));
    assert!(child_texts.iter().any(|text| text.contains("不要")));
    // c4 words no longer include old source [10,34); complete second occurrence
    // [34,94) remains; c1 still contains the full original retake + complete phrase.
    let c4_doc = built_v2
        .document
        .clips
        .iter()
        .find(|clip| clip.clip_uuid == c4_right.id)
        .expect("c4 right doc");
    // The leftover cut inside the original sentence is a C02 cut-boundary
    // degradation, so words are not fabricated; the clip source range [34,140)
    // still contains the complete second occurrence [34,100) and its text.
    assert_eq!(c4_doc.source_in_frame, 34);
    assert_eq!(c4_doc.source_out_frame, 140);
    assert!(c4_doc
        .sentences
        .iter()
        .any(|sentence| sentence.body_text.contains("我们今天讲三个问题")));
    assert!(c4_doc
        .sentences
        .iter()
        .flat_map(|sentence| sentence.words.iter())
        .all(|word| word.source_range.start_frame >= 34));
    let c1_doc = built_v2
        .document
        .clips
        .iter()
        .find(|clip| clip.clip_uuid == fx.c1)
        .expect("c1 doc");
    assert!(c1_doc
        .sentences
        .iter()
        .flat_map(|sentence| sentence.words.iter())
        .any(|word| word.text == "我们" && word.source_range.start_frame == 10));

    // Same request_id/candidate retry returns original v2 and never adds a version.
    let retry = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "req-natural-retake-c4".into(),
            candidate_ids: vec![c4_candidate.candidate_id.clone()],
        },
    )
    .await
    .expect("replay semantic");
    assert!(retry.replayed);
    assert_eq!(retry.revision_id, execute.revision_id);
    assert_eq!(retry.version_count, 2);
    assert_eq!(fx.fx.version_count().await, 2);
    // Same request_id with a different candidate conflicts stably, zero write.
    let bytes_before = fx.fx.project_bytes().await;
    let conflict = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "req-natural-retake-c4".into(),
            candidate_ids: vec![c1_candidate.candidate_id.clone()],
        },
    )
    .await
    .expect_err("same request id different candidate conflicts");
    assert_eq!(conflict.code, SpeechApplicationErrorCode::Conflict, "{conflict:?}");
    assert_eq!(fx.fx.version_count().await, 2);
    assert_eq!(fx.fx.project_bytes().await, bytes_before);

    // Raw v1 cannot smuggle extra op/manual timing.
    let raw = json!({
        "schema": SPEECH_EDIT_SCHEMA_V1,
        "project_id": fx.fx.project_id.to_string(),
        "expected_revision": v2.id.to_string(),
        "index_snapshot": "idx-s01-v2",
        "request_id": "req-raw-invalid",
        "edits": [{
            "op": "remove_words",
            "clip": "c1",
            "first": "w1",
            "last_inclusive": "w1",
            "start_frame": 1
        }],
    });
    let raw_error = submit_speech_edit_value(&fx.fx.workspace, &raw)
        .await
        .expect_err("raw v1 manual field rejected");
    assert_eq!(raw_error.code, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(fx.fx.version_count().await, 2);

    // Projection and protection status verified after execution.
    let report = verify_natural_projection(&fx.fx.workspace, fx.v1, v2.id)
        .expect("projection report");
    assert!(report.locks_preserved, "lock preserved: {report:?}");
    let caption_item = report
        .captions
        .iter()
        .find(|item| item.id == fx.cap1.to_string())
        .expect("caption preserved");
    assert!(caption_item.preserved);
    assert_eq!(caption_item.child_text.as_deref(), Some("原字幕"));
    // Manual caption edit later captures and blocks natural/pause changes over it.
    let edited = submit_edit_with_options(
        &fx.fx.workspace,
        &Engines::from_env(),
        &Provider::from_env().expect("provider"),
        &json!({
            "project_id": fx.fx.project_id.to_string(),
            "request_id": "manual-caption-s01",
            "expected_revision": v2.id.to_string(),
            "proof": "none",
            "compact": true,
            "caption_ops": [{"op": "patch", "id": fx.cap1.to_string(), "text": "人工改字"}]
        }),
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("manual caption edit");
    let v3 = edited.commit.revision_id;
    let project_after_manual = fx.fx.workspace.snapshot().await;
    let v3_rev = project_after_manual.revision(v3).expect("v3");
    assert_eq!(
        v3_rev.captions.iter().find(|c| c.id == fx.cap1).map(|c| c.text.as_str()),
        Some("人工改字")
    );
    // Build v3 index and natural analysis: candidate under manual caption range
    // is protected and not adopted.
    let built_v3 = fx
        .fx
        .build_index("idx-s01-v3", &v3.to_string(), Some("zh"), &fx.config)
        .await;
    let mut req_v3 = base_request(
        &fx.fx,
        "idx-s01-v3",
        &v3.to_string(),
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req_v3.speaker_profiles = vec![speaker_profile(&built_v3, 12, 20, 5)];
    let analysis_v3 = analyze(&fx.fx, req_v3).await.expect("analysis v3");
    assert!(
        analysis_v3
            .record
            .adopted_word_candidates
            .iter()
            .all(|candidate| candidate.clip_id != "c2" && candidate.clip_id != "c3")
    );
    assert!(analysis_v3
        .record
        .adopted_word_candidates
        .iter()
        .all(|candidate| !ranges_overlap_local(
            candidate.timeline_range,
            SpeechFrameRange::new(40, 110)
        )));
    // Direct strict v1 attempt to remove a word under the manual caption range
    // is rejected by C03 with zero writes and caption text preserved.
    let word_under_caption = built_v3
        .document
        .clips
        .iter()
        .find(|clip| clip.clip_uuid == fx.c1)
        .and_then(|clip| {
            clip.sentences
                .iter()
                .flat_map(|sentence| sentence.words.iter())
                .find(|word| word.source_range.start_frame == 46)
        })
        .expect("word under manual caption");
    let bytes_before_manual_reject = fx.fx.project_bytes().await;
    let manual_reject = submit_speech_edit_value(
        &fx.fx.workspace,
        &json!({
            "schema": SPEECH_EDIT_SCHEMA_V1,
            "project_id": fx.fx.project_id.to_string(),
            "expected_revision": v3.to_string(),
            "index_snapshot": "idx-s01-v3",
            "request_id": "req-manual-reject",
            "edits": [{
                "op": "remove_words",
                "clip": "c1",
                "first": word_under_caption.word_id,
                "last_inclusive": word_under_caption.word_id
            }]
        }),
    )
    .await
    .expect_err("manual caption protected word rejected zero write");
    assert_eq!(manual_reject.code, SpeechApplicationErrorCode::LockedRegion, "{manual_reject:?}");
    assert_eq!(fx.fx.version_count().await, 3);
    assert_eq!(fx.fx.project_bytes().await, bytes_before_manual_reject);
    assert_eq!(
        fx.fx
            .workspace
            .snapshot()
            .await
            .revision(v3)
            .expect("v3")
            .captions
            .iter()
            .find(|c| c.id == fx.cap1)
            .map(|c| c.text.as_str()),
        Some("人工改字")
    );
}

// Local helper to keep call sites concise.
fn speech_demo_range(start: i64, end: i64, id: &str) -> SpeechRecordingDemoRange {
    SpeechRecordingDemoRange {
        id: id.into(),
        timeline_start_frame: start,
        timeline_end_frame: end,
        label: Some("demo".into()),
    }
}
use cutline::speech::SpeechRecordingDemoRange;

// ---------------------------------------------------------------------------
// S02: pure pause trim + strict v1 restore + replay/restart
// ---------------------------------------------------------------------------

struct S02Fixture {
    fx: Fx,
    asset: Asset,
    c1: Uuid,
    cap1: Uuid,
    ov1: Uuid,
    audio: WindowedTranscriptInput,
    config: LocalBackendConfig,
    built_v1: cutline::application::speech::index::BuiltSpeechIndex,
}

async fn s02_fixture(name: &str) -> S02Fixture {
    let fx = Fx::open(name).await;
    let rate = rate25();
    let asset = asset(Uuid::new_v4(), 600);
    let c1 = Uuid::new_v4();
    let v1 = Uuid::new_v4();
    let cap1 = Uuid::new_v4();
    let ov1 = Uuid::new_v4();
    let music_sound = Uuid::new_v4();
    let sfx_sound = Uuid::new_v4();
    let mix = Mix {
        source_gain_db: 0.0,
        duck_music: false,
        // Round 2 moved the fixture music cue from 10000ms to 18000ms because
        // the conservative music-cue overlap guard rejects the second pause
        // after semantic deletion; the original 10000ms scenario remains
        // explicitly covered as safely rejected in the R3 regression below.
        cues: vec![
            cue(music_sound, "music", 18_000),
            cue(sfx_sound, "effect", 17_000),
        ],
    };
    let rev = revision(
        v1,
        vec![clip(c1, asset.id, 0, 0, 600, 1.0)],
        600,
        mix,
        vec![overlay(ov1, asset.id, 430, 470, 20)],
        vec![caption(cap1, 20, 70, "开场字幕")],
    );
    fx.seed(
        rate,
        vec![asset.clone()],
        vec![sound(music_sound, "music"), sound(sfx_sound, "sfx")],
        rev,
    )
    .await;
    let config = fx.config("fake-model-v1");
    let s1 = segment_spec(
        rate,
        asset.frames,
        1,
        20,
        60,
        "开场",
        &[(20, 40, "开场"), (40, 60, "白")],
    );
    let s2 = segment_spec(
        rate,
        asset.frames,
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
        asset.frames,
        3,
        400,
        468,
        "结束语",
        &[(400, 420, "结束"), (420, 468, "语")],
    );
    let tr = transcript(rate, asset.frames, "zh", vec![s1.clone(), s2.clone(), s3.clone()]);
    write_cache(&fx, rate, &asset, Some("zh"), &config, &tr).await;
    let built_v1 = fx.build_index("idx-s02-v1", "v1", Some("zh"), &config).await;
    let mut audio_words = Vec::new();
    for seg in [&s1, &s2, &s3] {
        audio_words.extend(audio_words_from_segment(rate, asset.frames, seg, 0.96));
    }
    let pauses = [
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
    ];
    let audio = build_audio_windows(
        &asset.id.to_string(),
        rate,
        asset.frames,
        5_000,
        1_000,
        &audio_words,
        &pauses,
    );
    S02Fixture {
        fx,
        asset,
        c1,
        cap1,
        ov1,
        audio,
        config,
        built_v1,
    }
}

#[tokio::test]
async fn s02_pause_trim_restores_only_word_free_gap_and_keeps_deleted_words_out() {
    let fx = s02_fixture("C04 S02 pause").await;
    // 1) Natural semantic removal creates a gap containing deleted words.
    let mut req = base_request(
        &fx.fx,
        "idx-s02-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req.speaker_profiles = vec![speaker_profile(&fx.built_v1, 20, 30, 10)];
    let analysis_v1 = analyze(&fx.fx, req).await.expect("analysis v1");
    let retake = analysis_v1
        .record
        .adopted_word_candidates
        .iter()
        .find(|candidate| candidate.clip_id == "c1")
        .expect("retake candidate")
        .clone();
    let semantic = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s02-v1".into(),
            request_id: "req-s02-semantic".into(),
            candidate_ids: vec![retake.candidate_id.clone()],
        },
    )
    .await
    .expect("semantic remove words");
    assert_eq!(semantic.revision_number, 2);
    let v2 = semantic.revision_id;
    let project_v2 = fx.fx.workspace.snapshot().await;
    let v2_rev = project_v2.revision(v2).expect("v2").clone();
    assert_eq!(v2_rev.frames, 600 - 24);
    assert_eq!(v2_rev.clips.len(), 2);

    // 2) Build C02 index on v2 and analyze pure pauses from full audio windows.
    let built_v2 = fx
        .fx
        .build_index("idx-s02-v2", &v2.to_string(), Some("zh"), &fx.config)
        .await;
    let pause_joins_none = collect_restore_candidates_public(&fx.fx, &v2)
        .await
        .expect("restore candidates after semantic");
    assert!(pause_joins_none
        .candidates
        .iter()
        .all(|candidate| !candidate.breath_available && candidate.safe_range.is_none()));
    let mut req2 = base_request(
        &fx.fx,
        "idx-s02-v2",
        &v2.to_string(),
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req2.speaker_profiles = vec![speaker_profile(&built_v2, 20, 30, 10)];
    let analysis_v2 = analyze(&fx.fx, req2).await.expect("analysis v2");
    let pauses = analysis_v2.record.adopted_pause_candidates.clone();
    assert_eq!(pauses.len(), 2, "two pure pause candidates: {pauses:?}");
    let first = pauses
        .iter()
        .find(|candidate| candidate.pause_id.contains("-80-140"))
        .expect("first pure pause candidate")
        .clone();
    let second = pauses
        .iter()
        .find(|candidate| candidate.pause_id.contains("-320-372"))
        .expect("second pure pause candidate")
        .clone();
    assert!(first.removed_source_range.start_frame >= 80);
    assert!(first.removed_source_range.end_frame <= 140);
    assert!(second.removed_source_range.start_frame >= 320);
    assert!(second.removed_source_range.end_frame <= 372);
    assert_ne!(first.candidate_id, second.candidate_id);

    // 3) Apply only the first pause candidate; second pause remains untouched.
    let pause_apply = apply_pause_candidate(
        &fx.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx.fx.project_id,
            expected_revision: v2.to_string(),
            index_snapshot: "idx-s02-v2".into(),
            request_id: "req-s02-pause".into(),
            candidate_id: first.candidate_id.clone(),
        },
    )
    .await
    .expect("apply pause candidate");
    assert_eq!(pause_apply.kind, NaturalExecutionKind::PauseTrim);
    assert_eq!(pause_apply.revision_number, 3);
    let v3 = pause_apply.revision_id;
    let removed_source = first.removed_source_range;
    let removed_timeline_len = first.removed_timeline_range.len();
    let seam = pause_apply.pause_seam.as_ref().expect("pause seam record").clone();
    assert_eq!(seam.removed_source_range, removed_source);
    assert_eq!(seam.left_clip_source_range.end_frame, removed_source.start_frame);
    assert_eq!(seam.right_clip_source_range.start_frame, removed_source.end_frame);
    assert_eq!(pause_apply.parent_revision_id, v2);
    assert_eq!(seam.left_clip_uuid, seam.parent_clip_uuid);
    assert!(removed_source.start_frame > 80 && removed_source.end_frame < 140);

    // Retry same candidate/request: no new version, same seam, replayed.
    let pause_retry = apply_pause_candidate(
        &fx.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx.fx.project_id,
            expected_revision: v2.to_string(),
            index_snapshot: "idx-s02-v2".into(),
            request_id: "req-s02-pause".into(),
            candidate_id: first.candidate_id.clone(),
        },
    )
    .await
    .expect("retry pause candidate");
    assert!(pause_retry.replayed);
    assert_eq!(pause_retry.revision_id, v3);
    assert_eq!(fx.fx.version_count().await, 3);
    // Same request id with other candidate conflicts zero write.
    let bytes_before = fx.fx.project_bytes().await;
    let conflict = apply_pause_candidate(
        &fx.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx.fx.project_id,
            expected_revision: v2.to_string(),
            index_snapshot: "idx-s02-v2".into(),
            request_id: "req-s02-pause".into(),
            candidate_id: second.candidate_id.clone(),
        },
    )
    .await
    .expect_err("same request id other candidate conflicts");
    assert_eq!(conflict.code, SpeechApplicationErrorCode::Conflict, "{conflict:?}");
    assert_eq!(fx.fx.version_count().await, 3);
    assert_eq!(fx.fx.project_bytes().await, bytes_before);

    // Post-trim projection and protection checks.
    let v2_to_v3 = verify_natural_projection(&fx.fx.workspace, v2, v3).expect("projection v2->v3");
    assert!(v2_to_v3.safe, "captions/overlays/audio preserved: {v2_to_v3:?}");
    assert_eq!(v2_to_v3.frame_delta, -removed_timeline_len);
    let cap = v2_to_v3
        .captions
        .iter()
        .find(|item| item.id == fx.cap1.to_string())
        .expect("caption");
    assert_eq!(cap.parent_text.as_deref(), Some("开场字幕"));
    assert_eq!(cap.child_text.as_deref(), Some("开场字幕"));
    let ov = v2_to_v3
        .overlays
        .iter()
        .find(|item| item.id == fx.ov1.to_string())
        .expect("overlay");
    assert!(ov.preserved);
    assert_eq!(v2_to_v3.audio_cues.len(), 2);
    assert!(v2_to_v3.audio_cues.iter().all(|item| item.preserved));
    // Second pause region still exists unchanged in its clip.
    let project_v3 = fx.fx.workspace.snapshot().await;
    let v3_rev = project_v3.revision(v3).expect("v3");
    let second_clip = v3_rev
        .clips
        .iter()
        .find(|clip| clip.in_frame <= 320 && clip.out_frame >= 372)
        .expect("second pause clip unchanged");
    assert!(second_clip.in_frame <= 320 && second_clip.out_frame >= 372);

    // 4) Rebuild child index with C02 + verified natural pause joins; deleted
    // word gap remains non-restorable, pure pause join is restorable.
    let built_v3 = build_and_register_natural_index(
        &fx.fx.workspace,
        cutline::application::speech::index::SpeechIndexBuildRequest {
            snapshot_id: "idx-s02-v3".into(),
            project_id: fx.fx.project_id,
            revision: v3.to_string(),
            language: Some("zh".into()),
            policy: TranscribePolicy::local_only(),
            backend: fx.config.clone(),
        },
    )
    .await
    .expect("natural child index v3");
    let pause_join = built_v3
        .snapshot
        .joins
        .iter()
        .find(|join| join.breath_available && join.id.starts_with("pj"))
        .expect("pause join present")
        .clone();
    let word_join = built_v3
        .snapshot
        .joins
        .iter()
        .find(|join| !join.breath_available && join.id.starts_with('j'))
        .expect("deleted-word join present")
        .clone();
    let word_gap = built_v3
        .timing
        .joins
        .iter()
        .find(|join| join.id == word_join.id)
        .expect("word join timing");
    assert!(ranges_overlap_local(
        SpeechFrameRange::new(word_gap.left_source_frame, word_gap.right_source_frame),
        SpeechFrameRange::new(200, 224)
    ));
    let pause_timing = built_v3
        .timing
        .joins
        .iter()
        .find(|join| join.id == pause_join.id)
        .expect("pause join timing");
    assert_eq!(pause_timing.left_source_frame, removed_source.start_frame);
    assert_eq!(pause_timing.right_source_frame, removed_source.end_frame);
    // Deleted-word gap cannot be restored as pure pause (strict v1).
    let bytes_before_restore = fx.fx.project_bytes().await;
    let v1_index = load_speech_index(&fx.fx.workspace, "idx-s02-v3")
        .expect("load index")
        .expect("index exists");
    assert_eq!(v1_index.resolved_revision_id, v3);
    let word_restore = submit_speech_edit_value(
        &fx.fx.workspace,
        &json!({
            "schema": SPEECH_EDIT_SCHEMA_V1,
            "project_id": fx.fx.project_id.to_string(),
            "expected_revision": v3.to_string(),
            "index_snapshot": "idx-s02-v3",
            "request_id": "req-restore-word-gap",
            "edits": [{"op": "restore_pause", "join": word_join.id, "amount": "one_breath"}]
        }),
    )
    .await
    .expect_err("word gap cannot restore as pause");
    assert_eq!(word_restore.code, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(
        word_restore.speech_error.as_ref().map(|e| e.code),
        Some(cutline::speech::SpeechEditErrorCode::JoinNoBreath)
    );
    assert_eq!(fx.fx.version_count().await, 3);
    assert_eq!(fx.fx.project_bytes().await, bytes_before_restore);

    // 5) Restore the pure pause through strict v1 restore_pause. Only the
    // removed word-free range returns; deleted words stay out.
    let restore = submit_speech_edit_value(
        &fx.fx.workspace,
        &json!({
            "schema": SPEECH_EDIT_SCHEMA_V1,
            "project_id": fx.fx.project_id.to_string(),
            "expected_revision": v3.to_string(),
            "index_snapshot": "idx-s02-v3",
            "request_id": "req-s02-restore-pause",
            "edits": [{"op": "restore_pause", "join": pause_join.id, "amount": "one_breath"}]
        }),
    )
    .await
    .expect("restore pure pause");
    assert_eq!(restore.revision_number, 4);
    let v4 = restore.revision_id;
    let project_v4 = fx.fx.workspace.snapshot().await;
    let v4_rev = project_v4.revision(v4).expect("v4");
    assert_eq!(v4_rev.frames, 600 - 24);
    assert_eq!(restore.join_records.len(), 1);
    let join_record = &restore.join_records[0];
    assert_eq!(join_record.restored_source_range, removed_source);
    assert_eq!(join_record.recoverable_source_range, first.source_range);
    assert!(join_record.restored_source_range.end_frame <= 140);
    assert!(!ranges_overlap_local(
        join_record.restored_source_range,
        SpeechFrameRange::new(200, 224)
    ));
    // Deleted words are still not in the restored revision's C02 index.
    let built_v4 = build_and_register_natural_index(
        &fx.fx.workspace,
        cutline::application::speech::index::SpeechIndexBuildRequest {
            snapshot_id: "idx-s02-v4".into(),
            project_id: fx.fx.project_id,
            revision: v4.to_string(),
            language: Some("zh".into()),
            policy: TranscribePolicy::local_only(),
            backend: fx.config.clone(),
        },
    )
    .await
    .expect("natural child index v4");
    assert!(built_v4
        .document
        .clips
        .iter()
        .flat_map(|clip| clip.sentences.iter())
        .flat_map(|sentence| sentence.words.iter())
        .all(|word| !ranges_overlap_local(word.source_range, SpeechFrameRange::new(200, 224))));
    // Restored pause join disappeared; old/other join cannot restore again.
    assert!(built_v4.snapshot.joins.iter().all(|join| !join.breath_available));
    let gone = submit_speech_edit_value(
        &fx.fx.workspace,
        &json!({
            "schema": SPEECH_EDIT_SCHEMA_V1,
            "project_id": fx.fx.project_id.to_string(),
            "expected_revision": v4.to_string(),
            "index_snapshot": "idx-s02-v4",
            "request_id": "req-restore-gone",
            "edits": [{"op": "restore_pause", "join": pause_join.id, "amount": "one_breath"}]
        }),
    )
    .await
    .expect_err("disappeared pause join cannot restore again");
    assert_eq!(gone.code, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(fx.fx.version_count().await, 4);
    // Retry same restore request_id returns v4 unchanged.
    let restore_retry = submit_speech_edit_value(
        &fx.fx.workspace,
        &json!({
            "schema": SPEECH_EDIT_SCHEMA_V1,
            "project_id": fx.fx.project_id.to_string(),
            "expected_revision": v3.to_string(),
            "index_snapshot": "idx-s02-v3",
            "request_id": "req-s02-restore-pause",
            "edits": [{"op": "restore_pause", "join": pause_join.id, "amount": "one_breath"}]
        }),
    )
    .await
    .expect("replay restore");
    assert!(restore_retry.replayed);
    assert_eq!(restore_retry.revision_id, v4);
    assert_eq!(fx.fx.version_count().await, 4);
    // Projection v3->v4 preserved captions/overlays/audio and restored exact gap.
    let v3_to_v4 = verify_natural_projection(&fx.fx.workspace, v3, v4).expect("projection v3->v4");
    assert!(v3_to_v4.safe, "projection safe: {v3_to_v4:?}");
    assert_eq!(v3_to_v4.frame_delta, removed_timeline_len);
    // Restart/reopen: records and replay remain recoverable.
    let fx = fx.fx.reopen().await;
    let project_after_reopen = fx.workspace.snapshot().await;
    assert_eq!(project_after_reopen.revisions.len(), 4);
    let analysis_reloaded =
        load_natural_analysis_record(&fx.workspace, &analysis_v2.analysis_id).expect("analysis reload");
    assert_eq!(analysis_reloaded, analysis_v2.record);
    let pause_record = load_natural_execution_record(&fx.workspace, v3)
        .expect("pause record load")
        .expect("pause record present");
    assert_eq!(pause_record.kind, NaturalExecutionKind::PauseTrim);
    assert_eq!(pause_record.pause_seam.as_ref(), Some(&seam));
    let listed = list_natural_pause_records(&fx.workspace, v4).expect("list pause records");
    assert!(listed.iter().any(|record| record.revision_id == v3));
    // Repair missing pause execution record on same request id without new version.
    fs::remove_file(natural_execution_path(&fx.workspace, v3)).expect("remove execution record");
    assert!(load_natural_execution_record(&fx.workspace, v3).expect("load").is_none());
    let repaired = apply_pause_candidate(
        &fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx.project_id,
            expected_revision: v2.to_string(),
            index_snapshot: "idx-s02-v2".into(),
            request_id: "req-s02-pause".into(),
            candidate_id: first.candidate_id.clone(),
        },
    )
    .await
    .expect("repair execution record on replay");
    assert!(repaired.replayed);
    assert!(repaired.seams_repaired);
    assert_eq!(repaired.revision_id, v3);
    assert_eq!(fx.version_count().await, 4);
    assert!(natural_execution_path(&fx.workspace, v3).exists());
    // Corrupt execution record is reported, not overwritten.
    let path = natural_execution_path(&fx.workspace, v3);
    let good_bytes = fs::read(&path).expect("record bytes");
    fs::write(&path, b"{\"corrupt\":true}").expect("corrupt record");
    let corrupt = apply_pause_candidate(
        &fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx.project_id,
            expected_revision: v2.to_string(),
            index_snapshot: "idx-s02-v2".into(),
            request_id: "req-s02-pause".into(),
            candidate_id: first.candidate_id.clone(),
        },
    )
    .await
    .expect_err("corrupt record must not be overwritten");
    assert_eq!(corrupt.code, SpeechApplicationErrorCode::CorruptRecord, "{corrupt:?}");
    assert_eq!(fs::read(&path).expect("corrupt bytes"), b"{\"corrupt\":true}");
    fs::write(&path, good_bytes).expect("restore record bytes");
}

fn ranges_overlap_local(left: SpeechFrameRange, right: SpeechFrameRange) -> bool {
    left.start_frame < right.end_frame && right.start_frame < left.end_frame
}

async fn collect_restore_candidates_public(
    fx: &Fx,
    revision_id: &Uuid,
) -> Result<cutline::application::speech::index::SpeechRestoreCandidateSet, SpeechApplicationError> {
    let project = fx.workspace.snapshot().await;
    cutline::application::speech::index::collect_restore_candidates(
        &fx.workspace,
        &project,
        *revision_id,
    )
}

// ---------------------------------------------------------------------------
// S01: missing evidence / low confidence / model unavailable / insufficient audio
// ---------------------------------------------------------------------------

#[tokio::test]
async fn s01_missing_timing_low_confidence_model_and_audio_insufficiency_keep_original() {
    // Low confidence: old retake words are uncertain/kept, no adopted delete.
    let fx = s01_fixture("C04 S01 low confidence", 0.50).await;
    let mut req = base_request(
        &fx.fx,
        "idx-s01-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req.speaker_profiles = vec![fx.profile.clone()];
    let outcome = analyze(&fx.fx, req).await.expect("low confidence analysis");
    assert!(outcome.record.adopted_word_candidates.is_empty());
    assert!(outcome
        .record
        .evidence_gaps
        .iter()
        .any(|gap| gap.reason
            == cutline::application::speech::natural::NaturalEvidenceGapReason::LowConfidence));
    let bytes = fx.fx.project_bytes().await;
    let reject = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "req-low-confidence".into(),
            candidate_ids: vec!["wc-missing".into()],
        },
    )
    .await
    .expect_err("no adopted candidate");
    assert_eq!(reject.code, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(fx.fx.version_count().await, 1);
    assert_eq!(fx.fx.project_bytes().await, bytes);

    // Insufficient audio: empty audio windows -> uncertain/kept, zero adoption.
    let mut no_audio = base_request(
        &fx.fx,
        "idx-s01-v1",
        "v1",
        SpeechRhythmMode::Natural,
        Vec::new(),
    );
    no_audio.speaker_profiles = vec![fx.profile.clone()];
    let no_audio_outcome = analyze(&fx.fx, no_audio).await.expect("no audio analysis");
    assert!(no_audio_outcome.record.adopted_word_candidates.is_empty());
    assert!(no_audio_outcome.record.adopted_pause_candidates.is_empty());
    assert!(no_audio_outcome
        .record
        .evidence_gaps
        .iter()
        .any(|gap| gap.reason
            == cutline::application::speech::natural::NaturalEvidenceGapReason::AudioEvidenceMissing));
    // Incomplete coverage also blocks pause adoption (keep original).
    let mut incomplete = fx.audio.clone();
    incomplete.windows.truncate(incomplete.windows.len().saturating_sub(1));
    let mut incomplete_req = base_request(
        &fx.fx,
        "idx-s01-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![incomplete],
    );
    incomplete_req.speaker_profiles = vec![fx.profile.clone()];
    let incomplete_outcome = analyze(&fx.fx, incomplete_req).await.expect("incomplete audio");
    assert!(incomplete_outcome.record.adopted_pause_candidates.is_empty());
    assert!(incomplete_outcome
        .record
        .evidence_gaps
        .iter()
        .any(|gap| gap.reason
            == cutline::application::speech::natural::NaturalEvidenceGapReason::AudioCoverageIncomplete));
    assert_eq!(fx.fx.version_count().await, 1);

    // Missing word timing: degraded sentence has no words and is never deleted.
    let fx_missing = Fx::open("C04 S01 missing word timing").await;
    let rate = rate25();
    let asset_a = asset(Uuid::new_v4(), 200);
    let c1 = Uuid::new_v4();
    let v1 = Uuid::new_v4();
    let rev = revision(
        v1,
        vec![clip(c1, asset_a.id, 0, 0, 200, 1.0)],
        200,
        Mix::default(),
        Vec::new(),
        Vec::new(),
    );
    fx_missing
        .seed(rate, vec![asset_a.clone()], Vec::new(), rev)
        .await;
    let config = fx_missing.config("fake-model-v1");
    let seg = segment_spec(rate, asset_a.frames, 1, 20, 100, "没有词级时间", &[]);
    let tr = transcript(rate, asset_a.frames, "zh", vec![seg]);
    write_cache(&fx_missing, rate, &asset_a, Some("zh"), &config, &tr).await;
    let built = fx_missing
        .build_index("idx-missing-words", "v1", Some("zh"), &config)
        .await;
    assert!(built.document.clips[0].sentences[0].degraded);
    let audio = build_audio_windows(
        &asset_a.id.to_string(),
        rate,
        asset_a.frames,
        5_000,
        1_000,
        &[],
        &[],
    );
    let mut req = base_request(
        &fx_missing,
        "idx-missing-words",
        "v1",
        SpeechRhythmMode::Natural,
        vec![audio],
    );
    req.speaker_profiles = vec![speaker_profile(&built, 12, 20, 5)];
    let outcome = analyze(&fx_missing, req).await.expect("missing timing analysis");
    assert!(outcome.record.adopted_word_candidates.is_empty());
    assert!(outcome.record.evidence_gaps.iter().any(|gap| {
        gap.reason
            == cutline::application::speech::natural::NaturalEvidenceGapReason::MissingWordTiming
    }));
    assert_eq!(fx_missing.version_count().await, 1);

    // Model/cache unavailable: building index without verified cache fails
    // structured and leaves project/version untouched.
    let fx_no_model = Fx::open("C04 S01 model unavailable").await;
    let asset_b = asset(Uuid::new_v4(), 120);
    let c1 = Uuid::new_v4();
    let v1 = Uuid::new_v4();
    let rev = revision(
        v1,
        vec![clip(c1, asset_b.id, 0, 0, 120, 1.0)],
        120,
        Mix::default(),
        Vec::new(),
        Vec::new(),
    );
    fx_no_model
        .seed(rate, vec![asset_b], Vec::new(), rev)
        .await;
    let config = fx_no_model.config("fake-model-v1");
    let bytes_before = fx_no_model.project_bytes().await;
    let build_error = cutline::application::speech::index::build_speech_index_from_revision(
        &fx_no_model.workspace,
        &cutline::application::speech::index::SpeechIndexBuildRequest {
            snapshot_id: "idx-no-model".into(),
            project_id: fx_no_model.project_id,
            revision: "v1".into(),
            language: Some("zh".into()),
            policy: TranscribePolicy::local_only(),
            backend: config.clone(),
        },
        None,
        &CancellationToken::new(),
    )
    .await
    .expect_err("no cache/model must not build a fresh index");
    assert_eq!(
        build_error.context.get("stage").and_then(Value::as_str),
        Some("build")
    );
    assert_eq!(fx_no_model.version_count().await, 1);
    assert_eq!(fx_no_model.project_bytes().await, bytes_before);

    // Removing the trusted cache after registration makes analysis stale and
    // keeps the original sentence/version unchanged.
    let cache_path = fx.fx.workspace.asset_transcript_path(fx.asset.id);
    fs::remove_file(&cache_path).expect("remove transcript cache");
    let mut stale_req = base_request(
        &fx.fx,
        "idx-s01-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    stale_req.speaker_profiles = vec![fx.profile.clone()];
    let stale = analyze(&fx.fx, stale_req)
        .await
        .expect_err("missing transcript cache invalidates index");
    assert!(
        matches!(
            stale.code,
            SpeechApplicationErrorCode::StaleSnapshot | SpeechApplicationErrorCode::Storage
        ),
        "{stale:?}"
    );
    assert_eq!(fx.fx.version_count().await, 1);
}

// ---------------------------------------------------------------------------
// S01: >601s and 17th pause full index decision (no summary truncation)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn s01_long_601s_and_seventeenth_pause_are_indexed_for_decisions() {
    let fx = Fx::open("C04 S01 long 601s").await;
    let rate = rate25();
    let total_frames = 15_050; // 602s at 25fps
    let asset = asset(Uuid::new_v4(), total_frames);
    let c1 = Uuid::new_v4();
    let v1 = Uuid::new_v4();
    let rev = revision(
        v1,
        vec![clip(c1, asset.id, 0, 0, total_frames, 1.0)],
        total_frames,
        Mix::default(),
        Vec::new(),
        Vec::new(),
    );
    fx.seed(rate, vec![asset.clone()], Vec::new(), rev).await;
    let config = fx.config("fake-model-v1");
    // A line after 601s (frame 15042..15048).
    let seg = segment_spec(
        rate,
        asset.frames,
        1,
        15_042,
        15_048,
        "六百零一秒之后",
        &[
            (15_042, 15_044, "六百"),
            (15_044, 15_046, "零一"),
            (15_046, 15_048, "秒"),
        ],
    );
    let tr = transcript(rate, asset.frames, "zh", vec![seg.clone()]);
    write_cache(&fx, rate, &asset, Some("zh"), &config, &tr).await;
    let built = fx.build_index("idx-long-601", "v1", Some("zh"), &config).await;
    let word_specs = audio_words_from_segment(rate, asset.frames, &seg, 0.96);
    // 20 pauses total; 17th at 400000ms (10000 frames); a pause after 601s at
    // frame 15030..15038 (601.2s..601.52s).
    let mut pauses = Vec::new();
    for index in 0..19u32 {
        let start_frame = 2_000 + i64::from(index) * 500;
        let start_frame = if index == 16 { 10_000 } else { start_frame };
        pauses.push(AudioPauseSpec {
            start_frame,
            end_frame: start_frame + 8,
            confidence: 0.96,
        });
    }
    pauses.push(AudioPauseSpec {
        start_frame: 15_030,
        end_frame: 15_038,
        confidence: 0.96,
    });
    assert_eq!(pauses.len(), 20);
    let audio = build_audio_windows(
        &asset.id.to_string(),
        rate,
        asset.frames,
        30_000,
        5_000,
        &word_specs,
        &pauses,
    );
    let full_index = build_overlap_index(&audio).expect("full overlap index");
    assert_eq!(full_index.pauses().len(), 20);
    // The short summary is truncated, but the complete index keeps all pauses.
    let summary = summarize_index(&full_index, TranscriptSummaryLimits::default());
    assert!(summary.truncated);
    let mut request = base_request(
        &fx,
        "idx-long-601",
        "v1",
        SpeechRhythmMode::Natural,
        vec![audio],
    );
    request.speaker_profiles = vec![speaker_profile(&built, 2, 4, 1)];
    let outcome = analyze(&fx, request).await.expect("long analysis");
    let pause_candidates: Vec<&NaturalPauseCandidate> = outcome
        .record
        .adopted_pause_candidates
        .iter()
        .collect();
    let pause_report: Vec<_> = outcome
        .record
        .candidate_report
        .candidates
        .iter()
        .filter(|candidate| candidate.pause_id.is_some())
        .collect();
    assert_eq!(pause_report.len(), 20, "all 20 pauses candidates (incl 17th/last)");
    assert!(outcome
        .record
        .rhythm_plan
        .decisions
        .iter()
        .any(|decision| decision.pause_id.contains("-10000-10008")));
    assert!(outcome
        .record
        .rhythm_plan
        .decisions
        .iter()
        .any(|decision| decision.pause_id.contains("-15030-15038")));
    assert!(pause_candidates
        .iter()
        .any(|candidate| candidate.source_range.start_frame == 15_030));
    assert!(outcome
        .record
        .audio_sources
        .iter()
        .any(|source| source.pause_count == 20));
    // The >601s line is fully indexed in the C02 document.
    assert!(built
        .document
        .clips
        .iter()
        .flat_map(|clip| clip.sentences.iter())
        .any(|sentence| sentence.body_text.contains("六百零一秒之后")));
}

// ---------------------------------------------------------------------------
// S02: lock / manual caption / projection-unsafe / planning-only / retries
// ---------------------------------------------------------------------------

#[tokio::test]
async fn s02_lock_projection_unsafe_and_planning_only_modes_do_not_execute() {
    let fx = s02_fixture("C04 S02 protections").await;
    let mut req = base_request(
        &fx.fx,
        "idx-s02-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req.speaker_profiles = vec![speaker_profile(&fx.built_v1, 20, 30, 10)];
    let analysis = analyze(&fx.fx, req).await.expect("analysis v1");
    let pause = analysis
        .record
        .adopted_pause_candidates
        .iter()
        .find(|candidate| candidate.pause_id.contains("-80-140"))
        .expect("pause candidate")
        .clone();
    // Lock the first pure pause range; execution is rejected zero-write.
    let lock = protection::lock_protection(
        &fx.fx.workspace,
        ProtectionLockRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            request_id: "lock-s02-pause".into(),
            object: ProtectionObjectInput::Range {
                clip: fx.c1.to_string(),
                start_frame: 85,
                end_frame: 135,
            },
        },
    )
    .await
    .expect("lock pause");
    let bytes_before = fx.fx.project_bytes().await;
    let error = apply_pause_candidate(
        &fx.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s02-v1".into(),
            request_id: "req-pause-locked".into(),
            candidate_id: pause.candidate_id.clone(),
        },
    )
    .await
    .expect_err("locked pause rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::LockedRegion, "{error:?}");
    assert_eq!(fx.fx.version_count().await, 1);
    assert_eq!(fx.fx.project_bytes().await, bytes_before);
    let project = fx.fx.workspace.snapshot().await;
    assert!(protection::protection_state_for_revision(&fx.fx.workspace, project.current().unwrap().id)
        .expect("state")
        .expect("state exists")
        .locks
        .iter()
        .any(|item| item.lock_id == lock.lock_id));

    // Planning-only modes: tight/preserve produce plans only, no adoption, no write.
    for mode in [SpeechRhythmMode::Tight, SpeechRhythmMode::PreserveOriginal] {
        let mut plan_req = base_request(
            &fx.fx,
            "idx-s02-v1",
            "v1",
            mode,
            vec![fx.audio.clone()],
        );
        plan_req.speaker_profiles = vec![speaker_profile(&fx.built_v1, 20, 30, 10)];
        let planned = analyze(&fx.fx, plan_req)
            .await
            .unwrap_or_else(|error| panic!("plan {mode:?}: {error}"));
        assert!(planned.record.planning_only);
        assert_eq!(planned.record.mode, mode);
        assert!(planned.record.adopted_word_candidates.is_empty());
        assert!(planned.record.adopted_pause_candidates.is_empty());
        assert!(!planned.record.execution_performed);
        assert_eq!(planned.record.rhythm_plan.strategy, mode);
        assert_eq!(fx.fx.version_count().await, 1);
        let conversion = natural_remove_words_request(
            &planned.record,
            &["any".into()],
            "req-planning",
        )
        .expect_err("planning only cannot convert to execution request");
        assert_eq!(conversion.code, SpeechApplicationErrorCode::InvalidRequest);
    }

    // Projection unsafe: a pause candidate overlapping a caption is not adopted.
    let unsafe_fixture = s02_fixture("C04 S02 unsafe caption").await;
    // Put a caption over the first pause middle [92,128) of source/timeline.
    let mut caption_rev = unsafe_fixture
        .fx
        .workspace
        .snapshot()
        .await
        .current()
        .cloned()
        .expect("v1");
    caption_rev.captions = vec![caption(Uuid::new_v4(), 92, 128, "跨停顿字幕")];
    unsafe_fixture
        .fx
        .workspace
        .update(|project| {
            project.revisions = vec![caption_rev.clone()];
            project.current = Some(caption_rev.id);
            Ok(())
        })
        .await
        .expect("update caption");
    // Index snapshot registered from original revision geometry shares clip
    // geometry but index record revision_id is v1; the caption change is only
    // in project revision with same id (not a new version in this fixture).
    let built = unsafe_fixture.built_v1.clone();
    let mut req = base_request(
        &unsafe_fixture.fx,
        "idx-s02-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![unsafe_fixture.audio.clone()],
    );
    req.speaker_profiles = vec![speaker_profile(&built, 20, 30, 10)];
    let unsafe_analysis = analyze(&unsafe_fixture.fx, req).await.expect("unsafe analysis");
    assert!(unsafe_analysis
        .record
        .adopted_pause_candidates
        .iter()
        .all(|candidate| !candidate.pause_id.contains("-80-140")));
    assert!(unsafe_analysis.record.evidence_gaps.iter().any(|gap| {
        gap.reason
            == cutline::application::speech::natural::NaturalEvidenceGapReason::PauseProjectionUnsafe
    }));
    let bytes = unsafe_fixture.fx.project_bytes().await;
    assert_eq!(unsafe_fixture.fx.version_count().await, 1);
    assert_eq!(unsafe_fixture.fx.project_bytes().await, bytes);
}

#[tokio::test]
async fn s02_manual_caption_and_reused_source_instances_remain_untouched() {
    // Reuse fixture: manual caption edit + pause trim later; caption preserved,
    // manual caption state and unrelated second pause/seam preserved.
    let fx = s02_fixture("C04 S02 manual caption").await;
    let edited = submit_edit_with_options(
        &fx.fx.workspace,
        &Engines::from_env(),
        &Provider::from_env().expect("provider"),
        &json!({
            "project_id": fx.fx.project_id.to_string(),
            "request_id": "manual-s02-caption",
            "expected_revision": "v1".to_string(),
            "proof": "none",
            "compact": true,
            "caption_ops": [{"op": "patch", "id": fx.cap1.to_string(), "text": "人工开场"}]
        }),
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("manual caption edit");
    let v2 = edited.commit.revision_id;
    let state_v2 = protection::protection_state_for_revision(&fx.fx.workspace, v2)
        .expect("state")
        .expect("state exists");
    assert_eq!(state_v2.manual_caption_edits.len(), 1);
    assert_eq!(state_v2.manual_caption_edits[0].text, "人工开场");
    // Build index v2 and analyze pauses; manual caption is outside pause range
    // and must be preserved while the pause candidate executes.
    let built_v2 = fx
        .fx
        .build_index("idx-s02-manual-v2", &v2.to_string(), Some("zh"), &fx.config)
        .await;
    let mut req = base_request(
        &fx.fx,
        "idx-s02-manual-v2",
        &v2.to_string(),
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req.speaker_profiles = vec![speaker_profile(&built_v2, 20, 30, 10)];
    let analysis = analyze(&fx.fx, req).await.expect("analysis v2");
    let pause = analysis
        .record
        .adopted_pause_candidates
        .iter()
        .find(|candidate| candidate.pause_id.contains("-80-140"))
        .expect("pause candidate")
        .clone();
    let applied = apply_pause_candidate(
        &fx.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx.fx.project_id,
            expected_revision: v2.to_string(),
            index_snapshot: "idx-s02-manual-v2".into(),
            request_id: "req-s02-manual-pause".into(),
            candidate_id: pause.candidate_id.clone(),
        },
    )
    .await
    .expect("apply pause with manual caption");
    let v3 = applied.revision_id;
    let report = verify_natural_projection(&fx.fx.workspace, v2, v3)
        .expect("projection v2->v3");
    assert!(report.safe, "manual caption preserved: {report:?}");
    let manual = report
        .manual_captions
        .iter()
        .find(|item| item.kind == "manual_caption")
        .expect("manual caption record");
    assert!(manual.preserved);
    assert_eq!(manual.parent_text.as_deref(), Some("人工开场"));
    assert_eq!(manual.child_text.as_deref(), Some("人工开场"));
    let project_v3 = fx.fx.workspace.snapshot().await;
    let v3_rev = project_v3.revision(v3).expect("v3");
    assert_eq!(
        v3_rev
            .captions
            .iter()
            .find(|caption| caption.id == fx.cap1)
            .map(|caption| caption.text.as_str()),
        Some("人工开场")
    );
    // Unrelated second pause clip remains source-identical.
    assert!(v3_rev
        .clips
        .iter()
        .any(|clip| clip.in_frame <= 320 && clip.out_frame >= 372));
}


#[tokio::test]
async fn s01_ambiguous_single_repeat_is_review_not_deleted_and_unknown_pause_fields_rejected() {
    let fx = Fx::open("C04 S01 ambiguous repeat").await;
    let rate = rate25();
    let asset = asset(Uuid::new_v4(), 200);
    let c1 = Uuid::new_v4();
    let v1 = Uuid::new_v4();
    let rev = revision(
        v1,
        vec![clip(c1, asset.id, 0, 0, 200, 1.0)],
        200,
        Mix::default(),
        Vec::new(),
        Vec::new(),
    );
    fx.seed(rate, vec![asset.clone()], Vec::new(), rev).await;
    let config = fx.config("fake-model-v1");
    let seg = segment_spec(
        rate,
        asset.frames,
        1,
        20,
        100,
        "我们 我们 好",
        &[
            (20, 35, "我们"),
            (35, 50, "我们"),
            (50, 65, "好"),
        ],
    );
    let tr = transcript(rate, asset.frames, "zh", vec![seg.clone()]);
    write_cache(&fx, rate, &asset, Some("zh"), &config, &tr).await;
    let built = fx.build_index("idx-ambiguous", "v1", Some("zh"), &config).await;
    let audio = build_audio_windows(
        &asset.id.to_string(),
        rate,
        asset.frames,
        5_000,
        1_000,
        &audio_words_from_segment(rate, asset.frames, &seg, 0.96),
        &[],
    );
    let mut req = base_request(
        &fx,
        "idx-ambiguous",
        "v1",
        SpeechRhythmMode::Natural,
        vec![audio],
    );
    req.speaker_profiles = vec![speaker_profile(&built, 12, 20, 5)];
    let outcome = analyze(&fx, req).await.expect("ambiguous analysis");
    assert!(outcome.record.adopted_word_candidates.is_empty());
    let review = outcome
        .record
        .candidate_report
        .candidates
        .iter()
        .find(|candidate| candidate.kind == cutline::speech::SpeechCandidateKind::Restatement)
        .expect("restatement candidate");
    assert_eq!(review.decision, cutline::speech::SpeechCandidateDecision::Review);
    assert!(review.reason_codes.contains(&cutline::speech::SpeechReasonCode::AmbiguousContext));
    assert_eq!(fx.version_count().await, 1);

    // Pause candidate apply rejects unknown/manual frame fields before any write.
    let parsed: Result<PauseCandidateApplyRequest, _> = serde_json::from_value(json!({
        "project_id": fx.project_id.to_string(),
        "expected_revision": "v1",
        "index_snapshot": "idx-ambiguous",
        "request_id": "bad-pause-shape",
        "candidate_id": "pc-x",
        "removed_timeline_range": {"start_frame": 0, "end_frame": 1}
    }));
    assert!(parsed.is_err(), "client frame/time fields are forbidden");
    let bytes = fx.project_bytes().await;
    let missing = apply_pause_candidate(
        &fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-ambiguous".into(),
            request_id: "missing-pause-candidate".into(),
            candidate_id: "pc-missing".into(),
        },
    )
    .await
    .expect_err("unknown candidate rejected zero write");
    assert_eq!(missing.code, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(missing.context["reason"], json!("candidate_not_found"));
    assert_eq!(fx.version_count().await, 1);
    assert_eq!(fx.project_bytes().await, bytes);
}

#[tokio::test]
async fn s02_pause_candidate_revalidates_freshness_and_local_evidence_zero_write() {
    let fx = s02_fixture("C04 S02 stale freshness").await;
    let mut req = base_request(
        &fx.fx,
        "idx-s02-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req.speaker_profiles = vec![speaker_profile(&fx.built_v1, 20, 30, 10)];
    let analysis = analyze(&fx.fx, req).await.expect("analysis");
    let pause = analysis
        .record
        .adopted_pause_candidates
        .iter()
        .find(|candidate| candidate.pause_id.contains("-80-140"))
        .expect("pause candidate")
        .clone();
    let bytes_before = fx.fx.project_bytes().await;
    // Change the source media bytes: bound freshness must fail before commit.
    fs::write(
        fx.fx.workspace.dir.join("media").join(format!("{}.mp4", fx.asset.id)),
        b"mutated-source-bytes",
    )
    .expect("mutate source");
    let error = apply_pause_candidate(
        &fx.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s02-v1".into(),
            request_id: "req-s02-stale-source".into(),
            candidate_id: pause.candidate_id.clone(),
        },
    )
    .await
    .expect_err("stale source rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::StaleSnapshot, "{error:?}");
    assert_eq!(fx.fx.version_count().await, 1);
    assert_eq!(fx.fx.project_bytes().await, bytes_before);
}

// ---------------------------------------------------------------------------
// C04 rework round 2: regression tests for independent review counterexamples
// ---------------------------------------------------------------------------

fn edit_input(project_id: Uuid, request_id: &str, expected: &str, extra: Value) -> Value {
    let mut map = extra.as_object().cloned().unwrap_or_default();
    map.insert("project_id".into(), json!(project_id.to_string()));
    map.insert("request_id".into(), json!(request_id));
    map.insert("expected_revision".into(), json!(expected));
    map.insert("proof".into(), json!("none"));
    map.insert("compact".into(), json!(true));
    Value::Object(map)
}

async fn replace_current_mix_cues(fx: &Fx, cues: Vec<Cue>) {
    let current = fx
        .workspace
        .snapshot()
        .await
        .current()
        .cloned()
        .expect("current revision");
    let mut updated = current.clone();
    updated.mix.cues = cues;
    fx.workspace
        .update(|project| {
            if let Some(slot) = project.revisions.iter_mut().find(|rev| rev.id == current.id) {
                *slot = updated.clone();
            }
            project.current = Some(updated.id);
            Ok(())
        })
        .await
        .expect("update revision mix cues");
}

fn truncate_audio_input(
    input: &WindowedTranscriptInput,
    new_duration_ms: u32,
) -> WindowedTranscriptInput {
    let mut windows = Vec::new();
    for window in &input.windows {
        let start = window.span.start_ms.min(new_duration_ms);
        let end = window.span.end_ms.min(new_duration_ms);
        if start >= end {
            continue;
        }
        let win_span = SourceSpan::new(start, end);
        let mut next = window.clone();
        next.span = win_span;
        next.words.retain_mut(|item| {
            let s = item.span.start_ms.max(win_span.start_ms);
            let e = item.span.end_ms.min(win_span.end_ms);
            if s < e {
                item.span = SourceSpan::new(s, e);
                true
            } else {
                false
            }
        });
        next.segments.retain_mut(|item| {
            let s = item.span.start_ms.max(win_span.start_ms);
            let e = item.span.end_ms.min(win_span.end_ms);
            if s < e {
                item.span = SourceSpan::new(s, e);
                true
            } else {
                false
            }
        });
        next.events.retain_mut(|item| {
            let s = item.span.start_ms.max(win_span.start_ms);
            let e = item.span.end_ms.min(win_span.end_ms);
            if s < e {
                item.span = SourceSpan::new(s, e);
                true
            } else {
                false
            }
        });
        windows.push(next);
    }
    WindowedTranscriptInput {
        schema_version: input.schema_version,
        source_id: input.source_id.clone(),
        duration_ms: new_duration_ms,
        windows,
    }
}

fn extend_audio_duration(input: &WindowedTranscriptInput, new_duration_ms: u32) -> WindowedTranscriptInput {
    let mut next = input.clone();
    next.duration_ms = new_duration_ms;
    if let Some(last) = next.windows.last_mut() {
        last.span.end_ms = new_duration_ms;
    }
    next
}

fn clear_natural_analyses(fx: &Fx) {
    let dir = fx.workspace.dir.join("speech").join("natural").join("analyses");
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                fs::remove_file(path).expect("remove analysis sidecar");
            }
        }
    }
}

#[tokio::test]
async fn r2_pause_candidate_rejects_audio_cue_overlap_and_boundaries_zero_write() {
    let cases: Vec<(&str, Vec<(&str, u32, u32)>)> = vec![
        ("effect_inside", vec![("effect", 4_400, 1_000)]),
        ("effect_start_boundary", vec![("effect", 3_680, 1_000)]),
        ("effect_end_boundary", vec![("effect", 5_120, 1_000)]),
        ("music_crossing", vec![("music", 3_000, 3_000)]),
        (
            "multiple_cues",
            vec![("effect", 4_400, 1_000), ("effect", 13_600, 1_000)],
        ),
    ];
    for (name, cue_specs) in cases {
        // Fresh fixture with cues present before analysis: candidate not adopted.
        let fx = s02_fixture(&format!("C04 R2 cue analysis {name}")).await;
        let project = fx.fx.workspace.snapshot().await;
        let sound_id = project.sounds.first().expect("sound").id;
        let mut cues = project.current().expect("current").mix.cues.clone();
        for (role, at_ms, duration_ms) in &cue_specs {
            cues.push(
                Cue::from_parts(sound_id, role, *at_ms, 0, 0, *duration_ms, -12.0, 0, 0)
                    .expect("valid cue"),
            );
        }
        replace_current_mix_cues(&fx.fx, cues).await;
        let bytes_before = fx.fx.project_bytes().await;
        let mut req = base_request(
            &fx.fx,
            "idx-s02-v1",
            "v1",
            SpeechRhythmMode::Natural,
            vec![fx.audio.clone()],
        );
        req.speaker_profiles = vec![speaker_profile(&fx.built_v1, 20, 30, 10)];
        let fresh = analyze(&fx.fx, req)
            .await
            .unwrap_or_else(|error| panic!("{name} cue analysis: {error}"));
        assert!(
            fresh
                .record
                .adopted_pause_candidates
                .iter()
                .all(|candidate| !candidate.pause_id.contains("-80-140")),
            "{name}: candidate must not be adopted when cue overlaps: {:?}",
            fresh.record.adopted_pause_candidates
        );
        assert!(
            fresh.record.evidence_gaps.iter().any(|gap| {
                gap.reason
                    == cutline::application::speech::natural::NaturalEvidenceGapReason::PauseProjectionUnsafe
                    && (gap.detail.contains("cue")
                        || gap.detail.contains("锚点")
                        || gap.detail.contains("音频"))
            }),
            "{name}: expected PauseProjectionUnsafe cue gap, got {:?}",
            fresh.record.evidence_gaps
        );
        assert_eq!(fx.fx.version_count().await, 1, "{name}: zero writes");
        assert_eq!(fx.fx.project_bytes().await, bytes_before, "{name}: project bytes unchanged");

        // Live revalidation: clean analysis candidate rejected after cue is added
        // in place, with zero writes.
        let fx_live = s02_fixture(&format!("C04 R2 cue live {name}")).await;
        let mut req_live = base_request(
            &fx_live.fx,
            "idx-s02-v1",
            "v1",
            SpeechRhythmMode::Natural,
            vec![fx_live.audio.clone()],
        );
        req_live.speaker_profiles = vec![speaker_profile(&fx_live.built_v1, 20, 30, 10)];
        let clean = analyze(&fx_live.fx, req_live)
            .await
            .unwrap_or_else(|error| panic!("{name} clean analysis: {error}"));
        let clean_pause = clean
            .record
            .adopted_pause_candidates
            .iter()
            .find(|candidate| candidate.pause_id.contains("-80-140"))
            .unwrap_or_else(|| panic!("{name} clean pause candidate"))
            .clone();
        let project = fx_live.fx.workspace.snapshot().await;
        let sound_id = project.sounds.first().expect("sound").id;
        let mut cues = project.current().expect("current").mix.cues.clone();
        for (role, at_ms, duration_ms) in &cue_specs {
            cues.push(
                Cue::from_parts(sound_id, role, *at_ms, 0, 0, *duration_ms, -12.0, 0, 0)
                    .expect("valid cue"),
            );
        }
        replace_current_mix_cues(&fx_live.fx, cues).await;
        let bytes_before = fx_live.fx.project_bytes().await;
        let error = apply_pause_candidate(
            &fx_live.fx.workspace,
            PauseCandidateApplyRequest {
                project_id: fx_live.fx.project_id,
                expected_revision: "v1".into(),
                index_snapshot: "idx-s02-v1".into(),
                request_id: format!("req-cue-{name}"),
                candidate_id: clean_pause.candidate_id.clone(),
            },
        )
        .await
        .expect_err("cue-protected pause cannot execute");
        assert!(
            error.code == SpeechApplicationErrorCode::InvalidRequest
                || error.code == SpeechApplicationErrorCode::LockedRegion,
            "{name}: unexpected error {error:?}"
        );
        assert_eq!(fx_live.fx.version_count().await, 1, "{name}: zero writes");
        assert_eq!(
            fx_live.fx.project_bytes().await,
            bytes_before,
            "{name}: project bytes unchanged"
        );
    }

    // Overlay crossing the pause interval is also rejected (existing caption path + overlay).
    let fx = s02_fixture("C04 R2 cue overlay").await;
    let current = fx.fx.workspace.snapshot().await.current().cloned().expect("current");
    let mut updated = current.clone();
    updated.overlays = vec![overlay(Uuid::new_v4(), fx.asset.id, 90, 130, 10)];
    fx.fx
        .workspace
        .update(|project| {
            if let Some(slot) = project.revisions.iter_mut().find(|rev| rev.id == current.id) {
                *slot = updated.clone();
            }
            Ok(())
        })
        .await
        .expect("update overlay");
    let mut req = base_request(
        &fx.fx,
        "idx-s02-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req.speaker_profiles = vec![speaker_profile(&fx.built_v1, 20, 30, 10)];
    let analysis = analyze(&fx.fx, req).await.expect("overlay crossing analysis");
    assert!(analysis
        .record
        .adopted_pause_candidates
        .iter()
        .all(|candidate| !candidate.pause_id.contains("-80-140")));
    assert!(analysis.record.evidence_gaps.iter().any(|gap| {
        gap.reason
            == cutline::application::speech::natural::NaturalEvidenceGapReason::PauseProjectionUnsafe
    }));
}

async fn pause_trimmed_fixture(name: &str) -> (S02Fixture, Uuid, Uuid, Uuid) {
    let fx = s02_fixture(name).await;
    let mut req = base_request(
        &fx.fx,
        "idx-s02-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req.speaker_profiles = vec![speaker_profile(&fx.built_v1, 20, 30, 10)];
    let analysis = analyze(&fx.fx, req).await.expect("analysis");
    let candidate = analysis
        .record
        .adopted_pause_candidates
        .iter()
        .find(|candidate| candidate.pause_id.contains("-80-140"))
        .expect("pause candidate")
        .clone();
    let applied = apply_pause_candidate(
        &fx.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s02-v1".into(),
            request_id: format!("req-r2-base-{name}"),
            candidate_id: candidate.candidate_id,
        },
    )
    .await
    .expect("base pause trim");
    let seam = applied.pause_seam.expect("pause seam");
    (fx, applied.revision_id, seam.left_clip_uuid, seam.right_clip_uuid)
}

#[tokio::test]
async fn r2_natural_index_degrades_transition_and_speed_mismatch_restore() {
    struct Case {
        name: &'static str,
        ops: fn(Uuid, Uuid) -> Value,
        expect_transition: bool,
        expect_speed: bool,
    }
    let cases = [
        Case {
            name: "right-transition",
            ops: |_left, right| {
                json!([{"op":"set_clip","clip_id":right.to_string(),"transition_in":{"kind":"fade","duration_frames":4}}])
            },
            expect_transition: true,
            expect_speed: false,
        },
        Case {
            name: "left-transition",
            ops: |left, _right| {
                json!([{"op":"set_clip","clip_id":left.to_string(),"transition_in":{"kind":"fade","duration_frames":4}}])
            },
            expect_transition: true,
            expect_speed: false,
        },
        Case {
            name: "both-transitions",
            ops: |left, right| {
                json!([
                    {"op":"set_clip","clip_id":left.to_string(),"transition_in":{"kind":"fade","duration_frames":4}},
                    {"op":"set_clip","clip_id":right.to_string(),"transition_in":{"kind":"fade","duration_frames":6}}
                ])
            },
            expect_transition: true,
            expect_speed: false,
        },
        Case {
            name: "speed-mismatch",
            ops: |_left, right| {
                json!([{"op":"set_clip","clip_id":right.to_string(),"speed":1.5}])
            },
            expect_transition: false,
            expect_speed: true,
        },
    ];
    for case in cases {
        let (fx, v2, left_clip, right_clip) = pause_trimmed_fixture(case.name).await;
        let edit = edit_input(
            fx.fx.project_id,
            &format!("r2-transition-edit-{}", case.name),
            &v2.to_string(),
            json!({"operations": (case.ops)(left_clip, right_clip)}),
        );
        let outcome = submit_edit_with_options(
            &fx.fx.workspace,
            &Engines::from_env(),
            &Provider::from_env().expect("provider"),
            &edit,
            EditExecutionOptions { render_preview: false },
        )
        .await
        .unwrap_or_else(|error| panic!("{} edit failed: {error:?}", case.name));
        let v3 = outcome.commit.revision_id;
        let snapshot_id = format!("idx-r2-{}-v3", case.name);
        let built = build_and_register_natural_index(
            &fx.fx.workspace,
            cutline::application::speech::index::SpeechIndexBuildRequest {
                snapshot_id: snapshot_id.clone(),
                project_id: fx.fx.project_id,
                revision: v3.to_string(),
                language: Some("zh".into()),
                policy: TranscribePolicy::local_only(),
                backend: fx.config.clone(),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("{} index build failed: {error:?}", case.name));
        let pause_join = built
            .snapshot
            .joins
            .iter()
            .find(|join| join.id.starts_with("pj"))
            .unwrap_or_else(|| panic!("{} pause join missing", case.name));
        assert!(!pause_join.breath_available, "{} join must degrade", case.name);
        let candidate = built
            .restore_candidates
            .candidates
            .iter()
            .find(|candidate| candidate.join_id == pause_join.id)
            .unwrap_or_else(|| panic!("{} degraded candidate missing", case.name));
        assert!(!candidate.breath_available);
        assert!(candidate.safe_range.is_none());
        if case.expect_transition {
            assert!(candidate
                .degraded_reasons
                .contains(&cutline::application::speech::index::SpeechIndexDegradationReason::TransitionOverlap));
        }
        if case.expect_speed {
            assert!(candidate.degraded_reasons.contains(
                &cutline::application::speech::index::SpeechIndexDegradationReason::SpeedBoundaryDegenerate
            ));
        }
        let bytes_before = fx.fx.project_bytes().await;
        let restore = submit_speech_edit_value(
            &fx.fx.workspace,
            &json!({
                "schema": SPEECH_EDIT_SCHEMA_V1,
                "project_id": fx.fx.project_id.to_string(),
                "expected_revision": v3.to_string(),
                "index_snapshot": snapshot_id,
                "request_id": format!("req-r2-restore-{}", case.name),
                "edits": [{"op":"restore_pause","join":pause_join.id,"amount":"one_breath"}]
            }),
        )
        .await
        .expect_err("degraded join restore rejected");
        assert_eq!(restore.code, SpeechApplicationErrorCode::InvalidRequest);
        assert_eq!(
            restore.speech_error.as_ref().map(|e| e.code),
            Some(cutline::speech::SpeechEditErrorCode::JoinNoBreath)
        );
        assert_eq!(fx.fx.version_count().await, 3, "{} zero write", case.name);
        assert_eq!(fx.fx.project_bytes().await, bytes_before);
    }
}

#[tokio::test]
async fn r2_audio_coverage_rejects_forged_duration_truncated_windows_and_bad_sources() {
    let fx = s02_fixture("C04 R2 forged coverage").await;
    let base_req = |audio: WindowedTranscriptInput| {
        let mut req = base_request(
            &fx.fx,
            "idx-s02-v1",
            "v1",
            SpeechRhythmMode::Natural,
            vec![audio],
        );
        req.speaker_profiles = vec![speaker_profile(&fx.built_v1, 20, 30, 10)];
        req
    };
    let baseline_bytes = fx.fx.project_bytes().await;

    // Forged shorter duration (18000ms vs real 24000ms) claims complete windows.
    let forged_short = truncate_audio_input(&fx.audio, 18_000);
    let short_index = build_overlap_index(&forged_short).expect("forged short index builds");
    assert!(short_index.report.coverage_complete);
    let short_outcome = analyze(&fx.fx, base_req(forged_short))
        .await
        .expect("forged short analysis");
    assert!(short_outcome.record.adopted_pause_candidates.is_empty());
    assert!(short_outcome.record.evidence_gaps.iter().any(|gap| {
        gap.reason
            == cutline::application::speech::natural::NaturalEvidenceGapReason::AudioCoverageIncomplete
            && gap.detail.contains("18000")
            && gap.detail.contains("24000")
    }));
    let short_summary = short_outcome
        .record
        .audio_sources
        .iter()
        .find(|source| source.source_id == fx.asset.id.to_string())
        .expect("short audio summary");
    assert!(!short_summary.coverage_complete);
    assert_eq!(short_summary.duration_ms, 18_000);
    assert_eq!(fx.fx.version_count().await, 1);
    assert_eq!(fx.fx.project_bytes().await, baseline_bytes);

    // Forged longer duration (30000ms) also rejected.
    let forged_long = extend_audio_duration(&fx.audio, 30_000);
    let long_outcome = analyze(&fx.fx, base_req(forged_long))
        .await
        .expect("forged long analysis");
    assert!(long_outcome.record.adopted_pause_candidates.is_empty());
    assert!(long_outcome.record.evidence_gaps.iter().any(|gap| {
        gap.reason
            == cutline::application::speech::natural::NaturalEvidenceGapReason::AudioCoverageIncomplete
            && gap.detail.contains("30000")
    }));
    let long_summary = long_outcome
        .record
        .audio_sources
        .iter()
        .find(|source| source.source_id == fx.asset.id.to_string())
        .expect("long audio summary");
    assert!(!long_summary.coverage_complete);

    // Real duration declared but missing tail windows -> coverage incomplete, no pause adoption.
    let mut missing_tail = fx.audio.clone();
    missing_tail.windows.truncate(missing_tail.windows.len().saturating_sub(2));
    let missing_index = build_overlap_index(&missing_tail).expect("missing tail index builds");
    assert!(!missing_index.report.coverage_complete);
    let missing_outcome = analyze(&fx.fx, base_req(missing_tail))
        .await
        .expect("missing tail analysis");
    assert!(missing_outcome.record.adopted_pause_candidates.is_empty());
    assert!(missing_outcome.record.evidence_gaps.iter().any(|gap| {
        gap.reason
            == cutline::application::speech::natural::NaturalEvidenceGapReason::AudioCoverageIncomplete
    }));

    // Window span beyond declared/real duration -> structured audio evidence error zero write.
    let mut out_of_bounds = fx.audio.clone();
    out_of_bounds.windows[0].span.end_ms = 25_000;
    let error = analyze(&fx.fx, base_req(out_of_bounds))
        .await
        .expect_err("out-of-bounds window rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(error.context["reason"], json!("audio_evidence_invalid"));

    // Unknown source id -> structured error zero write.
    let mut unknown_source = fx.audio.clone();
    unknown_source.source_id = Uuid::new_v4().to_string();
    let error = analyze(&fx.fx, base_req(unknown_source))
        .await
        .expect_err("unknown audio source rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(error.context["reason"], json!("unknown_audio_source"));
    assert_eq!(fx.fx.version_count().await, 1);
    assert_eq!(fx.fx.project_bytes().await, baseline_bytes);
}

#[tokio::test]
async fn r2_semantic_alias_replay_provenance_conflict_and_replay_without_analysis_sidecar() {
    let fx = s01_fixture("C04 R2 semantic alias", 0.96).await;
    let mut req = base_request(
        &fx.fx,
        "idx-s01-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req.speaker_profiles = vec![fx.profile.clone()];
    let analysis = analyze(&fx.fx, req.clone()).await.expect("analysis original");
    let c4 = analysis
        .record
        .adopted_word_candidates
        .iter()
        .find(|candidate| candidate.clip_id == "c4")
        .expect("c4 candidate")
        .clone();
    // Alternative analysis with different audio evidence digest -> same deleted
    // word range but different candidate identity/fingerprint.
    let mut alt_audio = fx.audio.clone();
    for window in &mut alt_audio.windows {
        for word in &mut window.words {
            if let Some(conf) = word.confidence.as_mut() {
                *conf = (*conf - 0.02).max(0.90);
            }
        }
    }
    let mut alt_req = base_request(
        &fx.fx,
        "idx-s01-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![alt_audio],
    );
    alt_req.speaker_profiles = vec![fx.profile.clone()];
    let alt_analysis = analyze(&fx.fx, alt_req).await.expect("analysis alt");
    let alt_c4 = alt_analysis
        .record
        .adopted_word_candidates
        .iter()
        .find(|candidate| candidate.clip_id == "c4")
        .expect("alt c4 candidate")
        .clone();
    assert_eq!(alt_c4.first_word_id, c4.first_word_id);
    assert_ne!(alt_c4.candidate_id, c4.candidate_id);

    let first = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "r2-alias-request".into(),
            candidate_ids: vec![c4.candidate_id.clone()],
        },
    )
    .await
    .expect("execute with alias");
    assert_eq!(first.revision_number, 2);
    let record = load_natural_execution_record(&fx.fx.workspace, first.revision_id)
        .expect("record load")
        .expect("record exists");
    assert_eq!(record.parent_revision, fx.v1.to_string());
    assert_eq!(
        record.semantic_request.as_ref().unwrap().expected_revision,
        fx.v1.to_string()
    );
    // Same request id/candidate/index with canonical UUID parent replays the original.
    let replayed = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: fx.v1.to_string(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "r2-alias-request".into(),
            candidate_ids: vec![c4.candidate_id.clone()],
        },
    )
    .await
    .expect("replay with canonical UUID");
    assert!(replayed.replayed);
    assert_eq!(replayed.revision_id, first.revision_id);
    assert_eq!(fx.fx.version_count().await, 2);
    // Same request id with a different candidate (same word range) conflicts zero write.
    let bytes_before = fx.fx.project_bytes().await;
    let conflict_candidate = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "r2-alias-request".into(),
            candidate_ids: vec![alt_c4.candidate_id.clone()],
        },
    )
    .await
    .expect_err("different provenance conflicts");
    assert_eq!(conflict_candidate.code, SpeechApplicationErrorCode::Conflict, "{conflict_candidate:?}");
    assert_eq!(fx.fx.version_count().await, 2);
    assert_eq!(fx.fx.project_bytes().await, bytes_before);

    // Remove execution record: commit-content provenance still rejects the
    // different-analysis candidate, while original candidate replays and repairs.
    let record_path = natural_execution_path(&fx.fx.workspace, first.revision_id);
    fs::remove_file(&record_path).expect("remove record");
    let conflict_no_record = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "r2-alias-request".into(),
            candidate_ids: vec![alt_c4.candidate_id.clone()],
        },
    )
    .await
    .expect_err("provenance conflict without record");
    assert_eq!(conflict_no_record.code, SpeechApplicationErrorCode::Conflict, "{conflict_no_record:?}");
    assert!(!record_path.exists(), "conflict must not write record");
    assert_eq!(fx.fx.version_count().await, 2);
    assert_eq!(fx.fx.project_bytes().await, bytes_before);
    let repaired = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: fx.v1.to_string(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "r2-alias-request".into(),
            candidate_ids: vec![c4.candidate_id.clone()],
        },
    )
    .await
    .expect("replay repairs missing record");
    assert_eq!(replayed.revision_id, repaired.revision_id);
    assert!(repaired.replayed);
    assert_eq!(fx.fx.version_count().await, 2);
    assert!(record_path.exists());

    // Different real parent (v2 index) with same request_id conflicts zero write.
    let v2 = first.revision_id;
    let _built_v2 = fx
        .fx
        .build_index("idx-s01-v2", &v2.to_string(), Some("zh"), &fx.config)
        .await;
    let bytes_before = fx.fx.project_bytes().await;
    let conflict_parent = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: v2.to_string(),
            index_snapshot: "idx-s01-v2".into(),
            request_id: "r2-alias-request".into(),
            candidate_ids: vec![c4.candidate_id.clone()],
        },
    )
    .await
    .expect_err("different parent conflicts");
    assert!(
        matches!(
            conflict_parent.code,
            SpeechApplicationErrorCode::Conflict
                | SpeechApplicationErrorCode::StaleRevision
                | SpeechApplicationErrorCode::InvalidRequest
        ),
        "{conflict_parent:?}"
    );
    assert_eq!(fx.fx.version_count().await, 2);
    assert_eq!(fx.fx.project_bytes().await, bytes_before);

    // Replay after deleting the mutable analysis sidecar still returns original.
    clear_natural_analyses(&fx.fx);
    let replay_no_sidecar = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "r2-alias-request".into(),
            candidate_ids: vec![c4.candidate_id.clone()],
        },
    )
    .await
    .expect("replay without analysis sidecar");
    assert!(replay_no_sidecar.replayed);
    assert_eq!(replay_no_sidecar.revision_id, first.revision_id);
    assert_eq!(fx.fx.version_count().await, 2);

    // Reverse alias direction: first UUID, then "v1" replays.
    let fx_rev = s01_fixture("C04 R2 semantic alias reverse", 0.96).await;
    let mut req_rev = base_request(
        &fx_rev.fx,
        "idx-s01-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx_rev.audio.clone()],
    );
    req_rev.speaker_profiles = vec![fx_rev.profile.clone()];
    let analysis_rev = analyze(&fx_rev.fx, req_rev).await.expect("analysis reverse");
    let c4_rev = analysis_rev
        .record
        .adopted_word_candidates
        .iter()
        .find(|candidate| candidate.clip_id == "c4")
        .expect("c4 rev")
        .clone();
    let first_rev = execute_natural_semantic_edit(
        &fx_rev.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx_rev.fx.project_id,
            expected_revision: fx_rev.v1.to_string(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "r2-alias-reverse".into(),
            candidate_ids: vec![c4_rev.candidate_id.clone()],
        },
    )
    .await
    .expect("execute UUID first");
    let replay_rev = execute_natural_semantic_edit(
        &fx_rev.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx_rev.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "r2-alias-reverse".into(),
            candidate_ids: vec![c4_rev.candidate_id.clone()],
        },
    )
    .await
    .expect("replay with alias");
    assert!(replay_rev.replayed);
    assert_eq!(replay_rev.revision_id, first_rev.revision_id);
    assert_eq!(fx_rev.fx.version_count().await, 2);

    // Pause replay also works after deleting mutable analysis sidecar.
    let (fx_pause, v2_pause, _l, _r) = pause_trimmed_fixture("C04 R2 pause replay no sidecar").await;
    let pause_record = load_natural_execution_record(&fx_pause.fx.workspace, v2_pause)
        .expect("pause record load")
        .expect("pause record exists");
    let pause_candidate_id = pause_record.candidate_ids[0].clone();
    clear_natural_analyses(&fx_pause.fx);
    let pause_replay = apply_pause_candidate(
        &fx_pause.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx_pause.fx.project_id,
            expected_revision: pause_record.parent_revision.clone(),
            index_snapshot: pause_record.index_snapshot.clone(),
            request_id: pause_record.request_id.clone(),
            candidate_id: pause_candidate_id,
        },
    )
    .await
    .expect("pause replay without analysis sidecar");
    assert!(pause_replay.replayed);
    assert_eq!(pause_replay.revision_id, v2_pause);
    assert_eq!(fx_pause.fx.version_count().await, 2);
    let pause_conflict = apply_pause_candidate(
        &fx_pause.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx_pause.fx.project_id,
            expected_revision: pause_record.parent_revision.clone(),
            index_snapshot: pause_record.index_snapshot.clone(),
            request_id: pause_record.request_id.clone(),
            candidate_id: "pc-other".into(),
        },
    )
    .await
    .expect_err("early replay mismatch candidate must conflict");
    assert_eq!(pause_conflict.code, SpeechApplicationErrorCode::Conflict);
}

#[tokio::test]
async fn r2_verify_projection_detects_speed_and_object_changes_and_accepts_expected_plan() {
    // Reviewer counterexample: unrelated clip speed change must be unsafe.
    let fx_speed = s01_fixture("C04 R2 projection speed", 0.96).await;
    let speed_edit = edit_input(
        fx_speed.fx.project_id,
        "r2-speed-c2",
        "v1",
        json!({"operations": [{"op":"set_clip","clip_id":fx_speed.c2.to_string(),"speed":1.5}]}),
    );
    let outcome = submit_edit_with_options(
        &fx_speed.fx.workspace,
        &Engines::from_env(),
        &Provider::from_env().expect("provider"),
        &speed_edit,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("speed edit");
    let report = verify_natural_projection(
        &fx_speed.fx.workspace,
        fx_speed.v1,
        outcome.commit.revision_id,
    )
    .expect("projection report");
    assert!(!report.safe, "speed change must make projection unsafe: {report:?}");
    assert!(report.warnings.iter().any(|warning| warning.contains("速度") || warning.contains("未编辑片段")));
    let c2_item = report
        .unedited_clips
        .iter()
        .find(|item| item.id == fx_speed.c2.to_string())
        .expect("c2 item");
    assert!(!c2_item.preserved);

    // Direct parent/child fixture for expected projection and object-change negatives.
    let fx = Fx::open("C04 R2 projection objects").await;
    let rate = rate25();
    let asset = asset(Uuid::new_v4(), 600);
    let c1 = Uuid::new_v4();
    let cap = Uuid::new_v4();
    let ov = Uuid::new_v4();
    let music_sound = Uuid::new_v4();
    let sfx_sound = Uuid::new_v4();
    let v1 = Uuid::new_v4();
    let mix = Mix {
        source_gain_db: 0.0,
        duck_music: false,
        // Round 2 moved the fixture music cue from 10000ms to 18000ms because
        // the conservative music-cue overlap guard rejects the second pause
        // after semantic deletion; the original 10000ms scenario remains
        // explicitly covered as safely rejected in the R3 regression below.
        cues: vec![
            cue(music_sound, "music", 18_000),
            cue(sfx_sound, "effect", 17_000),
        ],
    };
    let parent_rev = revision(
        v1,
        vec![clip(c1, asset.id, 0, 0, 600, 1.0)],
        600,
        mix,
        vec![overlay(ov, asset.id, 430, 470, 20)],
        vec![caption(cap, 20, 70, "投影字幕")],
    );
    fx.seed(
        rate,
        vec![asset.clone()],
        vec![sound(music_sound, "music"), sound(sfx_sound, "sfx")],
        parent_rev.clone(),
    )
    .await;

    // Same revision is safe.
    let same = verify_natural_projection(&fx.workspace, v1, v1).expect("same revision");
    assert!(same.safe, "{same:?}");

    // Expected RemoveRange plan projection: safe and positions match plan.
    let project = fx.workspace.snapshot().await;
    let remove_edit: cutline::project::Edit = serde_json::from_value(json!({
        "expected_revision": "v1",
        "operations": [{"op": "remove_range", "start_frame": 92, "end_frame": 128}]
    }))
    .expect("remove edit");
    let planned = cutline::project::plan(
        &project,
        &cutline::project::Turn::new("r2 expected remove".into(), None, None),
        remove_edit,
    )
    .expect("plan remove");
    let planned_id = planned.id;
    fx.workspace
        .update(|project| {
            project.revisions = vec![parent_rev.clone(), planned.clone()];
            project.current = Some(planned_id);
            Ok(())
        })
        .await
        .expect("install planned revision");
    let expectation = NaturalProjectionExpectation {
        expected_removals: vec![NaturalExpectedRemoval {
            parent_clip_uuid: c1,
            source_range: SpeechFrameRange::new(92, 128),
            timeline_range: SpeechFrameRange::new(92, 128),
        }],
        expected_insertions: vec![],
    };
    let planned_report = verify_natural_projection_with_expectation(
        &fx.workspace,
        v1,
        planned_id,
        &expectation,
    )
    .expect("planned report");
    assert!(planned_report.safe, "expected plan must be safe: {planned_report:?}");
    let planned_caption = planned_report
        .captions
        .iter()
        .find(|item| item.id == cap.to_string())
        .expect("caption item");
    assert!(planned_caption.preserved);
    assert_eq!(planned_caption.child_range, Some(SpeechFrameRange::new(20, 70)));
    let planned_overlay = planned_report
        .overlays
        .iter()
        .find(|item| item.id == ov.to_string())
        .expect("overlay item");
    assert!(planned_overlay.preserved);
    assert_eq!(planned_overlay.child_range, Some(SpeechFrameRange::new(394, 434)));
    assert_eq!(planned_report.audio_cues.len(), 2);
    assert!(planned_report.audio_cues.iter().all(|item| item.preserved));
    let planned_rev = planned.clone();
    let effect_cue = planned_rev
        .mix
        .cues
        .iter()
        .find(|cue| cue.sound_id == sfx_sound)
        .expect("effect cue");
    assert_eq!(effect_cue.at_ms, 15_560);
    let music_cue = planned_rev
        .mix
        .cues
        .iter()
        .find(|cue| cue.sound_id == music_sound)
        .expect("music cue");
    assert_eq!(music_cue.at_ms, 18_000);

    // Negative object changes: altered caption range, extra caption, moved
    // overlay, altered cue at_ms, dropped cue, and extra cue all return unsafe.
    let mut mutants: Vec<(&str, Revision)> = Vec::new();
    let mut m = planned.clone();
    m.id = Uuid::new_v4();
    m.captions[0].start_frame = 25;
    mutants.push(("caption_range", m));
    let mut m = planned.clone();
    m.id = Uuid::new_v4();
    m.captions.push(caption(Uuid::new_v4(), 100, 130, "额外字幕"));
    mutants.push(("extra_caption", m));
    let mut m = planned.clone();
    m.id = Uuid::new_v4();
    m.overlays[0].start_frame += 3;
    mutants.push(("overlay_shift", m));
    let mut m = planned.clone();
    m.id = Uuid::new_v4();
    if let Some(cue) = m.mix.cues.iter_mut().find(|c| c.sound_id == music_sound) {
        cue.at_ms += 40;
    }
    mutants.push(("cue_shift", m));
    let mut m = planned.clone();
    m.id = Uuid::new_v4();
    m.mix.cues.retain(|cue| cue.sound_id != sfx_sound);
    mutants.push(("cue_drop", m));
    let mut m = planned.clone();
    m.id = Uuid::new_v4();
    m.mix.cues.push(cue(Uuid::new_v4(), "effect", 1_000));
    mutants.push(("cue_extra", m));
    let mut m = planned.clone();
    m.id = Uuid::new_v4();
    m.clips[0].speed = 1.5;
    mutants.push(("clip_speed", m));
    for (name, mutant) in mutants {
        let mutant_id = mutant.id;
        fx.workspace
            .update(|project| {
                project.revisions = vec![parent_rev.clone(), mutant.clone()];
                project.current = Some(mutant_id);
                Ok(())
            })
            .await
            .expect("install mutant");
        let report = verify_natural_projection_with_expectation(
            &fx.workspace,
            v1,
            mutant_id,
            &expectation,
        )
        .unwrap_or_else(|error| panic!("{name} verify failed: {error:?}"));
        assert!(!report.safe, "{name} must be unsafe: {report:?}");
        assert!(!report.warnings.is_empty(), "{name} must report warning");
    }
}

async fn install_semantic_overlap_cue(fx: &S01Fixture) {
    let sound_id = Uuid::new_v4();
    let mut current = fx
        .fx
        .workspace
        .snapshot()
        .await
        .current()
        .cloned()
        .expect("current");
    // c4 timeline starts at 480; old retake source [10,34) is timeline
    // [490,514) = 19600..20560ms.
    current.mix.cues.push(cue(sound_id, "effect", 20_000));
    fx.fx
        .workspace
        .update(|project| {
            if !project.sounds.iter().any(|sound| sound.id == sound_id) {
                project.sounds.push(sound(sound_id, "sfx-r2"));
            }
            if let Some(slot) = project.revisions.iter_mut().find(|rev| rev.id == current.id) {
                *slot = current.clone();
            }
            project.current = Some(current.id);
            Ok(())
        })
        .await
        .expect("install cue");
}

#[tokio::test]
async fn r2_semantic_word_delete_rejects_overlapping_audio_cue_zero_write() {
    let fx = s01_fixture("C04 R2 semantic cue", 0.96).await;
    // Pre-seeded cue before analysis: c4 candidate not adopted, gap reported.
    install_semantic_overlap_cue(&fx).await;
    let mut req = base_request(
        &fx.fx,
        "idx-s01-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req.speaker_profiles = vec![fx.profile.clone()];
    let analysis = analyze(&fx.fx, req).await.expect("semantic cue analysis");
    assert!(analysis
        .record
        .adopted_word_candidates
        .iter()
        .all(|candidate| candidate.clip_id != "c4"));
    assert!(analysis.record.evidence_gaps.iter().any(|gap| {
        gap.reason
            == cutline::application::speech::natural::NaturalEvidenceGapReason::ObjectProjectionUnsafe
            && gap.detail.contains("cue")
    }));
    assert_eq!(fx.fx.version_count().await, 1);

    // Live revalidation: clean candidate rejected after cue is added, zero write.
    let fx_live = s01_fixture("C04 R2 semantic cue live", 0.96).await;
    let mut req_live = base_request(
        &fx_live.fx,
        "idx-s01-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx_live.audio.clone()],
    );
    req_live.speaker_profiles = vec![fx_live.profile.clone()];
    let clean = analyze(&fx_live.fx, req_live).await.expect("clean analysis");
    let c4 = clean
        .record
        .adopted_word_candidates
        .iter()
        .find(|candidate| candidate.clip_id == "c4")
        .expect("c4 candidate")
        .clone();
    install_semantic_overlap_cue(&fx_live).await;
    let bytes_before = fx_live.fx.project_bytes().await;
    let error = execute_natural_semantic_edit(
        &fx_live.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx_live.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "r2-semantic-cue-live".into(),
            candidate_ids: vec![c4.candidate_id],
        },
    )
    .await
    .expect_err("cue overlap must reject semantic execution");
    assert_eq!(error.code, SpeechApplicationErrorCode::InvalidRequest, "{error:?}");
    assert_eq!(fx_live.fx.version_count().await, 1);
    assert_eq!(fx_live.fx.project_bytes().await, bytes_before);
}

// ---------------------------------------------------------------------------
// C04 rework round 3: expectation-based projection, attributes, restore, replay
// ---------------------------------------------------------------------------

async fn verify_projection_after_ordinary_edit(
    fx: &Fx,
    parent_revision: Uuid,
    request_id: &str,
    expected: &str,
    operations: Value,
) -> (Uuid, cutline::application::speech::natural::NaturalProjectionReport) {
    let edit = edit_input(fx.project_id, request_id, expected, json!({"operations": operations}));
    let outcome = submit_edit_with_options(
        &fx.workspace,
        &Engines::from_env(),
        &Provider::from_env().expect("provider"),
        &edit,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .unwrap_or_else(|error| panic!("ordinary edit {request_id} failed: {error:?}"));
    let child = outcome.commit.revision_id;
    let report = verify_natural_projection(&fx.workspace, parent_revision, child)
        .unwrap_or_else(|error| panic!("verify {request_id}: {error:?}"));
    (child, report)
}

#[tokio::test]
async fn r3_verify_projection_rejects_collateral_splits_and_accepts_declared_target() {
    let fx = s01_fixture("C04 R3 collateral splits", 0.96).await;
    // 1) Unexpected interior remove_range on unedited c2 [140,330): must be unsafe.
    let (_child, report) = verify_projection_after_ordinary_edit(
        &fx.fx,
        fx.v1,
        "r3-collateral-c2-once",
        "v1",
        json!([{"op":"remove_range","start_frame":180,"end_frame":200}]),
    )
    .await;
    assert!(!report.safe, "collateral c2 split must be unsafe: {report:?}");
    assert!(!report.warnings.is_empty());
    let joined = report.warnings.join("\n");
    assert!(
        joined.contains(&fx.c2.to_string())
            || joined.contains("未编辑片段")
            || joined.contains("片段数量"),
        "warning must locate c2/extra split: {joined}"
    );
    let c2_item = report
        .unedited_clips
        .iter()
        .find(|item| item.id == fx.c2.to_string())
        .expect("c2 report item");
    assert!(!c2_item.preserved);

    // The same child is safe only when the target c2 removal is explicitly declared.
    let project = fx.fx.workspace.snapshot().await;
    let child_id = project.current.expect("current");
    let expectation = NaturalProjectionExpectation {
        expected_removals: vec![NaturalExpectedRemoval {
            parent_clip_uuid: fx.c2,
            // c2 source [150,340) at timeline [140,330), speed 1: remove [180,200) timeline -> source [190,210).
            source_range: SpeechFrameRange::new(190, 210),
            timeline_range: SpeechFrameRange::new(180, 200),
        }],
        expected_insertions: vec![],
    };
    let declared = verify_natural_projection_with_expectation(
        &fx.fx.workspace,
        fx.v1,
        child_id,
        &expectation,
    )
    .expect("declared c2 split");
    assert!(
        declared.safe,
        "declared target c2 split must be safe: {declared:?}"
    );

    // 2) Multiple interior removals in one unedited clip: unsafe.
    let fx_multi = s01_fixture("C04 R3 collateral multi split", 0.96).await;
    let (_child, report) = verify_projection_after_ordinary_edit(
        &fx_multi.fx,
        fx_multi.v1,
        "r3-collateral-c2-multi",
        "v1",
        json!([{"op":"remove_ranges","ranges":[
            {"start_frame":170,"end_frame":180},
            {"start_frame":200,"end_frame":210}
        ]}]),
    )
    .await;
    assert!(!report.safe, "multiple c2 splits must be unsafe: {report:?}");
    assert!(!report.warnings.is_empty());

    // 3) Multiple clips split (c2 + c3): unsafe with warnings.
    let fx_clips = s01_fixture("C04 R3 collateral two clips", 0.96).await;
    let (_child, report) = verify_projection_after_ordinary_edit(
        &fx_clips.fx,
        fx_clips.v1,
        "r3-collateral-c2-c3",
        "v1",
        json!([{"op":"remove_ranges","ranges":[
            {"start_frame":180,"end_frame":190},
            {"start_frame":360,"end_frame":370}
        ]}]),
    )
    .await;
    assert!(!report.safe, "two clips split must be unsafe: {report:?}");
    assert!(!report.warnings.is_empty());

    // 4) Adjacent boundary removal once (c2 end / c3 start): unsafe.
    let fx_boundary = s01_fixture("C04 R3 collateral boundary", 0.96).await;
    let (_child, report) = verify_projection_after_ordinary_edit(
        &fx_boundary.fx,
        fx_boundary.v1,
        "r3-collateral-boundary",
        "v1",
        json!([{"op":"remove_range","start_frame":330,"end_frame":340}]),
    )
    .await;
    assert!(!report.safe, "boundary removal must be unsafe: {report:?}");
    assert!(!report.warnings.is_empty());

    // 5) Zero-length declared removal expectation must be rejected as unsafe.
    let zero_expectation = NaturalProjectionExpectation {
        expected_removals: vec![NaturalExpectedRemoval {
            parent_clip_uuid: fx.c2,
            source_range: SpeechFrameRange::new(190, 190),
            timeline_range: SpeechFrameRange::new(180, 180),
        }],
        expected_insertions: vec![],
    };
    let zero_report = verify_natural_projection_with_expectation(
        &fx.fx.workspace,
        fx.v1,
        fx.v1,
        &zero_expectation,
    )
    .expect("zero expectation report");
    assert!(!zero_report.safe);
    assert!(zero_report
        .warnings
        .iter()
        .any(|warning| warning.contains("零时长") || warning.contains("空区间")));

    // 6) Identity projection without expectation remains safe.
    let identity = verify_natural_projection(&fx.fx.workspace, fx.v1, fx.v1)
        .expect("identity projection");
    assert!(identity.safe, "{identity:?}");
    assert!(identity.warnings.is_empty());

    // 7) Real ordinary set_clip changing c2 gain/scale/focus must be unsafe and
    // localized (independent review counterexample 2).
    let fx_props = s01_fixture("C04 R3 real set_clip props", 0.96).await;
    let edit = edit_input(
        fx_props.fx.project_id,
        "r3-real-set-clip-c2",
        "v1",
        json!({"operations":[{"op":"set_clip","clip_id":fx_props.c2.to_string(),
            "gain_db":-20.0,"scale":1.5,"focus_x":10,"focus_y":90}]}),
    );
    let changed = submit_edit_with_options(
        &fx_props.fx.workspace,
        &Engines::from_env(),
        &Provider::from_env().expect("provider"),
        &edit,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("real set_clip c2");
    let props_report = verify_natural_projection(
        &fx_props.fx.workspace,
        fx_props.v1,
        changed.commit.revision_id,
    )
    .expect("props report");
    assert!(!props_report.safe, "real clip props change must be unsafe: {props_report:?}");
    let joined = props_report.warnings.join("\n");
    for needle in ["gain_db", "scale", "focus_x", "focus_y"] {
        assert!(joined.contains(needle), "props warning missing {needle}: {joined}");
    }
    let c2_item = props_report
        .unedited_clips
        .iter()
        .find(|item| item.id == fx_props.c2.to_string())
        .expect("c2 props item");
    assert!(!c2_item.preserved);
}

#[tokio::test]
async fn r3_original_s02_music_10000_scenario_is_rejected_and_no_spurious_cue_warning() {
    let fx = s02_fixture("C04 R3 original music 10000").await;
    // Restore the original round-1 music anchor 10000ms (fixture now uses 18000ms
    // to keep two-pause positive path; this regression proves 10000ms is safely refused).
    let project = fx.fx.workspace.snapshot().await;
    let current = project.current().cloned().expect("current");
    let mut updated = current.clone();
    if let Some(cue) = updated.mix.cues.iter_mut().find(|cue| {
        matches!(serde_json::to_value(&cue.role), Ok(Value::String(role)) if role == "music")
    }) {
        cue.at_ms = 10_000;
    }
    fx.fx
        .workspace
        .update(|project| {
            if let Some(slot) = project.revisions.iter_mut().find(|rev| rev.id == current.id) {
                *slot = updated.clone();
            }
            Ok(())
        })
        .await
        .expect("set original music cue");
    let mut req = base_request(
        &fx.fx,
        "idx-s02-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req.speaker_profiles = vec![speaker_profile(&fx.built_v1, 20, 30, 10)];
    let analysis = analyze(&fx.fx, req).await.expect("analysis v1 music 10000");
    let retake = analysis
        .record
        .adopted_word_candidates
        .iter()
        .find(|candidate| candidate.clip_id == "c1")
        .expect("retake candidate")
        .clone();
    let semantic = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s02-v1".into(),
            request_id: "req-r3-music10000-semantic".into(),
            candidate_ids: vec![retake.candidate_id],
        },
    )
    .await
    .expect("semantic delete shifts timeline");
    let v2 = semantic.revision_id;
    let built_v2 = fx
        .fx
        .build_index("idx-s02-v2", &v2.to_string(), Some("zh"), &fx.config)
        .await;
    let mut req2 = base_request(
        &fx.fx,
        "idx-s02-v2",
        &v2.to_string(),
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req2.speaker_profiles = vec![speaker_profile(&built_v2, 20, 30, 10)];
    let analysis_v2 = analyze(&fx.fx, req2).await.expect("analysis v2 music 10000");
    assert!(
        analysis_v2
            .record
            .adopted_pause_candidates
            .iter()
            .any(|candidate| candidate.pause_id.contains("-80-140")),
        "first pause outside music cue remains available"
    );
    assert!(
        analysis_v2
            .record
            .adopted_pause_candidates
            .iter()
            .all(|candidate| !candidate.pause_id.contains("-320-372")),
        "second pause overlapped by original 10000ms music cue must be rejected: {:?}",
        analysis_v2.record.adopted_pause_candidates
    );
    assert!(analysis_v2.record.evidence_gaps.iter().any(|gap| {
        gap.reason
            == cutline::application::speech::natural::NaturalEvidenceGapReason::PauseProjectionUnsafe
            && gap.detail.contains("cue")
    }));
    assert_eq!(fx.fx.version_count().await, 2, "analysis itself writes no version");

    // No misleading cue warning when alignment fails and there are no cues.
    let fx_nocue = s02_fixture("C04 R3 no cue warning").await;
    let current = fx_nocue
        .fx
        .workspace
        .snapshot()
        .await
        .current()
        .cloned()
        .expect("current");
    let mut clean_mix = current.clone();
    clean_mix.mix.cues.clear();
    fx_nocue
        .fx
        .workspace
        .update(|project| {
            if let Some(slot) = project.revisions.iter_mut().find(|rev| rev.id == current.id) {
                *slot = clean_mix.clone();
            }
            Ok(())
        })
        .await
        .expect("clear cues");
    let mut req = base_request(
        &fx_nocue.fx,
        "idx-s02-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx_nocue.audio.clone()],
    );
    req.speaker_profiles = vec![speaker_profile(&fx_nocue.built_v1, 20, 30, 10)];
    let analysis_clean = analyze(&fx_nocue.fx, req).await.expect("clean analysis");
    let pause = analysis_clean
        .record
        .adopted_pause_candidates
        .iter()
        .find(|candidate| candidate.pause_id.contains("-80-140"))
        .expect("pause candidate")
        .clone();
    let applied = apply_pause_candidate(
        &fx_nocue.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx_nocue.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s02-v1".into(),
            request_id: "req-r3-nocue-pause".into(),
            candidate_id: pause.candidate_id,
        },
    )
    .await
    .expect("pause trim no cues");
    // Apply an unrelated ordinary edit whose projection is not declared -> unsafe.
    let edit = edit_input(
        fx_nocue.fx.project_id,
        "r3-nocue-speed",
        &applied.revision_id.to_string(),
        json!({"operations": [{"op":"set_clip","clip_id":fx_nocue.c1.to_string(),"speed":1.5}]}),
    );
    let edited = submit_edit_with_options(
        &fx_nocue.fx.workspace,
        &Engines::from_env(),
        &Provider::from_env().expect("provider"),
        &edit,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("speed edit");
    let report = verify_natural_projection(
        &fx_nocue.fx.workspace,
        applied.revision_id,
        edited.commit.revision_id,
    )
    .expect("no-cue report");
    assert!(!report.safe);
    assert!(
        report
            .warnings
            .iter()
            .all(|warning| !warning.contains("音频 cue") && !warning.contains("混音/音频 cue")),
        "no-cue alignment failure must not emit misleading cue warning: {:?}",
        report.warnings
    );
}

async fn install_child_revision(fx: &Fx, parent: &Revision, mutant: &Revision) -> Uuid {
    let mutant = mutant.clone();
    let parent = parent.clone();
    let mutant_id = mutant.id;
    fx.workspace
        .update(|project| {
            project.revisions = vec![parent.clone(), mutant.clone()];
            project.current = Some(mutant_id);
            Ok(())
        })
        .await
        .expect("install child");
    mutant_id
}

#[tokio::test]
async fn r3_verify_projection_full_attribute_matrix() {
    let fx = Fx::open("C04 R3 attribute matrix").await;
    let rate = rate25();
    let asset_a = asset(Uuid::new_v4(), 600);
    let asset_b = asset(Uuid::new_v4(), 600);
    let c1 = Uuid::new_v4();
    let cap = Uuid::new_v4();
    let ov = Uuid::new_v4();
    let music_sound = Uuid::new_v4();
    let sfx_sound = Uuid::new_v4();
    let v1 = Uuid::new_v4();
    let music_cue = Cue::from_parts(music_sound, "music", 10_000, 100, 250, 2_000, -12.0, 100, 100)
        .expect("music cue");
    let sfx_cue = Cue::from_parts(sfx_sound, "effect", 12_000, 50, 200, 1_000, -6.0, 50, 50)
        .expect("effect cue");
    let mix = Mix {
        source_gain_db: 0.0,
        duck_music: false,
        cues: vec![music_cue.clone(), sfx_cue.clone()],
    };
    let mut parent_caption = caption(cap, 20, 50, "原字幕");
    parent_caption.transcript_asset = Some(asset_a.id);
    parent_caption.highlight = Some("重点".into());
    let mut parent_overlay = overlay(ov, asset_a.id, 20, 60, 10);
    parent_overlay.scale = 1.0;
    parent_overlay.focus_x = 50;
    parent_overlay.focus_y = 50;
    let parent_rev = revision(
        v1,
        vec![clip(c1, asset_a.id, 0, 0, 600, 1.0)],
        600,
        mix,
        vec![parent_overlay.clone()],
        vec![parent_caption.clone()],
    );
    fx.seed(
        rate,
        vec![asset_a.clone(), asset_b.clone()],
        vec![sound(music_sound, "music"), sound(sfx_sound, "sfx")],
        parent_rev.clone(),
    )
    .await;

    // Identity child: completely safe (positive control).
    let mut identity = parent_rev.clone();
    identity.id = Uuid::new_v4();
    identity.number = 2;
    identity.parent = Some(v1);
    let identity_id = install_child_revision(&fx, &parent_rev, &identity).await;
    let report = verify_natural_projection(&fx.workspace, v1, identity_id).expect("identity");
    assert!(report.safe, "identity child must be safe: {report:?}");
    assert!(report.warnings.is_empty());

    let mut mutants: Vec<(&str, Revision, &str)> = Vec::new();
    let clone_mutant = |mutation: &dyn Fn(&mut Revision)| -> Revision {
        let mut m = identity.clone();
        m.id = Uuid::new_v4();
        mutation(&mut m);
        m
    };

    // Clip full field matrix.
    mutants.push(("clip_asset", clone_mutant(&|m| m.clips[0].asset_id = asset_b.id), "asset_id"));
    mutants.push(("clip_in", clone_mutant(&|m| m.clips[0].in_frame += 1), "in_frame"));
    mutants.push(("clip_out", clone_mutant(&|m| m.clips[0].out_frame -= 1), "out_frame"));
    mutants.push(("clip_start", clone_mutant(&|m| m.clips[0].start_frame += 1), "start_frame"));
    mutants.push(("clip_scale", clone_mutant(&|m| m.clips[0].scale = 1.2), "scale"));
    mutants.push(("clip_focus_x", clone_mutant(&|m| m.clips[0].focus_x = 40), "focus_x"));
    mutants.push(("clip_focus_y", clone_mutant(&|m| m.clips[0].focus_y = 70), "focus_y"));
    mutants.push(("clip_speed", clone_mutant(&|m| m.clips[0].speed = 1.2), "speed"));
    mutants.push(("clip_gain", clone_mutant(&|m| m.clips[0].gain_db = -3.0), "gain_db"));
    mutants.push((
        "clip_transition",
        clone_mutant(&|m| {
            m.clips[0].transition_in = Some(Transition {
                kind: TransitionKind::Fade,
                duration_frames: 4,
            });
        }),
        "transition_in",
    ));
    mutants.push(("clip_id", clone_mutant(&|m| m.clips[0].id = Uuid::new_v4()), "身份"));
    mutants.push((
        "clip_extra",
        clone_mutant(&|m| {
            let mut extra = m.clips[0].clone();
            extra.id = Uuid::new_v4();
            extra.start_frame = 600;
            m.clips.push(extra);
            m.frames = 1200;
        }),
        "片段数量",
    ));

    // Caption full field matrix.
    mutants.push(("caption_transcript_asset", clone_mutant(&|m| m.captions[0].transcript_asset = None), "transcript_asset"));
    mutants.push(("caption_start", clone_mutant(&|m| m.captions[0].start_frame += 1), "start_frame"));
    mutants.push(("caption_end", clone_mutant(&|m| m.captions[0].end_frame += 1), "end_frame"));
    mutants.push(("caption_text", clone_mutant(&|m| m.captions[0].text = "改字".into()), "text"));
    mutants.push(("caption_style", clone_mutant(&|m| m.captions[0].style = CaptionStyle::Title), "style"));
    mutants.push(("caption_position", clone_mutant(&|m| m.captions[0].position = CaptionPosition::Top), "position"));
    mutants.push(("caption_color", clone_mutant(&|m| m.captions[0].color = CaptionColor::Yellow), "color"));
    mutants.push(("caption_size", clone_mutant(&|m| m.captions[0].size = 120), "size"));
    mutants.push(("caption_highlight", clone_mutant(&|m| m.captions[0].highlight = None), "highlight"));
    mutants.push(("caption_id", clone_mutant(&|m| m.captions[0].id = Uuid::new_v4()), "字幕"));
    mutants.push((
        "caption_extra",
        clone_mutant(&|m| m.captions.push(caption(Uuid::new_v4(), 100, 120, "额外"))),
        "新增/重复字幕",
    ));

    // Overlay full field matrix.
    mutants.push(("overlay_track", clone_mutant(&|m| m.overlays[0].track = 2), "track"));
    mutants.push(("overlay_source_in", clone_mutant(&|m| {
        if let OverlaySource::Asset { in_frame, .. } = &mut m.overlays[0].source {
            *in_frame += 1;
        }
    }), "in_frame"));
    mutants.push(("overlay_source_kind", clone_mutant(&|m| m.overlays[0].source = OverlaySource::Image { id: Uuid::new_v4() }), "source"));
    mutants.push(("overlay_start", clone_mutant(&|m| m.overlays[0].start_frame += 1), "start_frame"));
    mutants.push(("overlay_end", clone_mutant(&|m| m.overlays[0].end_frame += 1), "end_frame"));
    mutants.push(("overlay_mode", clone_mutant(&|m| m.overlays[0].mode = OverlayMode::Full), "mode"));
    mutants.push(("overlay_x", clone_mutant(&|m| m.overlays[0].x = 60), "x"));
    mutants.push(("overlay_y", clone_mutant(&|m| m.overlays[0].y = 10), "y"));
    mutants.push(("overlay_width", clone_mutant(&|m| m.overlays[0].width_pct = 30), "width_pct"));
    mutants.push(("overlay_opacity", clone_mutant(&|m| m.overlays[0].opacity = 50), "opacity"));
    mutants.push(("overlay_fade", clone_mutant(&|m| m.overlays[0].fade_frames = 1), "fade_frames"));
    mutants.push(("overlay_scale", clone_mutant(&|m| m.overlays[0].scale = 1.2), "scale"));
    mutants.push(("overlay_focus_x", clone_mutant(&|m| m.overlays[0].focus_x = 40), "focus_x"));
    mutants.push(("overlay_focus_y", clone_mutant(&|m| m.overlays[0].focus_y = 60), "focus_y"));
    mutants.push(("overlay_speed", clone_mutant(&|m| m.overlays[0].speed = 1.2), "speed"));
    mutants.push(("overlay_gain", clone_mutant(&|m| m.overlays[0].gain_db = -6.0), "gain_db"));
    mutants.push(("overlay_id", clone_mutant(&|m| m.overlays[0].id = Uuid::new_v4()), "叠画"));
    mutants.push((
        "overlay_extra",
        clone_mutant(&|m| m.overlays.push(overlay(Uuid::new_v4(), asset_a.id, 80, 100, 0))),
        "新增/重复叠画",
    ));

    // Mix and cue full field matrix.
    mutants.push(("mix_gain", clone_mutant(&|m| m.mix.source_gain_db = -3.0), "source_gain_db"));
    mutants.push(("mix_duck", clone_mutant(&|m| m.mix.duck_music = true), "duck_music"));
    mutants.push(("cue_sound", clone_mutant(&|m| m.mix.cues[0].sound_id = Uuid::new_v4()), "sound_id"));
    mutants.push((
        "cue_role",
        clone_mutant(&|m| {
            m.mix.cues[0] = Cue::from_parts(
                music_sound, "ambience", 10_000, 100, 250, 2_000, -12.0, 100, 100,
            )
            .expect("cue");
        }),
        "role",
    ));
    mutants.push(("cue_at", clone_mutant(&|m| m.mix.cues[0].at_ms += 10), "at_ms"));
    mutants.push(("cue_in", clone_mutant(&|m| m.mix.cues[0].in_ms += 10), "in_ms"));
    mutants.push(("cue_sync", clone_mutant(&|m| m.mix.cues[0].sync_ms += 10), "sync_ms"));
    mutants.push(("cue_duration", clone_mutant(&|m| m.mix.cues[0].duration_ms += 100), "duration_ms"));
    mutants.push(("cue_gain", clone_mutant(&|m| m.mix.cues[0].gain_db = -9.0), "gain_db"));
    mutants.push(("cue_fade_in", clone_mutant(&|m| m.mix.cues[0].fade_in_ms += 10), "fade_in_ms"));
    mutants.push(("cue_fade_out", clone_mutant(&|m| m.mix.cues[0].fade_out_ms += 10), "fade_out_ms"));
    mutants.push(("cue_drop", clone_mutant(&|m| {
        m.mix.cues.remove(1);
    }), "cue"));
    mutants.push((
        "cue_extra",
        clone_mutant(&|m| m.mix.cues.push(cue(Uuid::new_v4(), "effect", 5_000))),
        "cue",
    ));
    mutants.push(("cue_order", clone_mutant(&|m| {
        m.mix.cues.swap(0, 1);
    }), "cue"));

    // Combined attributes in one mutant all reported.
    let combo = clone_mutant(&|m| {
        m.clips[0].gain_db = -7.0;
        m.clips[0].scale = 1.4;
        m.captions[0].color = CaptionColor::Yellow;
        m.captions[0].size = 140;
        m.overlays[0].scale = 1.3;
        m.overlays[0].focus_x = 20;
        m.mix.cues[0].gain_db = -18.0;
        m.mix.cues[0].at_ms += 80;
    });
    let combo_id = install_child_revision(&fx, &parent_rev, &combo).await;
    let combo_report = verify_natural_projection(&fx.workspace, v1, combo_id)
        .expect("combo report");
    assert!(!combo_report.safe);
    let combo_warnings = combo_report.warnings.join("\n");
    for needle in ["gain_db", "scale", "color", "size", "focus_x", "at_ms"] {
        assert!(
            combo_warnings.contains(needle),
            "combo warning must localize {needle}: {combo_warnings}"
        );
    }

    for (name, mutant, needle) in mutants {
        let mutant_id = install_child_revision(&fx, &parent_rev, &mutant).await;
        let report = verify_natural_projection(&fx.workspace, v1, mutant_id)
            .unwrap_or_else(|error| panic!("{name} verify failed: {error:?}"));
        assert!(!report.safe, "{name} must be unsafe: {report:?}");
        let joined = report.warnings.join("\n");
        assert!(
            joined.contains(needle),
            "{name}: warning must contain {needle:?}: {joined}"
        );
    }
}

#[tokio::test]
async fn r3_restore_inherits_full_clip_attributes_and_rejects_unsafe_mismatch() {
    let fx = s02_fixture("C04 R3 restore attrs").await;
    // Give the source clip non-default visual/audio attributes.
    let current = fx
        .fx
        .workspace
        .snapshot()
        .await
        .current()
        .cloned()
        .expect("current");
    let mut attributed = current.clone();
    attributed.clips[0].gain_db = -12.0;
    attributed.clips[0].scale = 1.25;
    attributed.clips[0].focus_x = 30;
    attributed.clips[0].focus_y = 60;
    fx.fx
        .workspace
        .update(|project| {
            if let Some(slot) = project.revisions.iter_mut().find(|rev| rev.id == current.id) {
                *slot = attributed.clone();
            }
            Ok(())
        })
        .await
        .expect("set non-default attributes");
    let mut req = base_request(
        &fx.fx,
        "idx-s02-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req.speaker_profiles = vec![speaker_profile(&fx.built_v1, 20, 30, 10)];
    let analysis = analyze(&fx.fx, req).await.expect("analysis attr");
    let pause = analysis
        .record
        .adopted_pause_candidates
        .iter()
        .find(|candidate| candidate.pause_id.contains("-80-140"))
        .expect("pause candidate")
        .clone();
    let applied = apply_pause_candidate(
        &fx.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s02-v1".into(),
            request_id: "req-r3-attr-pause".into(),
            candidate_id: pause.candidate_id,
        },
    )
    .await
    .expect("pause trim attr");
    let v2 = applied.revision_id;
    let seam = applied.pause_seam.expect("pause seam");
    let v2_rev = fx.fx.workspace.snapshot().await.revision(v2).expect("v2").clone();
    let left_v2 = v2_rev
        .clips
        .iter()
        .find(|clip| clip.id == seam.left_clip_uuid)
        .expect("left v2");
    let right_v2 = v2_rev
        .clips
        .iter()
        .find(|clip| clip.id == seam.right_clip_uuid)
        .expect("right v2");
    for clip in [left_v2, right_v2] {
        assert_eq!(clip.gain_db, -12.0);
        assert_eq!(clip.scale, 1.25);
        assert_eq!((clip.focus_x, clip.focus_y), (30, 60));
        assert!(clip.transition_in.is_none());
    }
    let built_v2 = build_and_register_natural_index(
        &fx.fx.workspace,
        cutline::application::speech::index::SpeechIndexBuildRequest {
            snapshot_id: "idx-r3-attrs-v2".into(),
            project_id: fx.fx.project_id,
            revision: v2.to_string(),
            language: Some("zh".into()),
            policy: TranscribePolicy::local_only(),
            backend: fx.config.clone(),
        },
    )
    .await
    .expect("natural index attr v2");
    let pause_join = built_v2
        .snapshot
        .joins
        .iter()
        .find(|join| join.id.starts_with("pj") && join.breath_available)
        .expect("preservable attr join");
    let restore = submit_speech_edit_value(
        &fx.fx.workspace,
        &json!({
            "schema": SPEECH_EDIT_SCHEMA_V1,
            "project_id": fx.fx.project_id.to_string(),
            "expected_revision": v2.to_string(),
            "index_snapshot": "idx-r3-attrs-v2",
            "request_id": "req-r3-attr-restore",
            "edits": [{"op":"restore_pause","join":pause_join.id,"amount":"one_breath"}]
        }),
    )
    .await
    .expect("restore preserved attrs");
    let v3 = restore.revision_id;
    let v3_rev = fx.fx.workspace.snapshot().await.revision(v3).expect("v3").clone();
    let inserted = v3_rev
        .clips
        .iter()
        .find(|clip| {
            clip.in_frame == seam.removed_source_range.start_frame
                && clip.out_frame == seam.removed_source_range.end_frame
        })
        .expect("restored inserted clip");
    assert_eq!(inserted.gain_db, -12.0, "restore must inherit gain_db");
    assert_eq!(inserted.scale, 1.25, "restore must inherit scale");
    assert_eq!((inserted.focus_x, inserted.focus_y), (30, 60));
    assert_eq!(inserted.speed, 1.0);
    assert!(inserted.transition_in.is_none());
    assert_eq!(inserted.asset_id, left_v2.asset_id);
    let report = verify_natural_projection(&fx.fx.workspace, v2, v3)
        .expect("projection v2->v3 attr");
    assert!(report.safe, "restored attrs must verify safe: {report:?}");
    assert!(report.warnings.is_empty());

    // Verifier must catch an inserted clip resetting inherited attributes.
    let record_v3 = cutline::application::speech::load_revision_speech_records(&fx.fx.workspace, v3)
        .expect("speech record")
        .expect("speech record exists");
    let join = &record_v3.join_records[0];
    let asset_id = record_v3
        .asset_map
        .get(&join.left_source)
        .copied()
        .unwrap_or_else(|| join.left_source.parse::<Uuid>().expect("asset uuid"));
    let expectation = NaturalProjectionExpectation {
        expected_removals: vec![],
        expected_insertions: vec![NaturalExpectedInsertion {
            asset_id,
            source_range: join.restored_source_range,
            timeline_frame: join.timeline_insert_frame,
            parent_timeline_frame: join.parent_timeline_frame,
            speed: join.restore_speed,
        }],
    };
    let mut reset = v3_rev.clone();
    reset.id = Uuid::new_v4();
    reset.number = v3_rev.number + 1;
    reset.parent = Some(v3);
    for clip in &mut reset.clips {
        if clip.in_frame == seam.removed_source_range.start_frame
            && clip.out_frame == seam.removed_source_range.end_frame
        {
            clip.gain_db = 0.0;
            clip.scale = 1.0;
            clip.focus_x = 50;
            clip.focus_y = 50;
        }
    }
    let reset_id = reset.id;
    let v2_clone = v2_rev.clone();
    fx.fx
        .workspace
        .update(|project| {
            if !project.revisions.iter().any(|rev| rev.id == reset_id) {
                project.revisions.push(reset.clone());
            }
            let _ = &v2_clone;
            project.current = Some(reset_id);
            Ok(())
        })
        .await
        .expect("install reset child");
    let reset_report = verify_natural_projection_with_expectation(
        &fx.fx.workspace,
        v2,
        reset_id,
        &expectation,
    )
    .expect("reset report");
    assert!(!reset_report.safe, "reset attrs must be unsafe: {reset_report:?}");
    let joined = reset_report.warnings.join("\n");
    for needle in ["插入片段", "gain_db", "scale", "focus_x", "focus_y"] {
        assert!(joined.contains(needle), "reset warning missing {needle}: {joined}");
    }

    // Attribute mismatch between left/right sides cannot be preserved: no
    // breath_available join is exposed and strict v1 restore is rejected zero-write.
    let fx_mis = s02_fixture("C04 R3 restore attrs mismatch").await;
    let current = fx_mis
        .fx
        .workspace
        .snapshot()
        .await
        .current()
        .cloned()
        .expect("current");
    let mut attributed = current.clone();
    attributed.clips[0].gain_db = -12.0;
    attributed.clips[0].scale = 1.25;
    attributed.clips[0].focus_x = 30;
    attributed.clips[0].focus_y = 60;
    fx_mis
        .fx
        .workspace
        .update(|project| {
            if let Some(slot) = project.revisions.iter_mut().find(|rev| rev.id == current.id) {
                *slot = attributed.clone();
            }
            Ok(())
        })
        .await
        .expect("set attrs mismatch fixture");
    let mut req = base_request(
        &fx_mis.fx,
        "idx-s02-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx_mis.audio.clone()],
    );
    req.speaker_profiles = vec![speaker_profile(&fx_mis.built_v1, 20, 30, 10)];
    let analysis = analyze(&fx_mis.fx, req).await.expect("analysis mismatch");
    let pause = analysis
        .record
        .adopted_pause_candidates
        .iter()
        .find(|candidate| candidate.pause_id.contains("-80-140"))
        .expect("pause candidate")
        .clone();
    let applied = apply_pause_candidate(
        &fx_mis.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx_mis.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s02-v1".into(),
            request_id: "req-r3-mismatch-pause".into(),
            candidate_id: pause.candidate_id,
        },
    )
    .await
    .expect("pause trim mismatch fixture");
    let seam = applied.pause_seam.expect("seam");
    let edit = edit_input(
        fx_mis.fx.project_id,
        "r3-right-attr-change",
        &applied.revision_id.to_string(),
        json!({"operations":[{"op":"set_clip","clip_id":seam.right_clip_uuid.to_string(),"scale":1.5}]}),
    );
    let changed = submit_edit_with_options(
        &fx_mis.fx.workspace,
        &Engines::from_env(),
        &Provider::from_env().expect("provider"),
        &edit,
        EditExecutionOptions { render_preview: false },
    )
    .await
    .expect("change right attr");
    let changed_id = changed.commit.revision_id;
    let built = build_and_register_natural_index(
        &fx_mis.fx.workspace,
        cutline::application::speech::index::SpeechIndexBuildRequest {
            snapshot_id: "idx-r3-mismatch-v3".into(),
            project_id: fx_mis.fx.project_id,
            revision: changed_id.to_string(),
            language: Some("zh".into()),
            policy: TranscribePolicy::local_only(),
            backend: fx_mis.config.clone(),
        },
    )
    .await
    .expect("natural index mismatch");
    assert!(
        built
            .snapshot
            .joins
            .iter()
            .all(|join| !join.id.starts_with("pj") || !join.breath_available),
        "mismatched attributes must not expose breath_available pause join: {:?}",
        built.snapshot.joins
    );
    let bytes_before = fx_mis.fx.project_bytes().await;
    let restore_error = submit_speech_edit_value(
        &fx_mis.fx.workspace,
        &json!({
            "schema": SPEECH_EDIT_SCHEMA_V1,
            "project_id": fx_mis.fx.project_id.to_string(),
            "expected_revision": changed_id.to_string(),
            "index_snapshot": "idx-r3-mismatch-v3",
            "request_id": "req-r3-restore-mismatch",
            "edits": [{"op":"restore_pause","join":"pj1","amount":"one_breath"}]
        }),
    )
    .await
    .expect_err("mismatch join restore rejected");
    assert_eq!(restore_error.code, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(fx_mis.fx.version_count().await, 3);
    assert_eq!(fx_mis.fx.project_bytes().await, bytes_before);
}

#[tokio::test]
async fn r3_equivalent_analysis_repairs_missing_records_and_different_provenance_conflicts() {
    // -- Semantic equivalent analyses --
    let fx = s01_fixture("C04 R3 equivalent semantic", 0.96).await;
    let mut req_a = base_request(
        &fx.fx,
        "idx-s01-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req_a.speaker_profiles = vec![fx.profile.clone()];
    let analysis_a = analyze(&fx.fx, req_a.clone()).await.expect("analysis a");
    let c4_a = analysis_a
        .record
        .adopted_word_candidates
        .iter()
        .find(|candidate| candidate.clip_id == "c4")
        .expect("c4 a")
        .clone();
    let mut req_b = req_a.clone();
    req_b.protected_ranges = vec![SpeechProtectedRange {
        id: "distant-protect".into(),
        locked: false,
        reason: Some("distant".into()),
        word_ids: vec![],
        sentence_ids: vec![],
        timeline_start_frame: Some(0),
        timeline_end_frame: Some(1),
    }];
    let analysis_b = analyze(&fx.fx, req_b).await.expect("analysis b");
    assert_ne!(analysis_a.record.analysis_id, analysis_b.record.analysis_id);
    let c4_b = analysis_b
        .record
        .adopted_word_candidates
        .iter()
        .find(|candidate| candidate.clip_id == "c4")
        .expect("c4 b")
        .clone();
    assert_eq!(c4_a.candidate_id, c4_b.candidate_id);
    assert_eq!(c4_a.candidate_fingerprint, c4_b.candidate_fingerprint);
    // Semantically different analysis same word range -> different candidate
    // identity/fingerprint (audio confidence evidence differs).
    let mut alt_audio = fx.audio.clone();
    for window in &mut alt_audio.windows {
        for word in &mut window.words {
            if let Some(conf) = word.confidence.as_mut() {
                *conf = (*conf - 0.02).max(0.90);
            }
        }
    }
    let mut req_alt = base_request(
        &fx.fx,
        "idx-s01-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![alt_audio],
    );
    req_alt.speaker_profiles = vec![fx.profile.clone()];
    let alt_analysis = analyze(&fx.fx, req_alt).await.expect("alt analysis");
    let c4_alt = alt_analysis
        .record
        .adopted_word_candidates
        .iter()
        .find(|candidate| candidate.clip_id == "c4")
        .expect("c4 alt")
        .clone();
    assert_ne!(c4_alt.candidate_id, c4_a.candidate_id);

    let executed = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "r3-equiv-semantic".into(),
            candidate_ids: vec![c4_a.candidate_id.clone()],
        },
    )
    .await
    .expect("execute semantic");
    let v2 = executed.revision_id;
    let record = load_natural_execution_record(&fx.fx.workspace, v2)
        .expect("record load")
        .expect("record exists");
    let selected_analysis = record.analysis_ids[0].clone();
    let remaining_analysis = if selected_analysis == analysis_a.record.analysis_id {
        analysis_b.record.analysis_id.clone()
    } else {
        analysis_a.record.analysis_id.clone()
    };
    // Delete execution record + selected analysis sidecar, keep equivalent analysis.
    fs::remove_file(natural_execution_path(&fx.fx.workspace, v2)).expect("remove record");
    fs::remove_file(natural_analysis_path(&fx.fx.workspace, &selected_analysis))
        .expect("remove selected analysis");
    assert!(natural_analysis_path(&fx.fx.workspace, &remaining_analysis).exists());
    let project_bytes_before = fx.fx.project_bytes().await;
    let repaired = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: fx.v1.to_string(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "r3-equiv-semantic".into(),
            candidate_ids: vec![c4_a.candidate_id.clone()],
        },
    )
    .await
    .expect("equivalent analysis repairs semantic record");
    assert!(repaired.replayed);
    assert_eq!(repaired.revision_id, v2);
    assert_eq!(fx.fx.version_count().await, 2);
    assert_eq!(fx.fx.project_bytes().await, project_bytes_before);
    let repaired_record = load_natural_execution_record(&fx.fx.workspace, v2)
        .expect("repaired record load")
        .expect("repaired record exists");
    assert_eq!(repaired_record.candidate_ids, vec![c4_a.candidate_id.clone()]);
    assert!(repaired_record
        .analysis_ids
        .contains(&remaining_analysis));
    // Semantically different candidate (same word range) still conflicts zero-write.
    let bytes_before_conflict = fx.fx.project_bytes().await;
    let conflict = execute_natural_semantic_edit(
        &fx.fx.workspace,
        NaturalSemanticExecuteRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s01-v1".into(),
            request_id: "r3-equiv-semantic".into(),
            candidate_ids: vec![c4_alt.candidate_id.clone()],
        },
    )
    .await
    .expect_err("different analysis candidate conflicts");
    assert_eq!(conflict.code, SpeechApplicationErrorCode::Conflict, "{conflict:?}");
    assert_eq!(fx.fx.version_count().await, 2);
    assert_eq!(fx.fx.project_bytes().await, bytes_before_conflict);

    // -- Pause equivalent analyses --
    let fx_pause = s02_fixture("C04 R3 equivalent pause").await;
    let mut req_pa = base_request(
        &fx_pause.fx,
        "idx-s02-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx_pause.audio.clone()],
    );
    req_pa.speaker_profiles = vec![speaker_profile(&fx_pause.built_v1, 20, 30, 10)];
    let pause_a = analyze(&fx_pause.fx, req_pa.clone()).await.expect("pause a");
    let first_a = pause_a
        .record
        .adopted_pause_candidates
        .iter()
        .find(|candidate| candidate.pause_id.contains("-80-140"))
        .expect("pause a candidate")
        .clone();
    let second = pause_a
        .record
        .adopted_pause_candidates
        .iter()
        .find(|candidate| candidate.pause_id.contains("-320-372"))
        .expect("pause second candidate")
        .clone();
    let mut req_pb = req_pa.clone();
    req_pb.protected_ranges = vec![SpeechProtectedRange {
        id: "distant-pause-protect".into(),
        locked: false,
        reason: Some("distant".into()),
        word_ids: vec![],
        sentence_ids: vec![],
        timeline_start_frame: Some(0),
        timeline_end_frame: Some(1),
    }];
    let pause_b = analyze(&fx_pause.fx, req_pb).await.expect("pause b");
    assert_ne!(pause_a.record.analysis_id, pause_b.record.analysis_id);
    let first_b = pause_b
        .record
        .adopted_pause_candidates
        .iter()
        .find(|candidate| candidate.pause_id.contains("-80-140"))
        .expect("pause b candidate")
        .clone();
    assert_eq!(first_a.candidate_id, first_b.candidate_id);
    assert_eq!(first_a.candidate_fingerprint, first_b.candidate_fingerprint);
    let applied = apply_pause_candidate(
        &fx_pause.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx_pause.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s02-v1".into(),
            request_id: "r3-equiv-pause".into(),
            candidate_id: first_a.candidate_id.clone(),
        },
    )
    .await
    .expect("apply pause");
    let v_pause = applied.revision_id;
    let pause_record = load_natural_execution_record(&fx_pause.fx.workspace, v_pause)
        .expect("pause record load")
        .expect("pause record exists");
    let selected_pause_analysis = pause_record.analysis_ids[0].clone();
    let remaining_pause_analysis =
        if selected_pause_analysis == pause_a.record.analysis_id {
            pause_b.record.analysis_id.clone()
        } else {
            pause_a.record.analysis_id.clone()
        };
    fs::remove_file(natural_execution_path(&fx_pause.fx.workspace, v_pause))
        .expect("remove pause record");
    fs::remove_file(natural_analysis_path(
        &fx_pause.fx.workspace,
        &selected_pause_analysis,
    ))
    .expect("remove selected pause analysis");
    assert!(natural_analysis_path(&fx_pause.fx.workspace, &remaining_pause_analysis).exists());
    let pause_bytes_before = fx_pause.fx.project_bytes().await;
    let pause_repaired = apply_pause_candidate(
        &fx_pause.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx_pause.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s02-v1".into(),
            request_id: "r3-equiv-pause".into(),
            candidate_id: first_a.candidate_id.clone(),
        },
    )
    .await
    .expect("equivalent analysis repairs pause record");
    assert!(pause_repaired.replayed);
    assert_eq!(pause_repaired.revision_id, v_pause);
    assert_eq!(fx_pause.fx.version_count().await, 2);
    assert_eq!(fx_pause.fx.project_bytes().await, pause_bytes_before);
    let pause_record_repaired =
        load_natural_execution_record(&fx_pause.fx.workspace, v_pause)
            .expect("pause record reload")
            .expect("pause record repaired");
    assert_eq!(pause_record_repaired.candidate_ids, vec![first_a.candidate_id]);
    assert!(pause_record_repaired
        .analysis_ids
        .contains(&remaining_pause_analysis));
    // Same request id with different pause candidate conflicts zero-write.
    let conflict_pause = apply_pause_candidate(
        &fx_pause.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx_pause.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s02-v1".into(),
            request_id: "r3-equiv-pause".into(),
            candidate_id: second.candidate_id.clone(),
        },
    )
    .await
    .expect_err("different pause candidate conflicts");
    assert_eq!(conflict_pause.code, SpeechApplicationErrorCode::Conflict);
    assert_eq!(fx_pause.fx.version_count().await, 2);
    assert_eq!(fx_pause.fx.project_bytes().await, pause_bytes_before);
}

// ---------------------------------------------------------------------------
// C04 rework round 4: multi-join strict v1 restore identity matching
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct ClipSpec {
    speed: f32,
    gain_db: f32,
    scale: f32,
    focus_x: u8,
    focus_y: u8,
}

struct MultiPauseFixture {
    fx: Fx,
    v_final: Uuid,
    final_snapshot: String,
    assets: Vec<Asset>,
    specs: Vec<ClipSpec>,
    seams: Vec<cutline::application::speech::natural::NaturalPauseSeam>,
    join_ids: Vec<String>,
}

async fn multi_pause_fixture(name: &str, specs: &[ClipSpec]) -> MultiPauseFixture {
    let fx = Fx::open(name).await;
    let rate = rate25();
    let config = fx.config("fake-model-v1");
    let mut assets = Vec::new();
    let mut clips = Vec::new();
    let mut timelines = Vec::new();
    let mut cursor = 0i64;
    for spec in specs {
        let asset = asset(Uuid::new_v4(), 160);
        let duration = ((160.0 / f64::from(spec.speed)).round() as i64).max(1);
        let mut clip = clip(Uuid::new_v4(), asset.id, cursor, 0, 160, spec.speed);
        clip.gain_db = spec.gain_db;
        clip.scale = spec.scale;
        clip.focus_x = spec.focus_x;
        clip.focus_y = spec.focus_y;
        clips.push(clip);
        timelines.push((cursor, cursor + duration));
        cursor += duration;
        assets.push(asset);
    }
    let rev_id = Uuid::new_v4();
    let rev = revision(
        rev_id,
        clips,
        cursor,
        Mix::default(),
        Vec::new(),
        Vec::new(),
    );
    fx.seed(rate, assets.clone(), Vec::new(), rev).await;
    let mut audio_windows = Vec::new();
    for asset in &assets {
        let seg = segment_spec(
            rate,
            asset.frames,
            1,
            20,
            60,
            "测试",
            &[(20, 35, "测"), (35, 50, "试")],
        );
        let tr = transcript(rate, asset.frames, "zh", vec![seg.clone()]);
        write_cache(&fx, rate, asset, Some("zh"), &config, &tr).await;
        audio_windows.push(build_audio_windows(
            &asset.id.to_string(),
            rate,
            asset.frames,
            5_000,
            1_000,
            &audio_words_from_segment(rate, asset.frames, &seg, 0.96),
            &[AudioPauseSpec {
                start_frame: 80,
                end_frame: 140,
                confidence: 0.96,
            }],
        ));
    }
    // Initial index/registration.
    let _built_v1 = fx.build_index(&format!("idx-{name}-v1"), "v1", Some("zh"), &config).await;
    let mut current = rev_id;
    let mut seams = Vec::new();
    for (index, asset) in assets.iter().enumerate() {
        let snapshot = format!("idx-{name}-step{index}");
        let built_step = fx
            .build_index(&snapshot, &current.to_string(), Some("zh"), &config)
            .await;
        let mut request = base_request(
            &fx,
            &snapshot,
            &current.to_string(),
            SpeechRhythmMode::Natural,
            audio_windows.clone(),
        );
        request.speaker_profiles = vec![speaker_profile(&built_step, 5, 10, 2)];
        let analysis = analyze(&fx, request)
            .await
            .unwrap_or_else(|error| panic!("{name} analysis target #{index}: {error}"));
        let candidate = analysis
            .record
            .adopted_pause_candidates
            .iter()
            .find(|candidate| candidate.asset_id == asset.id)
            .unwrap_or_else(|| {
                panic!(
                    "{name} target #{index} pause candidate missing: {:?}",
                    analysis.record.adopted_pause_candidates
                )
            })
            .clone();
        let applied = apply_pause_candidate(
            &fx.workspace,
            PauseCandidateApplyRequest {
                project_id: fx.project_id,
                expected_revision: current.to_string(),
                index_snapshot: snapshot,
                request_id: format!("req-{name}-pause-{index}"),
                candidate_id: candidate.candidate_id,
            },
        )
        .await
        .unwrap_or_else(|error| panic!("{name} pause apply #{index}: {error}"));
        seams.push(applied.pause_seam.expect("pause seam"));
        current = applied.revision_id;
    }
    let final_snapshot = format!("idx-{name}-final");
    let built_final = build_and_register_natural_index(
        &fx.workspace,
        cutline::application::speech::index::SpeechIndexBuildRequest {
            snapshot_id: final_snapshot.clone(),
            project_id: fx.project_id,
            revision: current.to_string(),
            language: Some("zh".into()),
            policy: TranscribePolicy::local_only(),
            backend: config.clone(),
        },
    )
    .await
    .unwrap_or_else(|error| panic!("{name} final natural index: {error}"));
    let mut join_ids = Vec::new();
    for (index, asset) in assets.iter().enumerate() {
        let join = built_final
            .snapshot
            .joins
            .iter()
            .find(|join| join.left_source == asset.id.to_string() && join.breath_available)
            .unwrap_or_else(|| panic!("{name} join missing for asset #{index}"));
        let timing = built_final
            .timing
            .joins
            .iter()
            .find(|timing| timing.id == join.id)
            .expect("join timing");
        assert_eq!(timing.left_source_frame, seams[index].removed_source_range.start_frame);
        assert_eq!(timing.right_source_frame, seams[index].removed_source_range.end_frame);
        join_ids.push(join.id.clone());
    }
    // Silence unused timeline helper variable while retaining explicit geometry.
    assert_eq!(timelines.len(), specs.len());
    MultiPauseFixture {
        fx,
        v_final: current,
        final_snapshot,
        assets,
        specs: specs.to_vec(),
        seams,
        join_ids,
    }
}

async fn submit_multi_restore(
    fixture: &MultiPauseFixture,
    request_id: &str,
    order: &[usize],
) -> Result<cutline::application::speech::SpeechSubmitOutcome, SpeechApplicationError> {
    let edits: Vec<Value> = order
        .iter()
        .map(|&index| {
            json!({
                "op": "restore_pause",
                "join": fixture.join_ids[index],
                "amount": "one_breath"
            })
        })
        .collect();
    submit_speech_edit_value(
        &fixture.fx.workspace,
        &json!({
            "schema": SPEECH_EDIT_SCHEMA_V1,
            "project_id": fixture.fx.project_id.to_string(),
            "expected_revision": fixture.v_final.to_string(),
            "index_snapshot": fixture.final_snapshot,
            "request_id": request_id,
            "edits": edits
        }),
    )
    .await
}

fn assert_restored_attributes_and_sources(
    fixture: &MultiPauseFixture,
    revision: &Revision,
) {
    assert_eq!(
        revision.clips.len(),
        fixture.assets.len() * 3,
        "each pause trim splits one clip, each restore adds one inserted clip"
    );
    for (index, spec) in fixture.specs.iter().enumerate() {
        let seam = &fixture.seams[index];
        let echo_source = match &seam.source_id {
            _ => &fixture.assets[index],
        };
        let inserted: Vec<&Clip> = revision
            .clips
            .iter()
            .filter(|clip| {
                clip.asset_id == echo_source.id
                    && clip.in_frame == seam.removed_source_range.start_frame
                    && clip.out_frame == seam.removed_source_range.end_frame
            })
            .collect();
        assert_eq!(
            inserted.len(),
            1,
            "expected exactly one restored inserted clip for asset #{index}"
        );
        let clip = inserted[0];
        assert_eq!(clip.gain_db, spec.gain_db, "restored gain mismatch asset #{index}");
        assert_eq!(clip.scale, spec.scale, "restored scale mismatch asset #{index}");
        assert_eq!(
            (clip.focus_x, clip.focus_y),
            (spec.focus_x, spec.focus_y),
            "restored focus mismatch asset #{index}"
        );
        assert_eq!(clip.speed, spec.speed, "restored speed mismatch asset #{index}");
        assert!(clip.transition_in.is_none());
        let expected_duration =
            ((seam.removed_source_range.len() as f64) / f64::from(spec.speed)).round() as i64;
        assert_eq!(clip.duration(), expected_duration.max(1));
    }
}

#[tokio::test]
async fn r4_multi_restore_reverse_and_forward_order_binds_attributes_and_speed_by_join() {
    let cases: Vec<(&str, Vec<ClipSpec>, Vec<usize>, bool)> = vec![
        (
            "C04 R4 two reverse",
            vec![
                ClipSpec { speed: 1.0, gain_db: -12.0, scale: 1.25, focus_x: 30, focus_y: 60 },
                ClipSpec { speed: 1.0, gain_db: 0.0, scale: 1.0, focus_x: 50, focus_y: 50 },
            ],
            vec![1, 0],
            false,
        ),
        (
            "C04 R4 two forward",
            vec![
                ClipSpec { speed: 1.0, gain_db: -12.0, scale: 1.25, focus_x: 30, focus_y: 60 },
                ClipSpec { speed: 1.0, gain_db: -4.0, scale: 1.1, focus_x: 45, focus_y: 55 },
            ],
            vec![0, 1],
            false,
        ),
        (
            "C04 R4 two different speed reverse",
            vec![
                ClipSpec { speed: 1.0, gain_db: -12.0, scale: 1.25, focus_x: 30, focus_y: 60 },
                ClipSpec { speed: 2.0, gain_db: -6.0, scale: 1.4, focus_x: 70, focus_y: 20 },
            ],
            vec![1, 0],
            true,
        ),
        (
            "C04 R4 two different speed forward",
            vec![
                ClipSpec { speed: 2.0, gain_db: -3.0, scale: 1.2, focus_x: 25, focus_y: 75 },
                ClipSpec { speed: 1.0, gain_db: -9.0, scale: 1.35, focus_x: 65, focus_y: 35 },
            ],
            vec![0, 1],
            true,
        ),
        (
            "C04 R4 three mixed order",
            vec![
                ClipSpec { speed: 1.0, gain_db: -12.0, scale: 1.25, focus_x: 30, focus_y: 60 },
                ClipSpec { speed: 2.0, gain_db: -6.0, scale: 1.4, focus_x: 70, focus_y: 20 },
                ClipSpec { speed: 1.0, gain_db: -2.0, scale: 1.1, focus_x: 10, focus_y: 90 },
            ],
            vec![2, 0, 1],
            true,
        ),
        (
            "C04 R4 four scrambled order",
            vec![
                ClipSpec { speed: 1.0, gain_db: -12.0, scale: 1.25, focus_x: 30, focus_y: 60 },
                ClipSpec { speed: 2.0, gain_db: -6.0, scale: 1.4, focus_x: 70, focus_y: 20 },
                ClipSpec { speed: 1.0, gain_db: -2.0, scale: 1.1, focus_x: 10, focus_y: 90 },
                ClipSpec { speed: 2.0, gain_db: -10.0, scale: 1.5, focus_x: 20, focus_y: 80 },
            ],
            vec![3, 1, 0, 2],
            true,
        ),
    ];
    for (name, specs, order, _different_speed) in cases {
        let fixture = multi_pause_fixture(name, &specs).await;
        let before_versions = fixture.fx.version_count().await;
        let outcome = submit_multi_restore(&fixture, &format!("req-{name}-restore"), &order)
            .await
            .unwrap_or_else(|error| panic!("{name} multi restore failed: {error:?}"));
        assert_eq!(outcome.version_count, before_versions + 1, "{name}");
        let project = fixture.fx.workspace.snapshot().await;
        let revision = project.revision(outcome.revision_id).expect("restored revision");
        assert_restored_attributes_and_sources(&fixture, revision);
        assert_eq!(outcome.join_records.len(), specs.len());
        let report = verify_natural_projection(&fixture.fx.workspace, fixture.v_final, outcome.revision_id)
            .unwrap_or_else(|error| panic!("{name} projection verify: {error:?}"));
        assert!(report.safe, "{name} restored projection must be safe: {report:?}");
        assert!(report.warnings.is_empty(), "{name} warnings: {:?}", report.warnings);
    }
}

#[tokio::test]
async fn r4_multi_restore_rejects_duplicate_unknown_and_ambiguous_requests_zero_write() {
    let fixture = multi_pause_fixture(
        "C04 R4 duplicate invalid",
        &[
            ClipSpec { speed: 1.0, gain_db: -12.0, scale: 1.25, focus_x: 30, focus_y: 60 },
            ClipSpec { speed: 1.0, gain_db: 0.0, scale: 1.0, focus_x: 50, focus_y: 50 },
        ],
    )
    .await;
    let bytes_before = fixture.fx.project_bytes().await;
    let versions_before = fixture.fx.version_count().await;
    // Same join twice in one request: compile/validation must reject zero-write.
    let duplicate = submit_multi_restore(
        &fixture,
        "req-r4-duplicate-join",
        &[0, 0],
    )
    .await
    .expect_err("duplicate join restore rejected");
    assert_eq!(duplicate.code, SpeechApplicationErrorCode::InvalidRequest, "{duplicate:?}");
    assert_eq!(fixture.fx.version_count().await, versions_before);
    assert_eq!(fixture.fx.project_bytes().await, bytes_before);
    // Unknown join id rejected zero-write.
    let unknown = submit_speech_edit_value(
        &fixture.fx.workspace,
        &json!({
            "schema": SPEECH_EDIT_SCHEMA_V1,
            "project_id": fixture.fx.project_id.to_string(),
            "expected_revision": fixture.v_final.to_string(),
            "index_snapshot": fixture.final_snapshot,
            "request_id": "req-r4-unknown-join",
            "edits": [{"op":"restore_pause","join":"pj-missing","amount":"one_breath"}]
        }),
    )
    .await
    .expect_err("unknown join rejected");
    assert_eq!(unknown.code, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(fixture.fx.version_count().await, versions_before);
    assert_eq!(fixture.fx.project_bytes().await, bytes_before);
    // Reverse-order restore retry with same request id replays original version
    // (no attribute swapping or version growth).
    let first = submit_multi_restore(&fixture, "req-r4-reverse-replay", &[1, 0])
        .await
        .expect("reverse restore");
    let first_revision = first.revision_id;
    let second = submit_multi_restore(&fixture, "req-r4-reverse-replay", &[1, 0])
        .await
        .expect("reverse restore replay");
    assert!(second.replayed);
    assert_eq!(second.revision_id, first_revision);
    assert_eq!(fixture.fx.version_count().await, versions_before + 1);
    let project = fixture.fx.workspace.snapshot().await;
    assert_restored_attributes_and_sources(
        &fixture,
        project.revision(first_revision).expect("first revision"),
    );
}

#[tokio::test]
async fn r4_mixed_remove_words_and_restore_in_one_strict_v1_request_keeps_both_semantics() {
    let fx = s02_fixture("C04 R4 mixed remove restore").await;
    // Non-default attributes on the source clip must survive both removal and restore.
    let current = fx
        .fx
        .workspace
        .snapshot()
        .await
        .current()
        .cloned()
        .expect("current");
    let mut attributed = current.clone();
    attributed.clips[0].gain_db = -12.0;
    attributed.clips[0].scale = 1.25;
    attributed.clips[0].focus_x = 30;
    attributed.clips[0].focus_y = 60;
    fx.fx
        .workspace
        .update(|project| {
            if let Some(slot) = project.revisions.iter_mut().find(|rev| rev.id == current.id) {
                *slot = attributed.clone();
            }
            Ok(())
        })
        .await
        .expect("set attrs");
    let mut req = base_request(
        &fx.fx,
        "idx-s02-v1",
        "v1",
        SpeechRhythmMode::Natural,
        vec![fx.audio.clone()],
    );
    req.speaker_profiles = vec![speaker_profile(&fx.built_v1, 20, 30, 10)];
    let analysis = analyze(&fx.fx, req).await.expect("analysis");
    let pause = analysis
        .record
        .adopted_pause_candidates
        .iter()
        .find(|candidate| candidate.pause_id.contains("-80-140"))
        .expect("pause candidate")
        .clone();
    let applied = apply_pause_candidate(
        &fx.fx.workspace,
        PauseCandidateApplyRequest {
            project_id: fx.fx.project_id,
            expected_revision: "v1".into(),
            index_snapshot: "idx-s02-v1".into(),
            request_id: "req-r4-mixed-pause".into(),
            candidate_id: pause.candidate_id,
        },
    )
    .await
    .expect("pause trim");
    let v2 = applied.revision_id;
    let seam = applied.pause_seam.expect("seam");
    let built_v2 = build_and_register_natural_index(
        &fx.fx.workspace,
        cutline::application::speech::index::SpeechIndexBuildRequest {
            snapshot_id: "idx-r4-mixed-v2".into(),
            project_id: fx.fx.project_id,
            revision: v2.to_string(),
            language: Some("zh".into()),
            policy: TranscribePolicy::local_only(),
            backend: fx.config.clone(),
        },
    )
    .await
    .expect("natural index v2");
    let pause_join = built_v2
        .snapshot
        .joins
        .iter()
        .find(|join| join.id.starts_with("pj") && join.breath_available)
        .expect("pause join")
        .clone();
    // Find the retake words in the right clip document ([200,224) source).
    let (remove_clip, first_word, last_word) = built_v2
        .document
        .clips
        .iter()
        .find_map(|clip| {
            let words: Vec<_> = clip
                .sentences
                .iter()
                .flat_map(|sentence| sentence.words.iter())
                .filter(|word| {
                    word.source_range.start_frame >= 200 && word.source_range.end_frame <= 224
                })
                .collect();
            (words.len() >= 2).then(|| {
                (
                    clip.clip_id.clone(),
                    words.first().unwrap().word_id.clone(),
                    words.last().unwrap().word_id.clone(),
                )
            })
        })
        .expect("retake words in v2 index");
    // Request order puts restore first, remove_words second; compile emits
    // RemoveRanges first, InsertSource second based on real projection.
    let bytes_before = fx.fx.project_bytes().await;
    let outcome = submit_speech_edit_value(
        &fx.fx.workspace,
        &json!({
            "schema": SPEECH_EDIT_SCHEMA_V1,
            "project_id": fx.fx.project_id.to_string(),
            "expected_revision": v2.to_string(),
            "index_snapshot": "idx-r4-mixed-v2",
            "request_id": "req-r4-mixed-batch",
            "edits": [
                {"op":"restore_pause","join":pause_join.id,"amount":"one_breath"},
                {"op":"remove_words","clip":remove_clip,"first":first_word,"last_inclusive":last_word}
            ]
        }),
    )
    .await
    .expect("mixed remove+restore request");
    assert_eq!(outcome.version_count, 3);
    let project_after = fx.fx.workspace.snapshot().await;
    let restored = project_after.revision(outcome.revision_id).expect("v3");
    // Restored inserted clip inherits non-default attrs.
    let inserted = restored
        .clips
        .iter()
        .find(|clip| {
            clip.in_frame == seam.removed_source_range.start_frame
                && clip.out_frame == seam.removed_source_range.end_frame
        })
        .expect("inserted clip");
    assert_eq!(inserted.gain_db, -12.0);
    assert_eq!(inserted.scale, 1.25);
    assert_eq!((inserted.focus_x, inserted.focus_y), (30, 60));
    // Removed words gap is still absent (words source range [200,224) not covered by inserted).
    assert!(!ranges_overlap_local(
        SpeechFrameRange::new(inserted.in_frame, inserted.out_frame),
        SpeechFrameRange::new(200, 224)
    ));
    // Remaining pieces retain non-default attrs too.
    for clip in &restored.clips {
        assert_eq!(clip.gain_db, -12.0);
        assert_eq!(clip.scale, 1.25);
        assert_eq!((clip.focus_x, clip.focus_y), (30, 60));
    }
    let report = verify_natural_projection(&fx.fx.workspace, v2, outcome.revision_id)
        .expect("mixed projection report");
    assert!(report.safe, "mixed projection must be safe: {report:?}");
    assert!(report.warnings.is_empty());
    assert_ne!(fx.fx.project_bytes().await, bytes_before);
}
