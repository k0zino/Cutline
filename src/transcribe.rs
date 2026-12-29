//! Speech-to-text transcription with frame-exact timestamps and per-asset caching.
//! Supports local faster-whisper, whisper-cli (whisper.cpp), OpenAI whisper CLI,
//! and an explicitly opted-in OpenAI-compatible `/v1/audio/transcriptions` API.
//!
//! C01 adds an identity-validated cache path (`src/transcribe/cache.rs`), an
//! explicit local policy that blocks uninformed cloud calls or model downloads,
//! and structured failures for missing local backends/models. Existing public
//! `Transcript` shapes and the legacy `load_cached` / `transcribe` signatures
//! remain compatible.
use std::{
    collections::BTreeMap,
    env, fmt,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    agent::Provider,
    media::{Engines, path_arg},
    platform,
    time::Rate,
};

pub mod cache;

pub use cache::{
    CacheError, CacheErrorCode, CacheReadPolicy, CacheWriteOutcome, SourceBindingInput,
    TranscriptCacheKey, cleanup_stale_cache_temps, invalidate_transcript_cache,
    load_verified_transcript, write_verified_transcript,
    write_verified_transcript_cancellable,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptWord {
    pub word: String,
    pub start_ms: u32,
    pub end_ms: u32,
    pub start_frame: i64,
    pub end_frame: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub id: usize,
    pub start_ms: u32,
    pub end_ms: u32,
    pub start_frame: i64,
    pub end_frame: i64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<TranscriptWord>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transcript {
    pub engine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub duration_ms: u32,
    pub segments: Vec<TranscriptSegment>,
}

impl TranscriptSegment {
    /// Word timings are only present when the backend supplied them; callers
    /// must not synthesize boundaries from segment text when this is false.
    pub fn has_word_timings(&self) -> bool {
        !self.words.is_empty()
    }
}

impl Transcript {
    /// True only when every segment carries backend-supplied word timings.
    /// Empty transcripts return false instead of implying precision.
    pub fn has_complete_word_timings(&self) -> bool {
        !self.segments.is_empty() && self.segments.iter().all(TranscriptSegment::has_word_timings)
    }

    /// Segment IDs without word timings. Downstream index builders must keep
    /// these sentence-level and never fabricate per-word boundaries.
    pub fn segments_without_word_timings(&self) -> Vec<usize> {
        self.segments
            .iter()
            .filter(|segment| segment.words.is_empty())
            .map(|segment| segment.id)
            .collect()
    }
}

/// Legacy compatibility loader for old projects and existing display/subtitle
/// call sites. Accepts a legacy bare `Transcript` JSON or a complete new cache
/// envelope, but never returns a corrupt/incomplete envelope. Trusted index
/// inputs must use [`load_verified_transcript`] with an identity key instead.
pub async fn load_cached(cache_path: &Path) -> Option<Transcript> {
    cache::load_compat_transcript(cache_path).await
}

/// Explicit transcription policy. The default (`local_only`) forbids cloud
/// calls and model downloads; both require deliberate opt-in by the caller.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TranscribePolicy {
    pub allow_cloud: bool,
    pub allow_model_download: bool,
}

impl Default for TranscribePolicy {
    fn default() -> Self {
        Self {
            allow_cloud: false,
            allow_model_download: false,
        }
    }
}

impl TranscribePolicy {
    pub fn local_only() -> Self {
        Self::default()
    }

    pub fn explicit_cloud() -> Self {
        Self {
            allow_cloud: true,
            allow_model_download: false,
        }
    }
}

/// Explicit local backend configuration. `from_env` preserves the existing
/// environment-variable discovery (`CUTLINE_PYTHON`, `CUTLINE_WHISPER_CLI`,
/// `CUTLINE_WHISPER_BIN`, `CUTLINE_WHISPER_MODEL`, `CUTLINE_WHISPER_MODEL_VERSION`);
/// tests can construct a deterministic configuration with controlled process
/// doubles instead of mutating process-global environment variables.
#[derive(Clone, Debug, Default)]
pub struct LocalBackendConfig {
    pub python: Option<PathBuf>,
    pub whisper_cpp: Option<PathBuf>,
    pub openai_whisper: Option<PathBuf>,
    pub whisper_model: Option<String>,
    pub model_version_override: Option<String>,
    pub params: BTreeMap<String, String>,
}

impl LocalBackendConfig {
    pub fn from_env() -> Self {
        Self {
            python: platform::find_executable(
                "CUTLINE_PYTHON",
                &["python3", "python", "python.exe"],
            ),
            whisper_cpp: platform::find_executable(
                "CUTLINE_WHISPER_CLI",
                &["whisper-cli", "whisper-cli.exe"],
            ),
            openai_whisper: platform::find_executable(
                "CUTLINE_WHISPER_BIN",
                &["whisper", "whisper.exe"],
            ),
            whisper_model: env::var("CUTLINE_WHISPER_MODEL")
                .ok()
                .filter(|value| !value.trim().is_empty()),
            model_version_override: env::var("CUTLINE_WHISPER_MODEL_VERSION")
                .ok()
                .filter(|value| !value.trim().is_empty()),
            params: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscribeErrorCode {
    LocalBackendUnavailable,
    LocalModelUnavailable,
    CloudUnavailable,
    Cancelled,
    SourceUnreadable,
    CacheIdentityInvalid,
    AudioExtractionFailed,
    BackendFailed,
    InvalidBackendResult,
    InvalidRequest,
}

impl TranscribeErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalBackendUnavailable => "local_backend_unavailable",
            Self::LocalModelUnavailable => "local_model_unavailable",
            Self::CloudUnavailable => "cloud_unavailable",
            Self::Cancelled => "cancelled",
            Self::SourceUnreadable => "source_unreadable",
            Self::CacheIdentityInvalid => "invalid_cache_identity",
            Self::AudioExtractionFailed => "audio_extraction_failed",
            Self::BackendFailed => "backend_failed",
            Self::InvalidBackendResult => "invalid_backend_result",
            Self::InvalidRequest => "invalid_request",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscribeError {
    pub code: TranscribeErrorCode,
    pub message: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub details: BTreeMap<String, String>,
}

impl TranscribeError {
    fn new(code: TranscribeErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: matches!(
                code,
                TranscribeErrorCode::BackendFailed
                    | TranscribeErrorCode::AudioExtractionFailed
                    | TranscribeErrorCode::SourceUnreadable
            ),
            details: BTreeMap::new(),
        }
    }

    fn with_detail(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.details.insert(key.into(), value.into());
        self
    }

    fn cancelled() -> Self {
        Self::new(TranscribeErrorCode::Cancelled, "本次语音转写已取消，未写入缓存")
    }
}

impl fmt::Display for TranscribeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for TranscribeError {}

/// Where a successful transcription result came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscribeSource {
    CacheHit,
    Fresh {
        cache_written: bool,
        cache_error: Option<CacheErrorCode>,
    },
}

#[derive(Clone, Debug)]
pub struct TranscribeOutcome {
    pub transcript: Transcript,
    pub identity: TranscriptIdentity,
    pub source: TranscribeSource,
}

#[derive(Clone, Debug)]
enum BackendKind {
    FasterWhisper {
        python: PathBuf,
        model: String,
    },
    WhisperCpp {
        bin: PathBuf,
        model_path: PathBuf,
    },
    WhisperCli {
        bin: PathBuf,
        model: String,
    },
    Cloud,
}

#[derive(Clone, Debug)]
struct ResolvedBackend {
    kind: BackendKind,
    engine: String,
    model_version: String,
    params: BTreeMap<String, String>,
}

/// Resolved cache identity (key + selected local/explicit backend). Speech
/// index builders should resolve the identity, then call
/// [`TranscriptIdentity::load_verified`] to read only trusted cached input.
#[derive(Clone, Debug)]
pub struct TranscriptIdentity {
    pub key: TranscriptCacheKey,
    backend: ResolvedBackend,
}

impl TranscriptIdentity {
    #[allow(clippy::too_many_arguments)]
    pub async fn resolve(
        effective_source: &Path,
        rate: Rate,
        total_frames: i64,
        language: Option<&str>,
        binding: &SourceBindingInput,
        policy: &TranscribePolicy,
        config: &LocalBackendConfig,
        provider: Option<&Provider>,
        cancel: &CancellationToken,
    ) -> Result<Self, TranscribeError> {
        if cancel.is_cancelled() {
            return Err(TranscribeError::cancelled());
        }
        let backend = select_backend(config, policy, provider, cancel).await?;
        if cancel.is_cancelled() {
            return Err(TranscribeError::cancelled());
        }
        let key = TranscriptCacheKey::build(
            effective_source,
            rate,
            total_frames,
            &backend.engine,
            &backend.model_version,
            language,
            &backend.params,
            binding,
        )
        .await
        .map_err(|error| match error.code {
            CacheErrorCode::SourceUnreadable => {
                TranscribeError::new(TranscribeErrorCode::SourceUnreadable, error.message)
            }
            _ => TranscribeError::new(TranscribeErrorCode::CacheIdentityInvalid, error.message),
        })?;
        Ok(Self { key, backend })
    }

    pub fn key(&self) -> &TranscriptCacheKey {
        &self.key
    }

    /// Read a verified cache entry for this exact identity. Missing, legacy,
    /// incomplete, corrupt or mismatched caches return a structured error.
    pub async fn load_verified(&self, cache_path: &Path) -> Result<Transcript, CacheError> {
        cache::load_verified_transcript(cache_path, &self.key).await
    }

    pub async fn load_verified_with_policy(
        &self,
        cache_path: &Path,
        policy: CacheReadPolicy,
    ) -> Result<Transcript, CacheError> {
        cache::load_verified_transcript_with_policy(cache_path, &self.key, policy).await
    }
}

pub struct TranscribeRequest<'a> {
    pub effective_source: &'a Path,
    pub cache_path: &'a Path,
    pub scratch: &'a Path,
    pub rate: Rate,
    pub total_frames: i64,
    pub language: Option<&'a str>,
    pub force: bool,
    pub binding: &'a SourceBindingInput,
    pub policy: &'a TranscribePolicy,
    pub config: &'a LocalBackendConfig,
    pub cancel: &'a CancellationToken,
}

/// Identity-aware transcription entry point. Cache hits and fresh analysis
/// share the same explicit policy/config; force bypasses only the cache read.
pub async fn transcribe_request(
    engines: &Engines,
    provider: &Provider,
    request: TranscribeRequest<'_>,
) -> Result<TranscribeOutcome, TranscribeError> {
    if request.cancel.is_cancelled() {
        return Err(TranscribeError::cancelled());
    }
    let identity = TranscriptIdentity::resolve(
        request.effective_source,
        request.rate,
        request.total_frames,
        request.language,
        request.binding,
        request.policy,
        request.config,
        Some(provider),
        request.cancel,
    )
    .await?;
    if request.cancel.is_cancelled() {
        return Err(TranscribeError::cancelled());
    }

    if !request.force {
        match cache::load_verified_transcript(request.cache_path, &identity.key).await {
            Ok(transcript) => {
                return Ok(TranscribeOutcome {
                    transcript,
                    identity,
                    source: TranscribeSource::CacheHit,
                });
            }
            Err(_) => {
                // Missing, legacy, corrupt, incomplete or identity-mismatched
                // entries are all misses. The previous file is left untouched
                // until a fresh complete result is atomically persisted.
            }
        }
    }
    if request.cancel.is_cancelled() {
        return Err(TranscribeError::cancelled());
    }

    let temp = tempfile::Builder::new()
        .prefix(".asr-")
        .tempdir_in(request.scratch)
        .map_err(|error| {
            TranscribeError::new(
                TranscribeErrorCode::AudioExtractionFailed,
                format!("无法创建转写临时目录：{error}"),
            )
            .with_detail("stage", "scratch")
        })?;
    let wav = temp.path().join("audio.wav");
    let input_arg = arg_path(request.effective_source)?;
    let wav_arg = arg_path(&wav)?;
    let args: Vec<String> = vec![
        "-hide_banner".into(),
        "-v".into(),
        "error".into(),
        "-y".into(),
        "-nostdin".into(),
        "-i".into(),
        input_arg,
        "-map".into(),
        "0:a:0".into(),
        "-vn".into(),
        "-sn".into(),
        "-dn".into(),
        "-ar".into(),
        "16000".into(),
        "-ac".into(),
        "1".into(),
        "-c:a".into(),
        "pcm_s16le".into(),
        wav_arg,
    ];
    let extracted = run_command(
        &engines.ffmpeg,
        &args,
        Duration::from_secs(120),
        request.cancel,
        &[],
    )
    .await
    .map_err(|failure| {
        map_command_failure(
            failure,
            TranscribeErrorCode::AudioExtractionFailed,
            "无法提取音频轨进行转写（请确认素材包含原声）",
        )
    })?;
    if !extracted.status.success() {
        return Err(TranscribeError::new(
            TranscribeErrorCode::AudioExtractionFailed,
            format!(
                "无法提取音频轨进行转写（请确认素材包含原声）：{}",
                stderr_tail(&extracted.stderr)
            ),
        )
        .with_detail("stage", "ffmpeg"));
    }
    if request.cancel.is_cancelled() {
        return Err(TranscribeError::cancelled());
    }

    let duration_ms = identity.key.duration_ms;
    let transcript = match &identity.backend.kind {
        BackendKind::FasterWhisper { python, model } => {
            run_faster_whisper(
                python,
                &wav,
                model,
                request.language,
                duration_ms,
                request.rate,
                request.total_frames,
                request.policy,
                request.cancel,
            )
            .await?
        }
        BackendKind::WhisperCpp { bin, model_path } => {
            run_whisper_cpp(
                bin,
                model_path,
                &wav,
                temp.path(),
                request.language,
                duration_ms,
                request.rate,
                request.total_frames,
                request.cancel,
            )
            .await?
        }
        BackendKind::WhisperCli { bin, model } => {
            run_whisper_cli(
                bin,
                model,
                &wav,
                temp.path(),
                request.language,
                duration_ms,
                request.rate,
                request.total_frames,
                request.cancel,
            )
            .await?
        }
        BackendKind::Cloud => {
            run_cloud(
                provider,
                &engines.ffmpeg,
                &wav,
                temp.path(),
                request.language,
                duration_ms,
                request.rate,
                request.total_frames,
                request.cancel,
            )
            .await?
        }
    };

    if request.cancel.is_cancelled() {
        return Err(TranscribeError::cancelled());
    }
    if let Err(error) = cache::validate_transcript(&identity.key, &transcript) {
        return Err(TranscribeError::new(
            TranscribeErrorCode::InvalidBackendResult,
            format!("转写结果校验失败：{}", error.message),
        ));
    }
    if request.cancel.is_cancelled() {
        return Err(TranscribeError::cancelled());
    }
    // The atomic cache persist is the protected commit point for cache write:
    // cancellation before persist removes the temp file and returns cancelled;
    // after a successful persist the complete cache stays and is reported.
    match cache::write_verified_transcript_cancellable(
        request.cache_path,
        &identity.key,
        &transcript,
        Some(request.cancel),
    )
    .await
    {
        Ok(CacheWriteOutcome::Cancelled) => Err(TranscribeError::cancelled()),
        Ok(CacheWriteOutcome::Published) => Ok(TranscribeOutcome {
            transcript,
            identity,
            source: TranscribeSource::Fresh {
                cache_written: true,
                cache_error: None,
            },
        }),
        Err(error) => Ok(TranscribeOutcome {
            transcript,
            identity,
            source: TranscribeSource::Fresh {
                cache_written: false,
                cache_error: Some(error.code),
            },
        }),
    }
}

/// Legacy wrapper preserved for existing callers (`src/agent.rs`,
/// `src/api.rs`). It now uses the explicit local-only policy and identity-aware
/// cache key; legacy identity-less cache files are not trusted by this path.
/// Cloud fallback or model download requires an explicit caller using
/// [`TranscribePolicy`] / [`transcribe_request`].
pub async fn transcribe(
    engines: &Engines,
    provider: &Provider,
    media_path: &Path,
    cache_path: &Path,
    scratch: &Path,
    rate: Rate,
    total_frames: i64,
    language: Option<&str>,
    force: bool,
) -> anyhow::Result<Transcript> {
    let config = LocalBackendConfig::from_env();
    let policy = TranscribePolicy::local_only();
    let binding = default_source_binding(cache_path);
    let cancel = CancellationToken::new();
    let request = TranscribeRequest {
        effective_source: media_path,
        cache_path,
        scratch,
        rate,
        total_frames,
        language,
        force,
        binding: &binding,
        policy: &policy,
        config: &config,
        cancel: &cancel,
    };
    transcribe_request(engines, provider, request)
        .await
        .map(|outcome| outcome.transcript)
        .map_err(anyhow::Error::new)
}

fn default_source_binding(cache_path: &Path) -> SourceBindingInput {
    if let Some(stem) = cache_path.file_stem().and_then(|stem| stem.to_str())
        && let Some(raw_id) = stem.strip_suffix(".transcript")
        && let Ok(asset_id) = uuid::Uuid::parse_str(raw_id)
    {
        return SourceBindingInput::for_asset(asset_id);
    }
    if let Some(parent) = cache_path
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        && let Ok(revision_id) = uuid::Uuid::parse_str(parent)
    {
        return SourceBindingInput::new(format!("revision:{revision_id}"), BTreeMap::new());
    }
    SourceBindingInput::new(
        cache_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("transcript")
            .to_owned(),
        BTreeMap::new(),
    )
}

fn default_params() -> BTreeMap<String, String> {
    let mut params = BTreeMap::new();
    params.insert("audio_sample_rate".into(), "16000".into());
    params.insert("audio_channels".into(), "1".into());
    params.insert("audio_codec".into(), "pcm_s16le".into());
    params
}

fn model_is_path_like(model: &str) -> bool {
    Path::new(model).is_absolute() || model.contains('/') || model.contains('\\')
}

fn model_label(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("model")
        .chars()
        .filter(|ch| !ch.is_control())
        .take(64)
        .collect::<String>()
}

async fn model_content_version(path: &Path) -> Result<String, TranscribeError> {
    let source = path.to_path_buf();
    let fingerprint = tokio::task::spawn_blocking(move || cache::fingerprint_model_path(&source))
        .await
        .map_err(|error| {
            TranscribeError::new(
                TranscribeErrorCode::LocalModelUnavailable,
                format!("计算本地模型内容指纹任务失败：{error}"),
            )
            .with_detail("model", model_label(path))
        })?
        .map_err(|error| {
            TranscribeError::new(
                TranscribeErrorCode::LocalModelUnavailable,
                format!("无法读取本地模型内容指纹：{}", error.message),
            )
            .with_detail("model", model_label(path))
        })?;
    Ok(format!("content:{fingerprint}"))
}

fn missing_local_model(model: &str) -> TranscribeError {
    let label = model_label(Path::new(model));
    TranscribeError::new(
        TranscribeErrorCode::LocalModelUnavailable,
        "指定的本地模型路径不存在；本地策略禁止自动下载",
    )
    .with_detail("model", if label.is_empty() { "model".into() } else { label })
    .with_detail("download_allowed", "false")
}

async fn select_backend(
    config: &LocalBackendConfig,
    policy: &TranscribePolicy,
    provider: Option<&Provider>,
    cancel: &CancellationToken,
) -> Result<ResolvedBackend, TranscribeError> {
    let override_version = config
        .model_version_override
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let mut missing_models = Vec::new();
    let mut saw_local_binary = false;

    if let Some(python) = config.python.as_ref() {
        saw_local_binary = true;
        if let Some(version) = probe_faster_whisper(python, cancel).await? {
            let model = config
                .whisper_model
                .clone()
                .unwrap_or_else(|| "small".into());
            let model_version = if let Some(override_value) = override_version {
                override_value.to_owned()
            } else {
                let model_path = Path::new(&model);
                if model_path.exists() {
                    format!("fw{version}:{}", model_content_version(model_path).await?)
                } else if model_is_path_like(&model) {
                    return Err(missing_local_model(&model));
                } else {
                    format!("{model}@fw-{version}")
                }
            };
            let mut params = default_params();
            params.insert("backend".into(), "faster-whisper".into());
            params.insert("word_timestamps".into(), "true".into());
            params.insert("vad_filter".into(), "true".into());
            params.insert("device".into(), "auto".into());
            params.insert("compute_type".into(), "int8".into());
            params.extend(config.params.clone());
            return Ok(ResolvedBackend {
                kind: BackendKind::FasterWhisper {
                    python: python.clone(),
                    model,
                },
                engine: "faster-whisper".into(),
                model_version,
                params,
            });
        }
    }

    if let Some(bin) = config.whisper_cpp.as_ref() {
        saw_local_binary = true;
        match config.whisper_model.as_deref().map(Path::new) {
            Some(model_path) if model_path.is_file() => {
                let model_version = if let Some(override_value) = override_version {
                    override_value.to_owned()
                } else {
                    model_content_version(model_path).await?
                };
                let mut params = default_params();
                params.insert("backend".into(), "whisper-cpp".into());
                params.insert("output_format".into(), "json".into());
                params.extend(config.params.clone());
                return Ok(ResolvedBackend {
                    kind: BackendKind::WhisperCpp {
                        bin: bin.clone(),
                        model_path: model_path.to_path_buf(),
                    },
                    engine: "whisper-cli".into(),
                    model_version,
                    params,
                });
            }
            _ => missing_models.push("whisper-cpp:model_file".into()),
        }
    }

    if let Some(bin) = config.openai_whisper.as_ref() {
        saw_local_binary = true;
        let model = config
            .whisper_model
            .clone()
            .unwrap_or_else(|| "small".into());
        let local_model = Path::new(&model)
            .is_file()
            .then(|| Path::new(&model).to_path_buf());
        if local_model.is_some() || policy.allow_model_download {
            if local_model.is_none() && model_is_path_like(&model) {
                return Err(missing_local_model(&model));
            }
            let model_version = if let Some(override_value) = override_version {
                override_value.to_owned()
            } else if let Some(path) = local_model.as_deref() {
                model_content_version(path).await?
            } else {
                model.clone()
            };
            let mut params = default_params();
            params.insert("backend".into(), "whisper-cli".into());
            params.insert("word_timestamps".into(), "true".into());
            params.insert("output_format".into(), "json".into());
            params.extend(config.params.clone());
            return Ok(ResolvedBackend {
                kind: BackendKind::WhisperCli {
                    bin: bin.clone(),
                    model,
                },
                engine: "whisper".into(),
                model_version,
                params,
            });
        }
        missing_models.push(format!("whisper-cli:model:{model}"));
    }

    if policy.allow_cloud {
        if let Some(provider) = provider
            && provider.ready()
        {
            let model = env::var("CUTLINE_ASR_MODEL")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "whisper-1".into());
            let model_version = override_version
                .map(str::to_owned)
                .unwrap_or_else(|| model.clone());
            let mut params = default_params();
            params.insert("backend".into(), "cloud-asr".into());
            params.insert("endpoint_origin".into(), provider.origin());
            params.insert("response_format".into(), "verbose_json".into());
            params.insert("timestamp_granularities".into(), "segment,word".into());
            params.extend(config.params.clone());
            return Ok(ResolvedBackend {
                kind: BackendKind::Cloud,
                engine: "cloud-asr".into(),
                model_version,
                params,
            });
        }
        return Err(TranscribeError::new(
            TranscribeErrorCode::CloudUnavailable,
            "已显式允许云端转写，但未配置可用 API 密钥或服务地址",
        )
        .with_detail("cloud_allowed", "true")
        .with_detail(
            "local_backends",
            if saw_local_binary { "present_but_unusable" } else { "none" },
        ));
    }

    if !missing_models.is_empty() {
        return Err(TranscribeError::new(
            TranscribeErrorCode::LocalModelUnavailable,
            "检测到本机转写程序，但缺少可用本地模型；本地策略禁止自动下载或安装",
        )
        .with_detail("missing", missing_models.join(","))
        .with_detail(
            "download_allowed",
            policy.allow_model_download.to_string(),
        )
        .with_detail("cloud_allowed", policy.allow_cloud.to_string()));
    }

    Err(TranscribeError::new(
        TranscribeErrorCode::LocalBackendUnavailable,
        "未检测到可用的本机语音转写引擎，且当前策略只允许本地分析；不会调用云端或下载模型",
    )
    .with_detail(
        "local_backends",
        if saw_local_binary { "present_but_unusable" } else { "none" },
    )
    .with_detail(
        "download_allowed",
        policy.allow_model_download.to_string(),
    )
    .with_detail("cloud_allowed", policy.allow_cloud.to_string()))
}

enum CommandFailure {
    Cancelled,
    Spawn(String),
    TimedOut(String),
}

async fn run_command(
    program: &Path,
    args: &[String],
    limit: Duration,
    cancel: &CancellationToken,
    envs: &[(&str, &str)],
) -> Result<std::process::Output, CommandFailure> {
    if cancel.is_cancelled() {
        return Err(CommandFailure::Cancelled);
    }
    let name = program
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("process")
        .to_owned();
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .env_remove("OPENAI_API_KEY");
    for (key, value) in envs {
        command.env(key, value);
    }
    platform::configure_background_command(&mut command);
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(CommandFailure::Cancelled),
        result = tokio::time::timeout(limit, command.output()) => result,
    };
    match result {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(error)) => Err(CommandFailure::Spawn(format!("无法启动 {name}：{error}"))),
        Err(_) => Err(CommandFailure::TimedOut(format!("{name} 执行超时"))),
    }
}

fn map_command_failure(
    failure: CommandFailure,
    code: TranscribeErrorCode,
    prefix: &str,
) -> TranscribeError {
    match failure {
        CommandFailure::Cancelled => TranscribeError::cancelled(),
        CommandFailure::Spawn(message) | CommandFailure::TimedOut(message) => {
            TranscribeError::new(code, format!("{prefix}：{message}"))
        }
    }
}

fn arg_path(path: &Path) -> Result<String, TranscribeError> {
    let value = path_arg(path).map_err(|error| {
        TranscribeError::new(
            TranscribeErrorCode::InvalidRequest,
            error.to_string(),
        )
    })?;
    Ok(value.to_owned())
}

fn stderr_tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let joined = text
        .lines()
        .rev()
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    joined.chars().take(400).collect()
}

async fn probe_faster_whisper(
    python: &Path,
    cancel: &CancellationToken,
) -> Result<Option<String>, TranscribeError> {
    let script = "import importlib.util, sys\nif importlib.util.find_spec('faster_whisper') is None:\n    sys.exit(1)\ntry:\n    import importlib.metadata as m\n    print(m.version('faster-whisper'))\nexcept Exception:\n    print('')\n";
    let args = vec!["-c".to_owned(), script.to_owned()];
    match run_command(python, &args, Duration::from_secs(5), cancel, &[]).await {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            Ok(Some(if version.is_empty() {
                "unknown".into()
            } else {
                version
            }))
        }
        Ok(_) => Ok(None),
        Err(CommandFailure::Cancelled) => Err(TranscribeError::cancelled()),
        Err(_) => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_faster_whisper(
    python: &Path,
    wav: &Path,
    model: &str,
    language: Option<&str>,
    duration_ms: u32,
    rate: Rate,
    total_frames: i64,
    policy: &TranscribePolicy,
    cancel: &CancellationToken,
) -> Result<Transcript, TranscribeError> {
    let local_only = !policy.allow_model_download;
    let script = r#"
import json, sys
try:
    from faster_whisper import WhisperModel
    wav, model_name, lang, local_only = sys.argv[1], sys.argv[2], (sys.argv[3] or None), sys.argv[4] == "1"
    kwargs = {"device": "auto", "compute_type": "int8"}
    if local_only:
        kwargs["local_files_only"] = True
    try:
        model = WhisperModel(model_name, **kwargs)
    except TypeError:
        if local_only:
            print(json.dumps({"__cutline_error": "local_model_unavailable", "detail": "faster-whisper 版本不支持 local_files_only"}, ensure_ascii=False))
            sys.exit(0)
        model = WhisperModel(model_name, device="auto", compute_type="int8")
    segs, info = model.transcribe(wav, language=lang, word_timestamps=True, vad_filter=True)
    out = {"language": getattr(info, "language", None), "segments": []}
    for s in segs:
        words = [{"word": w.word, "start": w.start, "end": w.end} for w in (s.words or [])]
        out["segments"].append({"start": s.start, "end": s.end, "text": s.text, "words": words})
    print(json.dumps(out, ensure_ascii=False))
except Exception as exc:
    detail = str(exc)[:400]
    lowered = detail.lower()
    local_missing = local_only and any(token in lowered for token in ("local_files_only", "offline", "localentry", "not found", "cannot find", "no such file"))
    kind = "local_model_unavailable" if local_missing else "backend_failed"
    print(json.dumps({"__cutline_error": kind, "detail": detail}, ensure_ascii=False))
"#;
    let args = vec![
        "-c".to_owned(),
        script.to_owned(),
        arg_path(wav)?,
        model.to_owned(),
        language.unwrap_or("").to_owned(),
        if local_only { "1" } else { "0" }.to_owned(),
    ];
    let offline = [
        ("HF_HUB_OFFLINE", "1"),
        ("TRANSFORMERS_OFFLINE", "1"),
        ("HF_DATASETS_OFFLINE", "1"),
    ];
    let envs: &[(&str, &str)] = if local_only { &offline } else { &[] };
    let output = run_command(python, &args, Duration::from_secs(600), cancel, envs)
        .await
        .map_err(|failure| {
            map_command_failure(
                failure,
                TranscribeErrorCode::BackendFailed,
                "faster-whisper 转写失败",
            )
        })?;
    if !output.status.success() {
        return Err(TranscribeError::new(
            TranscribeErrorCode::BackendFailed,
            format!("faster-whisper 转写失败：{}", stderr_tail(&output.stderr)),
        )
        .with_detail("backend", "faster-whisper"));
    }
    let raw: Value = serde_json::from_slice(&output.stdout).map_err(|_| {
        TranscribeError::new(
            TranscribeErrorCode::BackendFailed,
            "faster-whisper 没有返回有效 JSON",
        )
        .with_detail("backend", "faster-whisper")
    })?;
    if let Some(kind) = raw.get("__cutline_error").and_then(Value::as_str) {
        let detail = raw.get("detail").and_then(Value::as_str).unwrap_or("");
        if kind == "local_model_unavailable" {
            return Err(TranscribeError::new(
                TranscribeErrorCode::LocalModelUnavailable,
                "faster-whisper 所需本地模型不可用；本地策略禁止自动下载",
            )
            .with_detail("backend", "faster-whisper")
            .with_detail("model", model)
            .with_detail("download_allowed", policy.allow_model_download.to_string())
            .with_detail("detail", detail));
        }
        return Err(TranscribeError::new(
            TranscribeErrorCode::BackendFailed,
            format!("faster-whisper 转写失败：{detail}"),
        )
        .with_detail("backend", "faster-whisper"));
    }
    Ok(parse_segments_json(
        "faster-whisper",
        &raw,
        rate,
        total_frames,
        duration_ms,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn run_whisper_cpp(
    bin: &Path,
    model_path: &Path,
    wav: &Path,
    out_dir: &Path,
    language: Option<&str>,
    duration_ms: u32,
    rate: Rate,
    total_frames: i64,
    cancel: &CancellationToken,
) -> Result<Transcript, TranscribeError> {
    let prefix = out_dir.join("wcpp");
    let mut args = vec![
        "-m".to_owned(),
        arg_path(model_path)?,
        "-f".to_owned(),
        arg_path(wav)?,
        "-oj".to_owned(),
        "-of".to_owned(),
        arg_path(&prefix)?,
    ];
    if let Some(language) = language.map(str::trim).filter(|value| !value.is_empty()) {
        args.extend(["-l".to_owned(), language.to_owned()]);
    } else {
        args.extend(["-l".to_owned(), "auto".to_owned()]);
    }
    let output = run_command(bin, &args, Duration::from_secs(600), cancel, &[])
        .await
        .map_err(|failure| {
            map_command_failure(
                failure,
                TranscribeErrorCode::BackendFailed,
                "whisper-cli 转写失败",
            )
        })?;
    if !output.status.success() {
        return Err(TranscribeError::new(
            TranscribeErrorCode::BackendFailed,
            format!("whisper-cli 转写失败：{}", stderr_tail(&output.stderr)),
        )
        .with_detail("backend", "whisper-cli"));
    }
    let json_path = out_dir.join("wcpp.json");
    let bytes = tokio::fs::read(&json_path).await.map_err(|error| {
        TranscribeError::new(
            TranscribeErrorCode::BackendFailed,
            format!("无法读取 whisper-cli 输出：{error}"),
        )
        .with_detail("backend", "whisper-cli")
    })?;
    let raw: Value = serde_json::from_slice(&bytes).map_err(|_| {
        TranscribeError::new(
            TranscribeErrorCode::BackendFailed,
            "whisper-cli 返回了无效 JSON",
        )
        .with_detail("backend", "whisper-cli")
    })?;
    let language = raw["result"]["language"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let mut segments = Vec::new();
    for item in raw["transcription"].as_array().into_iter().flatten() {
        let start_s = item["offsets"]["from"].as_f64().unwrap_or(0.0) / 1000.0;
        let end_s = item["offsets"]["to"]
            .as_f64()
            .unwrap_or(start_s * 1000.0)
            / 1000.0;
        let text = item["text"].as_str().unwrap_or_default().to_owned();
        if let Some(segment) = build_segment(
            segments.len() + 1,
            start_s,
            end_s,
            text,
            Vec::new(),
            rate,
            total_frames,
            duration_ms,
        ) {
            segments.push(segment);
        }
    }
    Ok(Transcript {
        engine: "whisper-cli".into(),
        language,
        duration_ms,
        segments,
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_whisper_cli(
    bin: &Path,
    model: &str,
    wav: &Path,
    out_dir: &Path,
    language: Option<&str>,
    duration_ms: u32,
    rate: Rate,
    total_frames: i64,
    cancel: &CancellationToken,
) -> Result<Transcript, TranscribeError> {
    let mut args = vec![
        arg_path(wav)?,
        "--model".into(),
        model.to_owned(),
        "--output_format".into(),
        "json".into(),
        "--word_timestamps".into(),
        "True".into(),
        "--output_dir".into(),
        arg_path(out_dir)?,
    ];
    if let Some(language) = language.map(str::trim).filter(|value| !value.is_empty()) {
        args.extend(["--language".into(), language.to_owned()]);
    }
    let output = run_command(bin, &args, Duration::from_secs(600), cancel, &[])
        .await
        .map_err(|failure| {
            map_command_failure(
                failure,
                TranscribeErrorCode::BackendFailed,
                "whisper CLI 转写失败",
            )
        })?;
    if !output.status.success() {
        return Err(TranscribeError::new(
            TranscribeErrorCode::BackendFailed,
            format!("whisper CLI 转写失败：{}", stderr_tail(&output.stderr)),
        )
        .with_detail("backend", "whisper"));
    }
    let json_path = out_dir.join("audio.json");
    let bytes = tokio::fs::read(&json_path).await.map_err(|error| {
        TranscribeError::new(
            TranscribeErrorCode::BackendFailed,
            format!("无法读取 whisper CLI 输出：{error}"),
        )
        .with_detail("backend", "whisper")
    })?;
    let raw: Value = serde_json::from_slice(&bytes).map_err(|_| {
        TranscribeError::new(
            TranscribeErrorCode::BackendFailed,
            "whisper CLI 返回了无效 JSON",
        )
        .with_detail("backend", "whisper")
    })?;
    Ok(parse_segments_json(
        "whisper",
        &raw,
        rate,
        total_frames,
        duration_ms,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn run_cloud(
    provider: &Provider,
    ffmpeg: &Path,
    wav: &Path,
    out_dir: &Path,
    language: Option<&str>,
    duration_ms: u32,
    rate: Rate,
    total_frames: i64,
    cancel: &CancellationToken,
) -> Result<Transcript, TranscribeError> {
    let flac = out_dir.join("audio.flac");
    let args = vec![
        "-hide_banner".into(),
        "-v".into(),
        "error".into(),
        "-y".into(),
        "-nostdin".into(),
        "-i".into(),
        arg_path(wav)?,
        "-ar".into(),
        "16000".into(),
        "-ac".into(),
        "1".into(),
        "-c:a".into(),
        "flac".into(),
        arg_path(&flac)?,
    ];
    let output = run_command(ffmpeg, &args, Duration::from_secs(60), cancel, &[])
        .await
        .map_err(|failure| {
            map_command_failure(
                failure,
                TranscribeErrorCode::BackendFailed,
                "压缩转写音频失败",
            )
        })?;
    if !output.status.success() {
        return Err(TranscribeError::new(
            TranscribeErrorCode::BackendFailed,
            format!("压缩转写音频失败：{}", stderr_tail(&output.stderr)),
        )
        .with_detail("stage", "flac"));
    }
    let bytes = tokio::fs::read(&flac).await.map_err(|error| {
        TranscribeError::new(
            TranscribeErrorCode::BackendFailed,
            format!("读取压缩转写音频失败：{error}"),
        )
    })?;
    let raw = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(TranscribeError::cancelled()),
        result = provider.transcribe_audio_bytes(&bytes, "audio.flac", language) => {
            result.map_err(|error| {
                TranscribeError::new(
                    TranscribeErrorCode::BackendFailed,
                    format!("云端转写失败：{error}"),
                )
                .with_detail("backend", "cloud-asr")
            })?
        }
    };
    if cancel.is_cancelled() {
        return Err(TranscribeError::cancelled());
    }
    Ok(parse_segments_json(
        "cloud-asr",
        &raw,
        rate,
        total_frames,
        duration_ms,
    ))
}

pub(crate) fn ms_to_frame(ms: u32, rate: Rate, total_frames: i64) -> i64 {
    let f = ((f64::from(ms) / 1000.0) * rate.native_fps()).round() as i64;
    f.clamp(0, total_frames)
}

/// Deterministic ms -> frame projection shared by backend parsing and
/// cache-record validation. `start_ms < end_ms` is required by callers.
pub(crate) fn frame_span_for_ms(
    start_ms: u32,
    end_ms: u32,
    rate: Rate,
    total_frames: i64,
) -> (i64, i64) {
    let start_frame =
        ms_to_frame(start_ms, rate, total_frames).min(total_frames.saturating_sub(1));
    let end_frame = ms_to_frame(end_ms, rate, total_frames)
        .max(start_frame + 1)
        .min(total_frames);
    (start_frame, end_frame)
}

fn seconds_to_ms(seconds: f64) -> u32 {
    let value = if seconds.is_finite() {
        (seconds.max(0.0) * 1000.0).round()
    } else {
        0.0
    };
    if value <= 0.0 {
        0
    } else if value >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        value as u32
    }
}

fn build_segment(
    id: usize,
    start_s: f64,
    end_s: f64,
    text: String,
    raw_words: Vec<(String, f64, f64)>,
    rate: Rate,
    total_frames: i64,
    duration_ms: u32,
) -> Option<TranscriptSegment> {
    let text = text.trim().to_owned();
    if text.is_empty() {
        return None;
    }
    let duration_ms = duration_ms.max(1);
    let start_ms = seconds_to_ms(start_s).min(duration_ms - 1);
    let raw_end_ms = if end_s.is_finite() {
        seconds_to_ms(end_s.max(start_s))
    } else {
        start_ms.saturating_add(1)
    };
    let end_ms = raw_end_ms.clamp(start_ms.saturating_add(1), duration_ms);
    let (start_frame, end_frame) = frame_span_for_ms(start_ms, end_ms, rate, total_frames);
    let words = raw_words
        .into_iter()
        .filter_map(|(w, ws, we)| {
            let w = w.trim().to_owned();
            if w.is_empty() {
                return None;
            }
            let raw_start_ms = seconds_to_ms(ws);
            let raw_end_ms = if we.is_finite() {
                seconds_to_ms(we.max(ws))
            } else {
                raw_start_ms.saturating_add(1)
            };
            let w_start_ms = raw_start_ms.clamp(start_ms, end_ms.saturating_sub(1));
            let w_end_ms = raw_end_ms.clamp(w_start_ms.saturating_add(1), end_ms);
            let (wf0, wf1) = frame_span_for_ms(w_start_ms, w_end_ms, rate, total_frames);
            Some(TranscriptWord {
                word: w,
                start_ms: w_start_ms,
                end_ms: w_end_ms,
                start_frame: wf0,
                end_frame: wf1,
            })
        })
        .collect();
    Some(TranscriptSegment {
        id,
        start_ms,
        end_ms,
        start_frame,
        end_frame,
        text,
        words,
    })
}

fn parse_segments_json(
    engine: &str,
    raw: &Value,
    rate: Rate,
    total_frames: i64,
    duration_ms: u32,
) -> Transcript {
    let language = raw["language"]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let top_words: Vec<(String, f64, f64)> = raw["words"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| {
            Some((
                w["word"].as_str()?.to_owned(),
                w["start"].as_f64()?,
                w["end"].as_f64()?,
            ))
        })
        .collect();

    let mut segments = Vec::new();
    for item in raw["segments"].as_array().into_iter().flatten() {
        let start_s = item["start"].as_f64().unwrap_or(0.0);
        let end_s = item["end"].as_f64().unwrap_or(start_s);
        let text = item["text"].as_str().unwrap_or_default().to_owned();
        let seg_words: Vec<(String, f64, f64)> = item["words"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| {
                Some((
                    w["word"].as_str()?.to_owned(),
                    w["start"].as_f64()?,
                    w["end"].as_f64()?,
                ))
            })
            .collect();
        let words = if !seg_words.is_empty() {
            seg_words
        } else {
            top_words
                .iter()
                .filter(|(_, ws, we)| *ws >= start_s - 0.05 && *we <= end_s + 0.05)
                .cloned()
                .collect()
        };
        if let Some(seg) = build_segment(
            segments.len() + 1,
            start_s,
            end_s,
            text,
            words,
            rate,
            total_frames,
            duration_ms,
        ) {
            segments.push(seg);
        }
    }
    if segments.is_empty()
        && let Some(full_text) = raw["text"].as_str().filter(|text| !text.trim().is_empty())
        && let Some(seg) = build_segment(
            1,
            0.0,
            f64::from(duration_ms) / 1000.0,
            full_text.to_owned(),
            top_words,
            rate,
            total_frames,
            duration_ms,
        )
    {
        segments.push(seg);
    }
    Transcript {
        engine: engine.into(),
        language,
        duration_ms,
        segments,
    }
}
