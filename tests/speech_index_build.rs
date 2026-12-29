//! C02：从可信转写缓存构建可校验口播索引的集成测试。
//!
//! 全部使用隔离 tempdir Store/Workspace、合成源文件与身份校验缓存；
//! 不调用 FFmpeg/真实模型/网络。后端配置使用仅作身份解析的 fake whisper-cpp
//! 路径与本地模型文件（select_backend 仅检查模型文件存在，不启动进程）。

use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::Arc,
};

use cutline::{
    application::speech::{
        index::{
            build_speech_index_from_revision, collect_restore_candidates,
            load_speech_index_document, read_speech_index_page, register_built_speech_index,
            speech_index_safe_window_for_word_range, speech_index_safe_word_windows,
            validate_speech_index_freshness, validate_speech_index_freshness_with_config,
            BuiltSpeechIndex, SpeechIndexBuildRequest, SpeechIndexDegradationReason,
            SpeechIndexBinding, SpeechIndexClipDocument, SpeechIndexDisplayTextSource,
            SpeechIndexDocument, SpeechIndexFreshnessState, SpeechIndexGap, SpeechIndexPageRequest,
SpeechRestoreSafeRange, SpeechTranscriptBinding,
        },
        load_revision_speech_records, load_speech_index, speech_index_path,
        submit_speech_edit_value, SpeechApplicationError, SpeechApplicationErrorCode,
        SpeechIndexRecord,
    },
    audio::Mix,
    project::{
        Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, Revision, Transition,
        TransitionKind,
    },
    session::publish::sha256_hex,
    speech::{
        SpeechFrameRange, SpeechJoinState, SpeechSnapshot, SpeechTimingSnapshot,
        SPEECH_EDIT_SCHEMA_V1,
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

struct Fx {
    _temp: TempDir,
    workspace: Arc<Workspace>,
    project_id: Uuid,
    model: PathBuf,
}

impl Fx {
    async fn open(name: &str, rate: Rate) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_dir = temp.path().join("data");
        let store = Store::open(&data_dir).expect("open store");
        let created = store.create(name.into()).await.expect("create project");
        let workspace = store.get(created.id).await.expect("workspace");
        workspace
            .update(|project| {
                project.rate = Some(rate);
                Ok(())
            })
            .await
            .expect("set rate");
        let model = temp.path().join("fake-model.bin");
        fs::write(&model, b"model-v1").expect("write model");
        Self {
            _temp: temp,
            workspace,
            project_id: created.id,
            model,
        }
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

    async fn seed_with_assets(
        &self,
        rate: Rate,
        assets: Vec<Asset>,
        revision: Revision,
        contents: Vec<(Uuid, &[u8])>,
    ) {
        for (id, content) in contents {
            fs::write(
                self.workspace
                    .dir
                    .join("media")
                    .join(format!("{id}.mp4")),
                content,
            )
            .expect("write source media");
        }
        let revision_id = revision.id;
        self.workspace
            .update(|project| {
                project.rate = Some(rate);
                project.assets = assets;
                project.revisions = vec![revision];
                project.current = Some(revision_id);
                Ok(())
            })
            .await
            .expect("seed project");
    }

    async fn build(
        &self,
        snapshot_id: &str,
        revision: &str,
        language: Option<&str>,
        config: &LocalBackendConfig,
    ) -> Result<BuiltSpeechIndex, SpeechApplicationError> {
        let request = SpeechIndexBuildRequest {
            snapshot_id: snapshot_id.to_owned(),
            project_id: self.project_id,
            revision: revision.to_owned(),
            language: language.map(str::to_owned),
            policy: TranscribePolicy::local_only(),
            backend: config.clone(),
        };
        build_speech_index_from_revision(
            &self.workspace,
            &request,
            None,
            &CancellationToken::new(),
        )
        .await
    }

    fn document_path(&self, snapshot_id: &str) -> PathBuf {
        self.workspace
            .dir
            .join("speech/documents")
            .join(format!("{}.json", sha256_hex(snapshot_id.as_bytes())))
    }

    async fn project_bytes(&self) -> Vec<u8> {
        fs::read(self.workspace.dir.join("project.json")).expect("read project.json")
    }

    async fn version_count(&self) -> usize {
        self.workspace.snapshot().await.revisions.len()
    }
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

fn revision(rate: Rate, clips: Vec<Clip>, frames: i64) -> Revision {
    Revision {
        id: Uuid::new_v4(),
        number: 1,
        parent: None,
        actor: "test".into(),
        turn_id: Uuid::new_v4(),
        clips,
        rate,
        width: 1280,
        height: 720,
        frames,
        focus_frame: 0,
        mix: Mix::default(),
        overlays: Vec::new(),
        captions: Vec::new(),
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
    panic!("no ms boundary maps to frame {target_frame} at rate {rate:?}");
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

fn transcript(rate: Rate, total_frames: i64, language: &str, segments: Vec<TranscriptSegment>) -> Transcript {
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

async fn submit_remove(
    fx: &Fx,
    snapshot_id: &str,
    expected_revision: &str,
    request_id: &str,
    clip: &str,
    first: &str,
    last: &str,
) -> Result<cutline::application::speech::SpeechSubmitOutcome, SpeechApplicationError> {
    let value = json!({
        "schema": SPEECH_EDIT_SCHEMA_V1,
        "project_id": fx.project_id.to_string(),
        "expected_revision": expected_revision,
        "index_snapshot": snapshot_id,
        "request_id": request_id,
        "edits": [{
            "op": "remove_words",
            "clip": clip,
            "first": first,
            "last_inclusive": last,
        }],
    });
    submit_speech_edit_value(&fx.workspace, &value).await
}

fn context_reason(error: &SpeechApplicationError) -> &str {
    error
        .context
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("")
}

#[tokio::test]
async fn builds_25fps_speeds_reused_source_and_commits_one_edit() {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open("C02 25fps", rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, 200);
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let c3 = Uuid::new_v4();
    let c4 = Uuid::new_v4();
    let c5 = Uuid::new_v4();
    let rev = revision(
        rate,
        vec![
            clip(c1, asset_id, 0, 0, 24, 0.5),
            clip(c2, asset_id, 48, 30, 54, 1.0),
            clip(c3, asset_id, 72, 60, 84, 1.5),
            clip(c4, asset_id, 88, 0, 24, 2.0),
            clip(c5, asset_id, 100, 90, 114, 1.0),
        ],
        124,
    );
    let rev_id = rev.id;
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-25fps-v1")],
    )
    .await;
    let transcript = transcript(
        rate,
        200,
        "zh",
        vec![
            segment_spec(
                rate,
                200,
                1,
                0,
                24,
                "重复台词",
                &[
                    (0, 6, "今天"),
                    (6, 12, "我们"),
                    (12, 18, "重复"),
                    (18, 24, "台词"),
                ],
            ),
            segment_spec(
                rate,
                200,
                2,
                30,
                54,
                "第二段内容",
                &[
                    (30, 36, "第二"),
                    (36, 42, "段"),
                    (42, 48, "内容"),
                    (48, 54, "结束"),
                ],
            ),
            segment_spec(
                rate,
                200,
                3,
                60,
                84,
                "重复台词",
                &[
                    (60, 66, "今天"),
                    (66, 72, "我们"),
                    (72, 78, "重复"),
                    (78, 84, "台词"),
                ],
            ),
            segment_spec(rate, 200, 4, 90, 114, "无词时间句子", &[]),
        ],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &transcript).await;

    let built = fx
        .build("idx-speeds-25", "v1", Some("zh"), &config)
        .await
        .expect("build 25fps index");
    assert_eq!(built.snapshot.revision_id, rev_id.to_string());
    assert_eq!(built.timing.revision_id, rev_id.to_string());
    assert_eq!(built.timing.current_revision_id.as_deref(), Some(rev_id.to_string().as_str()));
    assert_eq!(built.timing.rate, Some(rate));
    assert_eq!(built.asset_map.len(), 1);
    assert_eq!(built.asset_map.get(&asset_id.to_string()), Some(&asset_id));
    assert_eq!(
        built
            .snapshot
            .clips
            .iter()
            .map(|clip| clip.id.as_str())
            .collect::<Vec<_>>(),
        vec!["c1", "c2", "c3", "c4", "c5"]
    );
    // Reused same-source segments produce separate instance-local IDs.
    let c1_sentence = &built.snapshot.clips[0].sentences[0];
    let c4_sentence = &built.snapshot.clips[3].sentences[0];
    assert_ne!(c1_sentence.id, c4_sentence.id);
    assert_eq!(c1_sentence.words.len(), 4);
    assert_eq!(c4_sentence.words.len(), 4);
    assert_ne!(c1_sentence.words[0].id, c4_sentence.words[0].id);
    // Speed projection: left-closed right-open source [0,6) maps to timeline
    // [start, start + round(6/speed)).
    let c1_t = &built.timing.clips[0];
    assert_eq!(c1_t.timeline_start_frame, 0);
    assert_eq!(c1_t.timeline_end_frame, 48);
    assert_eq!(c1_t.sentences[0].words[0].timeline_start_frame, 0);
    assert_eq!(c1_t.sentences[0].words[0].timeline_end_frame, 12);
    let c2_t = &built.timing.clips[1];
    assert_eq!(c2_t.sentences[0].words[0].source_start_frame, 30);
    assert_eq!(c2_t.sentences[0].words[0].timeline_start_frame, 48);
    assert_eq!(c2_t.sentences[0].words[0].timeline_end_frame, 54);
    let c3_t = &built.timing.clips[2];
    assert_eq!(c3_t.sentences[0].words[1].source_start_frame, 66);
    assert_eq!(c3_t.sentences[0].words[1].timeline_start_frame, 76);
    assert_eq!(c3_t.sentences[0].words[1].timeline_end_frame, 80);
    let c4_t = &built.timing.clips[3];
    assert_eq!(c4_t.sentences[0].words[0].timeline_start_frame, 88);
    assert_eq!(c4_t.sentences[0].words[0].timeline_end_frame, 91);
    // Missing word timing degrades to sentence-level without fabricated words.
    assert!(built.snapshot.clips[4].sentences[0].words.is_empty());
    assert!(built.timing.clips[4].sentences[0].words.is_empty());
    assert!(built.document.clips[4].sentences[0].degraded);
    assert!(built.document.clips[4].sentences[0]
        .degradation_reasons
        .contains(&SpeechIndexDegradationReason::MissingWordTiming));
    assert_eq!(built.document.clips[4].sentences[0].body_text, "无词时间句子");
    assert!(built.document.gaps.iter().any(|gap| {
        gap.reason == SpeechIndexDegradationReason::MissingWordTiming
            && gap.sentence_id.as_deref() == Some(built.document.clips[4].sentences[0].sentence_id.as_str())
    }));
    assert_eq!(
        built.binding.transcripts[0].missing_word_timing_segments,
        vec![4]
    );
    assert!(!built.binding.transcripts[0].word_timing_complete);
    assert!(built.binding.fingerprint.len() == 64);
    assert_eq!(built.binding.transcripts[0].engine, "whisper-cli");
    assert_eq!(built.binding.transcripts[0].model_version, "fake-model-v1");

    // Register via existing register_speech_index path, idempotent replay and reload.
    let outcome = register_built_speech_index(&fx.workspace, built.clone()).expect("register");
    assert!(!outcome.replayed);
    assert_eq!(outcome.resolved_revision_id, rev_id);
    assert!(!outcome.stale);
    let replay = register_built_speech_index(&fx.workspace, built.clone()).expect("re-register");
    assert!(replay.replayed);
    let loaded = load_speech_index(&fx.workspace, "idx-speeds-25")
        .expect("load index")
        .expect("index record");
    assert_eq!(loaded.resolved_revision_id, rev_id);
    assert!(loaded.binding.is_some());
    let loaded_doc = load_speech_index_document(&fx.workspace, "idx-speeds-25").expect("load doc");
    assert_eq!(loaded_doc, built.document);

    // Submit one legal edit on c4 only (safe interior words); c1 (same source
    // + same sentence text) stays.
    let first = &built.document.clips[3].sentences[0].words[1].word_id;
    let last = &built.document.clips[3].sentences[0].words[2].word_id;
    let submitted = submit_remove(
        &fx,
        "idx-speeds-25",
        &rev_id.to_string(),
        "req-remove-c4",
        "c4",
        first,
        last,
    )
    .await
    .expect("commit legal edit");
    assert!(!submitted.replayed);
    assert_eq!(submitted.parent_revision_id, rev_id);
    assert_eq!(submitted.version_count, 2);
    assert_eq!(submitted.plan.remove_words.len(), 1);
    assert_eq!(submitted.plan.remove_words[0].clip_id, "c4");
    assert_eq!(
        submitted.plan.remove_words[0].source_range,
        SpeechFrameRange::new(6, 18)
    );
    assert_eq!(
        submitted.plan.remove_words[0].parent_timeline_range,
        SpeechFrameRange::new(91, 97)
    );
    let project = fx.workspace.snapshot().await;
    assert_eq!(project.revisions.len(), 2);
    let v2 = project.current().expect("current v2");
    // c1 keeps its original clip identity and untouched source range.
    let kept_c1 = v2.clips.iter().find(|clip| clip.id == c1).expect("c1 survives");
    assert_eq!((kept_c1.in_frame, kept_c1.out_frame), (0, 24));
    // c4's surviving right part starts at source frame 18 (left-closed, right-open).
    assert!(v2.clips.iter().any(|clip| {
        clip.asset_id == asset_id && clip.in_frame == 18 && clip.out_frame == 24 && clip.speed == 2.0
    }));
    let record = load_revision_speech_records(&fx.workspace, submitted.revision_id)
        .expect("load committed record")
        .expect("record exists");
    assert_eq!(record.request_id, "req-remove-c4");
    assert_eq!(record.snapshot_id, "idx-speeds-25");
    assert_eq!(record.request.expected_revision, rev_id.to_string());
    // Historical index remains loadable after the commit.
    assert!(load_speech_index(&fx.workspace, "idx-speeds-25")
        .expect("load after commit")
        .is_some());
}

#[tokio::test]
async fn ntsc_rate_language_change_and_config_fingerprint() {
    let rate = Rate { num: 30000, den: 1001 };
    let fx = Fx::open("C02 ntsc", rate).await;
    let asset_id = Uuid::new_v4();
    let config_v1 = fx.config("fake-model-v1");
    let asset = asset(asset_id, 300);
    let clips = vec![
        clip(Uuid::new_v4(), asset_id, 0, 0, 30, 0.5),
        clip(Uuid::new_v4(), asset_id, 60, 60, 90, 1.0),
        clip(Uuid::new_v4(), asset_id, 90, 120, 150, 1.5),
        clip(Uuid::new_v4(), asset_id, 110, 180, 210, 2.0),
    ];
    let rev = revision(rate, clips, 125);
    let rev_id = rev.id;
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-ntsc-v1")],
    )
    .await;
    let words = |offset: i64| -> Vec<(i64, i64, &'static str)> {
        vec![
            (offset, offset + 6, "一"),
            (offset + 6, offset + 12, "二"),
            (offset + 12, offset + 18, "三"),
            (offset + 18, offset + 24, "四"),
            (offset + 24, offset + 30, "五"),
        ]
    };
    let zh_transcript = transcript(
        rate,
        300,
        "zh",
        vec![
            segment_spec(rate, 300, 1, 0, 30, "第一句", &words(0)),
            segment_spec(rate, 300, 2, 60, 90, "第二句", &words(60)),
            segment_spec(rate, 300, 3, 120, 150, "第三句", &words(120)),
            segment_spec(rate, 300, 4, 180, 210, "第四句", &words(180)),
        ],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config_v1, &zh_transcript).await;

    let built_zh = fx
        .build("idx-ntsc-zh", "v1", Some("zh"), &config_v1)
        .await
        .expect("build ntsc zh");
    assert_eq!(built_zh.timing.rate, Some(rate));
    assert_eq!(built_zh.timing.clips[0].timeline_end_frame, 60);
    assert_eq!(built_zh.timing.clips[1].timeline_start_frame, 60);
    assert_eq!(built_zh.timing.clips[2].timeline_end_frame, 110);
    assert_eq!(built_zh.timing.clips[3].timeline_end_frame, 125);
    // 6 source frames at 1.5x -> 4 timeline frames; at 2x -> 3 timeline frames.
    assert_eq!(built_zh.timing.clips[2].sentences[0].words[1].timeline_end_frame, 98);
    assert_eq!(built_zh.timing.clips[3].sentences[0].words[1].timeline_end_frame, 116);
    register_built_speech_index(&fx.workspace, built_zh.clone()).expect("register zh");

    let project = fx.workspace.snapshot().await;
    let record_zh: SpeechIndexRecord = load_speech_index(&fx.workspace, "idx-ntsc-zh")
        .expect("load")
        .expect("record");
    let fresh = validate_speech_index_freshness(&fx.workspace, &project, &record_zh)
        .expect("freshness");
    assert_eq!(fresh.state, SpeechIndexFreshnessState::Fresh);
    assert!(fresh.fresh);
    assert_eq!(fresh.checked_transcripts, 1);
    let fresh_cfg = validate_speech_index_freshness_with_config(
        &fx.workspace,
        &project,
        &record_zh,
        Some("zh"),
        &config_v1,
        &TranscribePolicy::local_only(),
        None,
        &CancellationToken::new(),
    )
    .await
    .expect("fresh config");
    assert!(fresh_cfg.fresh);
    // Engine/config fingerprint change is detected even before cache changes.
    let config_v2 = fx.config("fake-model-v2");
    let error = validate_speech_index_freshness_with_config(
        &fx.workspace,
        &project,
        &record_zh,
        Some("zh"),
        &config_v2,
        &TranscribePolicy::local_only(),
        None,
        &CancellationToken::new(),
    )
    .await
    .expect_err("config change must be stale");
    assert_eq!(error.code, SpeechApplicationErrorCode::StaleSnapshot);
    assert_eq!(context_reason(&error), "config_fingerprint_mismatch");
    // Language-only change must also invalidate freshness even when the cache
    // file still holds the old zh identity.
    let error = validate_speech_index_freshness_with_config(
        &fx.workspace,
        &project,
        &record_zh,
        Some("en"),
        &config_v1,
        &TranscribePolicy::local_only(),
        None,
        &CancellationToken::new(),
    )
    .await
    .expect_err("language-only change must be stale");
    assert_eq!(error.code, SpeechApplicationErrorCode::StaleSnapshot);
    assert_eq!(context_reason(&error), "config_fingerprint_mismatch");

    // Language change negative: no en cache for old source identity.
    let bytes_before = fx.project_bytes().await;
    let error = fx
        .build("idx-ntsc-en", "v1", Some("en"), &config_v1)
        .await
        .expect_err("missing en cache");
    assert_eq!(error.code, SpeechApplicationErrorCode::InvalidSnapshot);
    assert_eq!(context_reason(&error), "cache_identity_mismatch");
    assert!(!speech_index_path(&fx.workspace, "idx-ntsc-en").exists());
    assert_eq!(fx.project_bytes().await, bytes_before);

    // Language change positive: install en cache/transcript and rebuild.
    let en_transcript = transcript(
        rate,
        300,
        "en",
        vec![
            segment_spec(rate, 300, 1, 0, 30, "first line", &words(0)),
            segment_spec(rate, 300, 2, 60, 90, "second line", &words(60)),
            segment_spec(rate, 300, 3, 120, 150, "third line", &words(120)),
            segment_spec(rate, 300, 4, 180, 210, "fourth line", &words(180)),
        ],
    );
    write_cache(&fx, rate, &asset, Some("en"), &config_v1, &en_transcript).await;
    let built_en = fx
        .build("idx-ntsc-en", "v1", Some("en"), &config_v1)
        .await
        .expect("build en");
    assert_eq!(built_en.binding.transcripts[0].language.as_deref(), Some("en"));
    assert_eq!(built_en.binding.transcripts[0].engine, "whisper-cli");
    assert_ne!(built_en.binding.fingerprint, built_zh.binding.fingerprint);
    register_built_speech_index(&fx.workspace, built_en.clone()).expect("register en");
    // Old zh snapshot load still works, but freshness fails and new submit is zero-write.
    assert!(load_speech_index(&fx.workspace, "idx-ntsc-zh")
        .expect("load old")
        .is_some());
    let error = validate_speech_index_freshness(&fx.workspace, &project, &record_zh)
        .expect_err("cache replacement makes old snapshot stale");
    assert_eq!(error.code, SpeechApplicationErrorCode::StaleSnapshot);
    assert_eq!(context_reason(&error), "cache_identity_mismatch");
    let stale_submit = submit_remove(
        &fx,
        "idx-ntsc-zh",
        &rev_id.to_string(),
        "req-zh-stale",
        "c3",
        &built_zh.document.clips[2].sentences[0].words[0].word_id,
        &built_zh.document.clips[2].sentences[0].words[0].word_id,
    )
    .await
    .expect_err("stale zh snapshot new submit must fail");
    assert_eq!(stale_submit.code, SpeechApplicationErrorCode::StaleSnapshot);
    assert_eq!(fx.version_count().await, 1);
    assert_eq!(fx.project_bytes().await, bytes_before);
    // Fresh en snapshot commits via NTSC timing.
    let en_word = &built_en.document.clips[2].sentences[0].words[1].word_id;
    let submitted = submit_remove(
        &fx,
        "idx-ntsc-en",
        &rev_id.to_string(),
        "req-en-commit",
        "c3",
        en_word,
        en_word,
    )
    .await
    .expect("valid en edit");
    assert_eq!(submitted.version_count, 2);
    assert_eq!(submitted.plan.remove_words[0].source_range, SpeechFrameRange::new(126, 132));
}

#[tokio::test]
async fn cache_change_blocks_new_submit_but_historical_replay_and_source_rebuild_work() {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open("C02 freshness", rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, 200);
    let rev = revision(
        rate,
        vec![clip(Uuid::new_v4(), asset_id, 0, 0, 120, 1.0)],
        120,
    );
    let rev_id = rev.id;
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-v1")],
    )
    .await;
    let old_transcript = transcript(
        rate,
        200,
        "zh",
        vec![
            segment_spec(
                rate,
                200,
                1,
                0,
                60,
                "第一句内容",
                &[(0, 12, "第一"), (12, 24, "句"), (24, 36, "内容"), (36, 48, "继续")],
            ),
            segment_spec(
                rate,
                200,
                2,
                72,
                108,
                "第二句内容",
                &[(72, 84, "第二"), (84, 96, "句"), (96, 108, "内容")],
            ),
        ],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &old_transcript).await;
    let built_a = fx
        .build("idx-a", "v1", Some("zh"), &config)
        .await
        .expect("build a");
    register_built_speech_index(&fx.workspace, built_a.clone()).expect("register a");
    let v1_word = &built_a.document.clips[0].sentences[0].words[1].word_id;
    let first = submit_remove(
        &fx,
        "idx-a",
        &rev_id.to_string(),
        "req-a",
        "c1",
        v1_word,
        v1_word,
    )
    .await
    .expect("commit req-a");
    assert_eq!(first.version_count, 2);
    let v2_id = first.revision_id;

    // Build on v2 with the old cache; this snapshot starts fresh.
    let built_b = fx
        .build("idx-b", "v2", Some("zh"), &config)
        .await
        .expect("build b on v2");
    assert_eq!(built_b.snapshot.revision_id, v2_id.to_string());
    register_built_speech_index(&fx.workspace, built_b.clone()).expect("register b");
    let project_v2 = fx.workspace.snapshot().await;
    let record_b: SpeechIndexRecord = load_speech_index(&fx.workspace, "idx-b")
        .expect("load b")
        .expect("record b");
    assert!(validate_speech_index_freshness(&fx.workspace, &project_v2, &record_b)
        .expect("b fresh")
        .fresh);

    // Corrupt cache only: old snapshot loads but freshness fails and submit rejects zero-write.
    let cache_path = fx.workspace.asset_transcript_path(asset_id);
    let original_cache = fs::read(&cache_path).expect("cache bytes");
    fs::write(&cache_path, b"{truncated").expect("corrupt cache");
    let loaded = load_speech_index(&fx.workspace, "idx-b")
        .expect("load ignores cache")
        .expect("index");
    assert!(loaded.binding.is_some());
    let error = validate_speech_index_freshness(&fx.workspace, &project_v2, &record_b)
        .expect_err("corrupt cache stale");
    assert_eq!(error.code, SpeechApplicationErrorCode::StaleSnapshot);
    assert_eq!(context_reason(&error), "cache_corrupt");
    let bytes_before = fx.project_bytes().await;
    let (word_b_clip, word_b) = built_b
        .document
        .clips
        .iter()
        .flat_map(|clip| {
            clip.sentences
                .iter()
                .flat_map(move |sentence| {
                    sentence
                        .words
                        .iter()
                        .map(move |word| (clip.clip_id.clone(), word.word_id.clone()))
                })
        })
        .next()
        .expect("word after cut");
    let word_b = &word_b;
    let error = submit_remove(
        &fx,
        "idx-b",
        &v2_id.to_string(),
        "req-b-corrupt-cache",
        &word_b_clip,
        word_b,
        word_b,
    )
    .await
    .expect_err("corrupt cache blocks new submit");
    assert_eq!(error.code, SpeechApplicationErrorCode::StaleSnapshot);
    assert_eq!(context_reason(&error), "cache_corrupt");
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.project_bytes().await, bytes_before);
    fs::write(&cache_path, &original_cache).expect("restore cache");

    // Replace source content and transcript cache: old snapshot stale; replay still returns v2.
    fs::write(
        fx.workspace.dir.join("media").join(format!("{asset_id}.mp4")),
        b"material-v2-replaced-content",
    )
    .expect("replace source");
    let new_transcript = transcript(
        rate,
        200,
        "zh",
        vec![
            segment_spec(
                rate,
                200,
                1,
                0,
                60,
                "替换后的第一句",
                &[(0, 12, "替换"), (12, 24, "后"), (24, 36, "第一"), (36, 48, "句")],
            ),
            segment_spec(
                rate,
                200,
                2,
                72,
                108,
                "替换后的第二句",
                &[(72, 84, "第二"), (84, 96, "句"), (96, 108, "子")],
            ),
        ],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &new_transcript).await;
    let error = validate_speech_index_freshness(&fx.workspace, &project_v2, &record_b)
        .expect_err("source replacement stale");
    assert_eq!(error.code, SpeechApplicationErrorCode::StaleSnapshot);
    assert_eq!(context_reason(&error), "source_changed");
    let project = fx.workspace.snapshot().await;
    let state_before = fx.project_bytes().await;
    let error = submit_remove(
        &fx,
        "idx-b",
        &v2_id.to_string(),
        "req-b-source-replaced",
        &word_b_clip,
        word_b,
        word_b,
    )
    .await
    .expect_err("source changed blocks new submit");
    assert_eq!(error.code, SpeechApplicationErrorCode::StaleSnapshot);
    assert_eq!(context_reason(&error), "source_changed");
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.project_bytes().await, state_before);
    // Historical committed request still replays without creating a version.
    let replay = submit_remove(
        &fx,
        "idx-a",
        &rev_id.to_string(),
        "req-a",
        "c1",
        v1_word,
        v1_word,
    )
    .await
    .expect("historical replay");
    assert!(replay.replayed);
    assert_eq!(replay.revision_id, v2_id);
    assert_eq!(replay.revision_number, 2);
    assert_eq!(replay.version_count, 2);
    assert_eq!(fx.version_count().await, 2);
    // Historical document/page remain readable after cache/source replacement.
    let page = read_speech_index_page(
        &fx.workspace,
        "idx-b",
        &SpeechIndexPageRequest {
            offset: 0,
            limit: 2,
            clip_id: None,
        },
    )
    .expect("historical page");
    // v2 has left/right split clips: two clipped/degraded sentences from seg1
    // plus the intact seg2 sentence.
    assert_eq!(page.total_sentences, 3);
    assert!(page.sentences[0].body_text.contains("第一句"));

    // Rebuild positive: new source/cache produces a fresh snapshot that commits v3.
    let built_c = fx
        .build("idx-c", &v2_id.to_string(), Some("zh"), &config)
        .await
        .expect("rebuild after source replacement");
    assert_eq!(built_c.binding.transcripts[0].cache_key.material.size_bytes, b"material-v2-replaced-content".len() as u64);
    let (new_word_clip, new_word) = built_c
        .document
        .clips
        .iter()
        .flat_map(|clip| {
            clip.sentences
                .iter()
                .flat_map(move |sentence| {
                    sentence
                        .words
                        .iter()
                        .map(move |word| (clip.clip_id.clone(), word.word_id.clone()))
                })
        })
        .next()
        .expect("word after replacement");
    let new_word = &new_word;
    register_built_speech_index(&fx.workspace, built_c.clone()).expect("register c");
    let project_v3 = fx.workspace.snapshot().await;
    assert!(validate_speech_index_freshness(&fx.workspace, &project_v3, &project_v3_reloaded(&fx).await)
        .is_ok());
    let committed = submit_remove(
        &fx,
        "idx-c",
        &v2_id.to_string(),
        "req-c",
        &new_word_clip,
        new_word,
        new_word,
    )
    .await
    .expect("commit v3 with replaced source");
    assert_eq!(committed.version_count, 3);
    assert_ne!(committed.revision_id, v2_id);
    // Replay of old request still returns original v2 while current is v3.
    let replay_again = submit_remove(
        &fx,
        "idx-a",
        &rev_id.to_string(),
        "req-a",
        "c1",
        v1_word,
        v1_word,
    )
    .await
    .expect("replay survives newer version");
    assert!(replay_again.replayed);
    assert_eq!(replay_again.revision_id, v2_id);
    assert_eq!(replay_again.revision_number, 2);
    assert_eq!(replay_again.current_revision_id, Some(committed.revision_id));
    assert_eq!(fx.version_count().await, 3);
    let _ = project;
}

async fn project_v3_reloaded(fx: &Fx) -> SpeechIndexRecord {
    load_speech_index(&fx.workspace, "idx-c")
        .expect("load c")
        .expect("record c")
}

#[tokio::test]
async fn invalid_inputs_bad_mapping_duplicate_keys_stale_and_missing_asset_zero_commit() {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open("C02 invalid", rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, 200);
    let rev = revision(
        rate,
        vec![clip(Uuid::new_v4(), asset_id, 0, 0, 120, 1.0)],
        120,
    );
    let rev_id = rev.id;
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-invalid-tests")],
    )
    .await;
    let transcript = transcript(
        rate,
        200,
        "zh",
        vec![segment_spec(
            rate,
            200,
            1,
            0,
            60,
            "校验句子",
            &[(0, 12, "校验"), (12, 24, "句"), (24, 36, "子"), (36, 48, "结尾")],
        )],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &transcript).await;
    let baseline_bytes = fx.project_bytes().await;

    // Invalid identifiers and project/revision inputs.
    for bad_id in ["", " padded", "pad ", "bad\nid", &"x".repeat(257)] {
        let error = fx
            .build(bad_id, "v1", Some("zh"), &config)
            .await
            .expect_err("invalid snapshot id");
        assert_eq!(error.code, SpeechApplicationErrorCode::InvalidSnapshot);
        assert!(matches!(
            context_reason(&error),
            "empty_id" | "padded_id" | "control_character" | "too_long"
        ));
    }
    let mut request = SpeechIndexBuildRequest {
        snapshot_id: "idx-wrong-project".into(),
        project_id: Uuid::new_v4(),
        revision: "v1".into(),
        language: Some("zh".into()),
        policy: TranscribePolicy::local_only(),
        backend: config.clone(),
    };
    let error = build_speech_index_from_revision(
        &fx.workspace,
        &request,
        None,
        &CancellationToken::new(),
    )
    .await
    .expect_err("wrong project");
    assert_eq!(error.code, SpeechApplicationErrorCode::ProjectMismatch);
    request.project_id = fx.project_id;
    request.revision = "v99".into();
    let error = build_speech_index_from_revision(
        &fx.workspace,
        &request,
        None,
        &CancellationToken::new(),
    )
    .await
    .expect_err("missing revision");
    assert_eq!(error.code, SpeechApplicationErrorCode::RevisionNotFound);
    for unstable in ["current", "latest"] {
        request.revision = unstable.into();
        let error = build_speech_index_from_revision(
            &fx.workspace,
            &request,
            None,
            &CancellationToken::new(),
        )
        .await
        .expect_err("unstable revision");
        assert_eq!(error.code, SpeechApplicationErrorCode::InvalidSnapshot);
        assert_eq!(context_reason(&error), "unstable_revision_alias");
    }
    assert!(!speech_index_path(&fx.workspace, "idx-wrong-project").exists());

    // Missing cache / legacy cache are untrusted and do not write index.
    let cache_path = fx.workspace.asset_transcript_path(asset_id);
    let cache_bytes = fs::read(&cache_path).expect("cache");
    fs::remove_file(&cache_path).expect("remove cache");
    let error = fx
        .build("idx-missing-cache", "v1", Some("zh"), &config)
        .await
        .expect_err("missing cache");
    assert_eq!(error.code, SpeechApplicationErrorCode::InvalidSnapshot);
    assert_eq!(context_reason(&error), "cache_missing");
    fs::write(&cache_path, serde_json::to_vec(&transcript).expect("legacy json")).expect("legacy cache");
    let error = fx
        .build("idx-legacy-cache", "v1", Some("zh"), &config)
        .await
        .expect_err("legacy cache");
    assert_eq!(error.code, SpeechApplicationErrorCode::InvalidSnapshot);
    assert_eq!(context_reason(&error), "legacy_cache_unverified");
    fs::write(&cache_path, &cache_bytes).expect("restore cache");
    assert_eq!(fx.project_bytes().await, baseline_bytes);
    assert_eq!(fx.version_count().await, 1);

    // Build valid, then bad mapping registration is rejected with zero index writes.
    let built = fx
        .build("idx-valid", "v1", Some("zh"), &config)
        .await
        .expect("valid build");
    let mut bad_map = built.clone();
    bad_map.asset_map.insert(asset_id.to_string(), Uuid::new_v4());
    let error = register_built_speech_index(&fx.workspace, bad_map).expect_err("bad map");
    assert!(
        matches!(
            error.code,
            SpeechApplicationErrorCode::CorruptRecord | SpeechApplicationErrorCode::AssetMappingInvalid
        ),
        "unexpected bad-map error: {error:?}"
    );
    assert!(!speech_index_path(&fx.workspace, "idx-valid").exists());
    let mut missing_map = built.clone();
    missing_map.asset_map.clear();
    let error = register_built_speech_index(&fx.workspace, missing_map).expect_err("missing map");
    assert!(matches!(
        error.code,
        SpeechApplicationErrorCode::CorruptRecord
            | SpeechApplicationErrorCode::AssetMappingMissing
            | SpeechApplicationErrorCode::AssetMappingInvalid
    ));
    assert!(!speech_index_path(&fx.workspace, "idx-valid").exists());
    assert_eq!(fx.project_bytes().await, baseline_bytes);

    let outcome = register_built_speech_index(&fx.workspace, built.clone()).expect("register valid");
    assert!(!outcome.replayed);
    let valid_index_path = speech_index_path(&fx.workspace, "idx-valid");
    let valid_index_bytes = fs::read(&valid_index_path).expect("index bytes");
    let doc_path = fx
        .workspace
        .dir
        .join("speech/documents")
        .join(format!("{}.json", sha256_hex(b"idx-valid")));
    let valid_doc_bytes = fs::read(&doc_path).expect("doc bytes");

    // Duplicate JSON keys in persisted index are rejected on load/submit.
    let original = String::from_utf8(valid_index_bytes.clone()).expect("utf8");
    let duplicated = original.replacen(
        "{\n  \"schema_version\": 1,",
        "{\n  \"schema_version\": 1,\n  \"schema_version\": 1,",
        1,
    );
    assert_ne!(duplicated, original);
    fs::write(&valid_index_path, duplicated).expect("write duplicate");
    let error = load_speech_index(&fx.workspace, "idx-valid").expect_err("duplicate key");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "duplicate_json_key");
    let word_id = &built.document.clips[0].sentences[0].words[1].word_id;
    let error = submit_remove(
        &fx,
        "idx-valid",
        &rev_id.to_string(),
        "req-duplicate-key",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect_err("duplicate key submit");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(fx.version_count().await, 1);
    assert_eq!(fx.project_bytes().await, baseline_bytes);
    fs::write(&valid_index_path, &valid_index_bytes).expect("restore index");

    // Duplicate JSON keys in parse_speech_index_registration_body too.
    let raw = br#"{"snapshot":null,"snapshot":null,"timing":null,"asset_map":{}}"#;
    let error = cutline::application::speech::parse_speech_index_registration_body(raw)
        .expect_err("duplicate registration key");
    assert_eq!(error.code, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(context_reason(&error), "duplicate_json_key");

    // Corrupt document sidecar detected by page load.
    let doc_text = String::from_utf8(valid_doc_bytes.clone()).expect("doc utf8");
    let tampered = doc_text.replace("\"checksum\": \"", &format!("\"checksum\": \"{}", "0"));
    fs::write(&doc_path, tampered).expect("tamper doc");
    let error = read_speech_index_page(&fx.workspace, "idx-valid", &SpeechIndexPageRequest::default())
        .expect_err("corrupt doc");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "checksum_mismatch");
    fs::write(&doc_path, &valid_doc_bytes).expect("restore doc");

    // Missing asset blocks commit with zero writes.
    let saved_asset = fx.workspace.snapshot().await.assets[0].clone();
    fx.workspace
        .update(|project| {
            project.assets.retain(|item| item.id != asset_id);
            Ok(())
        })
        .await
        .expect("remove asset");
    let bytes_after_remove = fx.project_bytes().await;
    let error = submit_remove(
        &fx,
        "idx-valid",
        &rev_id.to_string(),
        "req-missing-asset",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect_err("missing asset blocks");
    assert!(matches!(
        error.code,
        SpeechApplicationErrorCode::AssetMappingInvalid | SpeechApplicationErrorCode::AssetMappingMissing
    ));
    assert_eq!(fx.version_count().await, 1);
    assert_eq!(fx.project_bytes().await, bytes_after_remove);
    fx.workspace
        .update(|project| {
            project.assets.push(saved_asset);
            Ok(())
        })
        .await
        .expect("restore asset");

    // Commit v2, then old revision snapshot registration/submit are zero-write.
    let committed = submit_remove(
        &fx,
        "idx-valid",
        &rev_id.to_string(),
        "req-valid-1",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect("commit valid");
    assert_eq!(committed.version_count, 2);
    let v2_id = committed.revision_id;
    let bytes_v2 = fx.project_bytes().await;
    let old_built = fx
        .build("idx-old-rev", "v1", Some("zh"), &config)
        .await
        .expect("build historical v1");
    assert_eq!(old_built.timing.current_revision_id.as_deref(), Some(v2_id.to_string().as_str()));
    let old_reg = register_built_speech_index(&fx.workspace, old_built.clone())
        .expect("stale registration allowed");
    assert!(old_reg.stale);
    let old_word = &old_built.document.clips[0].sentences[0].words[1].word_id;
    let error = submit_remove(
        &fx,
        "idx-old-rev",
        &rev_id.to_string(),
        "req-old-rev",
        "c1",
        old_word,
        old_word,
    )
    .await
    .expect_err("stale snapshot submit");
    assert_eq!(error.code, SpeechApplicationErrorCode::StaleSnapshot);
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.project_bytes().await, bytes_v2);
    // Old index on old parent after version advanced: parent conflict zero writes.
    let error = submit_remove(
        &fx,
        "idx-valid",
        &rev_id.to_string(),
        "req-old-parent",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect_err("old parent conflict");
    assert_eq!(error.code, SpeechApplicationErrorCode::StaleRevision);
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.project_bytes().await, bytes_v2);
    // Historical replay still succeeds.
    let replay = submit_remove(
        &fx,
        "idx-valid",
        &rev_id.to_string(),
        "req-valid-1",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect("replay");
    assert!(replay.replayed);
    assert_eq!(replay.revision_id, v2_id);
    let _ = valid_doc_bytes;
}

#[tokio::test]
async fn degrades_missing_cross_cut_transition_and_no_margin_with_paging_display_and_safe_windows() {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open("C02 degradation", rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, 400);
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let c3 = Uuid::new_v4();
    let c4 = Uuid::new_v4();
    let c5 = Uuid::new_v4();
    let mut c5_clip = clip(c5, asset_id, 196, 260, 320, 1.0);
    c5_clip.transition_in = Some(Transition {
        kind: TransitionKind::Fade,
        duration_frames: 10,
    });
    let mut rev = revision(
        rate,
        vec![
            clip(c1, asset_id, 0, 0, 60, 1.0),
            clip(c2, asset_id, 60, 60, 90, 1.0),
            clip(c3, asset_id, 90, 114, 180, 1.0),
            clip(c4, asset_id, 156, 200, 240, 1.0),
            c5_clip,
        ],
        256,
    );
    // Caption display text distinct from saved transcript body.
    rev.captions.push(Caption {
        transcript_asset: Some(asset_id),
        id: Uuid::new_v4(),
        start_frame: 4,
        end_frame: 24,
        text: "人工显示稿仅用于显示".into(),
        style: CaptionStyle::Subtitle,
        position: CaptionPosition::Bottom,
        color: CaptionColor::White,
        size: 100,
        highlight: None,
    });
    let rev_id = rev.id;
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-degrade")],
    )
    .await;
    let transcript = transcript(
        rate,
        400,
        "zh",
        vec![
            segment_spec(
                rate,
                400,
                1,
                4,
                20,
                "内部可靠句",
                &[(4, 8, "内部"), (8, 12, "可靠"), (12, 16, "词"), (16, 20, "句")],
            ),
            segment_spec(
                rate,
                400,
                2,
                60,
                72,
                "边缘词句",
                &[(60, 66, "边缘"), (66, 72, "词句")],
            ),
            segment_spec(
                rate,
                400,
                3,
                90,
                126,
                "跨切点台词",
                &[(90, 102, "跨"), (102, 114, "切"), (108, 120, "点"), (120, 126, "词")],
            ),
            segment_spec(rate, 400, 4, 200, 240, "只有句时间没有词时间", &[]),
            segment_spec(
                rate,
                400,
                5,
                260,
                300,
                "转场下的台词",
                &[(260, 270, "转场"), (270, 280, "下面"), (280, 300, "台词")],
            ),
            segment_spec(
                rate,
                400,
                6,
                300,
                320,
                "转场之后",
                &[(300, 310, "转场"), (310, 320, "之后")],
            ),
        ],
    );
    // Segment 3 words overlap each other (108..120 overlaps 102..114) and segment
    // crosses c3's clip start 114; it must be degraded rather than partially indexed.
    write_cache(&fx, rate, &asset, Some("zh"), &config, &transcript).await;
    let built = fx
        .build("idx-degrade", "v1", Some("zh"), &config)
        .await
        .expect("build degradation fixture");
    register_built_speech_index(&fx.workspace, built.clone()).expect("register degrade");

    let doc = load_speech_index_document(&fx.workspace, "idx-degrade").expect("load doc");
    let clip1 = &doc.clips[0];
    let clip2 = &doc.clips[1];
    let clip3 = &doc.clips[2];
    let clip4 = &doc.clips[3];
    let clip5 = &doc.clips[4];
    // Reliable sentence has words; body text preserved separately from display caption.
    let s1 = &clip1.sentences[0];
    assert!(!s1.degraded);
    assert_eq!(s1.words.len(), 4);
    assert_eq!(s1.body_text, "内部可靠句");
    assert_eq!(s1.display_text, "人工显示稿仅用于显示");
    assert_eq!(s1.display_text_source, SpeechIndexDisplayTextSource::Caption);
    // Edge word has zero source margin: timing exists but flagged degraded/unsafe.
    let s2 = &clip2.sentences[0];
    assert!(!s2.degraded);
    assert_eq!(s2.words[0].source_margin_before_frames, 0);
    assert!(s2.words[0].degraded);
    assert!(!s2.words[0].safe_to_edit);
    assert!(s2.words[0]
        .degradation_reasons
        .contains(&SpeechIndexDegradationReason::NoSourceMargin));
    assert!(s2.words[1].safe_to_edit);
    // Cross-cut / overlapping words degrade whole sentence without word IDs.
    let s3 = &clip3.sentences[0];
    assert!(s3.degraded);
    assert!(s3.words.is_empty());
    assert!(s3.degradation_reasons.iter().any(|reason| matches!(
        reason,
        SpeechIndexDegradationReason::CrossCutWord
            | SpeechIndexDegradationReason::SentenceCrossesCut
            | SpeechIndexDegradationReason::InvalidWordTiming
    )));
    assert!(built.snapshot.clips[2].sentences[0].words.is_empty());
    // Missing word timing: no fabricated word boundaries.
    let s4 = &clip4.sentences[0];
    assert!(s4.degraded);
    assert!(s4.words.is_empty());
    assert_eq!(s4.body_text, "只有句时间没有词时间");
    assert!(s4
        .degradation_reasons
        .contains(&SpeechIndexDegradationReason::MissingWordTiming));
    assert!(built.snapshot.clips[3].sentences[0].words.is_empty());
    assert!(built.timing.clips[3].sentences[0].words.is_empty());
    // Transition overlap degrades first sentence; later sentence remains word-level.
    assert!(clip5.sentences[0].degraded);
    assert!(clip5.sentences[0]
        .degradation_reasons
        .contains(&SpeechIndexDegradationReason::TransitionOverlap));
    assert!(clip5.sentences[0].words.is_empty());
    assert!(!clip5.sentences[1].degraded);
    assert_eq!(clip5.sentences[1].words.len(), 2);

    // Required gaps reported across reasons.
    let reasons: Vec<_> = doc.gaps.iter().map(|gap| gap.reason).collect();
    for required in [
        SpeechIndexDegradationReason::MissingWordTiming,
        SpeechIndexDegradationReason::NoSourceMargin,
        SpeechIndexDegradationReason::TransitionOverlap,
    ] {
        assert!(reasons.contains(&required), "missing gap reason {required:?}");
    }
    assert!(reasons.iter().any(|reason| matches!(
        reason,
        SpeechIndexDegradationReason::CrossCutWord
            | SpeechIndexDegradationReason::SentenceCrossesCut
            | SpeechIndexDegradationReason::InvalidWordTiming
    )));

    // Paginated short-ID reads: page 0 and page 1 disjoint, bounded excerpt,
    // gaps attached to page sentences.
    let page0 = read_speech_index_page(
        &fx.workspace,
        "idx-degrade",
        &SpeechIndexPageRequest {
            offset: 0,
            limit: 2,
            clip_id: None,
        },
    )
    .expect("page 0");
    assert_eq!(page0.total_sentences, 6);
    assert_eq!(page0.sentences.len(), 2);
    assert_eq!(page0.next_offset, Some(2));
    assert_eq!(page0.sentences[0].sentence_id, "s1");
    assert_eq!(page0.sentences[0].body_text, "内部可靠句");
    assert_eq!(page0.sentences[0].display_text, "人工显示稿仅用于显示");
    assert!(page0.sentences[0].display_excerpt.chars().count() <= 48);
    assert_eq!(page0.sentences[0].first_word_id.as_deref(), Some("w1"));
    assert_eq!(page0.sentences[0].last_word_id.as_deref(), Some("w4"));
    assert_eq!(page0.sentences[0].words.len(), 4);
    let page1 = read_speech_index_page(
        &fx.workspace,
        "idx-degrade",
        &SpeechIndexPageRequest {
            offset: 2,
            limit: 2,
            clip_id: None,
        },
    )
    .expect("page 1");
    assert_eq!(page1.next_offset, Some(4));
    assert!(page1
        .sentences
        .iter()
        .all(|sentence| sentence.sentence_id != page0.sentences[0].sentence_id));
    assert!(page1.gaps.iter().all(|gap| gap.clip_id == "c3" || gap.clip_id == "c4"));
    let last_page = read_speech_index_page(
        &fx.workspace,
        "idx-degrade",
        &SpeechIndexPageRequest {
            offset: 4,
            limit: 2,
            clip_id: None,
        },
    )
    .expect("last page");
    assert_eq!(last_page.next_offset, None);
    assert_eq!(last_page.sentences.len(), 2);
    assert!(last_page.sentences[0].degraded);
    let page_err = read_speech_index_page(
        &fx.workspace,
        "idx-degrade",
        &SpeechIndexPageRequest {
            offset: 0,
            limit: 0,
            clip_id: None,
        },
    )
    .expect_err("limit zero");
    assert_eq!(page_err.code, SpeechApplicationErrorCode::InvalidRequest);
    let page_filter = read_speech_index_page(
        &fx.workspace,
        "idx-degrade",
        &SpeechIndexPageRequest {
            offset: 0,
            limit: 20,
            clip_id: Some("c5".into()),
        },
    )
    .expect("filtered page");
    assert_eq!(page_filter.total_sentences, 2);
    assert!(page_filter.sentences.iter().all(|sentence| sentence.clip_id == "c5"));

    // Safe window filtering for C04: only genuinely safe words contribute.
    let safe = speech_index_safe_word_windows(&doc);
    // 4 safe words in c1 + 1 safe word in c2 + 1 safe word in c5 (its last
    // word touches the clip source end and is degraded) = 6.
    assert_eq!(safe.len(), 6);
    let safe_ids: Vec<_> = speech_index_safe_word_windows(&doc)
        .into_iter()
        .map(|window| window.first_word_id)
        .collect();
    assert!(safe_ids.contains(&s1.words[0].word_id));
    assert!(!safe_ids.contains(&s2.words[0].word_id));
    assert!(safe_ids.contains(&s2.words[1].word_id));
    assert!(!safe_ids.iter().any(|id| id.starts_with("w9")));
    // Range helper returns Some only for safe same-sentence range.
    let first_s1 = &s1.words[0].word_id;
    let last_s1 = &s1.words[3].word_id;
    assert!(speech_index_safe_window_for_word_range(&doc, "c1", first_s1, last_s1).is_some());
    assert!(speech_index_safe_window_for_word_range(&doc, "c2", &s2.words[0].word_id, &s2.words[1].word_id).is_none());
    assert!(speech_index_safe_window_for_word_range(&doc, "c1", first_s1, &s2.words[1].word_id).is_none());

    // No-margin degraded word is rejected by bound-submission validation.
    let bytes_before = fx.project_bytes().await;
    let error = submit_remove(
        &fx,
        "idx-degrade",
        &rev_id.to_string(),
        "req-no-margin-word",
        "c2",
        &s2.words[0].word_id,
        &s2.words[0].word_id,
    )
    .await
    .expect_err("no-margin word must not be deletable");
    assert_eq!(error.code, SpeechApplicationErrorCode::InvalidTiming);
    assert_eq!(context_reason(&error), "unsafe_word_window");
    assert_eq!(fx.version_count().await, 1);
    assert_eq!(fx.project_bytes().await, bytes_before);
    // Degraded sentence cannot be word-edited; fabricated word id is zero-write.
    let error = submit_remove(
        &fx,
        "idx-degrade",
        &rev_id.to_string(),
        "req-fabricated-word",
        "c4",
        "w1",
        "w1",
    )
    .await
    .expect_err("fabricated word id");
    assert_eq!(error.code, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(fx.version_count().await, 1);
    assert_eq!(fx.project_bytes().await, bytes_before);
}

#[tokio::test]
async fn seam_restore_candidates_come_only_from_verified_committed_records_and_instances() {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open("C02 seams", rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, 300);
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let rev = revision(
        rate,
        vec![
            clip(c1, asset_id, 0, 0, 120, 1.0),
            clip(c2, asset_id, 120, 120, 180, 1.0),
        ],
        180,
    );
    let rev_id = rev.id;
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-seams")],
    )
    .await;
    let transcript = transcript(
        rate,
        300,
        "zh",
        vec![
            segment_spec(
                rate,
                300,
                1,
                12,
                60,
                "四个词",
                &[(12, 24, "一"), (24, 36, "二"), (36, 48, "三"), (48, 60, "四")],
            ),
            segment_spec(
                rate,
                300,
                2,
                132,
                168,
                "后段",
                &[(132, 144, "后"), (144, 156, "段"), (156, 168, "尾")],
            ),
        ],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &transcript).await;
    let built_v1 = fx
        .build("idx-seam-v1", "v1", Some("zh"), &config)
        .await
        .expect("build v1");
    assert!(built_v1.restore_candidates.candidates.is_empty());
    assert!(!built_v1.restore_candidates.committed_record_verified);
    assert!(built_v1.snapshot.joins.is_empty());
    register_built_speech_index(&fx.workspace, built_v1.clone()).expect("register v1");

    // Before any commit there is no candidate from uncommitted snapshot.
    let project = fx.workspace.snapshot().await;
    let none = collect_restore_candidates(&fx.workspace, &project, rev_id).expect("collect v1");
    assert!(!none.committed_record_verified);
    assert!(none.candidates.is_empty());

    // Commit remove_words of the middle two words (creates a seam with deleted speech).
    let first = &built_v1.document.clips[0].sentences[0].words[1].word_id;
    let last = &built_v1.document.clips[0].sentences[0].words[2].word_id;
    let committed = submit_remove(
        &fx,
        "idx-seam-v1",
        &rev_id.to_string(),
        "req-seam-cut",
        "c1",
        first,
        last,
    )
    .await
    .expect("commit cut");
    assert_eq!(committed.version_count, 2);
    let v2_id = committed.revision_id;
    let v2 = fx.workspace.snapshot().await;

    // Candidates now derive from the verified committed record and actual left/right clips.
    let candidates = collect_restore_candidates(&fx.workspace, &v2, v2_id).expect("collect v2");
    assert!(candidates.committed_record_verified);
    assert_eq!(candidates.candidates.len(), 1);
    let candidate = &candidates.candidates[0];
    assert_eq!(candidate.committed_request_id, "req-seam-cut");
    assert_eq!(candidate.committed_revision_id, v2_id);
    assert_eq!(candidate.asset_id, asset_id);
    assert_eq!(candidate.gap_source_range, SpeechFrameRange::new(24, 48));
    assert_eq!(candidate.left_source_frame, 24);
    assert_eq!(candidate.right_source_frame, 48);
    assert!(!candidate.breath_available);
    assert!(candidate
        .degraded_reasons
        .contains(&SpeechIndexDegradationReason::GapContainsRemovedWords));
    assert!(candidate.safe_range.is_none());
    assert_ne!(candidate.left_clip_uuid, candidate.right_clip_uuid);

    // Building the child revision index includes only verified join info; the
    // gap contains deleted words so restore_pause is rejected JoinNoBreath zero-write.
    let built_v2 = fx
        .build("idx-seam-v2", "v2", Some("zh"), &config)
        .await
        .expect("build v2 index");
    assert_eq!(built_v2.snapshot.joins.len(), 1);
    assert_eq!(built_v2.snapshot.joins[0].state, SpeechJoinState::Available);
    assert!(!built_v2.snapshot.joins[0].breath_available);
    assert_eq!(built_v2.timing.joins.len(), 1);
    assert_eq!(built_v2.timing.joins[0].id, candidate.join_id);
    register_built_speech_index(&fx.workspace, built_v2.clone()).expect("register v2");
    let join_id = built_v2.snapshot.joins[0].id.clone();
    let request = json!({
        "schema": SPEECH_EDIT_SCHEMA_V1,
        "project_id": fx.project_id.to_string(),
        "expected_revision": v2_id.to_string(),
        "index_snapshot": "idx-seam-v2",
        "request_id": "req-seam-restore",
        "edits": [{"op": "restore_pause", "join": join_id, "amount": "one_breath"}],
    });
    let bytes_before = fx.project_bytes().await;
    let error = submit_speech_edit_value(&fx.workspace, &request)
        .await
        .expect_err("gap contains removed words cannot restore as pause");
    assert_eq!(error.code, SpeechApplicationErrorCode::InvalidRequest);
    assert_eq!(
        error.speech_error.as_ref().map(|inner| inner.code),
        Some(cutline::speech::SpeechEditErrorCode::JoinNoBreath)
    );
    assert_eq!(fx.version_count().await, 2);
    assert_eq!(fx.project_bytes().await, bytes_before);

    // Tampering the committed revision record must not yield candidate data.
    let record_path = cutline::application::speech::speech_revision_record_path(&fx.workspace, v2_id);
    let record_bytes = fs::read(&record_path).expect("record bytes");
    fs::write(&record_path, b"{\"corrupt\":true}").expect("corrupt record");
    let error = collect_restore_candidates(&fx.workspace, &v2, v2_id)
        .expect_err("corrupt committed record must not produce candidates");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    fs::write(&record_path, &record_bytes).expect("restore record");

    // Reserved safe-range filter accepts only breath-available, transition-free,
    // positive-margin same-instance candidates.
    let mut synthetic = candidate.clone();
    synthetic.breath_available = true;
    synthetic.degraded_reasons.clear();
    synthetic.gap_source_range = SpeechFrameRange::new(30, 36);
    synthetic.recoverable_source_range = SpeechFrameRange::new(24, 42);
    synthetic.left_source_frame = 30;
    synthetic.right_source_frame = 36;
    synthetic.speed = 1.0;
    let range: SpeechRestoreSafeRange = cutline::application::speech::index::compute_restore_safe_range(&synthetic)
        .expect("synthetic pure pause safe range");
    assert_eq!(range.source_range, SpeechFrameRange::new(30, 36));
    assert_eq!(range.timeline_range, SpeechFrameRange::new(candidate.timeline_frame, candidate.timeline_frame + 6));
    synthetic.breath_available = false;
    assert!(cutline::application::speech::index::compute_restore_safe_range(&synthetic).is_none());
    synthetic.breath_available = true;
    synthetic
        .degraded_reasons
        .push(SpeechIndexDegradationReason::TransitionOverlap);
    assert!(cutline::application::speech::index::compute_restore_safe_range(&synthetic).is_none());
}


fn document_checksum_view_matches(doc: &SpeechIndexDocument) -> Value {
    // Keep field order identical to SpeechIndexDocumentChecksumView in index.rs.
    json!({
        "schema_version": doc.schema_version,
        "snapshot_id": doc.snapshot_id,
        "project_id": doc.project_id,
        "revision_id": doc.revision_id,
        "resolved_revision_id": doc.resolved_revision_id,
        "rate": doc.rate,
        "binding_fingerprint": doc.binding_fingerprint,
        "clips": doc.clips,
        "gaps": doc.gaps,
    })
}

fn recompute_document_checksum(doc: &mut SpeechIndexDocument) {
    #[derive(Serialize)]
    struct View<'a> {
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
    let view = View {
        schema_version: doc.schema_version,
        snapshot_id: &doc.snapshot_id,
        project_id: doc.project_id,
        revision_id: &doc.revision_id,
        resolved_revision_id: doc.resolved_revision_id,
        rate: doc.rate,
        binding_fingerprint: &doc.binding_fingerprint,
        clips: &doc.clips,
        gaps: &doc.gaps,
    };
    let _ = document_checksum_view_matches(doc);
    doc.checksum = sha256_hex(&serde_json::to_vec(&view).expect("serialize document view"));
}

fn recompute_index_checksum(record: &mut SpeechIndexRecord) {
    #[derive(Serialize)]
    struct View<'a> {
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
        #[serde(skip_serializing_if = "Option::is_none")]
        binding: Option<&'a SpeechIndexBinding>,
    }
    let view = View {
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
        binding: record.binding.as_ref(),
    };
    record.checksum = sha256_hex(&serde_json::to_vec(&view).expect("serialize index view"));
}

#[tokio::test]
async fn cross_cut_source_in_out_and_speed_sentence_ranges_stay_clipped_and_mapped() {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open("C02 clipped ranges", rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, 400);
    let rev = revision(
        rate,
        vec![
            clip(Uuid::new_v4(), asset_id, 0, 50, 100, 1.0),
            clip(Uuid::new_v4(), asset_id, 50, 120, 180, 2.0),
            clip(Uuid::new_v4(), asset_id, 80, 200, 260, 1.5),
        ],
        120,
    );
    let rev_id = rev.id;
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-clipped-ranges")],
    )
    .await;
    let transcript = transcript(
        rate,
        400,
        "zh",
        vec![
            // Crosses c1 source-in 50: raw [40,60) -> clipped [50,60) / [0,10).
            segment_spec(
                rate,
                400,
                1,
                40,
                60,
                "跨源入点",
                &[(40, 45, "跨"), (45, 50, "源"), (50, 55, "入"), (55, 60, "点")],
            ),
            // Crosses c1 source-out 100: raw [90,110) -> clipped [90,100) / [40,50).
            segment_spec(
                rate,
                400,
                2,
                90,
                110,
                "跨源出点",
                &[(90, 95, "跨"), (95, 100, "出"), (100, 105, "越"), (105, 110, "界")],
            ),
            // Crosses c2 source-out 180 at speed 2: raw [165,195) -> clipped
            // [165,180), offsets 45..60 -> timeline [73,80).
            segment_spec(
                rate,
                400,
                3,
                165,
                195,
                "变速跨出点",
                &[(165, 171, "变"), (171, 177, "速"), (177, 183, "跨"), (183, 195, "出")],
            ),
            // Fully inside c3 [200,260) at speed 1.5; words map exactly to
            // timeline [93,103).
            segment_spec(
                rate,
                400,
                4,
                220,
                235,
                "变速内部句",
                &[(220, 226, "变速"), (226, 235, "内部")],
            ),
            // No intersection with any clip: omitted (not leaked).
            segment_spec(
                rate,
                400,
                5,
                300,
                320,
                "片段外台词",
                &[(300, 310, "片外"), (310, 320, "台词")],
            ),
        ],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &transcript).await;
    let built = fx
        .build("idx-clipped", "v1", Some("zh"), &config)
        .await
        .expect("build clipped fixture");
    let doc = &built.document;
    assert_eq!(doc.clips[0].sentences.len(), 2);
    assert_eq!(doc.clips[1].sentences.len(), 1);
    assert_eq!(doc.clips[2].sentences.len(), 1);
    let s1 = &doc.clips[0].sentences[0];
    assert_eq!(s1.source_range, SpeechFrameRange::new(50, 60));
    assert_eq!(s1.timeline_range, SpeechFrameRange::new(0, 10));
    assert!(s1.degraded);
    assert!(s1.degradation_reasons.contains(&SpeechIndexDegradationReason::CrossCutWord));
    let s2 = &doc.clips[0].sentences[1];
    assert_eq!(s2.source_range, SpeechFrameRange::new(90, 100));
    assert_eq!(s2.timeline_range, SpeechFrameRange::new(40, 50));
    assert!(s2.degraded);
    let s3 = &doc.clips[1].sentences[0];
    assert_eq!(s3.source_range, SpeechFrameRange::new(165, 180));
    assert_eq!(s3.timeline_range, SpeechFrameRange::new(73, 80));
    assert!(s3.degraded);
    let s4 = &doc.clips[2].sentences[0];
    assert!(!s4.degraded);
    assert_eq!(s4.source_range, SpeechFrameRange::new(220, 235));
    assert_eq!(s4.timeline_range, SpeechFrameRange::new(93, 103));
    assert_eq!(s4.words.len(), 2);
    // Every sentence and gap range stays inside its clip and maps exactly under
    // the project speed rounding rules.
    for clip in &doc.clips {
        let clip_source = SpeechFrameRange::new(clip.source_in_frame, clip.source_out_frame);
        let clip_timeline = SpeechFrameRange::new(clip.timeline_start_frame, clip.timeline_end_frame);
        for sentence in &clip.sentences {
            assert!(!sentence.source_range.is_empty());
            assert!(clip_source.contains_range(sentence.source_range));
            assert!(!sentence.timeline_range.is_empty());
            assert!(clip_timeline.contains_range(sentence.timeline_range));
        }
    }
    for gap in &doc.gaps {
        let clip = doc.clips.iter().find(|clip| clip.clip_id == gap.clip_id).unwrap();
        let clip_source = SpeechFrameRange::new(clip.source_in_frame, clip.source_out_frame);
        let clip_timeline = SpeechFrameRange::new(clip.timeline_start_frame, clip.timeline_end_frame);
        let source = gap.source_range.expect("gap source range");
        let timeline = gap.timeline_range.expect("gap timeline range");
        assert!(clip_source.contains_range(source), "gap {gap:?}");
        assert!(clip_timeline.contains_range(timeline), "gap {gap:?}");
    }
    assert!(doc
        .clips
        .iter()
        .flat_map(|clip| clip.sentences.iter())
        .all(|sentence| sentence.body_text != "片段外台词"));
    register_built_speech_index(&fx.workspace, built.clone()).expect("clipped ranges register");
    let page = read_speech_index_page(
        &fx.workspace,
        "idx-clipped",
        &SpeechIndexPageRequest {
            offset: 0,
            limit: 10,
            clip_id: None,
        },
    )
    .expect("page clipped");
    assert_eq!(page.total_sentences, 4);
    assert_eq!(page.binding_fingerprint, built.binding.fingerprint);
    let _ = rev_id;
}

#[tokio::test]
async fn timing_and_document_mismatches_are_rejected_at_register_load_and_submit() {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open("C02 timing doc crosscheck", rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, 100);
    let rev = revision(
        rate,
        vec![clip(Uuid::new_v4(), asset_id, 0, 0, 40, 1.0)],
        40,
    );
    let rev_id = rev.id;
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-crosscheck")],
    )
    .await;
    let transcript = transcript(
        rate,
        100,
        "zh",
        vec![segment_spec(
            rate,
            100,
            1,
            10,
            20,
            "边界测试",
            &[(10, 15, "边界"), (15, 20, "测试")],
        )],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &transcript).await;
    let built = fx
        .build("idx-xc", "v1", Some("zh"), &config)
        .await
        .expect("build cross-check fixture");
    let baseline_bytes = fx.project_bytes().await;
    let doc_path = fx.document_path("idx-xc");
    let index_path = speech_index_path(&fx.workspace, "idx-xc");

    // 1. Mutating public built.timing to another individually valid geometry
    // must be rejected before any index/document write.
    let mut mutated_timing = built.clone();
    mutated_timing.timing.clips[0].sentences[0].words[0].source_start_frame = 20;
    mutated_timing.timing.clips[0].sentences[0].words[0].source_end_frame = 25;
    mutated_timing.timing.clips[0].sentences[0].words[0].timeline_start_frame = 20;
    mutated_timing.timing.clips[0].sentences[0].words[0].timeline_end_frame = 25;
    mutated_timing.timing.clips[0].sentences[0].words[1].source_start_frame = 25;
    mutated_timing.timing.clips[0].sentences[0].words[1].source_end_frame = 30;
    mutated_timing.timing.clips[0].sentences[0].words[1].timeline_start_frame = 25;
    mutated_timing.timing.clips[0].sentences[0].words[1].timeline_end_frame = 30;
    let error = register_built_speech_index(&fx.workspace, mutated_timing.clone())
        .expect_err("mutated timing registration rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "binding_timeline_digest_mismatch");
    assert!(!index_path.exists());
    assert!(!doc_path.exists());
    assert_eq!(fx.project_bytes().await, baseline_bytes);
    // Direct legacy registration API with mutated timing also rejects.
    let project = fx.workspace.snapshot().await;
    let error = cutline::application::speech::register_speech_index(
        &fx.workspace,
        &project,
        mutated_timing.registration(),
    )
    .expect_err("direct register mutated timing rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert!(!index_path.exists());
    assert!(!doc_path.exists());

    // Wrong binding fingerprint is rejected with zero writes.
    let mut wrong_fp = built.clone();
    wrong_fp.binding.fingerprint = "0".repeat(64);
    let error = register_built_speech_index(&fx.workspace, wrong_fp)
        .expect_err("wrong fingerprint rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert!(!index_path.exists());
    assert!(!doc_path.exists());

    // 2. Document itself tampered (valid checksum) with missing/extra/reordered
    // words or mutated range is rejected at registration with zero writes.
    let mut missing_word = built.clone();
    missing_word.document.clips[0].sentences[0].words.pop();
    recompute_document_checksum(&mut missing_word.document);
    let error = register_built_speech_index(&fx.workspace, missing_word)
        .expect_err("document missing word rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);

    let mut extra_word = built.clone();
    let mut extra = extra_word.document.clips[0].sentences[0].words[0].clone();
    extra.word_id = "w999".into();
    extra_word.document.clips[0].sentences[0].words.push(extra);
    recompute_document_checksum(&mut extra_word.document);
    let error = register_built_speech_index(&fx.workspace, extra_word)
        .expect_err("document extra word rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);

    let mut reordered = built.clone();
    reordered.document.clips[0].sentences[0].words.swap(0, 1);
    recompute_document_checksum(&mut reordered.document);
    let error = register_built_speech_index(&fx.workspace, reordered)
        .expect_err("document reordered words rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);

    let mut range_changed = built.clone();
    range_changed.document.clips[0].sentences[0].words[0]
        .source_range = SpeechFrameRange::new(11, 15);
    recompute_document_checksum(&mut range_changed.document);
    let error = register_built_speech_index(&fx.workspace, range_changed)
        .expect_err("document range mismatch rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert!(!index_path.exists());
    assert!(!doc_path.exists());
    assert_eq!(fx.project_bytes().await, baseline_bytes);

    // Register valid snapshot.
    register_built_speech_index(&fx.workspace, built.clone()).expect("valid register");
    let valid_index_bytes = fs::read(&index_path).expect("index bytes");
    let valid_doc_bytes = fs::read(&doc_path).expect("doc bytes");
    let project = fx.workspace.snapshot().await;
    let record: SpeechIndexRecord = load_speech_index(&fx.workspace, "idx-xc")
        .expect("load")
        .expect("record");

    // 3. Tamper document range with recomputed checksum: load/page/submit reject.
    let mut tampered_doc = built.document.clone();
    tampered_doc.clips[0].sentences[0].words[0].source_range =
        SpeechFrameRange::new(11, 15);
    tampered_doc.clips[0].sentences[0].words[0].timeline_range =
        SpeechFrameRange::new(11, 15);
    recompute_document_checksum(&mut tampered_doc);
    fs::write(
        &doc_path,
        serde_json::to_vec_pretty(&tampered_doc).expect("doc json"),
    )
    .expect("write tampered doc");
    let error = load_speech_index_document(&fx.workspace, "idx-xc")
        .expect_err("load tampered doc rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "document_word_timing_mismatch");
    let error = read_speech_index_page(&fx.workspace, "idx-xc", &SpeechIndexPageRequest::default())
        .expect_err("page tampered doc rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    let word_id = &built.document.clips[0].sentences[0].words[0].word_id;
    let bytes_before = fx.project_bytes().await;
    let error = submit_remove(
        &fx,
        "idx-xc",
        &rev_id.to_string(),
        "req-tampered-doc",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect_err("submit tampered doc rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(fx.version_count().await, 1);
    assert_eq!(fx.project_bytes().await, bytes_before);
    fs::write(&doc_path, &valid_doc_bytes).expect("restore doc");

    // 4. Tamper persisted index timing with recomputed index checksum: binding
    // timeline digest and load/submit reject with zero writes.
    let mut tampered_record = record.clone();
    tampered_record.timing.clips[0].sentences[0].words[0].source_start_frame = 20;
    tampered_record.timing.clips[0].sentences[0].words[0].source_end_frame = 25;
    tampered_record.timing.clips[0].sentences[0].words[0].timeline_start_frame = 20;
    tampered_record.timing.clips[0].sentences[0].words[0].timeline_end_frame = 25;
    recompute_index_checksum(&mut tampered_record);
    fs::write(
        &index_path,
        serde_json::to_vec_pretty(&tampered_record).expect("index json"),
    )
    .expect("write tampered index");
    let error = load_speech_index(&fx.workspace, "idx-xc")
        .expect_err("load tampered timing rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "binding_timeline_digest_mismatch");
    let error = submit_remove(
        &fx,
        "idx-xc",
        &rev_id.to_string(),
        "req-tampered-timing",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect_err("submit tampered timing rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(fx.version_count().await, 1);
    assert_eq!(fx.project_bytes().await, bytes_before);
    fs::write(&index_path, &valid_index_bytes).expect("restore index");

    // Restored valid pair still submits one legal edit.
    let committed = submit_remove(
        &fx,
        "idx-xc",
        &rev_id.to_string(),
        "req-valid-xc",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect("valid submit after restore");
    assert_eq!(committed.version_count, 2);
    let _ = project;
}

#[tokio::test]
async fn sidecar_preflight_and_document_repair_keep_index_document_consistent() {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open("C02 sidecar repair", rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, 100);
    let rev = revision(
        rate,
        vec![clip(Uuid::new_v4(), asset_id, 0, 0, 40, 1.0)],
        40,
    );
    let rev_id = rev.id;
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-sidecar-repair")],
    )
    .await;
    let transcript = transcript(
        rate,
        100,
        "zh",
        vec![segment_spec(
            rate,
            100,
            1,
            10,
            20,
            "侧车测试",
            &[(10, 15, "侧车"), (15, 20, "测试")],
        )],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &transcript).await;
    let built = fx
        .build("idx-sidecar", "v1", Some("zh"), &config)
        .await
        .expect("build sidecar fixture");
    let index_path = speech_index_path(&fx.workspace, "idx-sidecar");
    let doc_path = fx.document_path("idx-sidecar");
    let baseline_bytes = fx.project_bytes().await;

    // A different valid document already at the target must conflict before
    // the index file is written (no overwrite, no partial index).
    let mut different_doc = built.document.clone();
    different_doc.clips[0].sentences[0].body_text = "不同正文".into();
    recompute_document_checksum(&mut different_doc);
    fs::create_dir_all(doc_path.parent().unwrap()).expect("create doc dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [fx.workspace.dir.join("speech"), fx.workspace.dir.join("speech/documents")] {
            if dir.exists() {
                let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
            }
        }
    }
    let different_bytes = serde_json::to_vec_pretty(&different_doc).expect("different doc");
    fs::write(&doc_path, &different_bytes).expect("write different doc");
    let error = register_built_speech_index(&fx.workspace, built.clone())
        .expect_err("existing different doc conflict before index write");
    assert_eq!(error.code, SpeechApplicationErrorCode::SnapshotConflict);
    assert!(!index_path.exists());
    assert_eq!(fs::read(&doc_path).unwrap(), different_bytes);
    assert_eq!(fx.project_bytes().await, baseline_bytes);

    // Corrupt existing document blocks before index write and is not overwritten.
    fs::write(&doc_path, b"{corrupt").expect("write corrupt doc");
    let error = register_built_speech_index(&fx.workspace, built.clone())
        .expect_err("corrupt existing doc rejected before index write");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert!(!index_path.exists());
    assert_eq!(fs::read(&doc_path).unwrap(), b"{corrupt");
    fs::remove_file(&doc_path).expect("remove corrupt test doc");

    // Register valid pair, then simulate an index-without-document intermediate
    // state: load/submit reject it, and re-running register repairs the document
    // without creating another index or version.
    register_built_speech_index(&fx.workspace, built.clone()).expect("register valid sidecar");
    let valid_doc_bytes = fs::read(&doc_path).expect("doc bytes");
    fs::remove_file(&doc_path).expect("remove doc for repair test");
    assert!(load_speech_index(&fx.workspace, "idx-sidecar")
        .expect("index load still returns record")
        .is_some());
    let error = load_speech_index_document(&fx.workspace, "idx-sidecar")
        .expect_err("missing doc load rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "missing_document");
    let word_id = &built.document.clips[0].sentences[0].words[0].word_id;
    let error = submit_remove(
        &fx,
        "idx-sidecar",
        &rev_id.to_string(),
        "req-missing-doc",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect_err("missing doc blocks submit");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "missing_document");
    assert_eq!(fx.version_count().await, 1);
    assert_eq!(fx.project_bytes().await, baseline_bytes);
    let repaired = register_built_speech_index(&fx.workspace, built.clone())
        .expect("re-register repairs missing document");
    assert!(repaired.replayed);
    assert_eq!(fs::read(&doc_path).unwrap(), valid_doc_bytes);
    let committed = submit_remove(
        &fx,
        "idx-sidecar",
        &rev_id.to_string(),
        "req-after-repair",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect("submit after document repaired");
    assert_eq!(committed.version_count, 2);
}

#[tokio::test]
async fn restore_candidates_aggregate_verified_ancestor_seams_after_unrelated_edit() {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open("C02 ancestor seams", rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, 300);
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let rev = revision(
        rate,
        vec![
            clip(c1, asset_id, 0, 0, 120, 1.0),
            clip(c2, asset_id, 120, 120, 180, 1.0),
        ],
        180,
    );
    let rev_id = rev.id;
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-ancestor-seams")],
    )
    .await;
    let transcript = transcript(
        rate,
        300,
        "zh",
        vec![
            segment_spec(
                rate,
                300,
                1,
                12,
                60,
                "四个词",
                &[(12, 24, "一"), (24, 36, "二"), (36, 48, "三"), (48, 60, "四")],
            ),
            segment_spec(
                rate,
                300,
                2,
                132,
                168,
                "后段",
                &[(132, 144, "后"), (144, 156, "段"), (156, 168, "尾")],
            ),
        ],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &transcript).await;
    let built_v1 = fx
        .build("idx-anc-v1", "v1", Some("zh"), &config)
        .await
        .expect("build v1");
    register_built_speech_index(&fx.workspace, built_v1.clone()).expect("register v1");
    let word1 = &built_v1.document.clips[0].sentences[0].words[1].word_id;
    let word2 = &built_v1.document.clips[0].sentences[0].words[2].word_id;
    let v2 = submit_remove(
        &fx,
        "idx-anc-v1",
        &rev_id.to_string(),
        "req-anc-cut1",
        "c1",
        word1,
        word2,
    )
    .await
    .expect("commit seam1");
    assert_eq!(v2.version_count, 2);
    let v2_id = v2.revision_id;

    let built_v2 = fx
        .build("idx-anc-v2", &v2_id.to_string(), Some("zh"), &config)
        .await
        .expect("build v2");
    register_built_speech_index(&fx.workspace, built_v2.clone()).expect("register v2");
    // Find the intact c2 sentence after c1 split: clip source [120,180).
    let (target_clip, target_word) = built_v2
        .document
        .clips
        .iter()
        .find(|clip| clip.source_in_frame == 120 && clip.source_out_frame == 180)
        .and_then(|clip| {
            clip.sentences
                .iter()
                .flat_map(|sentence| {
                    sentence
                        .words
                        .iter()
                        .map(move |word| (clip.clip_id.clone(), word.word_id.clone()))
                })
                .next()
        })
        .expect("c2 safe word in v2");
    let v3 = submit_remove(
        &fx,
        "idx-anc-v2",
        &v2_id.to_string(),
        "req-anc-cut2",
        &target_clip,
        &target_word,
        &target_word,
    )
    .await
    .expect("commit unrelated seam2 on v3");
    assert_eq!(v3.version_count, 3);
    let v3_id = v3.revision_id;
    let project_v3 = fx.workspace.snapshot().await;
    let candidates = collect_restore_candidates(&fx.workspace, &project_v3, v3_id)
        .expect("collect aggregated candidates");
    assert!(candidates.committed_record_verified);
    assert_eq!(candidates.candidates.len(), 2);
    let old = candidates
        .candidates
        .iter()
        .find(|candidate| candidate.committed_request_id == "req-anc-cut1")
        .expect("ancestor seam candidate survives unrelated edit");
    assert_eq!(old.committed_revision_id, v2_id);
    assert_eq!(old.gap_source_range, SpeechFrameRange::new(24, 48));
    assert_eq!(old.left_source_frame, 24);
    assert_eq!(old.right_source_frame, 48);
    assert!(!old.breath_available);
    assert!(old
        .degraded_reasons
        .contains(&SpeechIndexDegradationReason::GapContainsRemovedWords));
    assert!(old.safe_range.is_none());
    let new = candidates
        .candidates
        .iter()
        .find(|candidate| candidate.committed_request_id == "req-anc-cut2")
        .expect("current seam candidate");
    assert_eq!(new.committed_revision_id, v3_id);
    assert_eq!(new.gap_source_range, SpeechFrameRange::new(132, 144));
    // Both candidate clip UUIDs exist in current v3 revision.
    for candidate in &candidates.candidates {
        assert!(project_v3
            .revisions
            .iter()
            .find(|revision| revision.id == v3_id)
            .unwrap()
            .clips
            .iter()
            .any(|clip| clip.id == candidate.left_clip_uuid));
        assert!(project_v3
            .revisions
            .iter()
            .find(|revision| revision.id == v3_id)
            .unwrap()
            .clips
            .iter()
            .any(|clip| clip.id == candidate.right_clip_uuid));
    }
    let built_v3 = fx
        .build("idx-anc-v3", &v3_id.to_string(), Some("zh"), &config)
        .await
        .expect("build v3 with joins");
    assert_eq!(built_v3.snapshot.joins.len(), 2);
    assert_eq!(built_v3.timing.joins.len(), 2);
    assert!(built_v3.snapshot.joins.iter().all(|join| !join.breath_available));
    register_built_speech_index(&fx.workspace, built_v3).expect("register v3 joins");
}


fn legacy_binding_fingerprint_v1(binding: &SpeechIndexBinding) -> String {
    #[derive(Serialize)]
    struct View<'a> {
        schema_version: u32,
        project_id: Uuid,
        resolved_revision_id: Uuid,
        revision_frames: i64,
        rate: Rate,
        asset_map_digest: &'a str,
        transcripts: &'a [SpeechTranscriptBinding],
    }
    let view = View {
        schema_version: 1,
        project_id: binding.project_id,
        resolved_revision_id: binding.resolved_revision_id,
        revision_frames: binding.revision_frames,
        rate: binding.rate,
        asset_map_digest: &binding.asset_map_digest,
        transcripts: &binding.transcripts,
    };
    sha256_hex(&serde_json::to_vec(&view).expect("legacy fingerprint view"))
}

async fn language_fixture(
    name: &str,
    requested_language: Option<&str>,
    reported_language: Option<&str>,
) -> (Fx, SpeechIndexBuildRequest) {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open(name, rate).await;
    let asset_id = Uuid::new_v4();
    let asset = asset(asset_id, 100);
    let rev = revision(
        rate,
        vec![clip(Uuid::new_v4(), asset_id, 0, 0, 40, 1.0)],
        40,
    );
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-language-compat")],
    )
    .await;
    let mut tr = transcript(
        rate,
        100,
        "zh",
        vec![segment_spec(
            rate,
            100,
            1,
            10,
            20,
            "语言兼容",
            &[(10, 15, "语言"), (15, 20, "兼容")],
        )],
    );
    tr.language = reported_language.map(str::to_owned);
    let config = fx.config("fake-model-v1");
    write_cache(
        &fx,
        rate,
        &asset,
        requested_language,
        &config,
        &tr,
    )
    .await;
    let request = SpeechIndexBuildRequest {
        snapshot_id: "idx-language".into(),
        project_id: fx.project_id,
        revision: "v1".into(),
        language: requested_language.map(str::to_owned),
        policy: TranscribePolicy::local_only(),
        backend: config,
    };
    (fx, request)
}

#[tokio::test]
async fn language_compatibility_matches_c01_and_rejects_incompatible_document() {
    let cases: [(&str, Option<&str>, Option<&str>, Option<&str>); 4] = [
        ("zh-zh-CN", Some("zh"), Some("zh-CN"), Some("zh-cn")),
        ("auto-zh", None, Some("zh"), Some("zh")),
        ("zh-none", Some("zh"), None, None),
        ("zh-normalized", Some("zh"), Some(" ZH-CN "), Some("zh-cn")),
    ];
    for (name, requested, reported, expected_doc_language) in cases {
        let (fx, request) = language_fixture(name, requested, reported).await;
        let built = build_speech_index_from_revision(
            &fx.workspace,
            &request,
            None,
            &CancellationToken::new(),
        )
        .await
        .unwrap_or_else(|error| panic!("case {name} build failed: {error}"));
        assert_eq!(built.binding.schema_version, 2);
        assert_eq!(
            built.binding.transcripts[0].language.as_deref(),
            requested.map(str::trim).map(str::to_ascii_lowercase).as_deref()
        );
        assert_eq!(
            built.document.clips[0].language.as_deref(),
            expected_doc_language,
            "case {name} document language normalization"
        );
        register_built_speech_index(&fx.workspace, built.clone())
            .unwrap_or_else(|error| panic!("case {name} register failed: {error}"));
        let doc = load_speech_index_document(&fx.workspace, "idx-language")
            .unwrap_or_else(|error| panic!("case {name} doc load failed: {error}"));
        assert_eq!(doc.clips[0].language.as_deref(), expected_doc_language);
        let page = read_speech_index_page(
            &fx.workspace,
            "idx-language",
            &SpeechIndexPageRequest::default(),
        )
        .unwrap_or_else(|error| panic!("case {name} page failed: {error}"));
        assert_eq!(page.total_sentences, 1);
        let rev_id = built.snapshot.revision_id.clone();
        let word_id = &built.document.clips[0].sentences[0].words[0].word_id;
        let committed = submit_remove(
            &fx,
            "idx-language",
            &rev_id,
            "req-language",
            "c1",
            word_id,
            word_id,
        )
        .await
        .unwrap_or_else(|error| panic!("case {name} submit failed: {error}"));
        assert_eq!(committed.version_count, 2);
        assert_eq!(committed.parent_revision_id.to_string(), rev_id);
    }

    // Truly incompatible reported language (requested zh, document en) is
    // rejected at registration/load/submit with an explicit reason.
    let (fx, request) = language_fixture("zh-en-negative", Some("zh"), Some("zh")).await;
    let built = build_speech_index_from_revision(
        &fx.workspace,
        &request,
        None,
        &CancellationToken::new(),
    )
    .await
    .expect("zh build");
    let mut bad_doc = built.document.clone();
    bad_doc.clips[0].language = Some("en".into());
    recompute_document_checksum(&mut bad_doc);
    let mut bad_built = built.clone();
    bad_built.document = bad_doc.clone();
    let error = register_built_speech_index(&fx.workspace, bad_built)
        .expect_err("zh requested vs en reported must be rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "document_clip_language_mismatch");
    assert!(!speech_index_path(&fx.workspace, "idx-language").exists());
    assert!(!fx.document_path("idx-language").exists());

    register_built_speech_index(&fx.workspace, built.clone()).expect("register valid zh");
    let doc_path = fx.document_path("idx-language");
    let valid_doc_bytes = fs::read(&doc_path).expect("doc bytes");
    fs::write(
        &doc_path,
        serde_json::to_vec_pretty(&bad_doc).expect("bad doc json"),
    )
    .expect("write incompatible doc");
    let error = load_speech_index_document(&fx.workspace, "idx-language")
        .expect_err("load zh/en mismatch doc rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "document_clip_language_mismatch");
    let bytes_before = fx.project_bytes().await;
    let rev_id = built.snapshot.revision_id.clone();
    let word_id = &built.document.clips[0].sentences[0].words[0].word_id;
    let error = submit_remove(
        &fx,
        "idx-language",
        &rev_id,
        "req-zh-en",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect_err("submit with incompatible doc rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(fx.version_count().await, 1);
    assert_eq!(fx.project_bytes().await, bytes_before);
    fs::write(&doc_path, valid_doc_bytes).expect("restore doc");
    let _ = built.binding.timeline_digest.len();
}

#[tokio::test]
async fn gap_set_is_derived_from_degradation_flags_and_checksum_tampering_is_rejected() {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open("C02 gap integrity", rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, 100);
    let rev = revision(
        rate,
        vec![clip(Uuid::new_v4(), asset_id, 0, 0, 60, 1.0)],
        60,
    );
    let rev_id = rev.id;
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-gap-integrity")],
    )
    .await;
    let tr = transcript(
        rate,
        100,
        "zh",
        vec![
            segment_spec(
                rate,
                100,
                1,
                0,
                10,
                "边缘词",
                &[(0, 5, "边"), (5, 10, "缘")],
            ),
            segment_spec(rate, 100, 2, 20, 30, "缺词句", &[]),
        ],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &tr).await;
    let built = fx
        .build("idx-gaps", "v1", Some("zh"), &config)
        .await
        .expect("build gap fixture");
    assert_eq!(built.document.gaps.len(), 2);
    assert_eq!(built.document.gaps[0].reason, SpeechIndexDegradationReason::NoSourceMargin);
    assert_eq!(built.document.gaps[0].gap_id, "g1");
    assert_eq!(built.document.gaps[1].reason, SpeechIndexDegradationReason::MissingWordTiming);
    assert_eq!(built.document.gaps[1].gap_id, "g2");
    register_built_speech_index(&fx.workspace, built.clone()).expect("register valid gaps");
    let doc_path = fx.document_path("idx-gaps");
    let valid_doc_bytes = fs::read(&doc_path).expect("valid doc bytes");
    let word_id = &built.document.clips[0].sentences[0].words[1].word_id;

    let mut all_cases: Vec<(&str, SpeechIndexDocument)> = Vec::new();
    {
        let mut cleared = built.document.clone();
        cleared.gaps.clear();
        all_cases.push(("cleared", cleared));
        let mut missing_one = built.document.clone();
        missing_one.gaps.pop();
        all_cases.push(("missing_one", missing_one));
        let mut changed_reason = built.document.clone();
        changed_reason.gaps[0].reason = SpeechIndexDegradationReason::InvalidWordTiming;
        all_cases.push(("changed_reason", changed_reason));
        let mut duplicate_id = built.document.clone();
        duplicate_id.gaps[1].gap_id = "g1".into();
        all_cases.push(("duplicate_id", duplicate_id));
        let mut extra_gap = built.document.clone();
        let mut extra = extra_gap.gaps[0].clone();
        extra.gap_id = "g3".into();
        extra_gap.gaps.push(extra);
        all_cases.push(("extra_gap", extra_gap));
        let mut reordered = built.document.clone();
        reordered.gaps.reverse();
        all_cases.push(("reordered", reordered));
    }
    for (name, mut tampered) in all_cases {
        recompute_document_checksum(&mut tampered);
        fs::write(
            &doc_path,
            serde_json::to_vec_pretty(&tampered).expect("tampered doc json"),
        )
        .unwrap_or_else(|error| panic!("write tampered {name}: {error}"));
        let error = load_speech_index_document(&fx.workspace, "idx-gaps")
            .expect_err("tampered gap set must be rejected");
        assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
        assert_eq!(
            context_reason(&error),
            "document_gap_set_mismatch",
            "case {name}: {error:?}"
        );
    }
    // Missing gaps also blocks bound submission with zero writes.
    let bytes_before = fx.project_bytes().await;
    let error = submit_remove(
        &fx,
        "idx-gaps",
        &rev_id.to_string(),
        "req-gap-tampered",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect_err("tampered gaps blocks submit");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "document_gap_set_mismatch");
    assert_eq!(fx.version_count().await, 1);
    assert_eq!(fx.project_bytes().await, bytes_before);
    fs::write(&doc_path, &valid_doc_bytes).expect("restore final doc");
    let committed = submit_remove(
        &fx,
        "idx-gaps",
        &rev_id.to_string(),
        "req-gap-valid",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect("valid submit after restoring gaps");
    assert_eq!(committed.version_count, 2);
}

#[tokio::test]
async fn legacy_schema1_binding_without_timeline_digest_is_readable_fresh_and_replayable() {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open("C02 legacy binding", rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, 100);
    let rev = revision(
        rate,
        vec![clip(Uuid::new_v4(), asset_id, 0, 0, 40, 1.0)],
        40,
    );
    let rev_id = rev.id;
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-legacy-binding")],
    )
    .await;
    let tr = transcript(
        rate,
        100,
        "zh",
        vec![segment_spec(
            rate,
            100,
            1,
            10,
            20,
            "旧绑定",
            &[(10, 15, "旧"), (15, 20, "绑定")],
        )],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &tr).await;
    let built = fx
        .build("idx-legacy-binding", "v1", Some("zh"), &config)
        .await
        .expect("build legacy fixture");
    assert_eq!(built.binding.schema_version, 2);
    assert!(!built.binding.timeline_digest.is_empty());
    register_built_speech_index(&fx.workspace, built.clone()).expect("register schema2 baseline");
    let index_path = speech_index_path(&fx.workspace, "idx-legacy-binding");
    let doc_path = fx.document_path("idx-legacy-binding");
    let record: SpeechIndexRecord = load_speech_index(&fx.workspace, "idx-legacy-binding")
        .expect("load schema2")
        .expect("record");

    // Convert the persisted pair to round-1 schema 1 shape: no timeline_digest
    // field, legacy fingerprint view, document carries legacy fingerprint.
    let mut legacy_record = record.clone();
    let mut legacy_binding = record.binding.clone().expect("bound record");
    legacy_binding.schema_version = 1;
    legacy_binding.timeline_digest = String::new();
    legacy_binding.fingerprint = legacy_binding_fingerprint_v1(&legacy_binding);
    let legacy_fp = legacy_binding.fingerprint.clone();
    legacy_record.binding = Some(legacy_binding);
    recompute_index_checksum(&mut legacy_record);
    let mut legacy_doc = built.document.clone();
    legacy_doc.binding_fingerprint = legacy_fp.clone();
    recompute_document_checksum(&mut legacy_doc);
    let legacy_index_bytes = serde_json::to_vec_pretty(&legacy_record).expect("legacy index json");
    let legacy_doc_bytes = serde_json::to_vec_pretty(&legacy_doc).expect("legacy doc json");
    let legacy_index_text = String::from_utf8(legacy_index_bytes.clone()).unwrap();
    assert!(!legacy_index_text.contains("timeline_digest"));
    fs::write(&index_path, &legacy_index_bytes).expect("write legacy index");
    fs::write(&doc_path, &legacy_doc_bytes).expect("write legacy doc");

    let loaded = load_speech_index(&fx.workspace, "idx-legacy-binding")
        .expect("load legacy schema1")
        .expect("legacy record");
    assert_eq!(loaded.binding.as_ref().unwrap().schema_version, 1);
    assert!(loaded.binding.as_ref().unwrap().timeline_digest.is_empty());
    let loaded_doc = load_speech_index_document(&fx.workspace, "idx-legacy-binding")
        .expect("load legacy doc");
    assert_eq!(loaded_doc.binding_fingerprint, legacy_fp);
    let page = read_speech_index_page(
        &fx.workspace,
        "idx-legacy-binding",
        &SpeechIndexPageRequest::default(),
    )
    .expect("page legacy");
    assert_eq!(page.binding_fingerprint, legacy_fp);
    let project = fx.workspace.snapshot().await;
    let fresh = validate_speech_index_freshness(&fx.workspace, &project, &loaded)
        .expect("legacy freshness");
    assert!(fresh.fresh);
    assert_eq!(fresh.checked_transcripts, 1);

    // Tampered legacy fingerprint is still rejected (not a silent bypass).
    let mut wrong = legacy_record.clone();
    wrong.binding.as_mut().unwrap().fingerprint = "0".repeat(64);
    recompute_index_checksum(&mut wrong);
    fs::write(
        &index_path,
        serde_json::to_vec_pretty(&wrong).expect("wrong legacy json"),
    )
    .expect("write wrong legacy");
    let error = load_speech_index(&fx.workspace, "idx-legacy-binding")
        .expect_err("legacy wrong fingerprint rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "binding_fingerprint_mismatch");
    fs::write(&index_path, &legacy_index_bytes).expect("restore legacy index");

    let cache_path = fx.workspace.asset_transcript_path(asset_id);
    let cache_bytes = fs::read(&cache_path).expect("cache bytes");
    let word_id = &built.document.clips[0].sentences[0].words[0].word_id;

    // Freshness catches changed cache on legacy binding; new submit is zero-write.
    fs::write(&cache_path, b"{corrupt").expect("corrupt cache");
    let error = validate_speech_index_freshness(&fx.workspace, &project, &loaded)
        .expect_err("legacy freshness cache corrupt");
    assert_eq!(error.code, SpeechApplicationErrorCode::StaleSnapshot);
    assert_eq!(context_reason(&error), "cache_corrupt");
    let bytes_before = fx.project_bytes().await;
    let error = submit_remove(
        &fx,
        "idx-legacy-binding",
        &rev_id.to_string(),
        "req-legacy",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect_err("legacy stale submit rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::StaleSnapshot);
    assert_eq!(fx.version_count().await, 1);
    assert_eq!(fx.project_bytes().await, bytes_before);
    fs::write(&cache_path, &cache_bytes).expect("restore cache");
    assert!(validate_speech_index_freshness(&fx.workspace, &project, &loaded)
        .expect("legacy fresh restored")
        .fresh);

    // Fresh legacy submit succeeds, then corrupt cache + replay still returns v2.
    let committed = submit_remove(
        &fx,
        "idx-legacy-binding",
        &rev_id.to_string(),
        "req-legacy",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect("legacy submit succeeds");
    assert_eq!(committed.version_count, 2);
    assert_eq!(committed.parent_revision_id, rev_id);
    fs::write(&cache_path, b"{corrupt").expect("corrupt cache for replay");
    let replay = submit_remove(
        &fx,
        "idx-legacy-binding",
        &rev_id.to_string(),
        "req-legacy",
        "c1",
        word_id,
        word_id,
    )
    .await
    .expect("legacy replay succeeds even with corrupt cache");
    assert!(replay.replayed);
    assert_eq!(replay.revision_id, committed.revision_id);
    assert_eq!(replay.version_count, 2);
    assert_eq!(fx.version_count().await, 2);
}


#[tokio::test]
async fn new_registration_rejects_schema1_and_missing_timeline_digest_with_zero_writes() {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open("C02 new schema1 rejection", rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, 100);
    let rev = revision(
        rate,
        vec![clip(Uuid::new_v4(), asset_id, 0, 0, 40, 1.0)],
        40,
    );
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-new-schema-reject")],
    )
    .await;
    let tr = transcript(
        rate,
        100,
        "zh",
        vec![segment_spec(
            rate,
            100,
            1,
            10,
            20,
            "新写校验",
            &[(10, 15, "新"), (15, 20, "写")],
        )],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &tr).await;
    let built = fx
        .build("idx-new-schema", "v1", Some("zh"), &config)
        .await
        .expect("build schema2");
    assert_eq!(built.binding.schema_version, 2);
    let index_path = speech_index_path(&fx.workspace, "idx-new-schema");
    let doc_path = fx.document_path("idx-new-schema");
    let baseline_bytes = fx.project_bytes().await;

    // Downgrade a freshly built public index to schema 1/no digest/V1
    // fingerprint and update the document accordingly: new writes must reject.
    let mut legacy = built.clone();
    legacy.binding.schema_version = 1;
    legacy.binding.timeline_digest.clear();
    legacy.binding.fingerprint = legacy_binding_fingerprint_v1(&legacy.binding);
    legacy.document.binding_fingerprint = legacy.binding.fingerprint.clone();
    recompute_document_checksum(&mut legacy.document);
    let error = register_built_speech_index(&fx.workspace, legacy.clone())
        .expect_err("new schema1 built registration rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "new_registration_requires_schema2");
    assert!(!index_path.exists());
    assert!(!doc_path.exists());
    assert_eq!(fx.project_bytes().await, baseline_bytes);

    let project = fx.workspace.snapshot().await;
    let error = cutline::application::speech::register_speech_index(
        &fx.workspace,
        &project,
        legacy.registration(),
    )
    .expect_err("direct new schema1 registration rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "new_registration_requires_schema2");
    assert!(!index_path.exists());
    assert!(!doc_path.exists());
    assert_eq!(fx.project_bytes().await, baseline_bytes);

    // Schema 2 with invalid timeline_digest format variants is rejected without writes.
    let original_digest = built.binding.timeline_digest.clone();
    let digest_variants = vec![
        original_digest.to_ascii_uppercase(),
        original_digest[..63].to_owned(),
        format!("{original_digest}0"),
        format!("{}g", &original_digest[..63]),
        String::new(),
    ];
    for bad_digest in digest_variants {
        let mut missing_digest = built.clone();
        missing_digest.binding.timeline_digest = bad_digest;
        let error = register_built_speech_index(&fx.workspace, missing_digest)
            .expect_err("schema2 invalid timeline digest rejected");
        assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
        assert_eq!(
            context_reason(&error),
            "new_registration_missing_timeline_digest"
        );
        assert!(!index_path.exists());
        assert!(!doc_path.exists());
    }

    // Unknown future binding schema is rejected on new write too.
    let mut future_schema = built.clone();
    future_schema.binding.schema_version = 3;
    let error = register_built_speech_index(&fx.workspace, future_schema)
        .expect_err("unknown new binding schema rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "new_registration_requires_schema2");
    assert!(!index_path.exists());
    assert!(!doc_path.exists());

    // Original schema 2 input still registers normally.
    let outcome = register_built_speech_index(&fx.workspace, built.clone())
        .expect("valid schema2 new registration");
    assert!(!outcome.replayed);
    assert!(index_path.exists());
    assert!(doc_path.exists());
}

#[tokio::test]
async fn sentence_degradation_reasons_are_canonical_and_multi_reason_gaps_match() {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open("C02 sentence reason canonical", rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, 100);
    let mut rev = revision(
        rate,
        vec![{
            let mut clip = clip(Uuid::new_v4(), asset_id, 0, 0, 40, 1.0);
            clip.transition_in = Some(Transition {
                kind: TransitionKind::Fade,
                duration_frames: 10,
            });
            clip
        }],
        40,
    );
    rev.captions.clear();
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-reason-canonical")],
    )
    .await;
    // Missing word timing + transition overlap -> canonical sorted reasons
    // [MissingWordTiming, TransitionOverlap], with two matching gaps.
    let tr = transcript(
        rate,
        100,
        "zh",
        vec![segment_spec(rate, 100, 1, 0, 16, "多原因降级", &[])],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &tr).await;
    let built = fx
        .build("idx-reasons", "v1", Some("zh"), &config)
        .await
        .expect("build multi-reason sentence");
    let sentence = &built.document.clips[0].sentences[0];
    assert!(sentence.degraded);
    assert_eq!(
        sentence.degradation_reasons,
        vec![
            SpeechIndexDegradationReason::MissingWordTiming,
            SpeechIndexDegradationReason::TransitionOverlap,
        ]
    );
    assert_eq!(built.document.gaps.len(), 2);
    assert_eq!(built.document.gaps[0].gap_id, "g1");
    assert_eq!(
        built.document.gaps[0].reason,
        SpeechIndexDegradationReason::MissingWordTiming
    );
    assert_eq!(built.document.gaps[1].gap_id, "g2");
    assert_eq!(
        built.document.gaps[1].reason,
        SpeechIndexDegradationReason::TransitionOverlap
    );
    register_built_speech_index(&fx.workspace, built.clone()).expect("register valid multi-gap");
    let doc_path = fx.document_path("idx-reasons");
    let valid_doc_bytes = fs::read(&doc_path).expect("valid doc bytes");
    assert!(load_speech_index_document(&fx.workspace, "idx-reasons").is_ok());

    // Tamper matrix: duplicate reason + extra gap, duplicate-only single reason
    // + extra gap, unsorted reasons, illegal sentence-level reason.
    let mut duplicated_and_extra = built.document.clone();
    let mut duplicate_gap = duplicated_and_extra.gaps[0].clone();
    duplicate_gap.gap_id = "g3".into();
    duplicated_and_extra.clips[0].sentences[0]
        .degradation_reasons
        .push(SpeechIndexDegradationReason::MissingWordTiming);
    duplicated_and_extra.gaps.push(duplicate_gap);
    recompute_document_checksum(&mut duplicated_and_extra);
    fs::write(
        &doc_path,
        serde_json::to_vec_pretty(&duplicated_and_extra).expect("dup doc"),
    )
    .expect("write duplicated reason doc");
    let error = load_speech_index_document(&fx.workspace, "idx-reasons")
        .expect_err("duplicate sentence reason + extra gap rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "document_sentence_reason_set_invalid");

    let mut single_duplicate = built.document.clone();
    single_duplicate.clips[0].sentences[0].degradation_reasons = vec![
        SpeechIndexDegradationReason::MissingWordTiming,
        SpeechIndexDegradationReason::MissingWordTiming,
    ];
    let mut g1 = single_duplicate.gaps[0].clone();
    let mut g2 = single_duplicate.gaps[0].clone();
    g1.gap_id = "g1".into();
    g1.reason = SpeechIndexDegradationReason::MissingWordTiming;
    g2.gap_id = "g2".into();
    g2.reason = SpeechIndexDegradationReason::MissingWordTiming;
    single_duplicate.gaps = vec![g1, g2];
    recompute_document_checksum(&mut single_duplicate);
    fs::write(
        &doc_path,
        serde_json::to_vec_pretty(&single_duplicate).expect("single dup doc"),
    )
    .expect("write single duplicate reason doc");
    let error = load_speech_index_document(&fx.workspace, "idx-reasons")
        .expect_err("duplicate single reason rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "document_sentence_reason_set_invalid");

    let mut unsorted = built.document.clone();
    unsorted.clips[0].sentences[0].degradation_reasons.reverse();
    unsorted.gaps.reverse();
    recompute_document_checksum(&mut unsorted);
    fs::write(
        &doc_path,
        serde_json::to_vec_pretty(&unsorted).expect("unsorted doc"),
    )
    .expect("write unsorted reasons doc");
    let error = load_speech_index_document(&fx.workspace, "idx-reasons")
        .expect_err("unsorted sentence reasons rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "document_sentence_reason_set_invalid");

    let mut illegal_reason = built.document.clone();
    illegal_reason.clips[0].sentences[0].degradation_reasons[1] =
        SpeechIndexDegradationReason::NoSourceMargin;
    illegal_reason.gaps[1].reason = SpeechIndexDegradationReason::NoSourceMargin;
    recompute_document_checksum(&mut illegal_reason);
    fs::write(
        &doc_path,
        serde_json::to_vec_pretty(&illegal_reason).expect("illegal reason doc"),
    )
    .expect("write illegal sentence reason doc");
    let error = load_speech_index_document(&fx.workspace, "idx-reasons")
        .expect_err("illegal sentence-level reason rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "document_sentence_reason_set_invalid");

    // Restored canonical multi-reason document loads again.
    fs::write(&doc_path, valid_doc_bytes).expect("restore canonical doc");
    let loaded = load_speech_index_document(&fx.workspace, "idx-reasons")
        .expect("canonical multi-reason doc still valid");
    assert_eq!(loaded.gaps.len(), 2);
    let _ = built.binding.fingerprint;
}


#[tokio::test]
async fn semantically_impossible_sentence_reasons_and_gap_messages_are_rejected() {
    let rate = Rate { num: 25, den: 1 };
    let fx = Fx::open("C02 semantic reason facts", rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, 100);
    // Interior sentence [10,20) in clip c1 [0,40), no transition: only
    // MissingWordTiming is possible; TransitionOverlap/CrossCutWord/
    // SentenceCrossesCut are semantically impossible. c2 carries a safe word
    // so a bound submit request compiles and reaches document validation.
    let rev = revision(
        rate,
        vec![
            clip(Uuid::new_v4(), asset_id, 0, 0, 40, 1.0),
            clip(Uuid::new_v4(), asset_id, 40, 40, 100, 1.0),
        ],
        100,
    );
    let rev_id = rev.id;
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-semantic-reason")],
    )
    .await;
    let tr = transcript(
        rate,
        100,
        "zh",
        vec![
            segment_spec(rate, 100, 1, 10, 20, "内部缺词句", &[]),
            segment_spec(
                rate,
                100,
                2,
                60,
                80,
                "安全词句",
                &[(60, 70, "安全"), (70, 80, "词句")],
            ),
        ],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &tr).await;
    let built = fx
        .build("idx-semantic", "v1", Some("zh"), &config)
        .await
        .expect("build semantic fixture");
    let sentence = &built.document.clips[0].sentences[0];
    assert_eq!(
        sentence.degradation_reasons,
        vec![SpeechIndexDegradationReason::MissingWordTiming]
    );
    assert_eq!(sentence.source_range, SpeechFrameRange::new(10, 20));
    assert_eq!(built.document.gaps.len(), 1);
    register_built_speech_index(&fx.workspace, built.clone()).expect("register semantic baseline");
    let doc_path = fx.document_path("idx-semantic");
    let valid_doc_bytes = fs::read(&doc_path).expect("doc bytes");
    let valid_doc = load_speech_index_document(&fx.workspace, "idx-semantic")
        .expect("valid baseline doc");
    assert!(valid_doc.clips[0].sentences[0].words.is_empty());
    let safe_word_id = built.document.clips[1].sentences[0].words[0]
        .word_id
        .clone();

    for (name, forged_reason) in [
        (
            "transition-overlap-no-transition",
            SpeechIndexDegradationReason::TransitionOverlap,
        ),
        (
            "cross-cut-word-interior",
            SpeechIndexDegradationReason::CrossCutWord,
        ),
        (
            "sentence-crosses-cut-interior",
            SpeechIndexDegradationReason::SentenceCrossesCut,
        ),
    ] {
        let mut tampered = built.document.clone();
        tampered.clips[0].sentences[0].degradation_reasons = vec![forged_reason];
        tampered.gaps[0].reason = forged_reason;
        tampered.gaps[0].message = "伪造原因消息".into();
        recompute_document_checksum(&mut tampered);
        fs::write(
            &doc_path,
            serde_json::to_vec_pretty(&tampered).expect("tampered doc json"),
        )
        .expect("write forged reason doc");
        let error = load_speech_index_document(&fx.workspace, "idx-semantic")
            .expect_err("semantically impossible sentence reason must be rejected");
        assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
        assert_eq!(
            context_reason(&error),
            "document_sentence_reason_semantically_invalid",
            "case {name}: {error:?}"
        );
    }

    // Forged gap message alone (reason/range still consistent) is rejected by
    // the derived gap-set comparison.
    let mut forged_message = built.document.clone();
    forged_message.gaps[0].message = "篡改后的缺口消息".into();
    recompute_document_checksum(&mut forged_message);
    fs::write(
        &doc_path,
        serde_json::to_vec_pretty(&forged_message).expect("forged message doc"),
    )
    .expect("write forged message doc");
    let error = load_speech_index_document(&fx.workspace, "idx-semantic")
        .expect_err("forged gap message must be rejected");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "document_gap_set_mismatch");

    // A semantically forged document also blocks bound submission without writes.
    let mut forged_submit = built.document.clone();
    forged_submit.clips[0].sentences[0].degradation_reasons =
        vec![SpeechIndexDegradationReason::TransitionOverlap];
    forged_submit.gaps[0].reason = SpeechIndexDegradationReason::TransitionOverlap;
    forged_submit.gaps[0].message = "伪造转场".into();
    recompute_document_checksum(&mut forged_submit);
    fs::write(
        &doc_path,
        serde_json::to_vec_pretty(&forged_submit).expect("forged submit doc"),
    )
    .expect("write forged submit doc");
    let bytes_before = fx.project_bytes().await;
    let error = submit_remove(
        &fx,
        "idx-semantic",
        &rev_id.to_string(),
        "req-semantic-forged",
        "c2",
        &safe_word_id,
        &safe_word_id,
    )
    .await
    .expect_err("forged sentence reason blocks submit");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(context_reason(&error), "document_sentence_reason_semantically_invalid");
    assert_eq!(fx.version_count().await, 1);
    assert_eq!(fx.project_bytes().await, bytes_before);

    // Restore canonical document; legitimate explicit missing-word reason loads.
    fs::write(&doc_path, valid_doc_bytes).expect("restore semantic doc");
    let restored = load_speech_index_document(&fx.workspace, "idx-semantic")
        .expect("canonical explicit missing-word reason remains valid");
    assert_eq!(restored.gaps.len(), 1);
}


fn test_sentence_gap_message(reason: SpeechIndexDegradationReason) -> String {
    match reason {
        SpeechIndexDegradationReason::MissingWordTiming => {
            "转写缺少词级时间，降级保留整句，不按字数均分造词".to_owned()
        }
        SpeechIndexDegradationReason::InvalidWordTiming => {
            "词级时间结构不可靠，降级保留整句".to_owned()
        }
        SpeechIndexDegradationReason::CrossCutWord => {
            "词跨越裁切边界，降级保留整句".to_owned()
        }
        SpeechIndexDegradationReason::SentenceCrossesCut => {
            "句跨越裁切边界，降级保留整句".to_owned()
        }
        SpeechIndexDegradationReason::TransitionOverlap => {
            "句与转场区间重叠，降级保留整句".to_owned()
        }
        SpeechIndexDegradationReason::SpeedBoundaryDegenerate => {
            "变速取整导致词区间退化，降级保留整句".to_owned()
        }
        SpeechIndexDegradationReason::NoSourceMargin => {
            "词位于片段边缘，没有可保留源余量".to_owned()
        }
        SpeechIndexDegradationReason::NonIntegralBoundary => {
            "词边界在变速下不能精确往返".to_owned()
        }
        SpeechIndexDegradationReason::GapContainsRemovedWords => {
            "缺口包含已删除的词，不能当作纯停顿恢复".to_owned()
        }
    }
}

fn sentence_gaps_for_reasons(
    doc: &SpeechIndexDocument,
    reasons: &[SpeechIndexDegradationReason],
) -> Vec<SpeechIndexGap> {
    let clip = &doc.clips[0];
    let sentence = &clip.sentences[0];
    reasons
        .iter()
        .enumerate()
        .map(|(index, reason)| SpeechIndexGap {
            gap_id: format!("g{}", index + 1),
            clip_id: clip.clip_id.clone(),
            sentence_id: Some(sentence.sentence_id.clone()),
            word_id: None,
            reason: *reason,
            message: test_sentence_gap_message(*reason),
            source_range: Some(sentence.source_range),
            timeline_range: Some(sentence.timeline_range),
        })
        .collect()
}

async fn single_sentence_fixture(
    name: &str,
    rate: Rate,
    asset_frames: i64,
    clip_source: (i64, i64),
    speed: f32,
    transition_frames: Option<i64>,
    segment: (i64, i64),
    words: &[(i64, i64, &str)],
) -> (Fx, BuiltSpeechIndex, Uuid) {
    let fx = Fx::open(name, rate).await;
    let asset_id = Uuid::new_v4();
    let config = fx.config("fake-model-v1");
    let asset = asset(asset_id, asset_frames);
    let mut clip = clip(
        Uuid::new_v4(),
        asset_id,
        0,
        clip_source.0,
        clip_source.1,
        speed,
    );
    clip.transition_in = transition_frames.map(|duration_frames| Transition {
        kind: TransitionKind::Fade,
        duration_frames,
    });
    let timeline_end = clip.duration();
    let rev = revision(rate, vec![clip], timeline_end);
    let rev_id = rev.id;
    fx.seed_with_assets(
        rate,
        vec![asset.clone()],
        rev,
        vec![(asset_id, b"material-single-sentence")],
    )
    .await;
    let tr = transcript(
        rate,
        asset_frames,
        "zh",
        vec![segment_spec(
            rate,
            asset_frames,
            1,
            segment.0,
            segment.1,
            "单句",
            words,
        )],
    );
    write_cache(&fx, rate, &asset, Some("zh"), &config, &tr).await;
    let built = fx
        .build("idx-single", "v1", Some("zh"), &config)
        .await
        .expect("build single-sentence fixture");
    (fx, built, rev_id)
}

fn test_speed_is_treated_as_one(speed: f32) -> bool {
    (speed - 1.0).abs() < 1e-4
}

fn test_speed_can_generate_degenerate(speed: f32) -> bool {
    speed.is_finite()
        && (0.25..=4.0).contains(&speed)
        && speed > 1.0
        && !test_speed_is_treated_as_one(speed)
}

fn expected_sentence_reason_subset_allowed(
    reasons: &[SpeechIndexDegradationReason],
    speed: f32,
    raw_degenerate: bool,
    touches_boundary: bool,
    transition_overlap: bool,
    solo_speed_possible: bool,
) -> bool {
    if reasons.is_empty() {
        return false;
    }
    let has_missing = reasons.contains(&SpeechIndexDegradationReason::MissingWordTiming);
    let has_invalid = reasons.contains(&SpeechIndexDegradationReason::InvalidWordTiming);
    let has_cross_word = reasons.contains(&SpeechIndexDegradationReason::CrossCutWord);
    let has_cross_sentence = reasons.contains(&SpeechIndexDegradationReason::SentenceCrossesCut);
    let has_transition = reasons.contains(&SpeechIndexDegradationReason::TransitionOverlap);
    let has_speed = reasons.contains(&SpeechIndexDegradationReason::SpeedBoundaryDegenerate);
    if (has_cross_word || has_cross_sentence) && !touches_boundary {
        return false;
    }
    if has_cross_word && has_cross_sentence {
        return false;
    }
    if has_missing && has_invalid {
        return false;
    }
    if has_missing && has_cross_word {
        return false;
    }
    if has_invalid && (has_cross_word || has_cross_sentence) {
        return false;
    }
    if has_transition != transition_overlap {
        return false;
    }
    if raw_degenerate && !has_speed {
        return false;
    }
    if has_speed && !test_speed_can_generate_degenerate(speed) {
        return false;
    }
    if !raw_degenerate && has_speed {
        if reasons.len() != 1 {
            return false;
        }
        if !solo_speed_possible {
            return false;
        }
    }
    true
}

fn test_mapped_offset_clamped(offset: i64, speed: f32, timeline_len: i64) -> i64 {
    let raw = if test_speed_is_treated_as_one(speed) {
        offset
    } else {
        ((offset as f64 / f64::from(speed)).round()) as i64
    };
    raw.clamp(0, timeline_len)
}

fn test_nondegenerate_solo_speed_possible(built: &BuiltSpeechIndex) -> bool {
    let clip = &built.document.clips[0];
    let sentence = &clip.sentences[0];
    if !test_speed_can_generate_degenerate(clip.speed) {
        return false;
    }
    let timeline_len = clip.timeline_end_frame - clip.timeline_start_frame;
    let lo = sentence.source_range.start_frame - clip.source_in_frame;
    let hi = sentence.source_range.end_frame - clip.source_in_frame;
    if timeline_len <= 0 || lo < 0 || hi <= lo {
        return false;
    }
    (lo..hi).any(|offset| {
        let left = test_mapped_offset_clamped(offset, clip.speed, timeline_len);
        let right = test_mapped_offset_clamped(offset + 1, clip.speed, timeline_len);
        left >= right
    })
}

#[tokio::test]
async fn speed_degenerate_combinations_match_builder_invariants_and_legal_builders_survive() {
    let rate = Rate { num: 25, den: 1 };
    // Reviewer round-5 probe fixture: nondegenerate 1.5x missing-word sentence.
    let (fx, built, _) = single_sentence_fixture(
        "C02 speed combo probe",
        rate,
        100,
        (0, 30),
        1.5,
        None,
        (5, 25),
        &[],
    )
    .await;
    assert_eq!(
        built.document.clips[0].sentences[0].degradation_reasons,
        vec![SpeechIndexDegradationReason::MissingWordTiming]
    );
    assert_eq!(
        built.document.clips[0].sentences[0].source_range,
        SpeechFrameRange::new(5, 25)
    );
    assert_eq!(
        built.document.clips[0].sentences[0].timeline_range,
        SpeechFrameRange::new(3, 17)
    );
    register_built_speech_index(&fx.workspace, built.clone()).expect("register baseline");
    let doc_path = fx.document_path("idx-single");
    let baseline_bytes = fs::read(&doc_path).expect("doc bytes");
    let mut forged = built.document.clone();
    forged.clips[0].sentences[0].degradation_reasons = vec![
        SpeechIndexDegradationReason::MissingWordTiming,
        SpeechIndexDegradationReason::SpeedBoundaryDegenerate,
    ];
    forged.gaps = sentence_gaps_for_reasons(
        &forged,
        &forged.clips[0].sentences[0].degradation_reasons,
    );
    recompute_document_checksum(&mut forged);
    fs::write(
        &doc_path,
        serde_json::to_vec_pretty(&forged).expect("forged combo doc"),
    )
    .expect("write forged speed combo");
    let error = load_speech_index_document(&fx.workspace, "idx-single")
        .expect_err("nondegenerate speed reason combined with Missing must reject");
    assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
    assert_eq!(
        context_reason(&error),
        "document_sentence_reason_semantically_invalid"
    );
    fs::write(&doc_path, &baseline_bytes).expect("restore baseline");

    // Actual builder positive: nondegenerate source mapping + word-level
    // mapping collapse at 2x yields SpeedBoundaryDegenerate alone.
    let (fx_speed, built_speed, _) = single_sentence_fixture(
        "C02 nondegenerate speed alone",
        rate,
        100,
        (0, 20),
        2.0,
        None,
        (1, 3),
        &[(1, 2, "退")],
    )
    .await;
    let speed_sentence = &built_speed.document.clips[0].sentences[0];
    assert_eq!(
        speed_sentence.degradation_reasons,
        vec![SpeechIndexDegradationReason::SpeedBoundaryDegenerate]
    );
    assert_eq!(speed_sentence.source_range, SpeechFrameRange::new(1, 3));
    assert_eq!(speed_sentence.timeline_range, SpeechFrameRange::new(1, 2));
    assert_eq!(built_speed.document.gaps.len(), 1);
    register_built_speech_index(&fx_speed.workspace, built_speed.clone())
        .expect("register nondegenerate Speed alone");
    let loaded = load_speech_index_document(&fx_speed.workspace, "idx-single")
        .expect("load nondegenerate Speed alone");
    assert_eq!(
        loaded.clips[0].sentences[0].degradation_reasons,
        vec![SpeechIndexDegradationReason::SpeedBoundaryDegenerate]
    );
    // Adding another reason to that nondegenerate speed-only sentence rejects.
    let mut forged_speed = built_speed.document.clone();
    forged_speed.clips[0].sentences[0].degradation_reasons = vec![
        SpeechIndexDegradationReason::MissingWordTiming,
        SpeechIndexDegradationReason::SpeedBoundaryDegenerate,
    ];
    forged_speed.gaps = sentence_gaps_for_reasons(
        &forged_speed,
        &forged_speed.clips[0].sentences[0].degradation_reasons,
    );
    recompute_document_checksum(&mut forged_speed);
    let speed_doc_path = fx_speed.document_path("idx-single");
    let speed_doc_bytes = fs::read(&speed_doc_path).expect("speed doc bytes");
    fs::write(
        &speed_doc_path,
        serde_json::to_vec_pretty(&forged_speed).expect("forge speed doc"),
    )
    .expect("write forged speed doc");
    let error = load_speech_index_document(&fx_speed.workspace, "idx-single")
        .expect_err("Speed alone cannot gain accompanied reasons");
    assert_eq!(
        context_reason(&error),
        "document_sentence_reason_semantically_invalid"
    );
    fs::write(&speed_doc_path, speed_doc_bytes).expect("restore speed doc");

    // Actual builder positive: raw-degenerate mapping permits Missing + Speed.
    let (fx_deg, built_deg, _) = single_sentence_fixture(
        "C02 raw degenerate missing speed",
        rate,
        100,
        (0, 3),
        2.0,
        None,
        (1, 2),
        &[],
    )
    .await;
    let deg_sentence = &built_deg.document.clips[0].sentences[0];
    assert_eq!(deg_sentence.source_range, SpeechFrameRange::new(1, 2));
    assert_eq!(deg_sentence.timeline_range, SpeechFrameRange::new(1, 2));
    assert_eq!(
        deg_sentence.degradation_reasons,
        vec![
            SpeechIndexDegradationReason::MissingWordTiming,
            SpeechIndexDegradationReason::SpeedBoundaryDegenerate,
        ]
    );
    register_built_speech_index(&fx_deg.workspace, built_deg.clone())
        .expect("register raw-degenerate Missing+Speed");
    assert!(load_speech_index_document(&fx_deg.workspace, "idx-single").is_ok());
    // Removing mandatory Speed from a raw-degenerate mapping rejects.
    let mut missing_only = built_deg.document.clone();
    missing_only.clips[0].sentences[0].degradation_reasons =
        vec![SpeechIndexDegradationReason::MissingWordTiming];
    missing_only.gaps = sentence_gaps_for_reasons(
        &missing_only,
        &missing_only.clips[0].sentences[0].degradation_reasons,
    );
    recompute_document_checksum(&mut missing_only);
    let deg_doc_path = fx_deg.document_path("idx-single");
    let deg_doc_bytes = fs::read(&deg_doc_path).expect("deg doc bytes");
    fs::write(
        &deg_doc_path,
        serde_json::to_vec_pretty(&missing_only).expect("missing only doc"),
    )
    .expect("write missing-only doc");
    let error = load_speech_index_document(&fx_deg.workspace, "idx-single")
        .expect_err("raw-degenerate mapping requires Speed");
    assert_eq!(
        context_reason(&error),
        "document_sentence_reason_semantically_invalid"
    );
    fs::write(&deg_doc_path, deg_doc_bytes).expect("restore deg doc");

    // Actual builder positive: raw-degenerate + CrossCutWord + Speed is legal.
    let (fx_cross_deg, built_cross_deg, _) = single_sentence_fixture(
        "C02 raw degenerate cross speed",
        rate,
        100,
        (0, 4),
        2.0,
        None,
        (3, 5),
        &[(3, 4, "跨"), (4, 5, "越")],
    )
    .await;
    assert_eq!(
        built_cross_deg.document.clips[0].sentences[0].degradation_reasons,
        vec![
            SpeechIndexDegradationReason::CrossCutWord,
            SpeechIndexDegradationReason::SpeedBoundaryDegenerate,
        ]
    );
    register_built_speech_index(&fx_cross_deg.workspace, built_cross_deg.clone())
        .expect("register raw-degenerate CrossCut+Speed");
    assert!(load_speech_index_document(&fx_cross_deg.workspace, "idx-single").is_ok());
}

#[tokio::test]
async fn sentence_reason_subset_matrix_matches_builder_feasible_invariants() {
    let rate = Rate { num: 25, den: 1 };
    let reason_order = [
        SpeechIndexDegradationReason::MissingWordTiming,
        SpeechIndexDegradationReason::InvalidWordTiming,
        SpeechIndexDegradationReason::CrossCutWord,
        SpeechIndexDegradationReason::SentenceCrossesCut,
        SpeechIndexDegradationReason::TransitionOverlap,
        SpeechIndexDegradationReason::SpeedBoundaryDegenerate,
    ];
    // (name, asset frames, clip source, speed, transition, segment, words,
    //  raw_degenerate, touches_boundary, transition_overlap)
    let fixtures: Vec<(
        &str,
        i64,
        (i64, i64),
        f32,
        Option<i64>,
        (i64, i64),
        Vec<(i64, i64, &str)>,
        bool,
        bool,
        bool,
    )> = vec![
        (
            "interior missing 1x",
            100,
            (0, 40),
            1.0,
            None,
            (10, 20),
            vec![],
            false,
            false,
            false,
        ),
        (
            "interior missing 1.5x nondegenerate",
            100,
            (0, 30),
            1.5,
            None,
            (5, 25),
            vec![],
            false,
            false,
            false,
        ),
        (
            "interior missing + transition",
            100,
            (0, 40),
            1.0,
            Some(10),
            (2, 16),
            vec![],
            false,
            false,
            true,
        ),
        (
            "boundary cross at 1.5x nondegenerate",
            100,
            (0, 30),
            1.5,
            None,
            (25, 35),
            vec![(25, 27, "跨"), (27, 29, "切"), (29, 31, "出"), (31, 33, "点")],
            false,
            true,
            false,
        ),
        (
            "raw degenerate missing at 2x",
            100,
            (0, 3),
            2.0,
            None,
            (1, 2),
            vec![],
            true,
            false,
            false,
        ),
        (
            "raw degenerate boundary cross at 2x",
            100,
            (0, 4),
            2.0,
            None,
            (3, 5),
            vec![(3, 4, "跨"), (4, 5, "越")],
            true,
            true,
            false,
        ),
        (
            "interior missing 0.25x",
            100,
            (0, 30),
            0.25,
            None,
            (5, 25),
            vec![],
            false,
            false,
            false,
        ),
        (
            "interior missing 0.5x",
            100,
            (0, 30),
            0.5,
            None,
            (5, 25),
            vec![],
            false,
            false,
            false,
        ),
        (
            "interior missing 0.75x",
            100,
            (0, 30),
            0.75,
            None,
            (5, 25),
            vec![],
            false,
            false,
            false,
        ),
        (
            "interior missing near 1x below threshold",
            100,
            (0, 30),
            0.9999,
            None,
            (5, 25),
            vec![],
            false,
            false,
            false,
        ),
        (
            "interior missing 1.001x no collapse geometry",
            100,
            (0, 30),
            1.001,
            None,
            (5, 25),
            vec![],
            false,
            false,
            false,
        ),
        (
            "exact f32 threshold speed raw degenerate",
            5001,
            (0, 5000),
            1.0_f32 + 1e-4_f32,
            None,
            (4999, 5000),
            vec![],
            true,
            true,
            false,
        ),
    ];
    for (
        name,
        asset_frames,
        clip_source,
        speed,
        transition,
        segment,
        words,
        raw_degenerate,
        touches_boundary,
        transition_overlap,
    ) in fixtures
    {
        let (fx, built, _) = single_sentence_fixture(
            name,
            rate,
            asset_frames,
            clip_source,
            speed,
            transition,
            segment,
            &words,
        )
        .await;
        register_built_speech_index(&fx.workspace, built.clone())
            .unwrap_or_else(|error| panic!("{name}: baseline register failed: {error}"));
        let doc_path = fx.document_path("idx-single");
        let valid_doc_bytes = fs::read(&doc_path).expect("valid doc bytes");
        let loaded = load_speech_index_document(&fx.workspace, "idx-single")
            .unwrap_or_else(|error| panic!("{name}: baseline load failed: {error}"));
        let baseline_reasons = loaded.clips[0].sentences[0].degradation_reasons.clone();
        let solo_speed_possible = test_nondegenerate_solo_speed_possible(&built);
        assert!(
            expected_sentence_reason_subset_allowed(
                &baseline_reasons,
                speed,
                raw_degenerate,
                touches_boundary,
                transition_overlap,
                solo_speed_possible,
            ),
            "{name}: baseline reasons {baseline_reasons:?} not in feasible set"
        );
        let mut accepted = 0usize;
        let mut rejected = 0usize;
        for mask in 1u8..(1u8 << reason_order.len()) {
            let subset: Vec<SpeechIndexDegradationReason> = reason_order
                .iter()
                .enumerate()
                .filter(|(index, _)| mask & (1 << index) != 0)
                .map(|(_, reason)| *reason)
                .collect();
            let expected_allowed = expected_sentence_reason_subset_allowed(
                &subset,
                speed,
                raw_degenerate,
                touches_boundary,
                transition_overlap,
                solo_speed_possible,
            );
            let mut tampered = built.document.clone();
            tampered.clips[0].sentences[0].degradation_reasons = subset.clone();
            tampered.gaps = sentence_gaps_for_reasons(&tampered, &subset);
            recompute_document_checksum(&mut tampered);
            fs::write(
                &doc_path,
                serde_json::to_vec_pretty(&tampered).expect("matrix doc json"),
            )
            .expect("write matrix doc");
            let result = load_speech_index_document(&fx.workspace, "idx-single");
            if expected_allowed {
                accepted += 1;
                result.unwrap_or_else(|error| {
                    panic!("{name}: feasible subset {subset:?} rejected: {error:?}")
                });
            } else {
                rejected += 1;
                let error = result.expect_err(&format!(
                    "{name}: infeasible subset {subset:?} accepted"
                ));
                assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
                assert_eq!(
                    context_reason(&error),
                    "document_sentence_reason_semantically_invalid",
                    "{name}: subset {subset:?} wrong reason: {error:?}"
                );
            }
        }
        assert!(accepted > 0 && rejected > 0, "{name}: matrix must both accept and reject");
        fs::write(&doc_path, valid_doc_bytes).expect("restore matrix baseline");
    }
}


fn test_word_gap_message(reason: SpeechIndexDegradationReason) -> String {
    match reason {
        SpeechIndexDegradationReason::NoSourceMargin => "词贴片段源边界，无安全删除余量".to_owned(),
        SpeechIndexDegradationReason::NonIntegralBoundary => {
            "词边界在变速下不能精确往返，不提供安全区间".to_owned()
        }
        _ => "词区间降级".to_owned(),
    }
}

#[tokio::test]
async fn word_reason_subsets_and_gap_messages_match_derived_word_geometry() {
    let rate = Rate { num: 25, den: 1 };
    // (name, clip source, speed, word source, expected word reasons)
    let cases = [
        (
            "safe interior exact",
            (0, 10),
            1.0,
            (2, 5),
            Vec::<SpeechIndexDegradationReason>::new(),
        ),
        (
            "margin zero exact",
            (1, 10),
            2.0,
            (1, 3),
            vec![SpeechIndexDegradationReason::NoSourceMargin],
        ),
        (
            "nonintegral boundary",
            (0, 10),
            2.0,
            (1, 4),
            vec![SpeechIndexDegradationReason::NonIntegralBoundary],
        ),
        (
            "margin zero and nonintegral boundary",
            (1, 10),
            2.0,
            (1, 4),
            vec![
                SpeechIndexDegradationReason::NoSourceMargin,
                SpeechIndexDegradationReason::NonIntegralBoundary,
            ],
        ),
    ];
    for (name, clip_source, speed, word_source, expected_reasons) in cases {
        let (fx, built, _) = single_sentence_fixture(
            name,
            rate,
            100,
            clip_source,
            speed,
            None,
            (word_source.0, word_source.1 + 1),
            &[(word_source.0, word_source.1, "词")],
        )
        .await;
        let sentence = &built.document.clips[0].sentences[0];
        assert!(!sentence.degraded, "{name}: baseline sentence unexpectedly degraded");
        let word = &sentence.words[0];
        assert_eq!(
            word.degradation_reasons, expected_reasons,
            "{name}: baseline word reasons"
        );
        assert_eq!(word.degraded, !expected_reasons.is_empty());
        assert_eq!(word.safe_to_edit, expected_reasons.is_empty());
        let expected_gap_count = expected_reasons.len();
        assert_eq!(built.document.gaps.len(), expected_gap_count);
        register_built_speech_index(&fx.workspace, built.clone())
            .unwrap_or_else(|error| panic!("{name}: register failed: {error}"));
        let doc_path = fx.document_path("idx-single");
        let valid_doc_bytes = fs::read(&doc_path).expect("valid doc bytes");
        assert!(load_speech_index_document(&fx.workspace, "idx-single").is_ok());

        let word_reason_order = [
            SpeechIndexDegradationReason::NoSourceMargin,
            SpeechIndexDegradationReason::NonIntegralBoundary,
        ];
        for mask in 0u8..4 {
            let subset: Vec<SpeechIndexDegradationReason> = word_reason_order
                .iter()
                .enumerate()
                .filter(|(index, _)| mask & (1 << index) != 0)
                .map(|(_, reason)| *reason)
                .collect();
            let mut tampered = built.document.clone();
            let sentence_mut = &mut tampered.clips[0].sentences[0];
            let word_mut = &mut sentence_mut.words[0];
            word_mut.degradation_reasons = subset.clone();
            word_mut.degraded = !subset.is_empty();
            word_mut.safe_to_edit = subset.is_empty();
            // Rebuild word-level gaps exactly from the candidate reasons.
            tampered.gaps = subset
                .iter()
                .enumerate()
                .map(|(index, reason)| SpeechIndexGap {
                    gap_id: format!("g{}", index + 1),
                    clip_id: "c1".into(),
                    sentence_id: Some(sentence_mut.sentence_id.clone()),
                    word_id: Some(word_mut.word_id.clone()),
                    reason: *reason,
                    message: test_word_gap_message(*reason),
                    source_range: Some(word_mut.source_range),
                    timeline_range: Some(word_mut.timeline_range),
                })
                .collect();
            recompute_document_checksum(&mut tampered);
            fs::write(
                &doc_path,
                serde_json::to_vec_pretty(&tampered).expect("word matrix doc json"),
            )
            .expect("write word matrix doc");
            let result = load_speech_index_document(&fx.workspace, "idx-single");
            if subset == expected_reasons {
                result.unwrap_or_else(|error| {
                    panic!("{name}: exact word reasons {subset:?} rejected: {error:?}")
                });
            } else {
                let error = result.expect_err(&format!(
                    "{name}: wrong word reasons {subset:?} accepted"
                ));
                assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
                assert_eq!(
                    context_reason(&error),
                    "document_word_derived_flags_mismatch",
                    "{name}: subset {subset:?}: {error:?}"
                );
            }
        }
        // Forged word gap message with checksum recomputation is rejected.
        if !expected_reasons.is_empty() {
            let mut forged_msg = built.document.clone();
            forged_msg.gaps[0].message = "伪造词级缺口消息".into();
            recompute_document_checksum(&mut forged_msg);
            fs::write(
                &doc_path,
                serde_json::to_vec_pretty(&forged_msg).expect("forged word msg doc"),
            )
            .expect("write forged word msg doc");
            let error = load_speech_index_document(&fx.workspace, "idx-single")
                .expect_err("forged word gap message rejected");
            assert_eq!(context_reason(&error), "document_gap_set_mismatch");
        }
        fs::write(&doc_path, valid_doc_bytes).expect("restore valid word doc");
        assert!(load_speech_index_document(&fx.workspace, "idx-single").is_ok());
    }
}


#[tokio::test]
async fn speed_below_one_and_no_collapse_geometry_reject_solo_speed_degenerate() {
    let rate = Rate { num: 25, den: 1 };
    for speed in [0.25_f32, 0.5, 0.75, 0.9999, 1.001] {
        let name = format!("C02 solo speed rejected at {speed}x");
        let (fx, built, _) = single_sentence_fixture(
            &name,
            rate,
            100,
            (0, 30),
            speed,
            None,
            (5, 25),
            &[],
        )
        .await;
        let sentence = &built.document.clips[0].sentences[0];
        assert_eq!(
            sentence.degradation_reasons,
            vec![SpeechIndexDegradationReason::MissingWordTiming],
            "{name}: baseline reasons"
        );
        let source_range = sentence.source_range;
        let timeline_range = sentence.timeline_range;
        register_built_speech_index(&fx.workspace, built.clone())
            .unwrap_or_else(|error| panic!("{name}: register failed: {error}"));
        let doc_path = fx.document_path("idx-single");
        let valid_bytes = fs::read(&doc_path).expect("valid doc bytes");
        let mut forged = built.document.clone();
        forged.clips[0].sentences[0].degradation_reasons =
            vec![SpeechIndexDegradationReason::SpeedBoundaryDegenerate];
        forged.gaps = sentence_gaps_for_reasons(
            &forged,
            &forged.clips[0].sentences[0].degradation_reasons,
        );
        recompute_document_checksum(&mut forged);
        fs::write(
            &doc_path,
            serde_json::to_vec_pretty(&forged).expect("forged speed doc"),
        )
        .expect("write forged speed doc");
        let error = load_speech_index_document(&fx.workspace, "idx-single")
            .expect_err("solo Speed must reject for speed<=1 or no-collapse geometry");
        assert_eq!(error.code, SpeechApplicationErrorCode::CorruptRecord);
        assert_eq!(
            context_reason(&error),
            "document_sentence_reason_semantically_invalid",
            "{name}: source={source_range:?} timeline={timeline_range:?} error={error:?}"
        );
        fs::write(&doc_path, valid_bytes).expect("restore valid doc");
    }

    // Positive builder output at 1.5x with a one-frame word whose rounded
    // timeline interval collapses, while the sentence mapping is nondegenerate.
    let (fx, built, _) = single_sentence_fixture(
        "C02 solo speed positive 1.5x",
        rate,
        100,
        (0, 30),
        1.5,
        None,
        (5, 10),
        &[(7, 8, "退")],
    )
    .await;
    let sentence = &built.document.clips[0].sentences[0];
    assert_eq!(sentence.source_range, SpeechFrameRange::new(5, 10));
    assert_eq!(sentence.timeline_range, SpeechFrameRange::new(3, 7));
    assert_eq!(
        sentence.degradation_reasons,
        vec![SpeechIndexDegradationReason::SpeedBoundaryDegenerate]
    );
    register_built_speech_index(&fx.workspace, built.clone())
        .expect("register positive 1.5x solo Speed");
    assert!(load_speech_index_document(&fx.workspace, "idx-single").is_ok());
}


#[tokio::test]
async fn speed_threshold_f32_boundaries_share_exact_predicate_with_builder() {
    let rate = Rate { num: 25, den: 1 };
    let threshold = 1.0_f32 + 1e-4_f32;
    let below = f32::from_bits(threshold.to_bits() - 1);
    let above = f32::from_bits(threshold.to_bits() + 1);
    assert!(below < threshold && threshold < above);
    assert!(!test_speed_is_treated_as_one(threshold));
    assert!(!test_speed_is_treated_as_one(above));
    assert!(test_speed_is_treated_as_one(below));
    assert!(!test_speed_can_generate_degenerate(below));
    assert!(test_speed_can_generate_degenerate(threshold));
    assert!(test_speed_can_generate_degenerate(above));

    for (name, speed, expected_reasons) in [
        (
            "next f32 below threshold treated as 1x",
            below,
            vec![SpeechIndexDegradationReason::MissingWordTiming],
        ),
        (
            "exact f32 threshold non-1x raw degenerate",
            threshold,
            vec![
                SpeechIndexDegradationReason::MissingWordTiming,
                SpeechIndexDegradationReason::SpeedBoundaryDegenerate,
            ],
        ),
    ] {
        let (fx, built, _) = single_sentence_fixture(
            name,
            rate,
            5001,
            (0, 5000),
            speed,
            None,
            (4999, 5000),
            &[],
        )
        .await;
        let sentence = &built.document.clips[0].sentences[0];
        assert_eq!(
            sentence.degradation_reasons, expected_reasons,
            "{name}: builder reasons"
        );
        if speed == threshold {
            assert_eq!(sentence.source_range, SpeechFrameRange::new(4999, 5000));
            assert_eq!(sentence.timeline_range, SpeechFrameRange::new(4998, 4999));
            assert_eq!(built.document.gaps.len(), 2);
        }
        register_built_speech_index(&fx.workspace, built.clone())
            .unwrap_or_else(|error| panic!("{name}: builder output must register: {error}"));
        assert!(
            load_speech_index_document(&fx.workspace, "idx-single").is_ok(),
            "{name}: builder output must load"
        );
        if speed == below {
            // Below-threshold speed is treated as 1x and can never produce Speed.
            let doc_path = fx.document_path("idx-single");
            let valid_doc_bytes = fs::read(&doc_path).expect("valid doc bytes");
            let mut forged = built.document.clone();
            forged.clips[0].sentences[0].degradation_reasons =
                vec![SpeechIndexDegradationReason::SpeedBoundaryDegenerate];
            forged.gaps = sentence_gaps_for_reasons(
                &forged,
                &forged.clips[0].sentences[0].degradation_reasons,
            );
            recompute_document_checksum(&mut forged);
            fs::write(
                &doc_path,
                serde_json::to_vec_pretty(&forged).expect("forged below doc"),
            )
            .expect("write forged below doc");
            let error = load_speech_index_document(&fx.workspace, "idx-single")
                .expect_err("below-threshold treated-1x Speed rejected");
            assert_eq!(
                context_reason(&error),
                "document_sentence_reason_semantically_invalid"
            );
            fs::write(&doc_path, valid_doc_bytes).expect("restore valid below doc");
        }
    }

    // Next f32 above threshold is also non-1x; builder output must register.
    let (fx, built, _) = single_sentence_fixture(
        "next f32 above threshold",
        rate,
        5001,
        (0, 5000),
        above,
        None,
        (4999, 5000),
        &[],
    )
    .await;
    register_built_speech_index(&fx.workspace, built.clone())
        .expect("above-threshold builder output must register");
    assert!(load_speech_index_document(&fx.workspace, "idx-single").is_ok());
}
