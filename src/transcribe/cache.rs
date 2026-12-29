//! Identity-validated transcript cache records (C01).
//!
//! The public [`Transcript`] JSON shape stays unchanged for the UI/API and old
//! projects. New cache files are envelopes containing the full identity key,
//! a `complete` flag, the raw transcript and a SHA-256 integrity checksum.
//! Cache writes go to a same-directory temporary file, are `sync_all`ed and
//! only then atomically persisted over the target. A legacy bare `Transcript`
//! file is readable through the compatibility loader (`load_cached`) but is
//! never accepted by [`load_verified_transcript`].
//!
//! Identity fields cover the material content hash/size, normalized effective
//! source and source->asset mapping, normalized rate, total frames, duration in
//! milliseconds, engine, model version, normalized language and explicit
//! parameters. The checksum is an integrity/corruption check, not a secret
//! authentication mechanism.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs, io,
    io::{Read as _, Write as _},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    session::publish::sha256_hex,
    time::Rate,
    transcribe::{Transcript, TranscriptSegment, TranscriptWord},
};

pub const TRANSCRIPT_CACHE_SCHEMA_VERSION: u32 = 3;
/// Upper bound for a single transcript cache file (raw transcript or envelope).
pub const MAX_TRANSCRIPT_CACHE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_IDENTIFIER_CHARS: usize = 256;
const MAX_ENGINE_CHARS: usize = 128;
const MAX_MODEL_CHARS: usize = 512;
const MAX_PARAM_KEY_CHARS: usize = 128;
const MAX_PARAM_VALUE_CHARS: usize = 1024;
const MAX_LANGUAGE_CHARS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheErrorCode {
    Missing,
    LegacyUnverified,
    UnsupportedSchema,
    Corrupt,
    Incomplete,
    IdentityMismatch,
    Expired,
    InvalidIdentity,
    SourceUnreadable,
    WriteFailed,
    Io,
}

impl CacheErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "cache_missing",
            Self::LegacyUnverified => "legacy_cache_unverified",
            Self::UnsupportedSchema => "unsupported_cache_schema",
            Self::Corrupt => "cache_corrupt",
            Self::Incomplete => "cache_incomplete",
            Self::IdentityMismatch => "cache_identity_mismatch",
            Self::Expired => "cache_expired",
            Self::InvalidIdentity => "invalid_cache_identity",
            Self::SourceUnreadable => "source_unreadable",
            Self::WriteFailed => "cache_write_failed",
            Self::Io => "cache_io",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheError {
    pub code: CacheErrorCode,
    pub message: String,
    pub retryable: bool,
}

impl CacheError {
    pub fn new(code: CacheErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: matches!(
                code,
                CacheErrorCode::Io | CacheErrorCode::WriteFailed | CacheErrorCode::SourceUnreadable
            ),
        }
    }

    fn corrupt(reason: &str) -> Self {
        Self::new(CacheErrorCode::Corrupt, format!("转写缓存损坏或校验失败（{reason}）"))
    }
}

impl fmt::Display for CacheError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for CacheError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaterialIdentity {
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NormalizedRate {
    pub num: u32,
    pub den: u32,
}

impl NormalizedRate {
    pub fn to_rate(self) -> Rate {
        Rate {
            num: self.num,
            den: self.den,
        }
    }
}

fn gcd_u32(mut left: u32, mut right: u32) -> u32 {
    while right != 0 {
        let rest = left % right;
        left = right;
        right = rest;
    }
    left.max(1)
}

pub fn normalized_rate(rate: Rate) -> Result<NormalizedRate, CacheError> {
    if rate.num == 0 || rate.den == 0 {
        return Err(CacheError::new(
            CacheErrorCode::InvalidIdentity,
            "缓存身份帧率不能为零",
        ));
    }
    let gcd = gcd_u32(rate.num, rate.den);
    Ok(NormalizedRate {
        num: rate.num / gcd,
        den: rate.den / gcd,
    })
}

/// Explicit caller-supplied source binding. Mapping keys are trimmed and
/// UUID values are canonicalized to lowercase hyphenated form. The stored key
/// is sorted by `BTreeMap`, so insertion order and UUID case do not matter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceBindingInput {
    pub source_id: String,
    pub asset_map: BTreeMap<String, Uuid>,
}

impl SourceBindingInput {
    pub fn new(source_id: impl Into<String>, asset_map: BTreeMap<String, Uuid>) -> Self {
        Self {
            source_id: source_id.into(),
            asset_map,
        }
    }

    pub fn for_asset(asset_id: Uuid) -> Self {
        let id = asset_id.to_string();
        let mut asset_map = BTreeMap::new();
        asset_map.insert(id.clone(), asset_id);
        Self {
            source_id: id,
            asset_map,
        }
    }
}

/// Normalized, persisted source identity. The effective source itself is
/// captured by the non-reversible material content hash/size in the key; this
/// binding adds the normalized logical source ID and source->asset mapping.
/// No host absolute path is persisted (project relocation keeps cache hits).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceBinding {
    pub source_id: String,
    pub asset_map: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptCacheKey {
    pub schema_version: u32,
    pub material: MaterialIdentity,
    pub source: SourceBinding,
    pub rate: NormalizedRate,
    pub total_frames: i64,
    pub duration_ms: u32,
    pub engine: String,
    pub model_version: String,
    pub language: Option<String>,
    pub params: BTreeMap<String, String>,
}

impl TranscriptCacheKey {
    /// Build an identity key from the effective source file and explicit
    /// transcription configuration. Hashing streams the file without loading
    /// the whole source into memory.
    #[allow(clippy::too_many_arguments)]
    pub async fn build(
        effective_source: &Path,
        rate: Rate,
        total_frames: i64,
        engine: &str,
        model_version: &str,
        language: Option<&str>,
        params: &BTreeMap<String, String>,
        binding: &SourceBindingInput,
    ) -> Result<Self, CacheError> {
        build_key_async(
            effective_source,
            rate,
            total_frames,
            engine,
            model_version,
            language,
            params,
            binding,
        )
        .await
    }

    /// Rebuild the same normalized key using already-known material identity
    /// fields (used only for deterministic validation/tests).
    pub fn validate(&self) -> Result<(), CacheError> {
        if self.schema_version != TRANSCRIPT_CACHE_SCHEMA_VERSION {
            return Err(CacheError::new(
                CacheErrorCode::UnsupportedSchema,
                format!("不支持的缓存键版本 {}", self.schema_version),
            ));
        }
        if self.total_frames <= 0 {
            return Err(CacheError::new(
                CacheErrorCode::InvalidIdentity,
                "缓存身份总帧数必须大于 0",
            ));
        }
        if self.rate.num == 0 || self.rate.den == 0 {
            return Err(CacheError::new(
                CacheErrorCode::InvalidIdentity,
                "缓存身份帧率不能为零",
            ));
        }
        if gcd_u32(self.rate.num, self.rate.den) != 1 {
            // Normalize check: stored rate must already be reduced.
            return Err(CacheError::new(
                CacheErrorCode::InvalidIdentity,
                "缓存身份帧率必须约分",
            ));
        }
        if self.material.sha256.len() != 64
            || !self
                .material
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(CacheError::new(
                CacheErrorCode::InvalidIdentity,
                "缓存身份素材摘要格式无效",
            ));
        }
        if self.material.size_bytes == 0 {
            return Err(CacheError::new(
                CacheErrorCode::InvalidIdentity,
                "缓存身份素材大小无效",
            ));
        }
        let _ = normalize_bounded(&self.source.source_id, "源标识", MAX_IDENTIFIER_CHARS)?;
        for (key, value) in &self.source.asset_map {
            let _ = normalize_bounded(key, "映射键", MAX_IDENTIFIER_CHARS)?;
            if Uuid::parse_str(value).is_err() {
                return Err(CacheError::new(
                    CacheErrorCode::InvalidIdentity,
                    "缓存身份映射值不是规范 UUID",
                ));
            }
        }
        if self.duration_ms == 0
            || self.duration_ms
                != duration_ms_for(self.rate.to_rate(), self.total_frames)?
        {
            return Err(CacheError::new(
                CacheErrorCode::InvalidIdentity,
                "缓存身份时长与帧率/总帧不一致",
            ));
        }
        let _ = normalize_bounded(&self.engine, "引擎", MAX_ENGINE_CHARS)?;
        let _ = normalize_bounded(&self.model_version, "模型版本", MAX_MODEL_CHARS)?;
        let _ = normalize_language(self.language.as_deref())?;
        let _ = normalize_params(&self.params)?;
        Ok(())
    }
}

pub fn duration_ms_for(rate: Rate, total_frames: i64) -> Result<u32, CacheError> {
    if total_frames <= 0 || rate.num == 0 || rate.den == 0 {
        return Err(CacheError::new(
            CacheErrorCode::InvalidIdentity,
            "无法用无效帧率或总帧计算缓存时长",
        ));
    }
    let value = ((total_frames as f64 / rate.native_fps()) * 1000.0).round();
    if !value.is_finite() || value < 0.0 || value > f64::from(u32::MAX) {
        return Err(CacheError::new(
            CacheErrorCode::InvalidIdentity,
            "缓存时长超出范围",
        ));
    }
    Ok(value as u32)
}

fn normalize_bounded(value: &str, what: &str, max_chars: usize) -> Result<String, CacheError> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > max_chars
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || is_hidden_format_char(ch))
    {
        return Err(CacheError::new(
            CacheErrorCode::InvalidIdentity,
            format!("{what}不能为空、超长或包含控制字符"),
        ));
    }
    Ok(trimmed.to_owned())
}

fn is_hidden_format_char(ch: char) -> bool {
    matches!(ch, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

fn normalize_binding(binding: &SourceBindingInput) -> Result<SourceBinding, CacheError> {
    let source_id = normalize_bounded(binding.source_id.as_str(), "源标识", MAX_IDENTIFIER_CHARS)?;
    let mut asset_map = BTreeMap::new();
    for (raw_key, asset) in &binding.asset_map {
        let key = normalize_bounded(raw_key, "映射键", MAX_IDENTIFIER_CHARS)?;
        if asset_map.contains_key(&key) {
            return Err(CacheError::new(
                CacheErrorCode::InvalidIdentity,
                "规范化后的源映射键重复",
            ));
        }
        asset_map.insert(key, asset.to_string());
    }
    Ok(SourceBinding {
        source_id,
        asset_map,
    })
}

fn normalize_language(language: Option<&str>) -> Result<Option<String>, CacheError> {
    let Some(language) = language else {
        return Ok(None);
    };
    let trimmed = language.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_LANGUAGE_CHARS
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || is_hidden_format_char(ch))
    {
        return Err(CacheError::new(
            CacheErrorCode::InvalidIdentity,
            "语言代码不能超长或包含控制字符",
        ));
    }
    Ok(Some(trimmed.to_ascii_lowercase()))
}

fn normalize_params(
    params: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, CacheError> {
    let mut output = BTreeMap::new();
    for (raw_key, raw_value) in params {
        let key = normalize_bounded(raw_key, "参数名", MAX_PARAM_KEY_CHARS)?;
        let value = raw_value.trim();
        if value.chars().count() > MAX_PARAM_VALUE_CHARS
            || value
                .chars()
                .any(|ch| ch.is_control() || is_hidden_format_char(ch))
        {
            return Err(CacheError::new(
                CacheErrorCode::InvalidIdentity,
                "缓存参数值超长或包含控制字符",
            ));
        }
        if output.insert(key.clone(), value.to_owned()).is_some() {
            return Err(CacheError::new(
                CacheErrorCode::InvalidIdentity,
                format!("规范化后的缓存参数重复：{key}"),
            ));
        }
    }
    Ok(output)
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn hash_file(path: &Path) -> Result<(String, u64), CacheError> {
    let mut file = fs::File::open(path).map_err(|error| {
        CacheError::new(
            CacheErrorCode::SourceUnreadable,
            format!("无法读取有效源文件：{error}"),
        )
    })?;
    let metadata = file.metadata().map_err(|error| {
        CacheError::new(
            CacheErrorCode::SourceUnreadable,
            format!("无法读取有效源元数据：{error}"),
        )
    })?;
    if !metadata.is_file() {
        return Err(CacheError::new(
            CacheErrorCode::SourceUnreadable,
            "有效源不是普通文件",
        ));
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let count = file.read(&mut buffer).map_err(|error| {
            CacheError::new(
                CacheErrorCode::SourceUnreadable,
                format!("读取有效源失败：{error}"),
            )
        })?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        total = total.checked_add(count as u64).ok_or_else(|| {
            CacheError::new(CacheErrorCode::SourceUnreadable, "有效源大小超出范围")
        })?;
    }
    Ok((hex_lower(&hasher.finalize()), total))
}

fn hash_file_into(hasher: &mut Sha256, path: &Path) -> Result<u64, CacheError> {
    let mut file = fs::File::open(path).map_err(|error| {
        CacheError::new(
            CacheErrorCode::SourceUnreadable,
            format!("无法读取模型文件：{error}"),
        )
    })?;
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let count = file.read(&mut buffer).map_err(|error| {
            CacheError::new(
                CacheErrorCode::SourceUnreadable,
                format!("读取模型文件失败：{error}"),
            )
        })?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        total = total.saturating_add(count as u64);
    }
    Ok(total)
}

fn collect_model_files(
    directory: &Path,
    prefix: &str,
    files: &mut Vec<(String, std::path::PathBuf)>,
    visited: &mut BTreeSet<std::path::PathBuf>,
) -> Result<(), CacheError> {
    let canonical = fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
    if !visited.insert(canonical) {
        return Ok(());
    }
    let entries = fs::read_dir(directory).map_err(|error| {
        CacheError::new(
            CacheErrorCode::SourceUnreadable,
            format!("无法读取本地模型目录：{error}"),
        )
    })?;
    let mut entries: Vec<_> = entries
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| CacheError::new(CacheErrorCode::SourceUnreadable, format!("读取本地模型目录失败：{error}")))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().replace('\\', "/");
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let metadata = match fs::metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.is_dir() {
            collect_model_files(&entry.path(), &relative, files, visited)?;
        } else if metadata.is_file() {
            files.push((relative, entry.path()));
        }
    }
    Ok(())
}

/// Stable, non-reversible content fingerprint for a local model file or
/// directory. Directory names/files are included by relative path only (no
/// host absolute path), plus each regular file's size and streamed bytes.
pub(crate) fn fingerprint_model_path(path: &Path) -> Result<String, CacheError> {
    let metadata = fs::metadata(path).map_err(|error| {
        CacheError::new(
            CacheErrorCode::SourceUnreadable,
            format!("无法读取本地模型元数据：{error}"),
        )
    })?;
    let mut hasher = Sha256::new();
    if metadata.is_file() {
        let _ = hash_file_into(&mut hasher, path)?;
        return Ok(format!("file@{}", &hex_lower(&hasher.finalize())[..16]));
    }
    if !metadata.is_dir() {
        return Err(CacheError::new(
            CacheErrorCode::SourceUnreadable,
            "本地模型路径既不是文件也不是目录",
        ));
    }
    let mut files = Vec::new();
    let mut visited = BTreeSet::new();
    collect_model_files(path, "", &mut files, &mut visited)?;
    files.sort_by(|left, right| left.0.cmp(&right.0));
    hasher.update(b"cutline-model-dir-v1\0");
    for (relative, full_path) in files {
        let name_bytes = relative.as_bytes();
        hasher.update(&(name_bytes.len() as u64).to_be_bytes());
        hasher.update(name_bytes);
        let size = hash_file_into(&mut hasher, &full_path)?;
        hasher.update(&size.to_be_bytes());
    }
    Ok(format!("dir@{}", &hex_lower(&hasher.finalize())[..16]))
}

/// Used by the async wrapper so the blocking cache file hash does not stall a
/// runtime worker on large sources.
pub async fn build_key_async(
    effective_source: &Path,
    rate: Rate,
    total_frames: i64,
    engine: &str,
    model_version: &str,
    language: Option<&str>,
    params: &BTreeMap<String, String>,
    binding: &SourceBindingInput,
) -> Result<TranscriptCacheKey, CacheError> {
    let path = effective_source.to_path_buf();
    let rate_value = rate;
    let engine = engine.to_owned();
    let model = model_version.to_owned();
    let language = language.map(str::to_owned);
    let params = params.clone();
    let binding = binding.clone();
    tokio::task::spawn_blocking(move || {
        let rate = normalized_rate(rate_value)?;
        if total_frames <= 0 {
            return Err(CacheError::new(
                CacheErrorCode::InvalidIdentity,
                "缓存身份总帧数必须大于 0",
            ));
        }
        let duration_ms = duration_ms_for(rate.to_rate(), total_frames)?;
        let (sha256, size_bytes) = hash_file(&path)?;
        let source = normalize_binding(&binding)?;
        let engine = normalize_bounded(&engine, "引擎", MAX_ENGINE_CHARS)?;
        let model_version = normalize_bounded(&model, "模型版本", MAX_MODEL_CHARS)?;
        let language = normalize_language(language.as_deref())?;
        let params = normalize_params(&params)?;
        Ok(TranscriptCacheKey {
            schema_version: TRANSCRIPT_CACHE_SCHEMA_VERSION,
            material: MaterialIdentity { sha256, size_bytes },
            source,
            rate,
            total_frames,
            duration_ms,
            engine,
            model_version,
            language,
            params,
        })
    })
    .await
    .map_err(|error| {
        CacheError::new(
            CacheErrorCode::SourceUnreadable,
            format!("计算缓存身份任务失败：{error}"),
        )
    })?
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptCacheRecord {
    pub schema_version: u32,
    pub complete: bool,
    pub created_unix_ms: u64,
    pub key: TranscriptCacheKey,
    pub transcript: Transcript,
    pub checksum: String,
}

#[derive(Serialize)]
struct ChecksumView<'a> {
    schema_version: u32,
    complete: bool,
    created_unix_ms: u64,
    key: &'a TranscriptCacheKey,
    transcript: &'a Transcript,
}

fn compute_checksum(
    schema_version: u32,
    complete: bool,
    created_unix_ms: u64,
    key: &TranscriptCacheKey,
    transcript: &Transcript,
) -> String {
    let view = ChecksumView {
        schema_version,
        complete,
        created_unix_ms,
        key,
        transcript,
    };
    match serde_json::to_vec(&view) {
        Ok(bytes) => sha256_hex(&bytes),
        Err(_) => String::new(),
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Optional deterministic read policy. `max_age_ms` is compared against the
/// record creation time unless `now_unix_ms` overrides the clock (tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheReadPolicy {
    pub max_age_ms: Option<u64>,
    pub now_unix_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheWriteOutcome {
    Published,
    Cancelled,
}

/// Atomic cache write without cancellation checks (compatibility helper).
pub async fn write_verified_transcript(
    cache_path: &Path,
    key: &TranscriptCacheKey,
    transcript: &Transcript,
) -> Result<(), CacheError> {
    match write_verified_transcript_cancellable(cache_path, key, transcript, None).await? {
        CacheWriteOutcome::Published => Ok(()),
        CacheWriteOutcome::Cancelled => Err(CacheError::new(
            CacheErrorCode::WriteFailed,
            "缓存写入在发布前被取消",
        )),
    }
}

/// Cancellation-aware atomic cache write. The protected commit point is the
/// final same-directory `persist` (atomic rename): cancellation before rename
/// drops/removes the temporary file and returns `Cancelled`; cancellation
/// after a successful rename means the complete cache was already published
/// and `Published` is returned (never a partial record).
pub async fn write_verified_transcript_cancellable(
    cache_path: &Path,
    key: &TranscriptCacheKey,
    transcript: &Transcript,
    cancel: Option<&CancellationToken>,
) -> Result<CacheWriteOutcome, CacheError> {
    key.validate()?;
    validate_transcript(key, transcript)?;
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Ok(CacheWriteOutcome::Cancelled);
    }
    let created_unix_ms = now_unix_ms();
    let checksum = compute_checksum(
        TRANSCRIPT_CACHE_SCHEMA_VERSION,
        true,
        created_unix_ms,
        key,
        transcript,
    );
    if checksum.is_empty() {
        return Err(CacheError::new(
            CacheErrorCode::WriteFailed,
            "无法序列化转写缓存校验值",
        ));
    }
    let record = TranscriptCacheRecord {
        schema_version: TRANSCRIPT_CACHE_SCHEMA_VERSION,
        complete: true,
        created_unix_ms,
        key: key.clone(),
        transcript: transcript.clone(),
        checksum,
    };
    let bytes = serde_json::to_vec(&record).map_err(|error| {
        CacheError::new(
            CacheErrorCode::WriteFailed,
            format!("无法序列化转写缓存：{error}"),
        )
    })?;
    let target = cache_path.to_path_buf();
    let token = cancel.cloned();
    tokio::task::spawn_blocking(move || write_atomic_sync(&target, &bytes, token.as_ref()))
        .await
        .map_err(|error| {
            CacheError::new(
                CacheErrorCode::WriteFailed,
                format!("写入缓存任务失败：{error}"),
            )
        })?
}

fn write_atomic_sync(
    cache_path: &Path,
    bytes: &[u8],
    cancel: Option<&CancellationToken>,
) -> Result<CacheWriteOutcome, CacheError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Ok(CacheWriteOutcome::Cancelled);
    }
    let parent = cache_path.parent().filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|error| {
        CacheError::new(
            CacheErrorCode::WriteFailed,
            format!("创建缓存目录失败：{error}"),
        )
    })?;
    // Best-effort cleanup of abandoned temp files from earlier crashes. Only
    // same-prefix regular files older than an hour are removed so concurrent
    // writers in the same directory are not disturbed.
    let _ = cleanup_stale_temps_sync(parent, Duration::from_secs(60 * 60));
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Ok(CacheWriteOutcome::Cancelled);
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".transcript-cache-")
        .tempfile_in(parent)
        .map_err(|error| {
            CacheError::new(
                CacheErrorCode::WriteFailed,
                format!("创建缓存临时文件失败：{error}"),
            )
        })?;
    temp.write_all(bytes).map_err(|error| {
        CacheError::new(
            CacheErrorCode::WriteFailed,
            format!("写入缓存临时文件失败：{error}"),
        )
    })?;
    temp.as_file_mut().sync_all().map_err(|error| {
        CacheError::new(
            CacheErrorCode::WriteFailed,
            format!("同步缓存临时文件失败：{error}"),
        )
    })?;
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        // Drop removes the unpublished temp file; the previous target stays intact.
        return Ok(CacheWriteOutcome::Cancelled);
    }
    temp.persist(cache_path).map_err(|error| {
        CacheError::new(
            CacheErrorCode::WriteFailed,
            format!("原子发布缓存失败：{}", error.error),
        )
    })?;
    #[cfg(unix)]
    if let Ok(directory) = fs::File::open(parent) {
        let _ = directory.sync_all();
    }
    Ok(CacheWriteOutcome::Published)
}

/// Clean stale `.transcript-cache-*` temporary files in `directory` that are
/// regular files (never symlinks/directories) and at least `min_age` old.
/// Returns the number removed; individual removal failures are skipped.
pub async fn cleanup_stale_cache_temps(
    directory: &Path,
    min_age: Duration,
) -> Result<usize, CacheError> {
    let directory = directory.to_path_buf();
    tokio::task::spawn_blocking(move || cleanup_stale_temps_sync(&directory, min_age))
        .await
        .map_err(|error| {
            CacheError::new(
                CacheErrorCode::Io,
                format!("清理缓存临时文件任务失败：{error}"),
            )
        })?
}

fn cleanup_stale_temps_sync(directory: &Path, min_age: Duration) -> Result<usize, CacheError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(CacheError::new(
                CacheErrorCode::Io,
                format!("无法扫描缓存目录临时文件：{error}"),
            ));
        }
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(".transcript-cache-") {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else { continue };
        if !metadata.file_type().is_file() {
            continue;
        }
        let Ok(modified) = metadata.modified() else { continue };
        let Ok(age) = SystemTime::now().duration_since(modified) else { continue };
        if age < min_age {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

pub async fn load_verified_transcript(
    cache_path: &Path,
    expected_key: &TranscriptCacheKey,
) -> Result<Transcript, CacheError> {
    load_verified_transcript_with_policy(cache_path, expected_key, CacheReadPolicy::default()).await
}

pub async fn load_verified_transcript_with_policy(
    cache_path: &Path,
    expected_key: &TranscriptCacheKey,
    policy: CacheReadPolicy,
) -> Result<Transcript, CacheError> {
    expected_key.validate()?;
    let metadata = match tokio::fs::metadata(cache_path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(CacheError::new(
                CacheErrorCode::Missing,
                "转写缓存尚不存在",
            ));
        }
        Err(error) => {
            return Err(CacheError::new(
                CacheErrorCode::Io,
                format!("无法读取转写缓存元数据：{error}"),
            ));
        }
    };
    if !metadata.is_file() {
        return Err(CacheError::corrupt("not_regular_file"));
    }
    if metadata.len() > MAX_TRANSCRIPT_CACHE_BYTES {
        return Err(CacheError::corrupt("cache_too_large"));
    }
    let bytes = tokio::fs::read(cache_path).await.map_err(|error| {
        CacheError::new(
            CacheErrorCode::Io,
            format!("无法读取转写缓存：{error}"),
        )
    })?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| CacheError::corrupt("invalid_json"))?;
    if !value.is_object() {
        return Err(CacheError::corrupt("invalid_record_type"));
    }
    let Some(schema_value) = value.get("schema_version") else {
        return Err(CacheError::new(
            CacheErrorCode::LegacyUnverified,
            "旧转写缓存没有身份信息，不能作为可信索引输入",
        ));
    };
    let Some(schema_version) = schema_value.as_u64() else {
        return Err(CacheError::corrupt("invalid_schema_version"));
    };
    if schema_version != u64::from(TRANSCRIPT_CACHE_SCHEMA_VERSION) {
        return Err(CacheError::new(
            CacheErrorCode::UnsupportedSchema,
            format!("不支持的转写缓存版本 {schema_version}"),
        ));
    }
    let record: TranscriptCacheRecord =
        serde_json::from_value(value).map_err(|_| CacheError::corrupt("invalid_record"))?;
    if record.schema_version != TRANSCRIPT_CACHE_SCHEMA_VERSION {
        return Err(CacheError::new(
            CacheErrorCode::UnsupportedSchema,
            format!("不支持的转写缓存版本 {}", record.schema_version),
        ));
    }
    if !record.complete {
        return Err(CacheError::new(
            CacheErrorCode::Incomplete,
            "转写分析尚未完成，缓存不能作为可信索引输入",
        ));
    }
    let recomputed = compute_checksum(
        record.schema_version,
        record.complete,
        record.created_unix_ms,
        &record.key,
        &record.transcript,
    );
    if recomputed.is_empty() || recomputed != record.checksum {
        return Err(CacheError::corrupt("checksum_mismatch"));
    }
    record.key.validate()?;
    if &record.key != expected_key {
        return Err(CacheError::new(
            CacheErrorCode::IdentityMismatch,
            "转写缓存身份与当前素材/配置不一致",
        ));
    }
    validate_transcript(expected_key, &record.transcript)?;
    if let Some(max_age_ms) = policy.max_age_ms {
        let now = policy.now_unix_ms.unwrap_or_else(now_unix_ms);
        let age = now.saturating_sub(record.created_unix_ms);
        if age > max_age_ms {
            return Err(CacheError::new(
                CacheErrorCode::Expired,
                "转写缓存已超过允许的有效期",
            ));
        }
    }
    Ok(record.transcript)
}

/// Compatibility loader used by existing display/subtitle paths. It accepts
/// both the new complete envelope and a legacy bare `Transcript` JSON file,
/// but never returns a corrupt/incomplete envelope. Callers that need a
/// trusted index input must use [`load_verified_transcript`].
pub async fn load_compat_transcript(cache_path: &Path) -> Option<Transcript> {
    let metadata = tokio::fs::metadata(cache_path).await.ok()?;
    if !metadata.is_file() || metadata.len() > MAX_TRANSCRIPT_CACHE_BYTES {
        return None;
    }
    let bytes = tokio::fs::read(cache_path).await.ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    if value.get("schema_version").is_some() {
        let record: TranscriptCacheRecord = serde_json::from_value(value).ok()?;
        if record.schema_version != TRANSCRIPT_CACHE_SCHEMA_VERSION || !record.complete {
            return None;
        }
        let recomputed = compute_checksum(
            record.schema_version,
            record.complete,
            record.created_unix_ms,
            &record.key,
            &record.transcript,
        );
        if recomputed.is_empty() || recomputed != record.checksum {
            return None;
        }
        if validate_transcript(&record.key, &record.transcript).is_err() {
            return None;
        }
        return Some(record.transcript);
    }
    serde_json::from_value::<Transcript>(value).ok()
}

pub async fn invalidate_transcript_cache(cache_path: &Path) -> Result<bool, CacheError> {
    match tokio::fs::remove_file(cache_path).await {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(CacheError::new(
            CacheErrorCode::Io,
            format!("无法使转写缓存失效：{error}"),
        )),
    }
}

/// Validate that a cached/transcribed value is structurally consistent with
/// its identity key. Legal boundaries:
/// - an empty transcript (`segments == []`) is valid (silent audio analysis);
/// - every segment has `0 <= start_ms < end_ms <= duration_ms` and a frame
///   span that exactly matches the deterministic ms->frame projection for
///   `key.rate`/`key.total_frames`;
/// - segments may omit `words` or carry partial word timing; no word is ever
///   synthesized (missing word timing stays missing);
/// - every supplied word has `segment.start_ms <= word.start_ms < word.end_ms
///   <= segment.end_ms`, frame span matching the ms projection, and frame
///   bounds contained in its parent segment;
/// - when the requested key language is fixed and the backend reports a
///   language, their normalized primary subtags must agree (`zh` matches
///   `zh-CN`; `zh` never matches `en`); auto-detect keys (`None`) accept any
///   reported display language.
pub fn validate_transcript(
    key: &TranscriptCacheKey,
    transcript: &Transcript,
) -> Result<(), CacheError> {
    if transcript.engine != key.engine {
        return Err(CacheError::corrupt("engine_mismatch"));
    }
    if transcript.duration_ms != key.duration_ms {
        return Err(CacheError::corrupt("duration_mismatch"));
    }
    if let Some(reported) = transcript.language.as_deref() {
        let normalized = normalize_language(Some(reported))
            .map_err(|_| CacheError::corrupt("invalid_transcript_language"))?;
        let Some(reported) = normalized else {
            return Err(CacheError::corrupt("invalid_transcript_language"));
        };
        if let Some(requested) = key.language.as_deref()
            && !language_tags_compatible(requested, &reported)
        {
            return Err(CacheError::corrupt("language_mismatch"));
        }
    }
    let mut ids = BTreeSet::new();
    for (index, segment) in transcript.segments.iter().enumerate() {
        let path = format!("segments[{index}]");
        validate_transcript_segment(&path, segment, key, &mut ids)?;
    }
    Ok(())
}

fn language_tags_compatible(requested: &str, reported: &str) -> bool {
    let requested = requested.trim().to_ascii_lowercase();
    let reported = reported.trim().to_ascii_lowercase();
    if requested == reported {
        return true;
    }
    language_primary(&requested) == language_primary(&reported)
}

fn language_primary(tag: &str) -> &str {
    tag.split(['-', '_']).next().unwrap_or(tag)
}

fn validate_transcript_segment(
    path: &str,
    segment: &TranscriptSegment,
    key: &TranscriptCacheKey,
    ids: &mut BTreeSet<usize>,
) -> Result<(), CacheError> {
    if !ids.insert(segment.id) {
        return Err(CacheError::corrupt("duplicate_segment_id"));
    }
    if segment.text.trim().is_empty() {
        return Err(CacheError::corrupt("empty_segment_text"));
    }
    if segment.start_ms >= segment.end_ms {
        return Err(CacheError::corrupt("invalid_segment_ms_span"));
    }
    if segment.end_ms > key.duration_ms {
        return Err(CacheError::corrupt("segment_ms_out_of_duration"));
    }
    let (expected_start, expected_end) = super::frame_span_for_ms(
        segment.start_ms,
        segment.end_ms,
        key.rate.to_rate(),
        key.total_frames,
    );
    validate_span_matches(
        &format!("{path}.frames"),
        segment.start_frame,
        segment.end_frame,
        expected_start,
        expected_end,
        key.total_frames,
    )?;
    for (word_index, word) in segment.words.iter().enumerate() {
        validate_transcript_word(
            &format!("{path}.words[{word_index}]"),
            word,
            segment,
            key,
        )?;
    }
    Ok(())
}

fn validate_transcript_word(
    path: &str,
    word: &TranscriptWord,
    segment: &TranscriptSegment,
    key: &TranscriptCacheKey,
) -> Result<(), CacheError> {
    if word.word.trim().is_empty() {
        return Err(CacheError::corrupt("empty_word_text"));
    }
    if word.start_ms >= word.end_ms {
        return Err(CacheError::corrupt("invalid_word_ms_span"));
    }
    if word.start_ms < segment.start_ms
        || word.end_ms > segment.end_ms
        || word.end_ms > key.duration_ms
    {
        return Err(CacheError::corrupt("word_ms_outside_parent_segment"));
    }
    let (expected_start, expected_end) = super::frame_span_for_ms(
        word.start_ms,
        word.end_ms,
        key.rate.to_rate(),
        key.total_frames,
    );
    validate_span_matches(
        path,
        word.start_frame,
        word.end_frame,
        expected_start,
        expected_end,
        key.total_frames,
    )?;
    if word.start_frame < segment.start_frame || word.end_frame > segment.end_frame {
        return Err(CacheError::corrupt("word_frames_outside_parent_segment"));
    }
    Ok(())
}

fn validate_span_matches(
    path: &str,
    start_frame: i64,
    end_frame: i64,
    expected_start: i64,
    expected_end: i64,
    total_frames: i64,
) -> Result<(), CacheError> {
    let _ = path;
    if start_frame < 0
        || end_frame > total_frames
        || start_frame >= end_frame
        || end_frame <= 0
    {
        return Err(CacheError::corrupt("invalid_frame_span"));
    }
    if start_frame != expected_start || end_frame != expected_end {
        return Err(CacheError::corrupt("frame_ms_mismatch"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Minimal streaming SHA-256 (the repository has no direct sha2 dependency and
// the existing publish helper only accepts a single buffer).
// ---------------------------------------------------------------------------
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a,
                0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19,
            ],
            buffer: [0; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        let mut padding = [0u8; 128];
        padding[0] = 0x80;
        let pad_len = if self.buffer_len < 56 {
            56 - self.buffer_len
        } else {
            120 - self.buffer_len
        };
        let mut tail = Vec::with_capacity(pad_len + 8);
        tail.extend_from_slice(&padding[..pad_len]);
        tail.extend_from_slice(&bit_len.to_be_bytes());
        // Avoid changing total_len (only used for the bit length already saved).
        let saved = self.total_len;
        self.update(&tail);
        self.total_len = saved;
        let mut output = [0u8; 32];
        for (index, word) in self.state.iter().enumerate() {
            output[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        output
    }

    fn compress(&mut self, block: &[u8; 64]) {
        const K: [u32; 64] = [
            0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5,
            0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
            0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3,
            0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
            0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc,
            0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
            0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
            0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
            0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13,
            0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
            0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3,
            0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
            0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5,
            0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
            0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208,
            0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
        ];
        let mut w = [0u32; 64];
        for index in 0..16 {
            w[index] = u32::from_be_bytes([
                block[index * 4],
                block[index * 4 + 1],
                block[index * 4 + 2],
                block[index * 4 + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_sha256_matches_publish_helper() {
        for data in [
            b"".as_slice(),
            b"abc".as_slice(),
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq".as_slice(),
        ] {
            let mut hasher = Sha256::new();
            for chunk in data.chunks(7) {
                hasher.update(chunk);
            }
            assert_eq!(hex_lower(&hasher.finalize()), sha256_hex(data));
        }
    }
}
