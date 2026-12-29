//! C01：身份校验转写缓存、显式本地策略、可控进程替身与取消回归。
//!
//! 所有测试只使用 tempdir 合成文件、假 FFmpeg 假转写脚本和合成的
//! `Transcript`，不读取真实人声、不联网、不安装模型；真实模型与真实人声
//! 分支在报告中单列未测。带 `#[cfg(unix)]` 的进程/脚本替身用例只在 Unix
//! 编译运行；非 Unix 上它们不编译、不计为通过或忽略，报告分别计数。

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use cutline::{
    agent::Provider,
    audio::Mix,
    media::Engines,
    project::{
        self, Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, Edit, Revision,
        Turn,
    },
    session::publish::sha256_hex,
    store::Store,
    time::Rate,
    transcribe::{
        self, CacheErrorCode, CacheWriteOutcome, LocalBackendConfig, SourceBindingInput,
        TranscribeErrorCode, TranscribeOutcome, TranscribePolicy, TranscribeRequest,
        TranscribeSource, Transcript, TranscriptCacheKey, TranscriptSegment, TranscriptWord,
        cache, cleanup_stale_cache_temps, load_cached, transcribe_request,
        write_verified_transcript, write_verified_transcript_cancellable,
    },
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn rate25() -> Rate {
    Rate { num: 25, den: 1 }
}

fn test_engines(ffmpeg: &Path) -> Engines {
    let mut engines = Engines::from_env();
    engines.ffmpeg = ffmpeg.to_path_buf();
    engines.ffprobe = PathBuf::from("ffprobe-not-used");
    engines.filmcraft = PathBuf::from("filmcraft-not-used");
    engines
}

fn test_provider() -> Provider {
    Provider::from_env().expect("default provider config parses")
}

fn sample_transcript(engine: &str, duration_ms: u32) -> Transcript {
    Transcript {
        engine: engine.to_owned(),
        language: Some("zh".to_owned()),
        duration_ms,
        segments: vec![TranscriptSegment {
            id: 1,
            start_ms: 0,
            end_ms: 920,
            start_frame: 0,
            end_frame: 23,
            text: "我们今天讲三个问题".to_owned(),
            words: Vec::new(),
        }],
    }
}

fn transcript_with_words(engine: &str, duration_ms: u32) -> Transcript {
    Transcript {
        engine: engine.to_owned(),
        language: Some("zh".to_owned()),
        duration_ms,
        segments: vec![
            TranscriptSegment {
                id: 1,
                start_ms: 0,
                end_ms: 920,
                start_frame: 0,
                end_frame: 23,
                text: "我们今天".to_owned(),
                words: vec![
                    TranscriptWord {
                        word: "我们".into(),
                        start_ms: 0,
                        end_ms: 400,
                        start_frame: 0,
                        end_frame: 10,
                    },
                    TranscriptWord {
                        word: "今天".into(),
                        start_ms: 420,
                        end_ms: 900,
                        start_frame: 11,
                        end_frame: 23,
                    },
                ],
            },
            TranscriptSegment {
                id: 2,
                start_ms: 1_000,
                end_ms: 1_500,
                start_frame: 25,
                end_frame: 38,
                text: "讲三个问题".into(),
                words: Vec::new(),
            },
        ],
    }
}

fn base_binding() -> SourceBindingInput {
    let asset = Uuid::from_u128(0x1234_5678_9abc_def0_1234_5678_9abc_def0);
    let mut map = BTreeMap::new();
    map.insert("assetA".into(), asset);
    SourceBindingInput::new("assetA", map)
}

async fn base_key(media: &Path, binding: &SourceBindingInput) -> TranscriptCacheKey {
    let mut params = BTreeMap::new();
    params.insert("vad_filter".into(), "true".into());
    TranscriptCacheKey::build(
        media,
        rate25(),
        250,
        "whisper-cli",
        "fake-model-v1",
        Some("zh"),
        &params,
        binding,
    )
    .await
    .expect("build key")
}

fn line_count(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

#[cfg(unix)]
fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body).expect("write script");
    let mut perms = fs::metadata(path).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("chmod script");
}

#[cfg(unix)]
fn sh_quote(path: &Path) -> String {
    let escaped = path.to_string_lossy().replace('\'', "'\\''");
    format!("'{escaped}'")
}

#[cfg(unix)]
fn py_string(path: &Path) -> String {
    format!("{:?}", path.to_string_lossy())
}

#[cfg(unix)]
struct FakeBackend {
    _temp: TempDir,
    dir: PathBuf,
    ffmpeg: PathBuf,
    whisper_cpp: PathBuf,
    model: PathBuf,
    count: PathBuf,
    ffmpeg_count: PathBuf,
    control: PathBuf,
    pidfile: PathBuf,
    marker: PathBuf,
}

#[cfg(unix)]
fn fake_backend(script_prefix: &str, extra: &str) -> FakeBackend {
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().to_path_buf();
    let count = dir.join("backend-count.log");
    let ffmpeg_count = dir.join("ffmpeg-count.log");
    let control = dir.join("slow.control");
    let pidfile = dir.join("backend.pid");
    let marker = dir.join("backend.marker");
    let model = dir.join("fake-model.bin");
    fs::write(&model, b"fake model bytes").expect("write model");

    let ffmpeg_script = format!(
        "#!/bin/sh\nout=\"\"\nfor arg in \"$@\"; do out=\"$arg\"; done\nprintf 'ffmpeg\\n' >> {}\n: > \"$out\"\n",
        sh_quote(&ffmpeg_count)
    );
    let ffmpeg = dir.join("fake-ffmpeg");
    write_executable(&ffmpeg, &ffmpeg_script);

    let backend_script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys, time
args = sys.argv[1:]
prefix = None
lang = "zh"
i = 0
while i < len(args):
    if args[i] == "-of" and i + 1 < len(args):
        prefix = args[i + 1]
        i += 2
    elif args[i] == "-l" and i + 1 < len(args):
        if args[i + 1] not in ("auto", ""):
            lang = args[i + 1]
        i += 2
    else:
        i += 1
with open({count}, "a") as f:
    f.write("call\n")
{extra}
with open(prefix + ".json", "w") as f:
    json.dump({{"result": {{"language": lang}}, "transcription": [{{"offsets": {{"from": 0, "to": 920}}, "text": "我们今天讲三个问题"}}]}}, f, ensure_ascii=False)
"#,
        count = py_string(&count),
        extra = extra,
    );
    let whisper_cpp = dir.join(format!("{script_prefix}-whisper"));
    write_executable(&whisper_cpp, &backend_script);

    FakeBackend {
        _temp: temp,
        dir,
        ffmpeg,
        whisper_cpp,
        model,
        count,
        ffmpeg_count,
        control,
        pidfile,
        marker,
    }
}

#[cfg(unix)]
fn fast_config(backend: &FakeBackend) -> LocalBackendConfig {
    LocalBackendConfig {
        python: None,
        whisper_cpp: Some(backend.whisper_cpp.clone()),
        openai_whisper: None,
        whisper_model: Some(backend.model.to_string_lossy().into_owned()),
        model_version_override: Some("fake-model-v1".into()),
        params: BTreeMap::new(),
    }
}

#[cfg(unix)]
async fn run_fake(
    backend: &FakeBackend,
    config: &LocalBackendConfig,
    policy: &TranscribePolicy,
    media: &Path,
    cache: &Path,
    scratch: &Path,
    binding: &SourceBindingInput,
    language: Option<&str>,
    force: bool,
    frames: i64,
    cancel: &CancellationToken,
) -> Result<TranscribeOutcome, transcribe::TranscribeError> {
    let engines = test_engines(&backend.ffmpeg);
    let provider = test_provider();
    transcribe_request(
        &engines,
        &provider,
        TranscribeRequest {
            effective_source: media,
            cache_path: cache,
            scratch,
            rate: rate25(),
            total_frames: frames,
            language,
            force,
            binding,
            policy,
            config,
            cancel,
        },
    )
    .await
}

fn error_code_of(error: &cutline::transcribe::CacheError) -> CacheErrorCode {
    error.code
}

#[tokio::test]
async fn cache_key_covers_identity_fields_and_normalizes_equivalent_inputs() {
    let temp = tempfile::tempdir().expect("tempdir");
    let media = temp.path().join("clip.bin");
    let bytes = b"material-one";
    fs::write(&media, bytes).expect("write media");
    let binding = base_binding();

    let mut params = BTreeMap::new();
    params.insert(" vad_filter ".into(), " true ".into());
    params.insert(" beam_size ".into(), " 5 ".into());
    let key = TranscriptCacheKey::build(
        &media,
        Rate { num: 50, den: 2 },
        250,
        " whisper-cli ",
        " fake-model-v1 ",
        Some(" ZH "),
        &params,
        &SourceBindingInput::new(" assetA ", {
            let mut map = BTreeMap::new();
            map.insert(
                " assetA ".into(),
                Uuid::from_u128(0x1234_5678_9abc_def0_1234_5678_9abc_def0),
            );
            map
        }),
    )
    .await
    .expect("normalized key");

    assert_eq!(key.schema_version, cache::TRANSCRIPT_CACHE_SCHEMA_VERSION);
    assert_eq!(key.material.sha256, sha256_hex(bytes));
    assert_eq!(key.material.size_bytes, bytes.len() as u64);
    assert_eq!(key.rate.num, 25);
    assert_eq!(key.rate.den, 1);
    assert_eq!(key.total_frames, 250);
    assert_eq!(key.duration_ms, 10_000);
    assert_eq!(key.engine, "whisper-cli");
    assert_eq!(key.model_version, "fake-model-v1");
    assert_eq!(key.language.as_deref(), Some("zh"));
    assert_eq!(key.params.get("vad_filter").map(String::as_str), Some("true"));
    assert_eq!(key.params.get("beam_size").map(String::as_str), Some("5"));
    assert_eq!(key.source.source_id, "assetA");
    assert_eq!(
        key.source.asset_map.get("assetA").map(String::as_str),
        Some("12345678-9abc-def0-1234-56789abcdef0")
    );
    key.validate().expect("key validates");
    let key_json = serde_json::to_string(&key).unwrap();
    let host_text = temp.path().to_string_lossy().into_owned();
    assert!(
        !key_json.contains(&host_text),
        "cache key must not persist host absolute paths: {key_json}"
    );

    // 同名替换：路径不变，内容摘要变化。
    fs::write(&media, b"material-two-longer").expect("replace media");
    let replaced = base_key(&media, &binding).await;
    assert_ne!(replaced.material.sha256, key.material.sha256);
    assert_ne!(replaced, key);
    fs::write(&media, bytes).expect("restore media");

    let mut changed_params = BTreeMap::new();
    changed_params.insert("vad_filter".into(), "false".into());
    let mut other_binding = BTreeMap::new();
    other_binding.insert(
        "assetA".into(),
        Uuid::from_u128(0x1234_5678_9abc_def0_1234_5678_9abc_def0),
    );
    other_binding.insert("assetB".into(), Uuid::from_u128(9));
    let variants = [
        TranscriptCacheKey::build(
            &media,
            rate25(),
            250,
            "faster-whisper",
            "fake-model-v1",
            Some("zh"),
            &params,
            &binding,
        )
        .await
        .unwrap(),
        TranscriptCacheKey::build(
            &media,
            rate25(),
            250,
            "whisper-cli",
            "fake-model-v2",
            Some("zh"),
            &params,
            &binding,
        )
        .await
        .unwrap(),
        TranscriptCacheKey::build(
            &media,
            rate25(),
            250,
            "whisper-cli",
            "fake-model-v1",
            Some("en"),
            &params,
            &binding,
        )
        .await
        .unwrap(),
        TranscriptCacheKey::build(
            &media,
            rate25(),
            250,
            "whisper-cli",
            "fake-model-v1",
            Some("zh"),
            &changed_params,
            &binding,
        )
        .await
        .unwrap(),
        TranscriptCacheKey::build(
            &media,
            rate25(),
            100,
            "whisper-cli",
            "fake-model-v1",
            Some("zh"),
            &params,
            &binding,
        )
        .await
        .unwrap(),
        TranscriptCacheKey::build(
            &media,
            Rate { num: 30, den: 1 },
            250,
            "whisper-cli",
            "fake-model-v1",
            Some("zh"),
            &params,
            &binding,
        )
        .await
        .unwrap(),
        TranscriptCacheKey::build(
            &media,
            rate25(),
            250,
            "whisper-cli",
            "fake-model-v1",
            Some("zh"),
            &params,
            &SourceBindingInput::new("assetA", other_binding),
        )
        .await
        .unwrap(),
    ];
    let original = base_key(&media, &binding).await;
    assert!(variants.iter().all(|variant| variant != &original));

    // 同源复用：经符号链接访问同一有效源时 canonical 路径和内容身份一致。
    #[cfg(unix)]
    {
        let alias = temp.path().join("alias.bin");
        std::os::unix::fs::symlink(&media, &alias).expect("symlink");
        let via_alias = base_key(&alias, &binding).await;
        assert_eq!(via_alias, original);
    }

    // 结构化身份错误。
    let missing = temp.path().join("missing.bin");
    let error = TranscriptCacheKey::build(
        &missing,
        rate25(),
        250,
        "whisper-cli",
        "fake-model-v1",
        None,
        &BTreeMap::new(),
        &binding,
    )
    .await
    .expect_err("missing source");
    assert_eq!(error.code, CacheErrorCode::SourceUnreadable);
    let error = TranscriptCacheKey::build(
        &media,
        rate25(),
        0,
        "whisper-cli",
        "fake-model-v1",
        None,
        &BTreeMap::new(),
        &binding,
    )
    .await
    .expect_err("zero frames");
    assert_eq!(error.code, CacheErrorCode::InvalidIdentity);
    let error = TranscriptCacheKey::build(
        &media,
        rate25(),
        250,
        "whisper-cli",
        "fake-model-v1",
        None,
        &BTreeMap::new(),
        &SourceBindingInput::new("   ", BTreeMap::new()),
    )
    .await
    .expect_err("blank source id");
    assert_eq!(error.code, CacheErrorCode::InvalidIdentity);
}

#[tokio::test]
async fn legacy_shape_is_readable_while_verified_path_rejects_legacy_corrupt_incomplete_expired_and_invalidates() {
    let temp = tempfile::tempdir().expect("tempdir");
    let media = temp.path().join("media.bin");
    fs::write(&media, b"media").expect("media");
    let binding = base_binding();
    let key = base_key(&media, &binding).await;
    let transcript = sample_transcript("whisper-cli", key.duration_ms);

    // 旧项目裸 Transcript 的可读性与外部形状。
    let legacy_json = serde_json::to_value(&transcript).expect("legacy json");
    let object = legacy_json.as_object().expect("object");
    assert_eq!(
        object.keys().cloned().collect::<Vec<_>>(),
        vec!["duration_ms", "engine", "language", "segments"]
    );
    assert!(object.get("schema_version").is_none());
    assert!(object.get("identity").is_none());
    assert!(object["segments"][0].get("words").is_none());
    let cache_path = temp.path().join("cache").join("asset.transcript.json");
    fs::create_dir_all(cache_path.parent().unwrap()).expect("cache dir");
    fs::write(&cache_path, serde_json::to_vec(&legacy_json).unwrap()).expect("write legacy");
    assert_eq!(load_cached(&cache_path).await.expect("legacy readable"), transcript);
    let error = transcribe::load_verified_transcript(&cache_path, &key)
        .await
        .expect_err("legacy cache is not trusted");
    assert_eq!(error_code_of(&error), CacheErrorCode::LegacyUnverified);

    // 新格式写入后旧入口和新校验入口都能读；损坏/截断不再可读。
    write_verified_transcript(&cache_path, &key, &transcript)
        .await
        .expect("write verified");
    let bytes = fs::read(&cache_path).expect("cache bytes");
    assert_eq!(load_cached(&cache_path).await.expect("new readable"), transcript);
    assert_eq!(
        transcribe::load_verified_transcript(&cache_path, &key)
            .await
            .expect("verified"),
        transcript
    );

    fs::write(&cache_path, b"{truncated").expect("truncate");
    assert!(load_cached(&cache_path).await.is_none());
    let error = transcribe::load_verified_transcript(&cache_path, &key)
        .await
        .expect_err("truncated");
    assert_eq!(error_code_of(&error), CacheErrorCode::Corrupt);

    fs::write(&cache_path, &bytes).expect("restore");
    let mut tampered: Value = serde_json::from_slice(&bytes).expect("parse");
    tampered["transcript"]["segments"][0]["text"] = json!("篡改");
    fs::write(&cache_path, serde_json::to_vec(&tampered).unwrap()).expect("tamper");
    assert!(load_cached(&cache_path).await.is_none());
    let error = transcribe::load_verified_transcript(&cache_path, &key)
        .await
        .expect_err("tampered");
    assert_eq!(error_code_of(&error), CacheErrorCode::Corrupt);

    let mut unsupported: Value = serde_json::from_slice(&bytes).expect("parse");
    unsupported["schema_version"] = json!(99);
    fs::write(&cache_path, serde_json::to_vec(&unsupported).unwrap()).expect("schema");
    let error = transcribe::load_verified_transcript(&cache_path, &key)
        .await
        .expect_err("unsupported schema");
    assert_eq!(error_code_of(&error), CacheErrorCode::UnsupportedSchema);

    // 第 1 轮 schema 2 envelope 内含宿主路径/旧键形状，升级后不再可信。
    let mut previous_schema: Value = serde_json::from_slice(&bytes).expect("parse");
    previous_schema["schema_version"] = json!(2);
    fs::write(&cache_path, serde_json::to_vec(&previous_schema).unwrap()).expect("schema 2");
    assert!(load_cached(&cache_path).await.is_none());
    let error = transcribe::load_verified_transcript(&cache_path, &key)
        .await
        .expect_err("schema 2 must be rejected");
    assert_eq!(error_code_of(&error), CacheErrorCode::UnsupportedSchema);

    let mut incomplete: Value = serde_json::from_slice(&bytes).expect("parse");
    incomplete["complete"] = json!(false);
    fs::write(&cache_path, serde_json::to_vec(&incomplete).unwrap()).expect("incomplete");
    assert!(load_cached(&cache_path).await.is_none());
    let error = transcribe::load_verified_transcript(&cache_path, &key)
        .await
        .expect_err("incomplete");
    assert_eq!(error_code_of(&error), CacheErrorCode::Incomplete);

    fs::write(&cache_path, &bytes).expect("restore");
    let other_key = TranscriptCacheKey::build(
        &media,
        rate25(),
        250,
        "whisper-cli",
        "different-model",
        Some("zh"),
        &key.params,
        &binding,
    )
    .await
    .unwrap();
    let error = transcribe::load_verified_transcript(&cache_path, &other_key)
        .await
        .expect_err("identity mismatch");
    assert_eq!(error_code_of(&error), CacheErrorCode::IdentityMismatch);

    // 过期/显式失效。
    let error = transcribe::cache::load_verified_transcript_with_policy(
        &cache_path,
        &key,
        transcribe::CacheReadPolicy {
            max_age_ms: Some(1),
            now_unix_ms: Some(u64::MAX),
        },
    )
    .await
    .expect_err("expired");
    assert_eq!(error_code_of(&error), CacheErrorCode::Expired);
    assert!(
        transcribe::cache::load_verified_transcript_with_policy(
            &cache_path,
            &key,
            transcribe::CacheReadPolicy {
                max_age_ms: Some(u64::MAX),
                now_unix_ms: Some(0),
            },
        )
        .await
        .is_ok()
    );

    assert_eq!(transcribe::invalidate_transcript_cache(&cache_path).await.unwrap(), true);
    assert_eq!(transcribe::invalidate_transcript_cache(&cache_path).await.unwrap(), false);
    let error = transcribe::load_verified_transcript(&cache_path, &key)
        .await
        .expect_err("missing after invalidation");
    assert_eq!(error_code_of(&error), CacheErrorCode::Missing);
}

#[cfg(unix)]
#[tokio::test]
async fn process_double_cold_hot_force_and_identity_invalidation_call_counts() {
    let backend = fake_backend("fast", "");
    let media_dir = backend.dir.join("media");
    fs::create_dir_all(&media_dir).unwrap();
    let media = media_dir.join("clip.mp4");
    fs::write(&media, b"media-version-one").unwrap();
    let scratch = backend.dir.join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let cache = backend.dir.join("cache").join("asset.transcript.json");
    let binding = base_binding();
    let config = fast_config(&backend);
    let policy = TranscribePolicy::local_only();
    let cancel = CancellationToken::new();

    let first = run_fake(
        &backend, &config, &policy, &media, &cache, &scratch, &binding, None, false, 250, &cancel,
    )
    .await
    .expect("cold");
    assert_eq!(first.transcript.engine, "whisper-cli");
    assert_eq!(first.transcript.language.as_deref(), Some("zh"));
    assert_eq!(first.transcript.segments.len(), 1);
    assert_eq!(first.transcript.segments[0].text, "我们今天讲三个问题");
    assert!(first.transcript.segments[0].words.is_empty());
    assert!(!first.transcript.has_complete_word_timings());
    assert_eq!(first.transcript.segments_without_word_timings(), vec![1]);
    assert_eq!(
        first.source,
        TranscribeSource::Fresh {
            cache_written: true,
            cache_error: None
        }
    );
    assert_eq!(line_count(&backend.count), 1);
    assert_eq!(line_count(&backend.ffmpeg_count), 1);
    assert!(transcribe::load_verified_transcript(&cache, &first.identity.key)
        .await
        .is_ok());

    // 热读：同身份、同配置零新增识别，也不再次抽音频。
    let second = run_fake(
        &backend, &config, &policy, &media, &cache, &scratch, &binding, None, false, 250, &cancel,
    )
    .await
    .expect("hot");
    assert_eq!(second.source, TranscribeSource::CacheHit);
    assert_eq!(second.transcript.segments, first.transcript.segments);
    assert_eq!(line_count(&backend.count), 1);
    assert_eq!(line_count(&backend.ffmpeg_count), 1);

    // 规范化映射等价（键首尾空白被规范化）仍命中。
    let equivalent = SourceBindingInput::new(" assetA ", {
        let mut map = BTreeMap::new();
        map.insert(
            " assetA ".into(),
            Uuid::from_u128(0x1234_5678_9abc_def0_1234_5678_9abc_def0),
        );
        map
    });
    let normalized_hit = run_fake(
        &backend, &config, &policy, &media, &cache, &scratch, &equivalent, None, false, 250,
        &cancel,
    )
    .await
    .expect("normalized mapping hit");
    assert_eq!(normalized_hit.source, TranscribeSource::CacheHit);
    assert_eq!(line_count(&backend.count), 1);

    // force 跳过命中并重新识别、覆盖写入。
    let forced = run_fake(
        &backend, &config, &policy, &media, &cache, &scratch, &binding, None, true, 250, &cancel,
    )
    .await
    .expect("force");
    assert!(matches!(
        forced.source,
        TranscribeSource::Fresh {
            cache_written: true,
            cache_error: None
        }
    ));
    assert_eq!(line_count(&backend.count), 2);
    assert_eq!(line_count(&backend.ffmpeg_count), 2);

    // 同名替换（路径不变，内容变化）失效。
    fs::write(&media, b"media-version-two-and-longer").unwrap();
    let replaced = run_fake(
        &backend, &config, &policy, &media, &cache, &scratch, &binding, None, false, 250, &cancel,
    )
    .await
    .expect("same-name replacement");
    assert!(matches!(replaced.source, TranscribeSource::Fresh { .. }));
    assert_ne!(replaced.identity.key.material.sha256, forced.identity.key.material.sha256);
    assert_eq!(line_count(&backend.count), 3);

    // 语言、模型版本、参数、总帧（截断）变化分别失效。
    let language = run_fake(
        &backend, &config, &policy, &media, &cache, &scratch, &binding, Some("en"), false, 250,
        &cancel,
    )
    .await
    .expect("language change");
    assert!(matches!(language.source, TranscribeSource::Fresh { .. }));
    assert_eq!(line_count(&backend.count), 4);

    let mut model_config = config.clone();
    model_config.model_version_override = Some("fake-model-v2".into());
    let model = run_fake(
        &backend, &model_config, &policy, &media, &cache, &scratch, &binding, Some("en"), false,
        250, &cancel,
    )
    .await
    .expect("model change");
    assert!(matches!(model.source, TranscribeSource::Fresh { .. }));
    assert_eq!(line_count(&backend.count), 5);

    let mut param_config = model_config.clone();
    param_config.params.insert("beam_size".into(), "8".into());
    let params = run_fake(
        &backend, &param_config, &policy, &media, &cache, &scratch, &binding, Some("en"), false,
        250, &cancel,
    )
    .await
    .expect("params change");
    assert!(matches!(params.source, TranscribeSource::Fresh { .. }));
    assert_eq!(line_count(&backend.count), 6);

    let truncated = run_fake(
        &backend, &param_config, &policy, &media, &cache, &scratch, &binding, Some("en"), false,
        100, &cancel,
    )
    .await
    .expect("frame truncation");
    assert!(matches!(truncated.source, TranscribeSource::Fresh { .. }));
    assert_eq!(line_count(&backend.count), 7);

    // 损坏缓存重新分析后恢复为完整新格式。
    fs::write(&cache, b"{broken").unwrap();
    let repaired = run_fake(
        &backend, &param_config, &policy, &media, &cache, &scratch, &binding, Some("en"), false,
        100, &cancel,
    )
    .await
    .expect("repair corrupt");
    assert!(matches!(
        repaired.source,
        TranscribeSource::Fresh {
            cache_written: true,
            cache_error: None
        }
    ));
    assert_eq!(line_count(&backend.count), 8);
    assert!(transcribe::load_verified_transcript(&cache, &repaired.identity.key)
        .await
        .is_ok());

    // 旧无身份缓存不被信任：重新识别并写成新格式。
    let legacy = sample_transcript("whisper-cli", repaired.identity.key.duration_ms);
    fs::write(&cache, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let retrained = run_fake(
        &backend, &param_config, &policy, &media, &cache, &scratch, &binding, Some("en"), false,
        100, &cancel,
    )
    .await
    .expect("legacy miss");
    assert!(matches!(retrained.source, TranscribeSource::Fresh { .. }));
    assert_eq!(line_count(&backend.count), 9);
    let stored: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
    assert_eq!(stored["schema_version"], json!(cache::TRANSCRIPT_CACHE_SCHEMA_VERSION));
    assert_eq!(stored["complete"], json!(true));

    // 显式失效后冷读。
    assert_eq!(transcribe::invalidate_transcript_cache(&cache).await.unwrap(), true);
    let after_invalidate = run_fake(
        &backend, &param_config, &policy, &media, &cache, &scratch, &binding, Some("en"), false,
        100, &cancel,
    )
    .await
    .expect("after invalidation");
    assert!(matches!(after_invalidate.source, TranscribeSource::Fresh { .. }));
    assert_eq!(line_count(&backend.count), 10);
}

#[cfg(unix)]
#[tokio::test]
async fn local_policy_blocks_cloud_and_downloads_with_structured_failures() {
    let backend = fake_backend("policy", "");
    let media_dir = backend.dir.join("media");
    fs::create_dir_all(&media_dir).unwrap();
    let media = media_dir.join("clip.mp4");
    fs::write(&media, b"media-policy").unwrap();
    let scratch = backend.dir.join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let cache = backend.dir.join("cache").join("asset.transcript.json");
    let binding = base_binding();
    let cancel = CancellationToken::new();

    // 默认策略只允许本地，且旧解析缺省保持禁止。
    assert_eq!(TranscribePolicy::local_only(), TranscribePolicy::default());
    let parsed: TranscribePolicy = serde_json::from_str("{}").expect("default policy");
    assert_eq!(parsed, TranscribePolicy::local_only());
    assert!(!parsed.allow_cloud && !parsed.allow_model_download);

    // 无任何本机引擎：结构化 local_backend_unavailable，无外发、无缓存。
    let empty_config = LocalBackendConfig::default();
    let error = run_fake(
        &backend, &empty_config, &parsed, &media, &cache, &scratch, &binding, None, false, 250,
        &cancel,
    )
    .await
    .expect_err("no local backend");
    assert_eq!(error.code, TranscribeErrorCode::LocalBackendUnavailable);
    assert_eq!(error.details.get("cloud_allowed").map(String::as_str), Some("false"));
    assert_eq!(
        error.details.get("download_allowed").map(String::as_str),
        Some("false")
    );
    let serialized = serde_json::to_value(&error).unwrap();
    assert_eq!(serialized["code"], "local_backend_unavailable");
    assert!(!cache.exists());
    assert_eq!(fs::read_dir(&scratch).unwrap().count(), 0);
    assert_eq!(line_count(&backend.count), 0);

    // 有本机转写程序但本地模型不是文件：拒绝下载，程序不被执行。
    let mut missing_model_config = fast_config(&backend);
    missing_model_config.whisper_model = Some("small".into());
    missing_model_config.openai_whisper = Some(backend.whisper_cpp.clone());
    missing_model_config.whisper_cpp = None;
    let error = run_fake(
        &backend,
        &missing_model_config,
        &parsed,
        &media,
        &cache,
        &scratch,
        &binding,
        None,
        false,
        250,
        &cancel,
    )
    .await
    .expect_err("model download blocked");
    assert_eq!(error.code, TranscribeErrorCode::LocalModelUnavailable);
    assert_eq!(
        error.details.get("download_allowed").map(String::as_str),
        Some("false")
    );
    assert_eq!(line_count(&backend.count), 0);
    assert!(!cache.exists());

    // 显式云端策略但未提供 Provider：cloud_unavailable，不假装成功。
    let cloud = transcribe::TranscriptIdentity::resolve(
        &media,
        rate25(),
        250,
        None,
        &binding,
        &TranscribePolicy::explicit_cloud(),
        &empty_config,
        None,
        &cancel,
    )
    .await
    .expect_err("explicit cloud without provider");
    assert_eq!(cloud.code, TranscribeErrorCode::CloudUnavailable);
    assert_eq!(cloud.details.get("cloud_allowed").map(String::as_str), Some("true"));
}

#[cfg(unix)]
#[tokio::test]
async fn cancellation_terminates_backend_and_preserves_previous_trusted_cache() {
    let backend = fake_backend(
        "slow",
        r#"    if os.path.exists(CONTROL):
        with open(PIDFILE, "w") as pf:
            pf.write(str(os.getpid()))
        time.sleep(30)
        with open(MARKER, "w") as mf:
            mf.write("finished")
"#,
    );
    // Inject paths into the generated slow script by replacing placeholder-like
    // undefined names: recreate script explicitly with embedded absolute paths.
    let fail_control = backend.dir.join("fail.control");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys, time
args = sys.argv[1:]
prefix = None
i = 0
while i < len(args):
    if args[i] == "-of" and i + 1 < len(args):
        prefix = args[i + 1]
        i += 2
    else:
        i += 1
with open({count}, "a") as f:
    f.write("call\n")
if os.path.exists({fail_control}):
    sys.stderr.write("simulated backend failure\n")
    sys.exit(7)
if os.path.exists({control}):
    with open({pidfile}, "w") as pf:
        pf.write(str(os.getpid()))
    time.sleep(30)
    with open({marker}, "w") as mf:
        mf.write("finished")
with open(prefix + ".json", "w") as f:
    json.dump({{"result": {{"language": "zh"}}, "transcription": [{{"offsets": {{"from": 0, "to": 920}}, "text": "我们今天讲三个问题"}}]}}, f, ensure_ascii=False)
"#,
        count = py_string(&backend.count),
        fail_control = py_string(&fail_control),
        control = py_string(&backend.control),
        pidfile = py_string(&backend.pidfile),
        marker = py_string(&backend.marker),
    );
    write_executable(&backend.whisper_cpp, &script);

    let media_dir = backend.dir.join("media");
    fs::create_dir_all(&media_dir).unwrap();
    let media = media_dir.join("clip.mp4");
    fs::write(&media, b"media-cancel").unwrap();
    let scratch = backend.dir.join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let cache = backend.dir.join("cache").join("asset.transcript.json");
    let binding = base_binding();
    let config = fast_config(&backend);
    let policy = TranscribePolicy::local_only();

    // 先写入一份可信缓存作为必须保持的旧状态。
    let first = run_fake(
        &backend,
        &config,
        &policy,
        &media,
        &cache,
        &scratch,
        &binding,
        None,
        false,
        250,
        &CancellationToken::new(),
    )
    .await
    .expect("initial fast run");
    assert!(matches!(
        first.source,
        TranscribeSource::Fresh {
            cache_written: true,
            cache_error: None
        }
    ));
    let old_cache_bytes = fs::read(&cache).expect("cached bytes");
    assert_eq!(line_count(&backend.count), 1);

    // 已取消的 token：立即 cancelled，不调用后端、不改缓存。
    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();
    let error = run_fake(
        &backend,
        &config,
        &policy,
        &media,
        &cache,
        &scratch,
        &binding,
        None,
        false,
        250,
        &pre_cancelled,
    )
    .await
    .expect_err("pre-cancelled");
    assert_eq!(error.code, TranscribeErrorCode::Cancelled);
    assert_eq!(line_count(&backend.count), 1);
    assert_eq!(fs::read(&cache).unwrap(), old_cache_bytes);

    // 运行中取消：等替身写出 pid 后取消，返回 cancelled、杀进程、无标记、旧缓存不变。
    fs::write(&backend.control, b"slow").unwrap();
    let cancel = CancellationToken::new();
    let cancel_wait = cancel.clone();
    let pidfile_wait = backend.pidfile.clone();
    let canceller = async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            if pidfile_wait.exists() {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("backend double did not start");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel_wait.cancel();
    };
    let (result, ()) = tokio::time::timeout(
        Duration::from_secs(10),
        async {
            tokio::join!(
                run_fake(
                    &backend,
                    &config,
                    &policy,
                    &media,
                    &cache,
                    &scratch,
                    &binding,
                    None,
                    true,
                    250,
                    &cancel,
                ),
                canceller
            )
        },
    )
    .await
    .expect("cancellation completes within timeout");
    let error = result.expect_err("cancelled backend");
    assert_eq!(error.code, TranscribeErrorCode::Cancelled);
    assert_eq!(line_count(&backend.count), 2);
    assert!(!backend.marker.exists(), "cancelled backend must not finish");
    assert_eq!(fs::read(&cache).unwrap(), old_cache_bytes);
    assert!(
        transcribe::load_verified_transcript(&cache, &first.identity.key)
            .await
            .is_ok(),
        "previous trusted cache must stay readable"
    );

    // 后端未完成分析（失败退出）也不覆盖旧可信缓存，不留下临时缓存文件。
    fs::remove_file(&backend.control).unwrap();
    fs::write(&fail_control, b"fail").unwrap();
    let failed = run_fake(
        &backend,
        &config,
        &policy,
        &media,
        &cache,
        &scratch,
        &binding,
        None,
        true,
        250,
        &CancellationToken::new(),
    )
    .await
    .expect_err("backend failure");
    assert_eq!(failed.code, TranscribeErrorCode::BackendFailed);
    assert_eq!(fs::read(&cache).unwrap(), old_cache_bytes);
    let cache_dir_entries: Vec<_> = fs::read_dir(cache.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(cache_dir_entries, vec!["asset.transcript.json"]);
    assert!(
        transcribe::load_verified_transcript(&cache, &first.identity.key)
            .await
            .is_ok(),
        "failed backend leaves previous trusted cache readable"
    );

    #[cfg(target_os = "linux")]
    {
        let pid: u32 = fs::read_to_string(&backend.pidfile)
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while Path::new(&format!("/proc/{pid}")).exists() {
            if tokio::time::Instant::now() >= deadline {
                panic!("backend process {pid} still alive after cancellation");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test]
async fn missing_word_timing_is_preserved_and_invalid_word_precision_is_rejected() {
    let temp = tempfile::tempdir().expect("tempdir");
    let media = temp.path().join("media.bin");
    fs::write(&media, b"media-words").expect("media");
    let binding = base_binding();
    let key = base_key(&media, &binding).await;
    let cache_path = temp.path().join("cache").join("asset.transcript.json");

    // 无词级时间：保持 words 为空且不生成逐字边界。
    let no_words = sample_transcript("whisper-cli", key.duration_ms);
    write_verified_transcript(&cache_path, &key, &no_words)
        .await
        .expect("write no-word transcript");
    let loaded = transcribe::load_verified_transcript(&cache_path, &key)
        .await
        .expect("load no-word transcript");
    assert!(loaded.segments[0].words.is_empty());
    assert!(!loaded.segments[0].has_word_timings());
    assert!(!loaded.has_complete_word_timings());
    assert_eq!(loaded.segments_without_word_timings(), vec![1]);
    let serialized = serde_json::to_value(&loaded).unwrap();
    assert!(serialized["segments"][0].get("words").is_none());

    // 混合缺词：只保留至少有词时间的段，缺失段仍为空且列明。
    let mixed = transcript_with_words("whisper-cli", key.duration_ms);
    assert!(!mixed.has_complete_word_timings());
    assert_eq!(mixed.segments_without_word_timings(), vec![2]);
    write_verified_transcript(&cache_path, &key, &mixed)
        .await
        .expect("write mixed transcript");
    let loaded = transcribe::load_verified_transcript(&cache_path, &key)
        .await
        .expect("load mixed");
    assert_eq!(loaded.segments[0].words.len(), 2);
    assert!(loaded.segments[1].words.is_empty());
    assert_eq!(loaded.segments_without_word_timings(), vec![2]);

    let good_bytes = fs::read(&cache_path).expect("good bytes");

    let mut bad_word = mixed.clone();
    bad_word.segments[0].words[0].end_frame = 300; // 越界帧
    let error = write_verified_transcript(&cache_path, &key, &bad_word)
        .await
        .expect_err("out-of-range word");
    assert_eq!(error_code_of(&error), CacheErrorCode::Corrupt);
    assert_eq!(fs::read(&cache_path).unwrap(), good_bytes);

    let mut bad_ms = mixed.clone();
    bad_ms.segments[1].start_ms = 1_500;
    bad_ms.segments[1].end_ms = 1_500;
    let error = write_verified_transcript(&cache_path, &key, &bad_ms)
        .await
        .expect_err("zero-length segment");
    assert_eq!(error_code_of(&error), CacheErrorCode::Corrupt);
    assert_eq!(fs::read(&cache_path).unwrap(), good_bytes);

    let mut bad_duration = mixed.clone();
    bad_duration.duration_ms += 1;
    let error = write_verified_transcript(&cache_path, &key, &bad_duration)
        .await
        .expect_err("duration mismatch");
    assert_eq!(error_code_of(&error), CacheErrorCode::Corrupt);
    assert_eq!(fs::read(&cache_path).unwrap(), good_bytes);

    // 原始发音稿与字幕改写分离：人工改写的 Caption 不改变原始转写缓存。
    let before = fs::read(&cache_path).unwrap();
    let rewritten = Caption {
        transcript_asset: None,
        id: Uuid::new_v4(),
        start_frame: 0,
        end_frame: 23,
        text: "人工改写字幕：今天讲三件事".into(),
        style: CaptionStyle::Subtitle,
        position: CaptionPosition::Bottom,
        color: CaptionColor::White,
        size: 100,
        highlight: None,
    };
    assert_ne!(rewritten.text, loaded.segments[0].text);
    assert_eq!(fs::read(&cache_path).unwrap(), before);
    let reloaded = transcribe::load_verified_transcript(&cache_path, &key)
        .await
        .expect("reload");
    assert_eq!(reloaded.segments[0].text, "我们今天");
    let envelope: Value = serde_json::from_slice(&before).unwrap();
    assert!(!envelope.to_string().contains("人工改写字幕"));
}

#[tokio::test]
async fn cache_identity_has_no_host_path_and_survives_relocation_without_collisions() {
    let temp = tempfile::tempdir().expect("tempdir");
    let source_a = temp.path().join("project-a").join("media").join("clip.mp4");
    fs::create_dir_all(source_a.parent().unwrap()).unwrap();
    let bytes = b"relocatable-media-bytes";
    fs::write(&source_a, bytes).unwrap();
    let binding = base_binding();
    let key_a = base_key(&source_a, &binding).await;
    let transcript = sample_transcript("whisper-cli", key_a.duration_ms);
    let cache_a = temp
        .path()
        .join("project-a")
        .join("cache")
        .join("asset.transcript.json");
    write_verified_transcript(&cache_a, &key_a, &transcript)
        .await
        .expect("write cache A");
    let cache_text = fs::read_to_string(&cache_a).unwrap();
    let host_a = source_a
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(
        !cache_text.contains(&host_a),
        "cache record must not contain host absolute path: {cache_text}"
    );
    assert!(!cache_text.contains("effective_source"));
    assert!(!cache_text.contains("project-a"));
    assert!(
        !cache_text.contains(temp.path().to_string_lossy().as_ref()),
        "cache record must not contain temp root"
    );

    // 搬迁：素材与缓存复制到另一目录/文件名，同一绑定与内容仍命中。
    let source_b = temp
        .path()
        .join("project-b")
        .join("media")
        .join("renamed-source.mp4");
    fs::create_dir_all(source_b.parent().unwrap()).unwrap();
    fs::write(&source_b, bytes).unwrap();
    let cache_b = temp
        .path()
        .join("project-b")
        .join("cache")
        .join("asset.transcript.json");
    fs::create_dir_all(cache_b.parent().unwrap()).unwrap();
    fs::write(&cache_b, fs::read(&cache_a).unwrap()).unwrap();
    let key_b = base_key(&source_b, &binding).await;
    assert_eq!(key_b, key_a, "relocated same content+binding must keep the same key");
    let loaded = transcribe::load_verified_transcript(&cache_b, &key_b)
        .await
        .expect("relocated cache must hit");
    assert_eq!(loaded, transcript);

    // 不同内容（同名或异名）不命中旧缓存。
    fs::write(&source_b, b"relocatable-media-v2").unwrap();
    let key_changed = base_key(&source_b, &binding).await;
    assert_ne!(key_changed, key_b);
    let error = transcribe::load_verified_transcript(&cache_b, &key_changed)
        .await
        .expect_err("changed content must miss");
    assert_eq!(error_code_of(&error), CacheErrorCode::IdentityMismatch);
    fs::write(&source_b, bytes).unwrap();

    // 同内容不同素材/映射不碰撞。
    let other_asset = Uuid::from_u128(0xaaaa_bbbb_cccc_dddd_eeee_ffff_0000_1111);
    let mut other_map = BTreeMap::new();
    other_map.insert("assetB".into(), other_asset);
    let other_binding = SourceBindingInput::new("assetB", other_map);
    let key_other = base_key(&source_b, &other_binding).await;
    assert_ne!(key_other, key_a);
    let error = transcribe::load_verified_transcript(&cache_b, &key_other)
        .await
        .expect_err("different mapping must not reuse old cache");
    assert_eq!(error_code_of(&error), CacheErrorCode::IdentityMismatch);
}

#[tokio::test]
async fn validation_enforces_ms_duration_parent_frames_and_language_without_overrejecting() {
    let temp = tempfile::tempdir().expect("tempdir");
    let media = temp.path().join("media.bin");
    fs::write(&media, b"media-boundary").unwrap();
    let binding = base_binding();
    let params = BTreeMap::new();
    let key = TranscriptCacheKey::build(
        &media,
        rate25(),
        25,
        "whisper-cli",
        "fake-model-v1",
        Some("zh"),
        &params,
        &binding,
    )
    .await
    .expect("key duration 1000ms");
    assert_eq!(key.duration_ms, 1_000);
    let cache_path = temp.path().join("cache").join("asset.transcript.json");
    let valid = sample_transcript("whisper-cli", 1_000);
    write_verified_transcript(&cache_path, &key, &valid)
        .await
        .expect("valid baseline");
    let good_bytes = fs::read(&cache_path).unwrap();

    // 段 end_ms 超出总时长 1000ms（复核反例 5000 > 1000）必须拒绝。
    let mut bad = valid.clone();
    bad.segments[0].end_ms = 5_000;
    let error = write_verified_transcript(&cache_path, &key, &bad)
        .await
        .expect_err("segment end_ms beyond duration");
    assert_eq!(error_code_of(&error), CacheErrorCode::Corrupt);
    assert!(error.message.contains("segment_ms_out_of_duration"), "{error}");
    assert_eq!(fs::read(&cache_path).unwrap(), good_bytes);

    // 词毫秒超父段与总时长（复核反例 9000..9500）。
    let mut bad = valid.clone();
    bad.segments[0].words = vec![TranscriptWord {
        word: "假".into(),
        start_ms: 9_000,
        end_ms: 9_500,
        start_frame: 0,
        end_frame: 1,
    }];
    let error = write_verified_transcript(&cache_path, &key, &bad)
        .await
        .expect_err("word ms outside parent and duration");
    assert_eq!(error_code_of(&error), CacheErrorCode::Corrupt);
    assert!(
        error.message.contains("word_ms_outside_parent_segment"),
        "{error}"
    );

    // 词在总时长内但超出父段必须拒绝。
    let mut parent_segment = valid.clone();
    parent_segment.segments[0].end_ms = 500;
    parent_segment.segments[0].end_frame = 13;
    parent_segment.segments[0].words = vec![TranscriptWord {
        word: "界外".into(),
        start_ms: 600,
        end_ms: 700,
        start_frame: 15,
        end_frame: 18,
    }];
    let error = write_verified_transcript(&cache_path, &key, &parent_segment)
        .await
        .expect_err("word ms outside parent only");
    assert_eq!(error_code_of(&error), CacheErrorCode::Corrupt);
    assert!(
        error.message.contains("word_ms_outside_parent_segment"),
        "{error}"
    );

    // 帧与毫秒投影不一致（段/词）必须拒绝。
    let mut bad_frame = valid.clone();
    bad_frame.segments[0].end_frame = 1;
    let error = write_verified_transcript(&cache_path, &key, &bad_frame)
        .await
        .expect_err("segment frame-ms mismatch");
    assert_eq!(error_code_of(&error), CacheErrorCode::Corrupt);
    assert!(error.message.contains("frame_ms_mismatch"), "{error}");

    let mut bad_word_frame = valid.clone();
    bad_word_frame.segments[0].words = vec![TranscriptWord {
        word: "错帧".into(),
        start_ms: 0,
        end_ms: 400,
        start_frame: 0,
        end_frame: 5,
    }];
    let error = write_verified_transcript(&cache_path, &key, &bad_word_frame)
        .await
        .expect_err("word frame-ms mismatch");
    assert_eq!(error_code_of(&error), CacheErrorCode::Corrupt);
    assert!(error.message.contains("frame_ms_mismatch"), "{error}");

    // 词帧落在父段帧外（即使毫秒与投影一致也被父段帧约束拒绝）。
    let mut parent_frame = valid.clone();
    parent_frame.segments[0].end_ms = 500;
    parent_frame.segments[0].end_frame = 13;
    parent_frame.segments[0].words = vec![TranscriptWord {
        word: "越帧".into(),
        start_ms: 480,
        end_ms: 500,
        start_frame: 12,
        end_frame: 14,
    }];
    let error = write_verified_transcript(&cache_path, &key, &parent_frame)
        .await
        .expect_err("word frame outside parent");
    assert_eq!(error_code_of(&error), CacheErrorCode::Corrupt);

    // 语言：固定请求语言与后端上报不一致拒绝；同主语言子标签与自动检测允许。
    let mut bad_language = valid.clone();
    bad_language.language = Some("en".into());
    let error = write_verified_transcript(&cache_path, &key, &bad_language)
        .await
        .expect_err("language mismatch");
    assert_eq!(error_code_of(&error), CacheErrorCode::Corrupt);
    assert!(error.message.contains("language_mismatch"), "{error}");

    let mut regional = valid.clone();
    regional.language = Some("zh-CN".into());
    write_verified_transcript(&cache_path, &key, &regional)
        .await
        .expect("same primary language subtag accepted");
    let auto_key = TranscriptCacheKey::build(
        &media,
        rate25(),
        25,
        "whisper-cli",
        "fake-model-v1",
        None,
        &params,
        &binding,
    )
    .await
    .unwrap();
    let auto_detected = Transcript {
        engine: "whisper-cli".into(),
        language: Some("en".into()),
        duration_ms: 1_000,
        segments: Vec::new(),
    };
    write_verified_transcript(&cache_path, &auto_key, &auto_detected)
        .await
        .expect("auto-detect key accepts reported language");

    // 合法边界：空转写、多段有序 span、无词段均允许。
    write_verified_transcript(&cache_path, &key, &valid)
        .await
        .unwrap();
    let empty = Transcript {
        engine: "whisper-cli".into(),
        language: Some("zh".into()),
        duration_ms: 1_000,
        segments: Vec::new(),
    };
    write_verified_transcript(&cache_path, &key, &empty)
        .await
        .expect("empty transcript valid");
    assert_eq!(
        transcribe::load_verified_transcript(&cache_path, &key)
            .await
            .unwrap(),
        empty
    );
    let multi = Transcript {
        engine: "whisper-cli".into(),
        language: Some("zh".into()),
        duration_ms: 1_000,
        segments: vec![
            TranscriptSegment {
                id: 1,
                start_ms: 0,
                end_ms: 500,
                start_frame: 0,
                end_frame: 13,
                text: "第一段".into(),
                words: Vec::new(),
            },
            TranscriptSegment {
                id: 2,
                start_ms: 500,
                end_ms: 1_000,
                start_frame: 13,
                end_frame: 25,
                text: "第二段".into(),
                words: Vec::new(),
            },
        ],
    };
    write_verified_transcript(&cache_path, &key, &multi)
        .await
        .expect("multi-segment valid");
    let loaded = transcribe::load_verified_transcript(&cache_path, &key)
        .await
        .unwrap();
    assert_eq!(loaded, multi);
    assert!(!loaded.has_complete_word_timings());
    assert_eq!(loaded.segments_without_word_timings(), vec![1, 2]);
}

#[cfg(unix)]
#[tokio::test]
async fn faster_whisper_local_model_directory_content_change_invalidates_cache_and_overshoot_is_clamped(
) {
    let backend = fake_backend("fw", "");
    let media_dir = backend.dir.join("media");
    fs::create_dir_all(&media_dir).unwrap();
    let media = media_dir.join("clip.mp4");
    fs::write(&media, b"fw-media").unwrap();
    let scratch = backend.dir.join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let cache = backend.dir.join("cache").join("asset.transcript.json");
    let binding = base_binding();

    let model_dir = backend.dir.join("fw-local-model-dir");
    fs::create_dir_all(model_dir.join("nested")).unwrap();
    let model_file = model_dir.join("nested").join("model.bin");
    fs::write(&model_file, b"model-v1").unwrap();
    let model_dir_text = model_dir.to_string_lossy().into_owned();

    let fw_count = backend.dir.join("fw-count.log");
    let fw_python = backend.dir.join("fake-fw-python");
    let fw_script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys
script = sys.argv[2] if len(sys.argv) > 2 else ""
if "find_spec" in script:
    print("1.0.0")
    sys.exit(0)
if "WhisperModel" in script:
    with open({count}, "a") as f:
        local = sys.argv[6] if len(sys.argv) > 6 else ""
        f.write(f"offline={{os.environ.get('HF_HUB_OFFLINE','')}}|transformers={{os.environ.get('TRANSFORMERS_OFFLINE','')}}|local={{local}}\n")
    print(json.dumps({{"language": "zh", "segments": [{{"start": 0, "end": 5.0, "text": "模型输出", "words": []}}]}}, ensure_ascii=False))
    sys.exit(0)
sys.exit(2)
"#,
        count = py_string(&fw_count),
    );
    write_executable(&fw_python, &fw_script);

    let config = LocalBackendConfig {
        python: Some(fw_python),
        whisper_cpp: None,
        openai_whisper: None,
        whisper_model: Some(model_dir_text.clone()),
        model_version_override: None,
        params: BTreeMap::new(),
    };
    let policy = TranscribePolicy::local_only();
    let cancel = CancellationToken::new();

    let first = run_fake(
        &backend, &config, &policy, &media, &cache, &scratch, &binding, None, false, 25, &cancel,
    )
    .await
    .expect("cold faster-whisper");
    assert_eq!(first.transcript.engine, "faster-whisper");
    // 后端输出 5s 超过素材 1000ms：解析截断到 1000ms/25 帧而非拒绝。
    assert_eq!(first.transcript.segments[0].end_ms, 1_000);
    assert_eq!(first.transcript.segments[0].end_frame, 25);
    assert_eq!(
        first.source,
        TranscribeSource::Fresh {
            cache_written: true,
            cache_error: None
        }
    );
    assert!(first.identity.key.model_version.starts_with("fw1.0.0:content:dir@"));
    assert!(
        !first.identity.key.model_version.contains(&model_dir_text),
        "model version must be content fingerprint without host path: {}",
        first.identity.key.model_version
    );
    assert_eq!(line_count(&fw_count), 1);
    let env_line = fs::read_to_string(&fw_count).unwrap();
    assert!(env_line.contains("offline=1|transformers=1|local=1"), "{env_line}");

    let second = run_fake(
        &backend, &config, &policy, &media, &cache, &scratch, &binding, None, false, 25, &cancel,
    )
    .await
    .expect("hot faster-whisper");
    assert_eq!(second.source, TranscribeSource::CacheHit);
    assert_eq!(line_count(&fw_count), 1);

    // 同名模型文件内容 v1 -> v2 必须改变 model_version 并缓存失效。
    fs::write(&model_file, b"model-v2-completely-different-bytes").unwrap();
    let updated = run_fake(
        &backend, &config, &policy, &media, &cache, &scratch, &binding, None, false, 25, &cancel,
    )
    .await
    .expect("model changed");
    assert!(matches!(updated.source, TranscribeSource::Fresh { .. }));
    assert_ne!(updated.identity.key.model_version, first.identity.key.model_version);
    assert_eq!(line_count(&fw_count), 2);
    let stored = fs::read_to_string(&cache).unwrap();
    assert!(
        !stored.contains(&model_dir_text),
        "cache record must not persist model host path"
    );
    assert!(!stored.contains("effective_source"));
}

#[tokio::test]
async fn cancellable_cache_write_and_stale_temp_cleanup_are_explicit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let media = temp.path().join("media.bin");
    fs::write(&media, b"media-cancel-write").unwrap();
    let binding = base_binding();
    let key = base_key(&media, &binding).await;
    let transcript = sample_transcript("whisper-cli", key.duration_ms);
    let cache = temp.path().join("cache").join("asset.transcript.json");

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let outcome = write_verified_transcript_cancellable(&cache, &key, &transcript, Some(&cancelled))
        .await
        .expect("cancelled write returns outcome");
    assert_eq!(outcome, CacheWriteOutcome::Cancelled);
    assert!(!cache.exists());

    write_verified_transcript(&cache, &key, &transcript)
        .await
        .expect("published write");
    let bytes = fs::read(&cache).unwrap();
    let mut other = transcript.clone();
    other.segments[0].text = "另一段原始稿".into();
    let outcome = write_verified_transcript_cancellable(&cache, &key, &other, Some(&cancelled))
        .await
        .expect("cancelled overwrite");
    assert_eq!(outcome, CacheWriteOutcome::Cancelled);
    assert_eq!(fs::read(&cache).unwrap(), bytes);

    let directory = cache.parent().unwrap();
    let stale = directory.join(".transcript-cache-stale");
    let fresh = directory.join(".transcript-cache-fresh");
    let keep = directory.join("keep.txt");
    fs::write(&stale, b"old").unwrap();
    fs::write(&fresh, b"new").unwrap();
    fs::write(&keep, b"other").unwrap();
    assert_eq!(
        cleanup_stale_cache_temps(directory, Duration::from_secs(3600))
            .await
            .unwrap(),
        0
    );
    assert!(stale.exists() && fresh.exists());
    assert_eq!(
        cleanup_stale_cache_temps(directory, Duration::ZERO)
            .await
            .unwrap(),
        2
    );
    assert!(!stale.exists());
    assert!(!fresh.exists());
    assert!(keep.exists());
    assert_eq!(fs::read(&cache).unwrap(), bytes);
}

#[tokio::test]
async fn caption_rewrite_through_project_plan_keeps_raw_transcript_cache_separate() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let store = Store::open(&data_dir).expect("store");
    let created = store.create("字幕分离".into()).await.expect("create project");
    let workspace = store.get(created.id).await.expect("workspace");

    let asset_id = Uuid::new_v4();
    let revision_id = Uuid::new_v4();
    let clip_id = Uuid::new_v4();
    let caption_id = Uuid::new_v4();
    workspace
        .update(|project| {
            project.rate = Some(rate25());
            project.assets = vec![Asset {
                id: asset_id,
                name: "clip".into(),
                extension: "mp4".into(),
                width: 1920,
                height: 1080,
                frames: 250,
                has_audio: true,
                cuts: Vec::new(),
                samples: Vec::new(),
                external_path: None,
                workspace_rel: None,
            }];
            project.revisions = vec![Revision {
                id: revision_id,
                number: 1,
                parent: None,
                actor: "user".into(),
                turn_id: Uuid::new_v4(),
                clips: vec![Clip {
                    id: clip_id,
                    asset_id,
                    in_frame: 0,
                    out_frame: 250,
                    start_frame: 0,
                    scale: 1.0,
                    focus_x: 50,
                    focus_y: 50,
                    speed: 1.0,
                    gain_db: 0.0,
                    transition_in: None,
                }],
                rate: rate25(),
                width: 1920,
                height: 1080,
                frames: 250,
                focus_frame: 0,
                mix: Mix {
                    source_gain_db: 0.0,
                    duck_music: false,
                    cues: Vec::new(),
                },
                overlays: Vec::new(),
                captions: vec![Caption {
                    transcript_asset: Some(asset_id),
                    id: caption_id,
                    start_frame: 0,
                    end_frame: 23,
                    text: "我们今天讲三个问题".into(),
                    style: CaptionStyle::Subtitle,
                    position: CaptionPosition::Bottom,
                    color: CaptionColor::White,
                    size: 100,
                    highlight: None,
                }],
            }];
            project.current = Some(revision_id);
            Ok(())
        })
        .await
        .expect("seed project");

    let asset = workspace.snapshot().await.asset(asset_id).unwrap().clone();
    let media = workspace.source_path(&asset);
    fs::create_dir_all(media.parent().unwrap()).unwrap();
    fs::write(&media, b"caption-project-media").unwrap();
    let binding = SourceBindingInput::for_asset(asset_id);
    let key = TranscriptCacheKey::build(
        &media,
        rate25(),
        250,
        "whisper-cli",
        "fake-model-v1",
        Some("zh"),
        &BTreeMap::new(),
        &binding,
    )
    .await
    .unwrap();
    let transcript = sample_transcript("whisper-cli", key.duration_ms);
    let cache_path = workspace.asset_transcript_path(asset_id);
    write_verified_transcript(&cache_path, &key, &transcript)
        .await
        .unwrap();
    let cache_before = fs::read(&cache_path).unwrap();

    let project = workspace.snapshot().await;
    let turn = Turn::new("改一行字幕".into(), None, Some("manual-user".into()));
    let edit: Edit = serde_json::from_value(json!({
        "expected_revision": "v1",
        "caption_ops": [{
            "op": "patch",
            "id": caption_id.to_string(),
            "text": "人工改写字幕：今天讲三件事"
        }]
    }))
    .expect("edit affordance");
    let planned = project::plan(&project, &turn, edit).expect("plan caption patch");
    assert_eq!(planned.captions.len(), 1);
    assert_eq!(planned.captions[0].text, "人工改写字幕：今天讲三件事");
    assert_eq!(planned.captions[0].transcript_asset, Some(asset_id));
    assert_eq!(planned.captions[0].id, caption_id);
    workspace
        .update(|project| {
            project.revisions.push(planned);
            project.current = Some(project.revisions.last().unwrap().id);
            Ok(())
        })
        .await
        .expect("persist caption revision");
    let project_after = workspace.snapshot().await;
    assert_eq!(
        project_after.current().unwrap().captions[0].text,
        "人工改写字幕：今天讲三件事"
    );
    assert_eq!(fs::read(&cache_path).unwrap(), cache_before);
    let reloaded = transcribe::load_verified_transcript(&cache_path, &key)
        .await
        .expect("raw transcript still trusted");
    assert_eq!(reloaded.segments[0].text, "我们今天讲三个问题");
    assert_eq!(reloaded.language.as_deref(), Some("zh"));
    assert!(!reloaded.has_complete_word_timings());
    assert_eq!(reloaded.segments_without_word_timings(), vec![1]);
    let envelope: Value = serde_json::from_slice(&cache_before).unwrap();
    assert!(
        !envelope
            .to_string()
            .contains("人工改写字幕：今天讲三件事")
    );
}
