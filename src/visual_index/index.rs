//! T30-B offline local-change visual indexing core.
//!
//! This module is a pure, explicit-input layer: it plans sparse frame sampling,
//! plans and executes OCR only through an injected [`OcrProvider`], merges
//! continuous screen states into stable shots, and keeps an incremental cache
//! keyed by asset fingerprint plus configuration. It never reads media files,
//! runs FFmpeg/OCR, touches the network, or wires into API/Pi/tools.
//!
//! OCR text is stored and searched strictly as data. It is never parsed or
//! executed as an instruction. Text is sanitized (complete C0/C1 controls and
//! Unicode format-character ranges removed), capped in length, and candidate
//! search stays compact via T30-A. Search evidence uses T30-A's bounded text
//! (`MAX_OCR_TEXT_CHARS`); [`ocr_text_excerpt`] is a separate shorter display
//! helper. ZWJ (U+200D) is dropped as a format character, while normal CJK,
//! single-codepoint emoji, variation selectors and skin-tone modifiers survive.
//!
//! Stability semantics: a screen state is `stable` when its interval lasts
//! more than one frame; a shot is `stable` when it lasts more than one frame
//! and is not composed solely of single-frame titles. A state observed at only
//! one sampled frame only evidences that frame (no gap extrapolation), and a
//! lone single-frame action/button observation is demoted to a single-frame
//! title. Persistent multi-frame states keep their merged interval.
//!
//! Out of scope for this offline step (recorded as unverified): real ten-minute
//! screen-recording evaluation with 20+ queries, a real OCR engine, FFmpeg
//! decoding, and `inspect_project` / `view_frames` / `cover_speech` wiring.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde::{Deserialize, Serialize};

use super::{
    FrameInterval, MAX_VISUAL_SEARCH_CANDIDATES, OcrKind, OcrObservation, OcrRegion, OcrSource,
    VisualIndexSnapshot, VisualSearchCandidate, VisualSearchOptions, VisualSearchResult,
    VisualShot, search_visual_index_with_options,
};

/// Schema version for local index plans, cache manifests and search outcomes.
pub const LOCAL_VISUAL_INDEX_SCHEMA_VERSION: u32 = 1;
/// Maximum sanitized OCR text length stored in the project-local index.
pub const MAX_OCR_TEXT_CHARS: usize = 96;
/// Default short excerpt length for on-demand OCR display.
pub const MAX_OCR_EXCERPT_CHARS: usize = 32;
/// Maximum number of evidence frames kept per indexed shot.
pub const MAX_SHOT_EVIDENCE_FRAMES: usize = 16;
/// Safety cap for configuration's `max_frames`.
pub const MAX_CONFIG_MAX_FRAMES: usize = 10_000;
/// Full-frame normalized region used when a keyframe has no explicit bbox.
pub const DEFAULT_OCR_REGION: OcrRegion = OcrRegion { x: 0, y: 0, width: 100, height: 100 };

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VisualIndexError {
    InvalidConfig(String),
    InvalidFps,
    InvalidTotalFrames(i64),
    InvalidInterval(String),
    FrameOutOfRange(i64),
    SceneCutOutOfRange(i64),
    DuplicateFrameId(i64),
    InvalidTime(i64),
    TimeOverflow(i64),
    InvalidRegion(OcrRegion),
    InvalidOcrText(String),
    EmptySourceId,
    InvalidFingerprint,
    InvalidCacheKey(String),
    CacheMetadataMismatch,
    CacheMiss,
    UnsupportedSchemaVersion(u32),
    InvalidShot(String),
    InvalidSamplingPlan(String),
    InvalidExecution(String),
    InvalidCacheEntry(String),
    Provider(String),
}

impl fmt::Display for VisualIndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(reason) => write!(f, "invalid visual index config: {reason}"),
            Self::InvalidFps => write!(f, "invalid frame rate"),
            Self::InvalidTotalFrames(frames) => write!(f, "invalid total_frames: {frames}"),
            Self::InvalidInterval(reason) => write!(f, "invalid interval: {reason}"),
            Self::FrameOutOfRange(frame) => write!(f, "frame out of range: {frame}"),
            Self::SceneCutOutOfRange(frame) => write!(f, "scene cut out of range: {frame}"),
            Self::DuplicateFrameId(frame) => write!(f, "duplicate frame id: {frame}"),
            Self::InvalidTime(time_ms) => write!(f, "invalid time_ms: {time_ms}"),
            Self::TimeOverflow(frame) => write!(f, "time conversion overflow for frame {frame}"),
            Self::InvalidRegion(region) => write!(
                f,
                "invalid normalized region: x={} y={} width={} height={}",
                region.x, region.y, region.width, region.height
            ),
            Self::InvalidOcrText(reason) => write!(f, "invalid OCR text data: {reason}"),
            Self::EmptySourceId => write!(f, "source_id must not be empty"),
            Self::InvalidFingerprint => write!(f, "asset fingerprint must not be empty or unsafe"),
            Self::InvalidCacheKey(reason) => write!(f, "invalid cache key: {reason}"),
            Self::CacheMetadataMismatch => write!(f, "cache entry metadata does not match"),
            Self::CacheMiss => write!(f, "visual index cache key not found"),
            Self::UnsupportedSchemaVersion(version) => {
                write!(f, "unsupported visual index schema version: {version}")
            }
            Self::InvalidShot(reason) => write!(f, "invalid indexed shot: {reason}"),
            Self::InvalidSamplingPlan(reason) => {
                write!(f, "invalid sampling plan: {reason}")
            }
            Self::InvalidExecution(reason) => {
                write!(f, "invalid OCR execution: {reason}")
            }
            Self::InvalidCacheEntry(reason) => {
                write!(f, "invalid visual index cache entry: {reason}")
            }
            Self::Provider(reason) => write!(f, "OCR provider error: {reason}"),
        }
    }
}

impl std::error::Error for VisualIndexError {}

// ---------------------------------------------------------------------------
// Deterministic helpers (no external hash dependency)
// ---------------------------------------------------------------------------

fn fnv1a64(bytes: &[u8], seed: u64) -> u64 {
    let mut hash = seed;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn stable_digest_hex(parts: &[&str]) -> String {
    let mut canonical = String::new();
    for part in parts {
        canonical.push_str(&part.len().to_string());
        canonical.push(':');
        canonical.push_str(part);
        canonical.push('|');
    }
    let low = fnv1a64(canonical.as_bytes(), 0xcbf29ce484222325);
    let high = fnv1a64(canonical.as_bytes(), 0x84222325cbf29ce4);
    format!("{high:016x}{low:016x}")
}

fn validate_fps(fps_num: u32, fps_den: u32) -> Result<(), VisualIndexError> {
    if fps_num == 0 || fps_den == 0 {
        return Err(VisualIndexError::InvalidFps);
    }
    Ok(())
}

/// Deterministic floor conversion matching T30-A's `frame_to_ms`.
pub fn frame_to_time_ms(
    frame: i64,
    fps_num: u32,
    fps_den: u32,
) -> Result<i64, VisualIndexError> {
    validate_fps(fps_num, fps_den)?;
    if frame < 0 {
        return Err(VisualIndexError::FrameOutOfRange(frame));
    }
    let numerator = i128::from(frame) * 1_000 * i128::from(fps_den);
    let value = numerator / i128::from(fps_num);
    i64::try_from(value).map_err(|_| VisualIndexError::TimeOverflow(frame))
}

fn ms_to_frames_ceil(ms: u32, fps_num: u32, fps_den: u32) -> Result<i64, VisualIndexError> {
    validate_fps(fps_num, fps_den)?;
    let numerator = i128::from(ms) * i128::from(fps_num);
    let denominator = 1_000i128 * i128::from(fps_den);
    let frames = (numerator + denominator - 1) / denominator;
    i64::try_from(frames).map_err(|_| VisualIndexError::TimeOverflow(i64::MAX))
}

fn ceil_div_i64(value: i64, divisor: i64) -> i64 {
    if divisor <= 0 {
        return value;
    }
    ((i128::from(value) + i128::from(divisor) - 1) / i128::from(divisor)) as i64
}

fn validate_region(region: OcrRegion) -> Result<(), VisualIndexError> {
    let right = u32::from(region.x) + u32::from(region.width);
    let bottom = u32::from(region.y) + u32::from(region.height);
    if region.width == 0
        || region.height == 0
        || region.x > 100
        || region.y > 100
        || right > 100
        || bottom > 100
    {
        return Err(VisualIndexError::InvalidRegion(region));
    }
    Ok(())
}

fn sort_regions_in_place(regions: &mut Vec<OcrRegion>) {
    regions.sort_by_key(|r| (r.y, r.x, r.height, r.width));
    regions.dedup();
}

fn normalize_regions(regions: &[OcrRegion]) -> Result<Vec<OcrRegion>, VisualIndexError> {
    for region in regions {
        validate_region(*region)?;
    }
    let mut output = regions.to_vec();
    sort_regions_in_place(&mut output);
    Ok(output)
}

fn region_contained(inner: OcrRegion, outer: OcrRegion) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && u32::from(inner.x) + u32::from(inner.width)
            <= u32::from(outer.x) + u32::from(outer.width)
        && u32::from(inner.y) + u32::from(inner.height)
            <= u32::from(outer.y) + u32::from(outer.height)
}

/// Complete disallowed control/format set (C0/C1 controls and Unicode format
/// characters). Normal CJK text, single-codepoint emoji, variation selectors
/// and skin-tone modifiers are preserved. ZWJ (U+200D) is deliberately dropped
/// as part of `200B..=200F`, so ZWJ emoji sequences are split into their
/// visible components; this step has no emoji-sequence parser.
fn is_disallowed_format_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch as u32,
            0x00AD
                | 0x0600..=0x0605
                | 0x061C
                | 0x06DD
                | 0x070F
                | 0x0890..=0x0891
                | 0x08E2
                | 0x180E
                | 0x200B..=0x200F
                | 0x2028..=0x202E
                | 0x2060..=0x206F
                | 0xFEFF
                | 0xFFF9..=0xFFFB
                | 0x110BD
                | 0x110CD
                | 0x13430..=0x1343F
                | 0x1BCA0..=0x1BCA3
                | 0x1D173..=0x1D17A
                | 0xE0001
                | 0xE0020..=0xE007F
        )
}

fn sanitize_with_limit(raw: &str, max_chars: usize) -> String {
    let mut output = String::new();
    let mut count = 0usize;
    let mut pending_space = false;
    for ch in raw.chars() {
        // Line/paragraph separators are format characters for this data layer.
        if matches!(ch as u32, 0x2028 | 0x2029) {
            continue;
        }
        if ch.is_whitespace() {
            if !output.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if is_disallowed_format_char(ch) {
            continue;
        }
        if pending_space {
            if count >= max_chars {
                break;
            }
            output.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max_chars {
            break;
        }
        output.push(ch);
        count += 1;
    }
    output
}

/// Sanitize OCR text as untrusted data: drop control/format characters,
/// collapse whitespace, trim, and cap at [`MAX_OCR_TEXT_CHARS`] characters.
pub fn sanitize_ocr_text(raw: &str) -> String {
    sanitize_with_limit(raw, MAX_OCR_TEXT_CHARS)
}

/// Return a short, sanitized on-demand OCR excerpt capped to `max_chars`
/// characters (also capped at [`MAX_OCR_TEXT_CHARS`]). Search candidates reuse
/// T30-A's bounded evidence text (`MAX_OCR_TEXT_CHARS`); this shorter excerpt
/// is for explicit on-demand display and is not forced over T30-A's contract.
pub fn ocr_text_excerpt(raw: &str, max_chars: usize) -> String {
    let max_chars = max_chars.min(MAX_OCR_TEXT_CHARS);
    if max_chars == 0 {
        return String::new();
    }
    let sanitized = sanitize_ocr_text(raw);
    if sanitized.chars().count() <= max_chars {
        return sanitized;
    }
    let mut output: String = sanitized.chars().take(max_chars.saturating_sub(1)).collect();
    output.push('…');
    output
}

fn sanitize_text_field(raw: &str, max_chars: usize) -> Option<String> {
    let output = sanitize_with_limit(raw, max_chars);
    (!output.is_empty()).then_some(output)
}

fn sanitize_source_filename(raw: &str) -> Option<String> {
    let basename = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    sanitize_text_field(basename, 80)
}

fn normalize_width_char(ch: char) -> char {
    match ch as u32 {
        0x3000 => ' ',
        0xFF01..=0xFF5E => char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch),
        _ => ch,
    }
}

fn normalize_label(input: &str) -> String {
    let mut output = String::new();
    for ch in input.chars() {
        let ch = normalize_width_char(ch);
        for lower in ch.to_lowercase() {
            if lower.is_alphanumeric() {
                output.push(lower);
            }
        }
    }
    output
}

fn hamming_distance(left: u64, right: u64) -> u32 {
    (left ^ right).count_ones()
}

fn kind_rank(kind: OcrKind) -> u8 {
    match kind {
        OcrKind::Other => 0,
        OcrKind::SingleFrameTitle => 1,
        OcrKind::Button => 2,
        OcrKind::ActionText => 3,
    }
}

fn validate_identifier(value: &str, max_chars: usize) -> Option<&str> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > max_chars
        || trimmed.chars().any(is_disallowed_format_char)
    {
        return None;
    }
    Some(trimmed)
}

// ---------------------------------------------------------------------------
// Configuration and cache key
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisualIndexConfig {
    pub indexer_version: u32,
    pub sample_fps_num: u32,
    pub sample_fps_den: u32,
    pub window_ms: u32,
    pub min_gap_ms: u32,
    pub dedup_threshold: u8,
    pub ocr_language: String,
    pub ocr_engine_version: String,
    pub max_frames: usize,
}

impl VisualIndexConfig {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        indexer_version: u32,
        sample_fps_num: u32,
        sample_fps_den: u32,
        window_ms: u32,
        min_gap_ms: u32,
        dedup_threshold: u8,
        ocr_language: &str,
        ocr_engine_version: &str,
        max_frames: usize,
    ) -> Self {
        Self {
            indexer_version,
            sample_fps_num,
            sample_fps_den,
            window_ms,
            min_gap_ms,
            dedup_threshold,
            ocr_language: ocr_language.to_owned(),
            ocr_engine_version: ocr_engine_version.to_owned(),
            max_frames,
        }
    }

    pub fn validate(&self) -> Result<(), VisualIndexError> {
        if self.indexer_version == 0 {
            return Err(VisualIndexError::InvalidConfig(
                "indexer_version must be non-zero".to_owned(),
            ));
        }
        if self.sample_fps_num == 0 || self.sample_fps_den == 0 {
            return Err(VisualIndexError::InvalidConfig(
                "sample_fps must be a valid non-zero fraction".to_owned(),
            ));
        }
        if self.window_ms == 0 {
            return Err(VisualIndexError::InvalidConfig(
                "window_ms must be non-zero".to_owned(),
            ));
        }
        if self.min_gap_ms == 0 {
            return Err(VisualIndexError::InvalidConfig(
                "min_gap_ms must be non-zero".to_owned(),
            ));
        }
        if self.dedup_threshold > 64 {
            return Err(VisualIndexError::InvalidConfig(
                "dedup_threshold must be <= 64".to_owned(),
            ));
        }
        let language = validate_identifier(&self.ocr_language, 32).ok_or_else(|| {
            VisualIndexError::InvalidConfig(
                "ocr_language must be 1..=32 safe characters".to_owned(),
            )
        })?;
        if language != self.ocr_language {
            return Err(VisualIndexError::InvalidConfig(
                "ocr_language must not have surrounding whitespace".to_owned(),
            ));
        }
        let engine = validate_identifier(&self.ocr_engine_version, 64).ok_or_else(|| {
            VisualIndexError::InvalidConfig(
                "ocr_engine_version must be 1..=64 safe characters".to_owned(),
            )
        })?;
        if engine != self.ocr_engine_version {
            return Err(VisualIndexError::InvalidConfig(
                "ocr_engine_version must not have surrounding whitespace".to_owned(),
            ));
        }
        if self.max_frames == 0 || self.max_frames > MAX_CONFIG_MAX_FRAMES {
            return Err(VisualIndexError::InvalidConfig(format!(
                "max_frames must be 1..={MAX_CONFIG_MAX_FRAMES}"
            )));
        }
        Ok(())
    }

    /// Deterministic, unambiguous canonical config key string.
    pub fn cache_key_string(&self) -> Result<String, VisualIndexError> {
        self.validate()?;
        let fields = [
            "cutline.visual_index.config.v1".to_owned(),
            format!("indexer_version={}", self.indexer_version),
            format!("sample_fps={}/{}", self.sample_fps_num, self.sample_fps_den),
            format!("window_ms={}", self.window_ms),
            format!("min_gap_ms={}", self.min_gap_ms),
            format!("dedup_threshold={}", self.dedup_threshold),
            format!("ocr_language={}", self.ocr_language),
            format!("ocr_engine_version={}", self.ocr_engine_version),
            format!("max_frames={}", self.max_frames),
        ];
        let mut out = String::new();
        for field in fields {
            out.push_str(&field.len().to_string());
            out.push(':');
            out.push_str(&field);
            out.push(';');
        }
        Ok(out)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisualIndexCacheKey {
    pub asset_fingerprint: String,
    pub source_id: String,
    pub config_key: String,
}

impl VisualIndexCacheKey {
    pub fn compute(
        asset_fingerprint: &str,
        source_id: &str,
        config: &VisualIndexConfig,
    ) -> Result<Self, VisualIndexError> {
        let fingerprint = validate_identifier(asset_fingerprint, 256)
            .ok_or(VisualIndexError::InvalidFingerprint)?;
        let source = validate_identifier(source_id, 256)
            .ok_or(VisualIndexError::EmptySourceId)?;
        let config_key = config.cache_key_string()?;
        Ok(Self {
            asset_fingerprint: fingerprint.to_owned(),
            source_id: source.to_owned(),
            config_key,
        })
    }

    pub fn validate(&self) -> Result<(), VisualIndexError> {
        if validate_identifier(&self.asset_fingerprint, 256)
            != Some(self.asset_fingerprint.as_str())
        {
            return Err(VisualIndexError::InvalidFingerprint);
        }
        if validate_identifier(&self.source_id, 256) != Some(self.source_id.as_str()) {
            return Err(VisualIndexError::EmptySourceId);
        }
        if validate_identifier(&self.config_key, 2048) != Some(self.config_key.as_str()) {
            return Err(VisualIndexError::InvalidCacheKey(
                "config_key must be non-empty, trimmed and safe".to_owned(),
            ));
        }
        Ok(())
    }

    pub fn digest_hex(&self) -> String {
        stable_digest_hex(&[
            "visual-index-cache-key-v1",
            &self.asset_fingerprint,
            &self.source_id,
            &self.config_key,
        ])
    }
}

// ---------------------------------------------------------------------------
// Frame observations and sampling plan
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameOcrText {
    pub text: String,
    pub region: OcrRegion,
    pub confidence: u8,
    #[serde(default)]
    pub kind: OcrKind,
    #[serde(default)]
    pub repeated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameObservation {
    pub frame_index: i64,
    pub time_ms: i64,
    pub perceptual_hash: u64,
    #[serde(default)]
    pub scene_cut: bool,
    #[serde(default)]
    pub changed_regions: Vec<OcrRegion>,
    #[serde(default)]
    pub menu_changed: bool,
    #[serde(default)]
    pub popup_changed: bool,
    #[serde(default)]
    pub scroll_changed: bool,
    #[serde(default)]
    pub ocr: Vec<FrameOcrText>,
}

impl FrameObservation {
    pub fn is_near_duplicate(&self, other: &FrameObservation, threshold: u8) -> bool {
        !self.scene_cut
            && !other.scene_cut
            && !self.menu_changed
            && !other.menu_changed
            && !self.popup_changed
            && !other.popup_changed
            && !self.scroll_changed
            && !other.scroll_changed
            && self.changed_regions.is_empty()
            && other.changed_regions.is_empty()
            && hamming_distance(self.perceptual_hash, other.perceptual_hash)
                <= u32::from(threshold)
            && frame_ocr_signature_raw(self) == frame_ocr_signature_raw(other)
    }
}

fn frame_ocr_signature_raw(obs: &FrameObservation) -> Vec<(String, OcrRegion, OcrKind)> {
    let mut items: Vec<(String, OcrRegion, OcrKind)> = obs
        .ocr
        .iter()
        .map(|item| (sanitize_ocr_text(&item.text), item.region, item.kind))
        .filter(|(text, _, _)| !text.is_empty())
        .collect();
    items.sort_by_key(|(text, region, kind)| {
        (text.clone(), region.y, region.x, region.height, region.width, kind_rank(*kind))
    });
    items
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameRole {
    StartBoundary,
    EndBoundary,
    SceneCut,
    ChangeBefore,
    ChangeAt,
    ChangeAfter,
    MenuChange,
    PopupChange,
    ScrollChange,
    DenseChangeWindow,
    StaticSample,
    TargetBoundary,
    TargetSample,
}

impl FrameRole {
    pub fn is_ocr_eligible(self) -> bool {
        matches!(
            self,
            Self::SceneCut
                | Self::ChangeBefore
                | Self::ChangeAt
                | Self::ChangeAfter
                | Self::MenuChange
                | Self::PopupChange
                | Self::ScrollChange
                | Self::TargetBoundary
                | Self::TargetSample
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SampledFrame {
    pub frame_index: i64,
    pub time_ms: i64,
    pub roles: Vec<FrameRole>,
    #[serde(default)]
    pub regions: Vec<OcrRegion>,
}

impl SampledFrame {
    pub fn ocr_eligible(&self) -> bool {
        self.roles.iter().any(|role| role.is_ocr_eligible())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamplingPlan {
    pub schema_version: u32,
    pub total_frames: i64,
    pub fps_num: u32,
    pub fps_den: u32,
    #[serde(default)]
    pub scope: Option<FrameInterval>,
    pub requested: Vec<SampledFrame>,
    pub deduplicated_observations: usize,
    pub change_events: usize,
    pub static_interval_frames: i64,
    pub static_samples_thinned: bool,
    pub truncated: bool,
    /// Roles dropped or limited by the `max_frames` budget. `StaticSample` is
    /// recorded when the static grid is thinned or no static frame fits.
    #[serde(default)]
    pub dropped_roles: Vec<FrameRole>,
    pub sampled_ratio_ppm: u64,
}

impl SamplingPlan {
    pub fn len(&self) -> usize {
        self.requested.len()
    }

    pub fn is_empty(&self) -> bool {
        self.requested.is_empty()
    }
}

#[derive(Clone, Debug)]
struct PendingFrame {
    roles: Vec<FrameRole>,
    regions: Vec<OcrRegion>,
    priority: u8,
}

/// Budget priority: key change/cut frames first, boundaries second, action
/// before/after context third, dense window fourth, static samples last.
fn role_priority(role: FrameRole) -> u8 {
    match role {
        FrameRole::SceneCut
        | FrameRole::ChangeAt
        | FrameRole::MenuChange
        | FrameRole::PopupChange
        | FrameRole::ScrollChange => 5,
        FrameRole::StartBoundary
        | FrameRole::EndBoundary
        | FrameRole::TargetBoundary
        | FrameRole::TargetSample => 4,
        FrameRole::ChangeBefore | FrameRole::ChangeAfter => 3,
        FrameRole::DenseChangeWindow => 2,
        FrameRole::StaticSample => 1,
    }
}

fn insert_pending(
    map: &mut BTreeMap<i64, PendingFrame>,
    frame: i64,
    role: FrameRole,
    _caller_priority: u8,
    regions: &[OcrRegion],
) {
    let priority = role_priority(role);
    let entry = map.entry(frame).or_insert_with(|| PendingFrame {
        roles: Vec::new(),
        regions: Vec::new(),
        priority,
    });
    if !entry.roles.contains(&role) {
        entry.roles.push(role);
        entry.roles.sort();
    }
    entry.priority = entry.priority.max(priority);
    for region in regions {
        if !entry.regions.contains(region) {
            entry.regions.push(*region);
        }
    }
    sort_regions_in_place(&mut entry.regions);
}

fn validate_observations(
    observations: &[FrameObservation],
    total_frames: i64,
    fps_num: u32,
    fps_den: u32,
) -> Result<Vec<(FrameObservation, Vec<OcrRegion>)>, VisualIndexError> {
    let mut seen = BTreeSet::new();
    let mut validated = Vec::with_capacity(observations.len());
    for obs in observations {
        if obs.frame_index < 0 || obs.frame_index >= total_frames {
            return Err(VisualIndexError::FrameOutOfRange(obs.frame_index));
        }
        if !seen.insert(obs.frame_index) {
            return Err(VisualIndexError::DuplicateFrameId(obs.frame_index));
        }
        if obs.time_ms < 0 {
            return Err(VisualIndexError::InvalidTime(obs.time_ms));
        }
        let expected = frame_to_time_ms(obs.frame_index, fps_num, fps_den)?;
        if obs.time_ms != expected {
            return Err(VisualIndexError::InvalidTime(obs.time_ms));
        }
        let regions = normalize_regions(&obs.changed_regions)?;
        for item in &obs.ocr {
            validate_region(item.region)?;
        }
        validated.push((obs.clone(), regions));
    }
    validated.sort_by_key(|(obs, _)| obs.frame_index);
    Ok(validated)
}

fn validate_scene_cuts(
    scene_cuts: &[i64],
    total_frames: i64,
) -> Result<BTreeSet<i64>, VisualIndexError> {
    let mut cuts = BTreeSet::new();
    for &cut in scene_cuts {
        if cut < 0 || cut >= total_frames {
            return Err(VisualIndexError::SceneCutOutOfRange(cut));
        }
        cuts.insert(cut);
    }
    Ok(cuts)
}

#[derive(Clone, Debug)]
struct DenseWindow {
    start: i64,
    end: i64,
    step: i64,
    regions: Vec<OcrRegion>,
}

/// Plan sparse frame analysis. It never enumerates every source frame: anchors
/// are bounded by input events, dense change windows are bounded by
/// `config.max_frames`, and static sampling is calculated analytically.
#[allow(clippy::too_many_arguments)]
pub fn plan_frame_sampling(
    total_frames: i64,
    fps_num: u32,
    fps_den: u32,
    config: &VisualIndexConfig,
    observations: &[FrameObservation],
    scene_cuts: &[i64],
    scope: Option<FrameInterval>,
) -> Result<SamplingPlan, VisualIndexError> {
    config.validate()?;
    validate_fps(fps_num, fps_den)?;
    if total_frames <= 0 {
        return Err(VisualIndexError::InvalidTotalFrames(total_frames));
    }
    // Fail early on frame->ms overflow instead of panicking later.
    frame_to_time_ms(total_frames - 1, fps_num, fps_den)?;

    let (domain_start, domain_end) = if let Some(scope) = scope {
        if !scope.is_valid() || scope.end_frame > total_frames {
            return Err(VisualIndexError::InvalidInterval(format!(
                "scope [{}, {}) outside [0, {total_frames})",
                scope.start_frame, scope.end_frame
            )));
        }
        (scope.start_frame, scope.end_frame)
    } else {
        (0, total_frames)
    };

    let validated = validate_observations(observations, total_frames, fps_num, fps_den)?;
    let mut cuts = validate_scene_cuts(scene_cuts, total_frames)?;
    for (obs, _) in &validated {
        if obs.scene_cut {
            cuts.insert(obs.frame_index);
        }
    }
    let in_scope_cuts: BTreeSet<i64> = cuts
        .iter()
        .copied()
        .filter(|&cut| cut > domain_start && cut < domain_end)
        .collect();

    let window_frames = ms_to_frames_ceil(config.window_ms, fps_num, fps_den)?.max(1);
    let min_gap_frames = ms_to_frames_ceil(config.min_gap_ms, fps_num, fps_den)?.max(1);
    let static_interval_frames = {
        let numerator = i128::from(fps_num) * i128::from(config.sample_fps_den);
        let denominator = i128::from(fps_den) * i128::from(config.sample_fps_num);
        let frames = (numerator + denominator - 1) / denominator;
        i64::try_from(frames)
            .map_err(|_| VisualIndexError::TimeOverflow(i64::MAX))?
            .max(1)
    };

    let mut anchors: BTreeMap<i64, PendingFrame> = BTreeMap::new();
    let boundary_role = if scope.is_some() {
        FrameRole::TargetBoundary
    } else {
        FrameRole::StartBoundary
    };
    insert_pending(&mut anchors, domain_start, boundary_role, 3, &[]);
    if domain_end - 1 != domain_start {
        let end_role = if scope.is_some() {
            FrameRole::TargetBoundary
        } else {
            FrameRole::EndBoundary
        };
        insert_pending(&mut anchors, domain_end - 1, end_role, 3, &[]);
    }
    for &cut in &in_scope_cuts {
        insert_pending(&mut anchors, cut, FrameRole::SceneCut, 3, &[]);
    }

    let mut dense_windows = Vec::new();
    let mut deduplicated_observations = 0usize;
    let mut change_events = 0usize;
    let mut previous: Option<&FrameObservation> = None;

    for (obs, regions) in &validated {
        if !(domain_start <= obs.frame_index && obs.frame_index < domain_end) {
            continue;
        }
        let scene_changed = obs.scene_cut || in_scope_cuts.contains(&obs.frame_index);
        let flags = obs.menu_changed || obs.popup_changed || obs.scroll_changed;
        let ocr_changed = previous
            .map(|prev| frame_ocr_signature_raw(prev) != frame_ocr_signature_raw(obs))
            .unwrap_or(false);
        let hash_changed = previous
            .map(|prev| {
                hamming_distance(prev.perceptual_hash, obs.perceptual_hash)
                    > u32::from(config.dedup_threshold)
            })
            .unwrap_or(false);
        let changed = scene_changed
            || flags
            || !regions.is_empty()
            || ocr_changed
            || hash_changed;

        if changed {
            change_events += 1;
            if scene_changed {
                insert_pending(&mut anchors, obs.frame_index, FrameRole::SceneCut, 3, regions);
            }
            if obs.menu_changed {
                insert_pending(&mut anchors, obs.frame_index, FrameRole::MenuChange, 3, regions);
            }
            if obs.popup_changed {
                insert_pending(&mut anchors, obs.frame_index, FrameRole::PopupChange, 3, regions);
            }
            if obs.scroll_changed {
                insert_pending(&mut anchors, obs.frame_index, FrameRole::ScrollChange, 3, regions);
            }
            insert_pending(&mut anchors, obs.frame_index, FrameRole::ChangeAt, 3, regions);

            if obs.frame_index > domain_start {
                let before = obs
                    .frame_index
                    .saturating_sub(window_frames)
                    .max(domain_start);
                if before < obs.frame_index {
                    insert_pending(&mut anchors, before, FrameRole::ChangeBefore, 3, regions);
                }
            }
            if obs.frame_index < domain_end - 1 {
                let after = obs
                    .frame_index
                    .saturating_add(window_frames)
                    .min(domain_end - 1);
                if after > obs.frame_index {
                    insert_pending(&mut anchors, after, FrameRole::ChangeAfter, 3, regions);
                }
            }

            let window_start = obs
                .frame_index
                .saturating_sub(window_frames)
                .max(domain_start);
            let window_end = obs
                .frame_index
                .saturating_add(window_frames)
                .min(domain_end - 1);
            let span = i128::from(window_end - window_start);
            let mut step = min_gap_frames;
            if span > 0 && span / i128::from(step) > config.max_frames as i128 {
                step = ceil_div_i64(
                    i64::try_from(span).unwrap_or(i64::MAX),
                    config.max_frames as i64,
                )
                .max(min_gap_frames)
                .max(1);
            }
            dense_windows.push(DenseWindow {
                start: window_start,
                end: window_end,
                step,
                regions: regions.clone(),
            });
        } else if previous.is_some() {
            deduplicated_observations += 1;
        }
        previous = Some(obs);
    }

    let mut truncated = false;
    let mut dropped_roles: BTreeSet<FrameRole> = BTreeSet::new();
    if anchors.len() > config.max_frames {
        truncated = true;
        let mut keyed: Vec<(u8, i64)> = anchors
            .iter()
            .map(|(frame, pending)| (pending.priority, *frame))
            .collect();
        keyed.sort_by(|left, right| {
            right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1))
        });
        let keep: BTreeSet<i64> = keyed
            .into_iter()
            .take(config.max_frames)
            .map(|(_, frame)| frame)
            .collect();
        for (frame, pending) in &anchors {
            if !keep.contains(frame) {
                dropped_roles.extend(pending.roles.iter().copied());
            }
        }
        anchors.retain(|frame, _| keep.contains(frame));
    }

    'dense: for window in &dense_windows {
        let mut frame = window.start;
        while frame <= window.end {
            if anchors.contains_key(&frame) {
                insert_pending(
                    &mut anchors,
                    frame,
                    FrameRole::DenseChangeWindow,
                    2,
                    &window.regions,
                );
            } else {
                if anchors.len() >= config.max_frames {
                    truncated = true;
                    dropped_roles.insert(FrameRole::DenseChangeWindow);
                    break 'dense;
                }
                insert_pending(
                    &mut anchors,
                    frame,
                    FrameRole::DenseChangeWindow,
                    2,
                    &window.regions,
                );
            }
            if window.end - frame < window.step {
                break;
            }
            frame += window.step;
        }
    }

    let mut static_samples_thinned = false;
    let mut effective_static_interval = static_interval_frames;
    let domain_len = domain_end - domain_start;
    let natural_count = (i128::from(domain_len) + i128::from(static_interval_frames) - 1)
        / i128::from(static_interval_frames);
    let remaining = config.max_frames.saturating_sub(anchors.len());
    if remaining == 0 {
        if natural_count > 0 {
            // Static sampling is the lowest priority; record clearly that the
            // budget could not include any static sample.
            static_samples_thinned = true;
            dropped_roles.insert(FrameRole::StaticSample);
        }
    } else if natural_count <= remaining as i128 {
        let mut k = 0i128;
        while k < natural_count {
            let offset = k * i128::from(static_interval_frames);
            let frame = domain_start + i64::try_from(offset).unwrap_or(i64::MAX);
            if frame >= domain_end {
                break;
            }
            if !anchors.contains_key(&frame) && anchors.len() < config.max_frames {
                insert_pending(&mut anchors, frame, FrameRole::StaticSample, 1, &[]);
            } else if anchors.contains_key(&frame) {
                insert_pending(&mut anchors, frame, FrameRole::StaticSample, 1, &[]);
            }
            k += 1;
        }
    } else {
        static_samples_thinned = true;
        dropped_roles.insert(FrameRole::StaticSample);
        let thinned_step =
            ceil_div_i64(domain_len, remaining as i64).max(static_interval_frames);
        effective_static_interval = thinned_step;
        let mut k = 0i128;
        while k < remaining as i128 && anchors.len() < config.max_frames {
            let offset = i128::from(thinned_step) * k + i128::from(thinned_step) / 2;
            let frame = match i64::try_from(offset) {
                Ok(value) => domain_start.saturating_add(value),
                Err(_) => break,
            };
            if frame >= domain_end {
                break;
            }
            if !anchors.contains_key(&frame) {
                insert_pending(&mut anchors, frame, FrameRole::StaticSample, 1, &[]);
            }
            k += 1;
        }
    }

    let mut requested = Vec::with_capacity(anchors.len());
    for (frame_index, pending) in anchors {
        let mut roles = pending.roles;
        roles.sort();
        roles.dedup();
        let mut regions = pending.regions;
        sort_regions_in_place(&mut regions);
        requested.push(SampledFrame {
            frame_index,
            time_ms: frame_to_time_ms(frame_index, fps_num, fps_den)?,
            roles,
            regions,
        });
    }
    let requested_count = requested.len() as i128;
    let sampled_ratio_ppm =
        ((requested_count * 1_000_000) / i128::from(total_frames)).max(0) as u64;

    Ok(SamplingPlan {
        schema_version: LOCAL_VISUAL_INDEX_SCHEMA_VERSION,
        total_frames,
        fps_num,
        fps_den,
        scope,
        requested,
        deduplicated_observations,
        change_events,
        static_interval_frames: effective_static_interval,
        static_samples_thinned,
        truncated,
        dropped_roles: dropped_roles.into_iter().collect(),
        sampled_ratio_ppm,
    })
}

/// Pure local-change strategy wrapper.
#[derive(Clone, Debug)]
pub struct LocalChangeDetector {
    config: VisualIndexConfig,
}

impl LocalChangeDetector {
    pub fn new(config: VisualIndexConfig) -> Result<Self, VisualIndexError> {
        config.validate()?;
        Ok(Self { config })
    }

    pub fn config(&self) -> &VisualIndexConfig {
        &self.config
    }

    pub fn is_near_duplicate(&self, left: &FrameObservation, right: &FrameObservation) -> bool {
        left.is_near_duplicate(right, self.config.dedup_threshold)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn plan_sampling(
        &self,
        total_frames: i64,
        fps_num: u32,
        fps_den: u32,
        observations: &[FrameObservation],
        scene_cuts: &[i64],
        scope: Option<FrameInterval>,
    ) -> Result<SamplingPlan, VisualIndexError> {
        plan_frame_sampling(
            total_frames,
            fps_num,
            fps_den,
            &self.config,
            observations,
            scene_cuts,
            scope,
        )
    }
}

// ---------------------------------------------------------------------------
// OCR plan and injected provider
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OcrScope {
    pub interval: FrameInterval,
    #[serde(default)]
    pub regions: Vec<OcrRegion>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OcrTask {
    pub frame_index: i64,
    pub time_ms: i64,
    pub regions: Vec<OcrRegion>,
    pub language: String,
    pub engine_version: String,
    pub roles: Vec<FrameRole>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OcrPlan {
    pub schema_version: u32,
    pub key: VisualIndexCacheKey,
    pub total_frames: i64,
    pub fps_num: u32,
    pub fps_den: u32,
    #[serde(default)]
    pub target_interval: Option<FrameInterval>,
    pub tasks: Vec<OcrTask>,
    pub skipped_cached: usize,
    pub skipped_static: usize,
    pub cached_frames: Vec<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OcrFrameResult {
    pub frame_index: i64,
    pub time_ms: i64,
    pub regions: Vec<OcrRegion>,
    pub observations: Vec<FrameOcrText>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OcrExecution {
    pub schema_version: u32,
    pub key: VisualIndexCacheKey,
    pub total_frames: i64,
    pub fps_num: u32,
    pub fps_den: u32,
    pub calls: Vec<OcrTask>,
    pub frames: Vec<OcrFrameResult>,
}

pub trait OcrProvider {
    fn recognize(&mut self, task: &OcrTask) -> Result<Vec<FrameOcrText>, VisualIndexError>;
}

fn validate_sampling_plan(sampling: &SamplingPlan) -> Result<(), VisualIndexError> {
    if sampling.schema_version != LOCAL_VISUAL_INDEX_SCHEMA_VERSION {
        return Err(VisualIndexError::UnsupportedSchemaVersion(sampling.schema_version));
    }
    validate_fps(sampling.fps_num, sampling.fps_den)?;
    if sampling.total_frames <= 0 {
        return Err(VisualIndexError::InvalidTotalFrames(sampling.total_frames));
    }
    // Fail closed on extreme frame->ms overflow (u32 millisecond window math
    // stays in i128 before conversion).
    frame_to_time_ms(sampling.total_frames - 1, sampling.fps_num, sampling.fps_den)?;
    if let Some(scope) = sampling.scope {
        validate_interval_within(scope, sampling.total_frames, "sampling scope")?;
    }
    let mut seen = BTreeSet::new();
    for frame in &sampling.requested {
        if frame.frame_index < 0 || frame.frame_index >= sampling.total_frames {
            return Err(VisualIndexError::FrameOutOfRange(frame.frame_index));
        }
        if !seen.insert(frame.frame_index) {
            return Err(VisualIndexError::DuplicateFrameId(frame.frame_index));
        }
        if frame.time_ms != frame_to_time_ms(frame.frame_index, sampling.fps_num, sampling.fps_den)? {
            return Err(VisualIndexError::InvalidTime(frame.time_ms));
        }
        for region in &frame.regions {
            validate_region(*region)?;
        }
    }
    Ok(())
}

/// Plan OCR only for key/change frames, using cache hits to avoid duplicate
/// engine calls. With a `scope`, only frames inside that single interval are
/// considered and the scope regions override the change bbox list. If the
/// full sampling plan has no OCR-eligible frame inside the explicit scope
/// (for example a static source), sparse target boundaries/representative
/// frame are added. If the sampling plan itself was scoped, the OCR scope must
/// be contained within that sampling scope.
pub fn plan_ocr(
    sampling: &SamplingPlan,
    config: &VisualIndexConfig,
    cache: &VisualIndexCache,
    key: &VisualIndexCacheKey,
    scope: Option<&OcrScope>,
) -> Result<OcrPlan, VisualIndexError> {
    config.validate()?;
    validate_sampling_plan(sampling)?;
    key.validate()?;
    let expected_config_key = config.cache_key_string()?;
    if key.config_key != expected_config_key {
        return Err(VisualIndexError::InvalidCacheKey(
            "config_key does not match explicit config".to_owned(),
        ));
    }
    if cache.schema_version != LOCAL_VISUAL_INDEX_SCHEMA_VERSION {
        return Err(VisualIndexError::UnsupportedSchemaVersion(cache.schema_version));
    }
    cache.validate()?;
    let cached_entry = if let Some(entry) = cache.get(key) {
        if entry.total_frames != sampling.total_frames
            || entry.fps_num != sampling.fps_num
            || entry.fps_den != sampling.fps_den
        {
            return Err(VisualIndexError::CacheMetadataMismatch);
        }
        Some(entry)
    } else {
        None
    };
    let scope_regions = if let Some(scope) = scope {
        if !scope.interval.is_valid() || scope.interval.end_frame > sampling.total_frames {
            return Err(VisualIndexError::InvalidInterval(format!(
                "OCR scope [{}, {}) outside [0, {})",
                scope.interval.start_frame, scope.interval.end_frame, sampling.total_frames
            )));
        }
        if let Some(sampling_scope) = sampling.scope
            && (scope.interval.start_frame < sampling_scope.start_frame
                || scope.interval.end_frame > sampling_scope.end_frame)
        {
            return Err(VisualIndexError::InvalidInterval(format!(
                "OCR scope [{}, {}) outside sampling scope [{}, {})",
                scope.interval.start_frame,
                scope.interval.end_frame,
                sampling_scope.start_frame,
                sampling_scope.end_frame
            )));
        }
        Some(normalize_regions(&scope.regions)?)
    } else {
        None
    };
    let mut tasks: Vec<OcrTask> = Vec::new();
    let mut skipped_cached = 0usize;
    let mut skipped_static_frames: BTreeSet<i64> = BTreeSet::new();
    let mut cached_frames = Vec::new();
    let mut eligible_in_scope = 0usize;

    for frame in &sampling.requested {
        if let Some(scope) = scope
            && !scope.interval.contains_frame(frame.frame_index)
        {
            continue;
        }
        if !frame.ocr_eligible() {
            skipped_static_frames.insert(frame.frame_index);
            continue;
        }
        eligible_in_scope += 1;
        let regions = if let Some(override_regions) = scope_regions.as_ref()
            && !override_regions.is_empty()
        {
            override_regions.clone()
        } else if !frame.regions.is_empty() {
            frame.regions.clone()
        } else {
            vec![DEFAULT_OCR_REGION]
        };
        let regions = normalize_regions(&regions)?;
        if let Some(entry) = cached_entry
            && entry
                .ocr
                .iter()
                .any(|cached| cached.frame_index == frame.frame_index && cached.regions == regions)
        {
            skipped_cached += 1;
            cached_frames.push(frame.frame_index);
            continue;
        }
        tasks.push(OcrTask {
            frame_index: frame.frame_index,
            time_ms: frame.time_ms,
            regions,
            language: config.ocr_language.clone(),
            engine_version: config.ocr_engine_version.clone(),
            roles: frame.roles.clone(),
        });
    }

    // On-demand scope over a full static plan: add sparse target boundaries
    // and the midpoint representative frame so OCR can still be requested for
    // a specific interval without ever scanning every static frame.
    if let Some(scope) = scope
        && eligible_in_scope == 0
    {
        let start = scope.interval.start_frame;
        let end = scope.interval.end_frame - 1;
        let mid = start + (scope.interval.end_frame - scope.interval.start_frame) / 2;
        let target_frames: BTreeSet<i64> = [start, mid, end].into_iter().collect();
        for frame_index in target_frames {
            if !scope.interval.contains_frame(frame_index) {
                continue;
            }
            let sampled_regions = sampling
                .requested
                .iter()
                .find(|frame| frame.frame_index == frame_index)
                .map(|frame| frame.regions.clone())
                .unwrap_or_default();
            let regions = if let Some(override_regions) = scope_regions.as_ref()
                && !override_regions.is_empty()
            {
                override_regions.clone()
            } else if !sampled_regions.is_empty() {
                sampled_regions
            } else {
                vec![DEFAULT_OCR_REGION]
            };
            let regions = normalize_regions(&regions)?;
            if tasks
                .iter()
                .any(|task| task.frame_index == frame_index && task.regions == regions)
            {
                continue;
            }
            if let Some(entry) = cached_entry
                && entry.ocr.iter().any(|cached| {
                    cached.frame_index == frame_index && cached.regions == regions
                })
            {
                skipped_cached += 1;
                cached_frames.push(frame_index);
                continue;
            }
            let role = if frame_index == start || frame_index == end {
                FrameRole::TargetBoundary
            } else {
                FrameRole::TargetSample
            };
            tasks.push(OcrTask {
                frame_index,
                time_ms: frame_to_time_ms(frame_index, sampling.fps_num, sampling.fps_den)?,
                regions,
                language: config.ocr_language.clone(),
                engine_version: config.ocr_engine_version.clone(),
                roles: vec![role],
            });
        }
    }
    tasks.sort_by_key(|task| task.frame_index);
    cached_frames.sort_unstable();
    cached_frames.dedup();

    // A static frame that became a target task or cache hit is not a skipped
    // static frame; count only static frames still outside task/cache coverage.
    let mut covered_frames: BTreeSet<i64> = tasks.iter().map(|task| task.frame_index).collect();
    covered_frames.extend(cached_frames.iter().copied());
    if let Some(entry) = cached_entry {
        covered_frames.extend(entry.ocr.iter().map(|cached| cached.frame_index));
    }
    let skipped_static = skipped_static_frames
        .into_iter()
        .filter(|frame| !covered_frames.contains(frame))
        .count();

    Ok(OcrPlan {
        schema_version: LOCAL_VISUAL_INDEX_SCHEMA_VERSION,
        key: key.clone(),
        total_frames: sampling.total_frames,
        fps_num: sampling.fps_num,
        fps_den: sampling.fps_den,
        target_interval: scope.map(|scope| scope.interval),
        tasks,
        skipped_cached,
        skipped_static,
        cached_frames,
    })
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

/// Execute a pure OCR plan through an injected provider. Results are sanitized
/// and regions validated; text remains data only. Provider panics are isolated
/// with `catch_unwind` and returned as structured errors with frame context.
pub fn execute_ocr_plan(
    plan: &OcrPlan,
    provider: &mut impl OcrProvider,
) -> Result<OcrExecution, VisualIndexError> {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    if plan.schema_version != LOCAL_VISUAL_INDEX_SCHEMA_VERSION {
        return Err(VisualIndexError::UnsupportedSchemaVersion(plan.schema_version));
    }
    validate_fps(plan.fps_num, plan.fps_den)?;
    if plan.total_frames <= 0 {
        return Err(VisualIndexError::InvalidTotalFrames(plan.total_frames));
    }
    plan.key.validate()?;
    let mut calls = Vec::with_capacity(plan.tasks.len());
    let mut frames = Vec::with_capacity(plan.tasks.len());
    for task in &plan.tasks {
        if task.frame_index < 0 || task.frame_index >= plan.total_frames {
            return Err(VisualIndexError::FrameOutOfRange(task.frame_index));
        }
        if task.time_ms != frame_to_time_ms(task.frame_index, plan.fps_num, plan.fps_den)? {
            return Err(VisualIndexError::InvalidTime(task.time_ms));
        }
        if task.regions.is_empty() {
            return Err(VisualIndexError::InvalidRegion(OcrRegion::default()));
        }
        for region in &task.regions {
            validate_region(*region)?;
        }
        let language = validate_identifier(&task.language, 32)
            .ok_or_else(|| VisualIndexError::InvalidConfig("invalid task language".to_owned()))?;
        if language != task.language {
            return Err(VisualIndexError::InvalidConfig(
                "invalid task language".to_owned(),
            ));
        }
        let engine = validate_identifier(&task.engine_version, 64).ok_or_else(|| {
            VisualIndexError::InvalidConfig("invalid task engine_version".to_owned())
        })?;
        if engine != task.engine_version {
            return Err(VisualIndexError::InvalidConfig(
                "invalid task engine_version".to_owned(),
            ));
        }
        calls.push(task.clone());
        let recognized = catch_unwind(AssertUnwindSafe(|| provider.recognize(task)));
        let raw_items = match recognized {
            Ok(Ok(items)) => items,
            Ok(Err(error)) => {
                return Err(match error {
                    VisualIndexError::Provider(reason) => VisualIndexError::Provider(reason),
                    other => VisualIndexError::Provider(other.to_string()),
                });
            }
            Err(payload) => {
                return Err(VisualIndexError::Provider(format!(
                    "provider panicked for frame {}: {}",
                    task.frame_index,
                    panic_payload_message(payload)
                )));
            }
        };
        let mut observations: Vec<FrameOcrText> = Vec::new();
        for item in raw_items {
            validate_region(item.region)?;
            if !task
                .regions
                .iter()
                .any(|outer| region_contained(item.region, *outer))
            {
                return Err(VisualIndexError::InvalidRegion(item.region));
            }
            let text = sanitize_ocr_text(&item.text);
            if text.is_empty() {
                continue;
            }
            let confidence = item.confidence.min(100);
            if let Some(existing) = observations
                .iter_mut()
                .find(|existing| existing.text == text && existing.region == item.region)
            {
                if confidence > existing.confidence {
                    existing.confidence = confidence;
                }
                existing.repeated |= item.repeated;
                if kind_rank(item.kind) > kind_rank(existing.kind) {
                    existing.kind = item.kind;
                }
                continue;
            }
            observations.push(FrameOcrText {
                text,
                region: item.region,
                confidence,
                kind: item.kind,
                repeated: item.repeated,
            });
        }
        observations.sort_by(|left, right| {
            (
                left.region.y,
                left.region.x,
                left.region.height,
                left.region.width,
                &left.text,
            )
                .cmp(&(
                    right.region.y,
                    right.region.x,
                    right.region.height,
                    right.region.width,
                    &right.text,
                ))
        });
        frames.push(OcrFrameResult {
            frame_index: task.frame_index,
            time_ms: task.time_ms,
            regions: task.regions.clone(),
            observations,
        });
    }
    Ok(OcrExecution {
        schema_version: LOCAL_VISUAL_INDEX_SCHEMA_VERSION,
        key: plan.key.clone(),
        total_frames: plan.total_frames,
        fps_num: plan.fps_num,
        fps_den: plan.fps_den,
        calls,
        frames,
    })
}

// ---------------------------------------------------------------------------
// Indexed shots and continuous screen states
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShotSource {
    /// Shot carries OCR text data.
    Ocr,
    /// No OCR text: boundaries/representative frame only, labelled with file name.
    FileNameFallback,
    /// No OCR text and no file name: scene boundary fallback only.
    #[default]
    SceneBoundary,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexedOcrObservation {
    pub text: String,
    pub region: OcrRegion,
    pub frame: i64,
    pub interval: FrameInterval,
    pub confidence: u8,
    pub keyframe: bool,
    pub kind: OcrKind,
    pub repeated: bool,
    pub source: OcrSource,
}

impl IndexedOcrObservation {
    pub fn to_ocr_observation(&self) -> OcrObservation {
        OcrObservation {
            text: self.text.clone(),
            region: self.region,
            frame: self.frame,
            interval: self.interval,
            confidence: self.confidence,
            keyframe: self.keyframe,
            kind: self.kind,
            repeated: self.repeated,
            source: self.source,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenStateInterval {
    pub state_id: String,
    pub interval: FrameInterval,
    pub start_ms: i64,
    pub end_ms: i64,
    pub representative_frame: i64,
    pub representative_hash: u64,
    /// True when the merged state interval lasts more than one frame.
    pub stable: bool,
    #[serde(default)]
    pub menu_changed: bool,
    #[serde(default)]
    pub popup_changed: bool,
    #[serde(default)]
    pub scroll_changed: bool,
    #[serde(default)]
    pub changed_regions: Vec<OcrRegion>,
    pub has_text: bool,
    #[serde(default)]
    pub ocr: Vec<IndexedOcrObservation>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexedShot {
    pub shot_id: String,
    pub interval: FrameInterval,
    pub start_ms: i64,
    pub end_ms: i64,
    /// True when the shot lasts more than one frame and is not solely
    /// composed of single-frame titles.
    pub stable: bool,
    pub representative_frame: i64,
    pub representative_hash: u64,
    #[serde(default)]
    pub evidence_frames: Vec<i64>,
    pub source: ShotSource,
    #[serde(default)]
    pub filename: Option<String>,
    /// Optional visual description for text-less B-roll, filled only on demand
    /// by a later step; never fabricated here.
    #[serde(default)]
    pub visual_description: Option<String>,
    #[serde(default)]
    pub changed_regions: Vec<OcrRegion>,
    pub screen_states: Vec<ScreenStateInterval>,
    #[serde(default)]
    pub ocr: Vec<IndexedOcrObservation>,
}

impl IndexedShot {
    pub fn to_visual_shot(&self) -> VisualShot {
        VisualShot {
            shot_id: self.shot_id.clone(),
            interval: self.interval,
            stable: self.stable,
            ocr: self
                .ocr
                .iter()
                .map(IndexedOcrObservation::to_ocr_observation)
                .collect(),
        }
    }

    /// Clip this shot and its OCR interval visibilities to `target`.
    pub fn to_visual_shot_clipped(&self, target: FrameInterval) -> Option<VisualShot> {
        let visible = self.interval.overlap(target)?;
        let mut ocr = Vec::new();
        for observation in &self.ocr {
            let Some(overlap) = observation.interval.overlap(visible) else {
                continue;
            };
            let mut converted = observation.to_ocr_observation();
            converted.interval = overlap;
            converted.frame = converted.frame.clamp(overlap.start_frame, overlap.end_frame - 1);
            ocr.push(converted);
        }
        Some(VisualShot {
            shot_id: self.shot_id.clone(),
            interval: visible,
            stable: self.stable,
            ocr,
        })
    }
}

fn stable_shot_id(source_id: &str, start_frame: i64) -> String {
    let digest = stable_digest_hex(&["visual-index-shot-v1", source_id, &start_frame.to_string()]);
    format!("shot-{}-{start_frame}", &digest[..12])
}

#[derive(Clone)]
struct TempStateOcr {
    text: String,
    normalized: String,
    region: OcrRegion,
    frame: i64,
    kind: OcrKind,
    repeated: bool,
    confidence_sum: u32,
    count: u32,
}

struct RawState<'a> {
    start_frame: i64,
    end_frame: i64,
    frames: Vec<&'a FrameObservation>,
    flags: (bool, bool, bool),
    changed_regions: Vec<OcrRegion>,
    hash: u64,
}

fn cap_evidence_frames(mut frames: Vec<i64>, preferred: i64) -> Vec<i64> {
    frames.sort_unstable();
    frames.dedup();
    if frames.len() <= MAX_SHOT_EVIDENCE_FRAMES {
        if !frames.contains(&preferred) {
            if frames.len() == MAX_SHOT_EVIDENCE_FRAMES
                && let Some(index) = frames.iter().position(|&frame| frame != preferred)
            {
                frames.remove(index);
            }
            frames.push(preferred);
            frames.sort_unstable();
            frames.dedup();
        }
        return frames;
    }
    let len = frames.len();
    let mut selected = Vec::with_capacity(MAX_SHOT_EVIDENCE_FRAMES);
    for slot in 0..(MAX_SHOT_EVIDENCE_FRAMES - 1) {
        let index = slot * (len - 1) / (MAX_SHOT_EVIDENCE_FRAMES - 2);
        selected.push(frames[index]);
    }
    selected.push(preferred);
    selected.sort_unstable();
    selected.dedup();
    selected
}

fn sort_indexed_ocr(observations: &mut [IndexedOcrObservation]) {
    observations.sort_by(|left, right| {
        (
            left.interval.start_frame,
            left.interval.end_frame,
            left.region.y,
            left.region.x,
            left.region.height,
            left.region.width,
            kind_rank(left.kind),
            &left.text,
        )
            .cmp(&(
                right.interval.start_frame,
                right.interval.end_frame,
                right.region.y,
                right.region.x,
                right.region.height,
                right.region.width,
                kind_rank(right.kind),
                &right.text,
            ))
    });
}

/// Merge contiguous observations with the same `(normalized text, region,
/// kind)` across adjacent screen states, independent of other labels sorted
/// between them, then mark remaining duplicate labels in the shot repeated.
fn merge_and_mark_shot_ocr(
    observations: Vec<IndexedOcrObservation>,
) -> Vec<IndexedOcrObservation> {
    let mut merged: Vec<IndexedOcrObservation> = Vec::new();
    for observation in observations {
        let normalized = normalize_label(&observation.text);
        let merge_index = merged.iter().position(|previous| {
            previous.interval.end_frame == observation.interval.start_frame
                && previous.region == observation.region
                && previous.kind == observation.kind
                && previous.kind != OcrKind::SingleFrameTitle
                && normalize_label(&previous.text) == normalized
        });
        if let Some(index) = merge_index {
            let previous = &mut merged[index];
            previous.interval = FrameInterval::new(
                previous.interval.start_frame,
                observation.interval.end_frame,
            );
            previous.confidence =
                ((u16::from(previous.confidence) + u16::from(observation.confidence)) / 2) as u8;
            previous.repeated |= observation.repeated;
        } else {
            merged.push(observation);
        }
    }
    let mut label_counts: BTreeMap<String, usize> = BTreeMap::new();
    for observation in &merged {
        // Mirror T30-A: only action/button kinds count toward duplicate-label
        // exclusion; titles and unknown text stay ineligible by kind.
        if !matches!(observation.kind, OcrKind::ActionText | OcrKind::Button) {
            continue;
        }
        let normalized = normalize_label(&observation.text);
        if !normalized.is_empty() {
            *label_counts.entry(normalized).or_insert(0) += 1;
        }
    }
    for observation in &mut merged {
        let normalized = normalize_label(&observation.text);
        if !normalized.is_empty()
            && label_counts.get(&normalized).copied().unwrap_or(0) > 1
        {
            observation.repeated = true;
        }
    }
    // Demote a lone single-frame action/button observation to a title snapshot
    // even when unrelated Other labels share the same frame. Multiple action
    // labels (real short transitions) and persistent multi-frame observations
    // remain eligible.
    let action_indices: Vec<usize> = merged
        .iter()
        .enumerate()
        .filter(|(_, observation)| {
            matches!(observation.kind, OcrKind::ActionText | OcrKind::Button)
        })
        .map(|(index, _)| index)
        .collect();
    if action_indices.len() == 1 {
        let index = action_indices[0];
        let action_interval = merged[index].interval;
        // Only evidence from a single observed frame is a title-like snapshot.
        // Unrelated labels at other frames keep this partial single-frame label
        // as-is (T30-A temporal coverage remains only one frame).
        if action_interval.duration_frames() <= 1
            && merged.iter().all(|observation| observation.interval == action_interval)
        {
            merged[index].kind = OcrKind::SingleFrameTitle;
        }
    }
    sort_indexed_ocr(&mut merged);
    merged
}

fn sync_demoted_ocr_into_states(
    merged: &[IndexedOcrObservation],
    states: &mut [ScreenStateInterval],
) {
    for state in states {
        for observation in &mut state.ocr {
            if !matches!(observation.kind, OcrKind::ActionText | OcrKind::Button) {
                continue;
            }
            let demoted = merged.iter().any(|shot_observation| {
                shot_observation.kind == OcrKind::SingleFrameTitle
                    && shot_observation.region == observation.region
                    && shot_observation.interval == observation.interval
                    && normalize_label(&shot_observation.text) == normalize_label(&observation.text)
            });
            if demoted {
                observation.kind = OcrKind::SingleFrameTitle;
            }
        }
    }
}

fn merge_state_ocr(states: &[ScreenStateInterval]) -> Vec<IndexedOcrObservation> {
    let mut observations = Vec::new();
    for state in states {
        observations.extend(state.ocr.iter().cloned());
    }
    merge_and_mark_shot_ocr(observations)
}

/// Build stable indexed shots and continuous interface-state intervals from
/// explicit frame observations. Text-less shots keep boundaries and a
/// representative frame with an explicit fallback source; no OCR is invented.
#[allow(clippy::too_many_arguments)]
pub fn build_indexed_shots(
    source_id: &str,
    filename: Option<&str>,
    total_frames: i64,
    fps_num: u32,
    fps_den: u32,
    config: &VisualIndexConfig,
    scene_cuts: &[i64],
    frames: &[FrameObservation],
) -> Result<Vec<IndexedShot>, VisualIndexError> {
    if total_frames <= 0 {
        return Err(VisualIndexError::InvalidTotalFrames(total_frames));
    }
    build_indexed_shots_in_range(
        source_id,
        filename,
        total_frames,
        fps_num,
        fps_den,
        config,
        scene_cuts,
        frames,
        FrameInterval::new(0, total_frames),
    )
}

/// Incremental variant for one explicitly requested source interval. Shot
/// boundaries stay in global source frames, so results can be merged into a
/// partial cache without shifting other analyzed ranges.
#[allow(clippy::too_many_arguments)]
pub fn build_indexed_shots_in_range(
    source_id: &str,
    filename: Option<&str>,
    total_frames: i64,
    fps_num: u32,
    fps_den: u32,
    config: &VisualIndexConfig,
    scene_cuts: &[i64],
    frames: &[FrameObservation],
    range: FrameInterval,
) -> Result<Vec<IndexedShot>, VisualIndexError> {
    config.validate()?;
    validate_fps(fps_num, fps_den)?;
    if total_frames <= 0 {
        return Err(VisualIndexError::InvalidTotalFrames(total_frames));
    }
    validate_interval_within(range, total_frames, "build range")?;
    frame_to_time_ms(total_frames - 1, fps_num, fps_den)?;
    let source_id = validate_identifier(source_id, 256)
        .ok_or(VisualIndexError::EmptySourceId)?;
    let filename = filename.and_then(sanitize_source_filename);

    let validated = validate_observations(frames, total_frames, fps_num, fps_den)?;
    let mut cuts = validate_scene_cuts(scene_cuts, total_frames)?;
    for (obs, _) in &validated {
        if obs.scene_cut {
            cuts.insert(obs.frame_index);
        }
    }
    let mut boundaries: Vec<i64> = cuts
        .into_iter()
        .filter(|&cut| cut > range.start_frame && cut < range.end_frame)
        .collect();
    boundaries.push(range.start_frame);
    boundaries.push(range.end_frame);
    boundaries.sort_unstable();
    boundaries.dedup();

    let mut shots = Vec::new();
    for bounds in boundaries.windows(2) {
        let shot_start = bounds[0];
        let shot_end = bounds[1];
        if shot_end <= shot_start {
            continue;
        }
        let shot_id = stable_shot_id(source_id, shot_start);
        let shot_frames: Vec<&FrameObservation> = validated
            .iter()
            .filter(|(obs, _)| {
                shot_start <= obs.frame_index && obs.frame_index < shot_end
            })
            .map(|(obs, _)| obs)
            .collect();

        let mut states: Vec<RawState<'_>> = Vec::new();
        let mut current: Option<RawState<'_>> = None;
        let mut leading_emitted = false;
        for obs in &shot_frames {
            if !leading_emitted && current.is_none() && obs.frame_index > shot_start {
                states.push(RawState {
                    start_frame: shot_start,
                    end_frame: obs.frame_index,
                    frames: Vec::new(),
                    flags: (false, false, false),
                    changed_regions: Vec::new(),
                    hash: 0,
                });
                leading_emitted = true;
            }
            let sig = frame_ocr_signature_raw(obs);
            let flags = (obs.menu_changed, obs.popup_changed, obs.scroll_changed);
            let can_merge = current.as_ref().is_some_and(|state| {
                state.flags == flags
                    && obs.changed_regions.is_empty()
                    && frame_ocr_signature_raw(state.frames[state.frames.len() - 1]) == sig
                    && (flags.2
                        || hamming_distance(state.hash, obs.perceptual_hash)
                            <= u32::from(config.dedup_threshold))
            });
            if can_merge {
                if let Some(state) = current.as_mut() {
                    state.frames.push(obs);
                }
            } else {
                if let Some(mut state) = current.take() {
                    state.end_frame = obs.frame_index;
                    states.push(state);
                }
                let regions = normalize_regions(&obs.changed_regions)?;
                current = Some(RawState {
                    start_frame: obs.frame_index,
                    end_frame: shot_end,
                    frames: vec![obs],
                    flags,
                    changed_regions: regions,
                    hash: obs.perceptual_hash,
                });
            }
        }
        if let Some(mut state) = current.take() {
            state.end_frame = shot_end;
            states.push(state);
        }
        if states.is_empty() {
            states.push(RawState {
                start_frame: shot_start,
                end_frame: shot_end,
                frames: Vec::new(),
                flags: (false, false, false),
                changed_regions: Vec::new(),
                hash: 0,
            });
        }

        let mut screen_states = Vec::with_capacity(states.len());
        let mut all_changed_regions = Vec::new();

        for (state_index, state) in states.iter().enumerate() {
            let singleton_state = state.frames.len() == 1;
            let interval = FrameInterval::new(state.start_frame, state.end_frame);
            let start_ms = frame_to_time_ms(state.start_frame, fps_num, fps_den)?;
            let end_ms = frame_to_time_ms(state.end_frame, fps_num, fps_den)?;
            let representative_frame = if state.frames.is_empty() {
                state.start_frame + (state.end_frame - state.start_frame) / 2
            } else {
                state.frames[0].frame_index
            };
            let representative_hash =
                state.frames.first().map(|obs| obs.perceptual_hash).unwrap_or(0);
            all_changed_regions.extend(state.changed_regions.iter().copied());

            let mut temp_ocr: Vec<TempStateOcr> = Vec::new();
            for obs in &state.frames {
                for item in &obs.ocr {
                    validate_region(item.region)?;
                    let text = sanitize_ocr_text(&item.text);
                    if text.is_empty() {
                        continue;
                    }
                    let normalized = normalize_label(&text);
                    let mut kind = item.kind;
                    if matches!(kind, OcrKind::ActionText | OcrKind::Button)
                        && interval.duration_frames() <= 1
                    {
                        // Never let a single-frame title masquerade as action proof.
                        kind = OcrKind::SingleFrameTitle;
                    }
                    if let Some(existing) = temp_ocr.iter_mut().find(|entry| {
                        entry.normalized == normalized
                            && entry.region == item.region
                            && entry.kind == kind
                    }) {
                        existing.repeated |= item.repeated;
                        existing.confidence_sum += u32::from(item.confidence.min(100));
                        existing.count += 1;
                    } else {
                        temp_ocr.push(TempStateOcr {
                            text,
                            normalized,
                            region: item.region,
                            frame: obs.frame_index,
                            kind,
                            repeated: item.repeated,
                            confidence_sum: u32::from(item.confidence.min(100)),
                            count: 1,
                        });
                    }
                }
            }
            let mut state_ocr: Vec<IndexedOcrObservation> = temp_ocr
                .into_iter()
                .map(|entry| {
                    let confidence = (entry.confidence_sum / entry.count.max(1)).min(100) as u8;
                    // A single observed frame cannot be extrapolated across a long
                    // state gap; it only evidences that observed frame. Persistent
                    // multi-frame states keep their merged state interval.
                    let observation_interval =
                        if entry.kind == OcrKind::SingleFrameTitle || singleton_state {
                            FrameInterval::new(entry.frame, entry.frame + 1)
                        } else {
                            interval
                        };
                    IndexedOcrObservation {
                        text: entry.text,
                        region: entry.region,
                        frame: entry.frame,
                        interval: observation_interval,
                        confidence,
                        keyframe: true,
                        kind: entry.kind,
                        repeated: entry.repeated,
                        source: OcrSource::LocalOcr,
                    }
                })
                .collect();
            sort_indexed_ocr(&mut state_ocr);
            let has_text = !state_ocr.is_empty();

            let mut changed_regions = state.changed_regions.clone();
            sort_regions_in_place(&mut changed_regions);
            let state_duration = interval.duration_frames();
            screen_states.push(ScreenStateInterval {
                state_id: format!("{shot_id}-state-{state_index}"),
                interval,
                start_ms,
                end_ms,
                representative_frame,
                representative_hash,
                stable: state_duration > 1,
                menu_changed: state.flags.0,
                popup_changed: state.flags.1,
                scroll_changed: state.flags.2,
                changed_regions,
                has_text,
                ocr: state_ocr,
            });
        }

        // Merge contiguous identical OCR labels across state boundary changes
        // (by label key, not just the last sorted item), then mark remaining
        // duplicate labels in this shot repeated.
        let merged_ocr = merge_state_ocr(&screen_states);
        sync_demoted_ocr_into_states(&merged_ocr, &mut screen_states);

        let duration = shot_end - shot_start;
        let midpoint = shot_start + duration / 2;
        let (representative_frame, representative_hash) = shot_frames
            .iter()
            .min_by_key(|obs| {
                (
                    (obs.frame_index - midpoint).abs(),
                    obs.frame_index,
                )
            })
            .map(|obs| (obs.frame_index, obs.perceptual_hash))
            .unwrap_or((midpoint, 0));

        let mut evidence = BTreeSet::new();
        evidence.insert(representative_frame);
        evidence.insert(shot_start);
        evidence.insert(shot_end - 1);
        for (index, obs) in shot_frames.iter().enumerate() {
            let flagged = obs.scene_cut
                || !obs.changed_regions.is_empty()
                || obs.menu_changed
                || obs.popup_changed
                || obs.scroll_changed
                || !obs.ocr.is_empty();
            if flagged {
                evidence.insert(obs.frame_index);
                if index > 0 {
                    evidence.insert(shot_frames[index - 1].frame_index);
                }
                if index + 1 < shot_frames.len() {
                    evidence.insert(shot_frames[index + 1].frame_index);
                }
            }
        }
        let evidence_frames =
            cap_evidence_frames(evidence.into_iter().collect(), representative_frame);

        sort_regions_in_place(&mut all_changed_regions);
        let stable = duration > 1
            && !(!merged_ocr.is_empty()
                && merged_ocr
                    .iter()
                    .all(|observation| observation.kind == OcrKind::SingleFrameTitle));
        let source = if !merged_ocr.is_empty() {
            ShotSource::Ocr
        } else if filename.is_some() {
            ShotSource::FileNameFallback
        } else {
            ShotSource::SceneBoundary
        };

        shots.push(IndexedShot {
            shot_id,
            interval: FrameInterval::new(shot_start, shot_end),
            start_ms: frame_to_time_ms(shot_start, fps_num, fps_den)?,
            end_ms: frame_to_time_ms(shot_end, fps_num, fps_den)?,
            stable,
            representative_frame,
            representative_hash,
            evidence_frames,
            source,
            filename: filename.clone(),
            visual_description: None,
            changed_regions: all_changed_regions,
            screen_states,
            ocr: merged_ocr,
        });
    }
    Ok(shots)
}

/// Build a T30-A snapshot from indexed shots for the existing pure search.
pub fn shots_to_visual_snapshot(
    snapshot_id: impl Into<String>,
    fps_num: u32,
    fps_den: u32,
    shots: &[IndexedShot],
) -> VisualIndexSnapshot {
    let mut snapshot = VisualIndexSnapshot::new(snapshot_id).with_rate(fps_num, fps_den);
    snapshot.shots = shots.iter().map(IndexedShot::to_visual_shot).collect();
    snapshot
}

/// Pure frame-analyzer wrapper over the explicit build function.
#[derive(Clone, Debug)]
pub struct FrameAnalyzer {
    config: VisualIndexConfig,
}

impl FrameAnalyzer {
    pub fn new(config: VisualIndexConfig) -> Result<Self, VisualIndexError> {
        config.validate()?;
        Ok(Self { config })
    }

    pub fn config(&self) -> &VisualIndexConfig {
        &self.config
    }

    #[allow(clippy::too_many_arguments)]
    pub fn build_shots(
        &self,
        source_id: &str,
        filename: Option<&str>,
        total_frames: i64,
        fps_num: u32,
        fps_den: u32,
        scene_cuts: &[i64],
        frames: &[FrameObservation],
    ) -> Result<Vec<IndexedShot>, VisualIndexError> {
        build_indexed_shots(
            source_id,
            filename,
            total_frames,
            fps_num,
            fps_den,
            &self.config,
            scene_cuts,
            frames,
        )
    }

    pub fn plan_ocr(
        &self,
        sampling: &SamplingPlan,
        cache: &VisualIndexCache,
        key: &VisualIndexCacheKey,
        scope: Option<&OcrScope>,
    ) -> Result<OcrPlan, VisualIndexError> {
        plan_ocr(sampling, &self.config, cache, key, scope)
    }
}

// ---------------------------------------------------------------------------
// Coverage, incremental ranges, cache
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexCoverage {
    pub total_frames: i64,
    pub analyzed_ranges: Vec<FrameInterval>,
    pub pending_ranges: Vec<FrameInterval>,
    pub analyzed_frames: i64,
    pub analyzed_ratio_ppm: u64,
    pub complete: bool,
}

fn validate_interval_within(
    interval: FrameInterval,
    total_frames: i64,
    label: &str,
) -> Result<(), VisualIndexError> {
    if !interval.is_valid()
        || interval.start_frame < 0
        || interval.end_frame > total_frames
    {
        return Err(VisualIndexError::InvalidInterval(format!(
            "{label} [{}, {}) outside [0, {total_frames})",
            interval.start_frame, interval.end_frame
        )));
    }
    Ok(())
}

/// Validate and merge overlapping/adjacent left-closed right-open intervals.
pub fn merge_intervals(
    total_frames: i64,
    ranges: &[FrameInterval],
) -> Result<Vec<FrameInterval>, VisualIndexError> {
    if total_frames <= 0 {
        return Err(VisualIndexError::InvalidTotalFrames(total_frames));
    }
    let mut validated = Vec::with_capacity(ranges.len());
    for range in ranges {
        validate_interval_within(*range, total_frames, "range")?;
        validated.push(*range);
    }
    validated.sort_by_key(|range| (range.start_frame, range.end_frame));
    let mut merged: Vec<FrameInterval> = Vec::new();
    for range in validated {
        if let Some(last) = merged.last_mut()
            && range.start_frame <= last.end_frame
        {
            last.end_frame = last.end_frame.max(range.end_frame);
            continue;
        }
        merged.push(range);
    }
    Ok(merged)
}

pub fn compute_coverage(
    total_frames: i64,
    analyzed_ranges: &[FrameInterval],
) -> Result<IndexCoverage, VisualIndexError> {
    let analyzed_ranges = merge_intervals(total_frames, analyzed_ranges)?;
    let analyzed_frames: i64 = analyzed_ranges
        .iter()
        .map(|range| range.duration_frames())
        .sum();
    let mut pending_ranges = Vec::new();
    let mut cursor = 0i64;
    for range in &analyzed_ranges {
        if cursor < range.start_frame {
            pending_ranges.push(FrameInterval::new(cursor, range.start_frame));
        }
        cursor = cursor.max(range.end_frame);
    }
    if cursor < total_frames {
        pending_ranges.push(FrameInterval::new(cursor, total_frames));
    }
    let analyzed_ratio_ppm =
        ((i128::from(analyzed_frames) * 1_000_000) / i128::from(total_frames)) as u64;
    Ok(IndexCoverage {
        total_frames,
        complete: pending_ranges.is_empty() && analyzed_frames == total_frames,
        analyzed_ranges,
        pending_ranges,
        analyzed_frames,
        analyzed_ratio_ppm,
    })
}

/// Return ranges inside `requested` (or the whole source) not yet analyzed.
pub fn pending_ranges(
    total_frames: i64,
    analyzed_ranges: &[FrameInterval],
    requested: Option<FrameInterval>,
) -> Result<Vec<FrameInterval>, VisualIndexError> {
    let coverage = compute_coverage(total_frames, analyzed_ranges)?;
    let requested = requested.unwrap_or(FrameInterval::new(0, total_frames));
    validate_interval_within(requested, total_frames, "requested")?;
    let mut pending = Vec::new();
    for gap in coverage.pending_ranges {
        if let Some(overlap) = gap.overlap(requested) {
            pending.push(overlap);
        }
    }
    Ok(pending)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrameSignatureRecord {
    pub frame_index: i64,
    pub time_ms: i64,
    pub perceptual_hash: u64,
    pub scene_cut: bool,
    pub menu_changed: bool,
    pub popup_changed: bool,
    pub scroll_changed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CachedOcrFrame {
    pub frame_index: i64,
    pub time_ms: i64,
    pub regions: Vec<OcrRegion>,
    pub observations: Vec<FrameOcrText>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisualIndexCacheEntry {
    pub key: VisualIndexCacheKey,
    pub total_frames: i64,
    pub fps_num: u32,
    pub fps_den: u32,
    #[serde(default)]
    pub analyzed_ranges: Vec<FrameInterval>,
    #[serde(default)]
    pub shots: Vec<IndexedShot>,
    #[serde(default)]
    pub frame_signatures: Vec<FrameSignatureRecord>,
    #[serde(default)]
    pub ocr: Vec<CachedOcrFrame>,
}

fn validate_cached_ocr_text(text: &str) -> Result<(), VisualIndexError> {
    if text.is_empty()
        || text.chars().count() > MAX_OCR_TEXT_CHARS
        || text.chars().any(is_disallowed_format_char)
        || sanitize_ocr_text(text) != text
    {
        return Err(VisualIndexError::InvalidOcrText(
            "cached OCR text is not sanitized".to_owned(),
        ));
    }
    Ok(())
}

fn validate_indexed_ocr_observation(
    observation: &IndexedOcrObservation,
    container: FrameInterval,
    fps_num: u32,
    fps_den: u32,
) -> Result<(), VisualIndexError> {
    validate_cached_ocr_text(&observation.text)?;
    validate_region(observation.region)?;
    validate_interval_within(observation.interval, container.end_frame, "ocr interval")?;
    if observation.interval.start_frame < container.start_frame {
        return Err(VisualIndexError::InvalidShot(format!(
            "OCR interval [{}, {}) outside container [{}, {})",
            observation.interval.start_frame,
            observation.interval.end_frame,
            container.start_frame,
            container.end_frame
        )));
    }
    if !observation.interval.contains_frame(observation.frame) {
        return Err(VisualIndexError::InvalidShot(
            "OCR evidence frame outside observation interval".to_owned(),
        ));
    }
    if observation.confidence > 100 {
        return Err(VisualIndexError::InvalidOcrText(
            "OCR confidence must be <= 100".to_owned(),
        ));
    }
    if observation.kind == OcrKind::SingleFrameTitle
        && observation.interval.duration_frames() != 1
    {
        return Err(VisualIndexError::InvalidShot(
            "SingleFrameTitle observation must cover exactly one frame".to_owned(),
        ));
    }
    let _ = frame_to_time_ms(observation.interval.start_frame, fps_num, fps_den)?;
    let _ = frame_to_time_ms(observation.interval.end_frame, fps_num, fps_den)?;
    Ok(())
}

fn validate_shot_structure(
    shot: &IndexedShot,
    total_frames: i64,
    fps_num: u32,
    fps_den: u32,
    shot_ids: &mut BTreeSet<String>,
    state_ids: &mut BTreeSet<String>,
) -> Result<(), VisualIndexError> {
    if validate_identifier(&shot.shot_id, 256) != Some(shot.shot_id.as_str())
        || !shot_ids.insert(shot.shot_id.clone())
    {
        return Err(VisualIndexError::InvalidShot(
            "empty, unsafe or duplicate shot_id".to_owned(),
        ));
    }
    validate_interval_within(shot.interval, total_frames, "shot")?;
    let expected_start = frame_to_time_ms(shot.interval.start_frame, fps_num, fps_den)?;
    let expected_end = frame_to_time_ms(shot.interval.end_frame, fps_num, fps_den)?;
    if shot.start_ms != expected_start || shot.end_ms != expected_end {
        return Err(VisualIndexError::InvalidShot(format!(
            "shot {} has inconsistent millisecond bounds",
            shot.shot_id
        )));
    }
    if !shot.interval.contains_frame(shot.representative_frame) {
        return Err(VisualIndexError::InvalidShot(format!(
            "shot {} representative frame outside interval",
            shot.shot_id
        )));
    }
    if shot.evidence_frames.len() > MAX_SHOT_EVIDENCE_FRAMES {
        return Err(VisualIndexError::InvalidShot(format!(
            "shot {} has too many evidence frames",
            shot.shot_id
        )));
    }
    let mut previous_evidence: Option<i64> = None;
    for &frame in &shot.evidence_frames {
        if !shot.interval.contains_frame(frame) {
            return Err(VisualIndexError::InvalidShot(format!(
                "shot {} evidence frame {frame} outside interval",
                shot.shot_id
            )));
        }
        if previous_evidence.is_some_and(|previous| previous >= frame) {
            return Err(VisualIndexError::InvalidShot(format!(
                "shot {} evidence frames must be sorted and unique",
                shot.shot_id
            )));
        }
        previous_evidence = Some(frame);
    }
    if normalize_regions(&shot.changed_regions)? != shot.changed_regions {
        return Err(VisualIndexError::InvalidShot(format!(
            "shot {} changed_regions must be sorted and unique",
            shot.shot_id
        )));
    }
    if let Some(filename) = &shot.filename
        && sanitize_source_filename(filename).as_deref() != Some(filename.as_str())
    {
        return Err(VisualIndexError::InvalidShot(format!(
            "shot {} filename must be a sanitized basename",
            shot.shot_id
        )));
    }
    if let Some(description) = &shot.visual_description
        && (description.chars().count() > 512
            || description.chars().any(is_disallowed_format_char))
    {
        return Err(VisualIndexError::InvalidShot(format!(
            "shot {} description is not sanitized",
            shot.shot_id
        )));
    }
    if shot.screen_states.is_empty() {
        return Err(VisualIndexError::InvalidShot(format!(
            "shot {} has no screen states",
            shot.shot_id
        )));
    }
    let mut cursor = shot.interval.start_frame;
    for state in &shot.screen_states {
        if validate_identifier(&state.state_id, 256) != Some(state.state_id.as_str())
            || !state_ids.insert(state.state_id.clone())
        {
            return Err(VisualIndexError::InvalidShot(
                "empty, unsafe or duplicate state_id".to_owned(),
            ));
        }
        validate_interval_within(state.interval, total_frames, "state")?;
        if state.interval.start_frame != cursor || state.interval.end_frame > shot.interval.end_frame {
            return Err(VisualIndexError::InvalidShot(format!(
                "shot {} screen states must be contiguous and inside shot",
                shot.shot_id
            )));
        }
        cursor = state.interval.end_frame;
        if state.start_ms != frame_to_time_ms(state.interval.start_frame, fps_num, fps_den)?
            || state.end_ms != frame_to_time_ms(state.interval.end_frame, fps_num, fps_den)?
        {
            return Err(VisualIndexError::InvalidShot(format!(
                "state {} has inconsistent millisecond bounds",
                state.state_id
            )));
        }
        if !state.interval.contains_frame(state.representative_frame) {
            return Err(VisualIndexError::InvalidShot(format!(
                "state {} representative frame outside interval",
                state.state_id
            )));
        }
        if normalize_regions(&state.changed_regions)? != state.changed_regions {
            return Err(VisualIndexError::InvalidShot(format!(
                "state {} changed_regions must be sorted and unique",
                state.state_id
            )));
        }
        if state.has_text != !state.ocr.is_empty() {
            return Err(VisualIndexError::InvalidShot(format!(
                "state {} has_text does not match OCR observations",
                state.state_id
            )));
        }
        for observation in &state.ocr {
            validate_indexed_ocr_observation(observation, state.interval, fps_num, fps_den)?;
        }
    }
    if cursor != shot.interval.end_frame {
        return Err(VisualIndexError::InvalidShot(format!(
            "shot {} screen states do not cover shot interval",
            shot.shot_id
        )));
    }
    for observation in &shot.ocr {
        validate_indexed_ocr_observation(observation, shot.interval, fps_num, fps_den)?;
    }
    Ok(())
}

fn validate_cached_ocr_frame(
    cached: &CachedOcrFrame,
    total_frames: i64,
    fps_num: u32,
    fps_den: u32,
) -> Result<(), VisualIndexError> {
    if cached.frame_index < 0 || cached.frame_index >= total_frames {
        return Err(VisualIndexError::FrameOutOfRange(cached.frame_index));
    }
    if cached.time_ms != frame_to_time_ms(cached.frame_index, fps_num, fps_den)? {
        return Err(VisualIndexError::InvalidTime(cached.time_ms));
    }
    if cached.regions.is_empty() {
        return Err(VisualIndexError::InvalidRegion(OcrRegion::default()));
    }
    let normalized = normalize_regions(&cached.regions)?;
    if normalized != cached.regions {
        return Err(VisualIndexError::InvalidCacheEntry(
            "cached OCR regions must be valid, sorted and unique".to_owned(),
        ));
    }
    for observation in &cached.observations {
        validate_region(observation.region)?;
        if !cached
            .regions
            .iter()
            .any(|outer| region_contained(observation.region, *outer))
        {
            return Err(VisualIndexError::InvalidRegion(observation.region));
        }
        validate_cached_ocr_text(&observation.text)?;
        if observation.confidence > 100 {
            return Err(VisualIndexError::InvalidOcrText(
                "cached OCR confidence must be <= 100".to_owned(),
            ));
        }
    }
    Ok(())
}

fn clip_ocr_observation_to_range(
    observation: &IndexedOcrObservation,
    range: FrameInterval,
) -> Option<IndexedOcrObservation> {
    let overlap = observation.interval.overlap(range)?;
    let mut clipped = observation.clone();
    clipped.interval = overlap;
    clipped.frame = clipped.frame.clamp(overlap.start_frame, overlap.end_frame - 1);
    Some(clipped)
}

fn clip_state_to_range(
    state: &ScreenStateInterval,
    range: FrameInterval,
    fps_num: u32,
    fps_den: u32,
) -> Result<Option<ScreenStateInterval>, VisualIndexError> {
    let Some(overlap) = state.interval.overlap(range) else {
        return Ok(None);
    };
    let mut ocr = Vec::new();
    for observation in &state.ocr {
        if let Some(clipped) = clip_ocr_observation_to_range(observation, overlap) {
            ocr.push(clipped);
        }
    }
    sort_indexed_ocr(&mut ocr);
    let has_text = !ocr.is_empty();
    let mut changed_regions = state.changed_regions.clone();
    sort_regions_in_place(&mut changed_regions);
    let state_id = if overlap == state.interval {
        state.state_id.clone()
    } else {
        format!(
            "{}-clip-{}-{}",
            state.state_id, overlap.start_frame, overlap.end_frame
        )
    };
    Ok(Some(ScreenStateInterval {
        state_id,
        interval: overlap,
        start_ms: frame_to_time_ms(overlap.start_frame, fps_num, fps_den)?,
        end_ms: frame_to_time_ms(overlap.end_frame, fps_num, fps_den)?,
        representative_frame: state
            .representative_frame
            .clamp(overlap.start_frame, overlap.end_frame - 1),
        representative_hash: state.representative_hash,
        stable: overlap.duration_frames() > 1,
        menu_changed: state.menu_changed,
        popup_changed: state.popup_changed,
        scroll_changed: state.scroll_changed,
        changed_regions,
        has_text,
        ocr,
    }))
}

fn clip_shot_to_range(
    shot: &IndexedShot,
    range: FrameInterval,
    fps_num: u32,
    fps_den: u32,
) -> Result<Option<IndexedShot>, VisualIndexError> {
    let Some(overlap) = shot.interval.overlap(range) else {
        return Ok(None);
    };
    if overlap == shot.interval {
        return Ok(Some(shot.clone()));
    }
    let mut screen_states = Vec::new();
    for state in &shot.screen_states {
        if let Some(clipped) = clip_state_to_range(state, overlap, fps_num, fps_den)? {
            screen_states.push(clipped);
        }
    }
    screen_states.sort_by_key(|state| (state.interval.start_frame, state.interval.end_frame));
    let ocr = merge_state_ocr(&screen_states);
    sync_demoted_ocr_into_states(&ocr, &mut screen_states);
    let midpoint = overlap.start_frame + overlap.duration_frames() / 2;
    let (representative_frame, representative_hash) =
        if overlap.contains_frame(shot.representative_frame) {
            (shot.representative_frame, shot.representative_hash)
        } else if let Some(state) = screen_states.iter().min_by_key(|state| {
            (
                (state.representative_frame - midpoint).abs(),
                state.representative_frame,
            )
        }) {
            (state.representative_frame, state.representative_hash)
        } else {
            (midpoint, 0)
        };
    let mut evidence: Vec<i64> = shot
        .evidence_frames
        .iter()
        .copied()
        .filter(|frame| overlap.contains_frame(*frame))
        .collect();
    evidence.push(representative_frame);
    evidence.push(overlap.start_frame);
    evidence.push(overlap.end_frame - 1);
    let evidence_frames = cap_evidence_frames(evidence, representative_frame);
    let mut changed_regions: Vec<OcrRegion> = screen_states
        .iter()
        .flat_map(|state| state.changed_regions.iter().copied())
        .collect();
    sort_regions_in_place(&mut changed_regions);
    let stable = overlap.duration_frames() > 1
        && !(!ocr.is_empty() && ocr.iter().all(|item| item.kind == OcrKind::SingleFrameTitle));
    let source = if !ocr.is_empty() {
        ShotSource::Ocr
    } else if shot.filename.is_some() {
        ShotSource::FileNameFallback
    } else {
        ShotSource::SceneBoundary
    };
    Ok(Some(IndexedShot {
        shot_id: format!(
            "{}-clip-{}-{}",
            shot.shot_id, overlap.start_frame, overlap.end_frame
        ),
        interval: overlap,
        start_ms: frame_to_time_ms(overlap.start_frame, fps_num, fps_den)?,
        end_ms: frame_to_time_ms(overlap.end_frame, fps_num, fps_den)?,
        stable,
        representative_frame,
        representative_hash,
        evidence_frames,
        source,
        filename: shot.filename.clone(),
        visual_description: shot.visual_description.clone(),
        changed_regions,
        screen_states,
        ocr,
    }))
}

impl VisualIndexCacheEntry {
    pub fn coverage(&self) -> Result<IndexCoverage, VisualIndexError> {
        compute_coverage(self.total_frames, &self.analyzed_ranges)
    }

    pub fn to_visual_snapshot(&self, snapshot_id: impl Into<String>) -> VisualIndexSnapshot {
        let mut snapshot =
            VisualIndexSnapshot::new(snapshot_id).with_rate(self.fps_num, self.fps_den);
        snapshot.shots = self.shots.iter().map(IndexedShot::to_visual_shot).collect();
        snapshot
    }

    fn validate(&self) -> Result<(), VisualIndexError> {
        self.key.validate()?;
        if self.total_frames <= 0 {
            return Err(VisualIndexError::InvalidTotalFrames(self.total_frames));
        }
        validate_fps(self.fps_num, self.fps_den)?;
        frame_to_time_ms(self.total_frames - 1, self.fps_num, self.fps_den)?;
        let analyzed = merge_intervals(self.total_frames, &self.analyzed_ranges)?;
        if analyzed != self.analyzed_ranges {
            return Err(VisualIndexError::InvalidCacheEntry(
                "analyzed_ranges must be sorted, merged and non-overlapping".to_owned(),
            ));
        }
        let mut shot_ids = BTreeSet::new();
        let mut state_ids = BTreeSet::new();
        let mut shot_ranges = Vec::with_capacity(self.shots.len());
        for shot in &self.shots {
            validate_shot_structure(
                shot,
                self.total_frames,
                self.fps_num,
                self.fps_den,
                &mut shot_ids,
                &mut state_ids,
            )?;
            shot_ranges.push(shot.interval);
        }
        let mut sorted_ranges = shot_ranges.clone();
        sorted_ranges.sort_by_key(|range| (range.start_frame, range.end_frame));
        for pair in sorted_ranges.windows(2) {
            if pair[0].end_frame > pair[1].start_frame {
                return Err(VisualIndexError::InvalidShot(
                    "indexed shots must not overlap".to_owned(),
                ));
            }
        }
        let merged_shots = merge_intervals(self.total_frames, &shot_ranges)?;
        if merged_shots != analyzed {
            return Err(VisualIndexError::InvalidCacheEntry(
                "shots must cover exactly the analyzed ranges".to_owned(),
            ));
        }
        let mut previous_frame: Option<i64> = None;
        for record in &self.frame_signatures {
            if record.frame_index < 0 || record.frame_index >= self.total_frames {
                return Err(VisualIndexError::FrameOutOfRange(record.frame_index));
            }
            if record.time_ms != frame_to_time_ms(record.frame_index, self.fps_num, self.fps_den)?
            {
                return Err(VisualIndexError::InvalidTime(record.time_ms));
            }
            if previous_frame.is_some_and(|previous| previous >= record.frame_index) {
                return Err(VisualIndexError::DuplicateFrameId(record.frame_index));
            }
            previous_frame = Some(record.frame_index);
            if !analyzed
                .iter()
                .any(|range| range.contains_frame(record.frame_index))
            {
                return Err(VisualIndexError::InvalidCacheEntry(format!(
                    "frame signature {} outside analyzed ranges",
                    record.frame_index
                )));
            }
        }
        let mut cached_keys: BTreeSet<(i64, Vec<(u16, u16, u16, u16)>)> = BTreeSet::new();
        for cached in &self.ocr {
            validate_cached_ocr_frame(cached, self.total_frames, self.fps_num, self.fps_den)?;
            let key = (cached.frame_index, region_key(&cached.regions));
            if !cached_keys.insert(key) {
                return Err(VisualIndexError::InvalidCacheEntry(
                    "duplicate cached OCR frame/region entry".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisualIndexCache {
    pub schema_version: u32,
    #[serde(default)]
    pub entries: Vec<VisualIndexCacheEntry>,
}

impl Default for VisualIndexCache {
    fn default() -> Self {
        Self::new()
    }
}

impl VisualIndexCache {
    pub fn new() -> Self {
        Self {
            schema_version: LOCAL_VISUAL_INDEX_SCHEMA_VERSION,
            entries: Vec::new(),
        }
    }

    pub fn get(&self, key: &VisualIndexCacheKey) -> Option<&VisualIndexCacheEntry> {
        self.entries.iter().find(|entry| entry.key == *key)
    }

    pub fn validate(&self) -> Result<(), VisualIndexError> {
        if self.schema_version != LOCAL_VISUAL_INDEX_SCHEMA_VERSION {
            return Err(VisualIndexError::UnsupportedSchemaVersion(self.schema_version));
        }
        let mut keys = BTreeSet::new();
        for entry in &self.entries {
            if !keys.insert(entry.key.clone()) {
                return Err(VisualIndexError::InvalidCacheKey(
                    "duplicate cache entry key".to_owned(),
                ));
            }
            entry.validate()?;
        }
        Ok(())
    }

    /// Remove entries from the same source that no longer match `keep_key`
    /// (for example after asset fingerprint, indexer version, sampling, or OCR
    /// language/engine changes). Returns the number of removed entries.
    pub fn invalidate_stale_key(&mut self, keep_key: &VisualIndexCacheKey) -> usize {
        let before = self.entries.len();
        self.entries.retain(|entry| {
            entry.key.source_id != keep_key.source_id || entry.key == *keep_key
        });
        before.saturating_sub(self.entries.len())
    }

    fn upsert_entry(&mut self, entry: VisualIndexCacheEntry) {
        if let Some(existing) = self.entries.iter_mut().find(|item| item.key == entry.key) {
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
        self.entries.sort_by(|left, right| left.key.cmp(&right.key));
    }
}

fn check_entry_metadata(
    cache: &VisualIndexCache,
    key: &VisualIndexCacheKey,
    total_frames: i64,
    fps_num: u32,
    fps_den: u32,
) -> Result<(), VisualIndexError> {
    key.validate()?;
    if total_frames <= 0 {
        return Err(VisualIndexError::InvalidTotalFrames(total_frames));
    }
    validate_fps(fps_num, fps_den)?;
    frame_to_time_ms(total_frames - 1, fps_num, fps_den)?;
    if cache.schema_version != LOCAL_VISUAL_INDEX_SCHEMA_VERSION {
        return Err(VisualIndexError::UnsupportedSchemaVersion(cache.schema_version));
    }
    if let Some(entry) = cache.get(key)
        && (entry.total_frames != total_frames
            || entry.fps_num != fps_num
            || entry.fps_den != fps_den)
    {
        return Err(VisualIndexError::CacheMetadataMismatch);
    }
    Ok(())
}

fn validate_new_shots_tile_interval(
    new_shots: &[IndexedShot],
    analyzed_interval: FrameInterval,
    total_frames: i64,
    fps_num: u32,
    fps_den: u32,
) -> Result<(), VisualIndexError> {
    let mut shot_ids = BTreeSet::new();
    let mut state_ids = BTreeSet::new();
    for shot in new_shots {
        validate_shot_structure(
            shot,
            total_frames,
            fps_num,
            fps_den,
            &mut shot_ids,
            &mut state_ids,
        )?;
        if shot.interval.start_frame < analyzed_interval.start_frame
            || shot.interval.end_frame > analyzed_interval.end_frame
        {
            return Err(VisualIndexError::InvalidShot(format!(
                "shot {} outside analyzed interval",
                shot.shot_id
            )));
        }
    }
    let mut sorted: Vec<&IndexedShot> = new_shots.iter().collect();
    sorted.sort_by_key(|shot| (shot.interval.start_frame, shot.interval.end_frame));
    let mut cursor = analyzed_interval.start_frame;
    for shot in sorted {
        if shot.interval.start_frame != cursor {
            return Err(VisualIndexError::InvalidShot(
                "new shots must tile the analyzed interval without gaps or overlaps".to_owned(),
            ));
        }
        cursor = shot.interval.end_frame;
    }
    if cursor != analyzed_interval.end_frame {
        return Err(VisualIndexError::InvalidShot(
            "new shots must cover the whole analyzed interval".to_owned(),
        ));
    }
    Ok(())
}

/// Decode `(ocr_language, ocr_engine_version)` from the canonical length-
/// prefixed config key produced by [`VisualIndexConfig::cache_key_string`].
fn parse_config_key_ocr_fields(config_key: &str) -> Option<(String, String)> {
    let mut fields: Vec<&str> = Vec::new();
    let mut rest = config_key;
    while !rest.is_empty() {
        let colon = rest.find(':')?;
        let length_part = &rest[..colon];
        if length_part.is_empty() || !length_part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let length: usize = length_part.parse().ok()?;
        let after_colon = &rest[colon + 1..];
        let value = after_colon.get(..length)?;
        if after_colon.as_bytes().get(length) != Some(&b';') {
            return None;
        }
        fields.push(value);
        rest = after_colon.get(length + 1..)?;
    }
    if fields.len() != 9 || fields[0] != "cutline.visual_index.config.v1" {
        return None;
    }
    let language = fields[6].strip_prefix("ocr_language=")?;
    let engine = fields[7].strip_prefix("ocr_engine_version=")?;
    if language.is_empty() || engine.is_empty() {
        return None;
    }
    Some((language.to_owned(), engine.to_owned()))
}

/// Record analysis for one interval incrementally: shots outside the interval
/// are preserved (clipped/split when an old shot crosses the analyzed
/// boundary), shots inside are replaced, frame signatures inside are updated,
/// and OCR cache entries inside the re-analyzed interval are cleared. All
/// validation happens before the cache is modified.
#[allow(clippy::too_many_arguments)]
pub fn record_analysis(
    cache: &mut VisualIndexCache,
    key: &VisualIndexCacheKey,
    total_frames: i64,
    fps_num: u32,
    fps_den: u32,
    analyzed_interval: FrameInterval,
    new_shots: Vec<IndexedShot>,
    frames: &[FrameObservation],
) -> Result<IndexCoverage, VisualIndexError> {
    validate_interval_within(analyzed_interval, total_frames, "analysis interval")?;
    check_entry_metadata(cache, key, total_frames, fps_num, fps_den)?;
    let validated = validate_observations(frames, total_frames, fps_num, fps_den)?;
    for (obs, _) in &validated {
        if !analyzed_interval.contains_frame(obs.frame_index) {
            return Err(VisualIndexError::InvalidInterval(format!(
                "frame {} outside analysis interval",
                obs.frame_index
            )));
        }
    }
    validate_new_shots_tile_interval(
        &new_shots,
        analyzed_interval,
        total_frames,
        fps_num,
        fps_den,
    )?;

    let mut entry = cache.get(key).cloned().unwrap_or_else(|| VisualIndexCacheEntry {
        key: key.clone(),
        total_frames,
        fps_num,
        fps_den,
        analyzed_ranges: Vec::new(),
        shots: Vec::new(),
        frame_signatures: Vec::new(),
        ocr: Vec::new(),
    });
    let mut ranges = entry.analyzed_ranges.clone();
    ranges.push(analyzed_interval);
    entry.analyzed_ranges = merge_intervals(total_frames, &ranges)?;

    let mut combined_shots = Vec::new();
    for old in &entry.shots {
        let old_range = old.interval;
        if old_range.end_frame <= analyzed_interval.start_frame
            || old_range.start_frame >= analyzed_interval.end_frame
        {
            combined_shots.push(old.clone());
            continue;
        }
        if old_range.start_frame < analyzed_interval.start_frame {
            let left = FrameInterval::new(old_range.start_frame, analyzed_interval.start_frame);
            if let Some(clipped) = clip_shot_to_range(old, left, fps_num, fps_den)? {
                combined_shots.push(clipped);
            }
        }
        if old_range.end_frame > analyzed_interval.end_frame {
            let right = FrameInterval::new(analyzed_interval.end_frame, old_range.end_frame);
            if let Some(clipped) = clip_shot_to_range(old, right, fps_num, fps_den)? {
                combined_shots.push(clipped);
            }
        }
    }
    combined_shots.extend(new_shots);
    combined_shots.sort_by(|left, right| {
        (
            left.interval.start_frame,
            left.interval.end_frame,
            &left.shot_id,
        )
            .cmp(&(
                right.interval.start_frame,
                right.interval.end_frame,
                &right.shot_id,
            ))
    });
    entry.shots = combined_shots;

    entry.frame_signatures.retain(|record| {
        !analyzed_interval.contains_frame(record.frame_index)
    });
    for (obs, _) in validated {
        entry.frame_signatures.push(FrameSignatureRecord {
            frame_index: obs.frame_index,
            time_ms: obs.time_ms,
            perceptual_hash: obs.perceptual_hash,
            scene_cut: obs.scene_cut,
            menu_changed: obs.menu_changed,
            popup_changed: obs.popup_changed,
            scroll_changed: obs.scroll_changed,
        });
    }
    entry
        .frame_signatures
        .sort_by_key(|record| record.frame_index);
    entry.ocr.retain(|cached| {
        !analyzed_interval.contains_frame(cached.frame_index)
    });
    entry.validate()?;
    let coverage = entry.coverage()?;
    cache.upsert_entry(entry);
    Ok(coverage)
}

/// Store sanitized OCR execution results in the cache atomically: all calls,
/// frames, regions, observations and consistency checks run before any cache
/// entry is created or modified. On error the cache is unchanged.
pub fn record_ocr_execution(
    cache: &mut VisualIndexCache,
    execution: &OcrExecution,
) -> Result<(), VisualIndexError> {
    if execution.schema_version != LOCAL_VISUAL_INDEX_SCHEMA_VERSION {
        return Err(VisualIndexError::UnsupportedSchemaVersion(execution.schema_version));
    }
    check_entry_metadata(
        cache,
        &execution.key,
        execution.total_frames,
        execution.fps_num,
        execution.fps_den,
    )?;
    let (expected_language, expected_engine) =
        parse_config_key_ocr_fields(&execution.key.config_key).ok_or_else(|| {
            VisualIndexError::InvalidCacheKey(
                "config_key does not contain canonical OCR language/engine fields".to_owned(),
            )
        })?;
    // Validate every frame result before call/frame pairing so bounds/time
    // errors are reported deterministically even if call metadata is also off.
    for frame in &execution.frames {
        if frame.frame_index < 0 || frame.frame_index >= execution.total_frames {
            return Err(VisualIndexError::FrameOutOfRange(frame.frame_index));
        }
        if frame.time_ms
            != frame_to_time_ms(frame.frame_index, execution.fps_num, execution.fps_den)?
        {
            return Err(VisualIndexError::InvalidTime(frame.time_ms));
        }
        let regions = normalize_regions(&frame.regions)?;
        if regions.is_empty() {
            return Err(VisualIndexError::InvalidRegion(OcrRegion::default()));
        }
        for item in &frame.observations {
            validate_region(item.region)?;
            if !regions
                .iter()
                .any(|outer| region_contained(item.region, *outer))
            {
                return Err(VisualIndexError::InvalidRegion(item.region));
            }
        }
    }
    if execution.calls.len() != execution.frames.len() {
        return Err(VisualIndexError::InvalidExecution(
            "calls and frames must have the same length".to_owned(),
        ));
    }
    let mut normalized_frames = Vec::with_capacity(execution.frames.len());
    let mut seen = BTreeSet::new();
    for (call, frame) in execution.calls.iter().zip(&execution.frames) {
        if call.frame_index != frame.frame_index || call.time_ms != frame.time_ms {
            return Err(VisualIndexError::InvalidExecution(
                "call task and frame result do not match".to_owned(),
            ));
        }
        if call.frame_index < 0 || call.frame_index >= execution.total_frames {
            return Err(VisualIndexError::FrameOutOfRange(call.frame_index));
        }
        if call.time_ms
            != frame_to_time_ms(call.frame_index, execution.fps_num, execution.fps_den)?
        {
            return Err(VisualIndexError::InvalidTime(call.time_ms));
        }
        if validate_identifier(&call.language, 32) != Some(call.language.as_str())
            || validate_identifier(&call.engine_version, 64)
                != Some(call.engine_version.as_str())
        {
            return Err(VisualIndexError::InvalidExecution(
                "call task language/engine metadata is invalid".to_owned(),
            ));
        }
        if call.language != expected_language || call.engine_version != expected_engine {
            return Err(VisualIndexError::InvalidExecution(
                "call task language/engine_version does not match cache key config".to_owned(),
            ));
        }
        let call_regions = normalize_regions(&call.regions)?;
        if call_regions.is_empty() {
            return Err(VisualIndexError::InvalidRegion(OcrRegion::default()));
        }
        let regions = normalize_regions(&frame.regions)?;
        if regions.is_empty() {
            return Err(VisualIndexError::InvalidRegion(OcrRegion::default()));
        }
        if regions != call_regions {
            return Err(VisualIndexError::InvalidExecution(
                "call task regions do not match frame regions".to_owned(),
            ));
        }
        let key = (frame.frame_index, region_key(&regions));
        if !seen.insert(key) {
            return Err(VisualIndexError::InvalidExecution(
                "duplicate frame/region task in execution".to_owned(),
            ));
        }
        let mut observations = Vec::new();
        for item in &frame.observations {
            validate_region(item.region)?;
            if !regions
                .iter()
                .any(|outer| region_contained(item.region, *outer))
            {
                return Err(VisualIndexError::InvalidRegion(item.region));
            }
            let text = sanitize_ocr_text(&item.text);
            if text.is_empty() {
                continue;
            }
            observations.push(FrameOcrText {
                text,
                region: item.region,
                confidence: item.confidence.min(100),
                kind: item.kind,
                repeated: item.repeated,
            });
        }
        normalized_frames.push(CachedOcrFrame {
            frame_index: frame.frame_index,
            time_ms: frame.time_ms,
            regions,
            observations,
        });
    }

    let mut entry = cache.get(&execution.key).cloned().unwrap_or_else(|| {
        VisualIndexCacheEntry {
            key: execution.key.clone(),
            total_frames: execution.total_frames,
            fps_num: execution.fps_num,
            fps_den: execution.fps_den,
            analyzed_ranges: Vec::new(),
            shots: Vec::new(),
            frame_signatures: Vec::new(),
            ocr: Vec::new(),
        }
    });
    for cached in normalized_frames {
        if let Some(existing) = entry.ocr.iter_mut().find(|item| {
            item.frame_index == cached.frame_index && item.regions == cached.regions
        }) {
            *existing = cached;
        } else {
            entry.ocr.push(cached);
        }
    }
    entry.ocr.sort_by(|left, right| {
        (left.frame_index, region_key(&left.regions))
            .cmp(&(right.frame_index, region_key(&right.regions)))
    });
    entry.validate()?;
    cache.upsert_entry(entry);
    Ok(())
}

fn region_key(regions: &[OcrRegion]) -> Vec<(u16, u16, u16, u16)> {
    regions
        .iter()
        .map(|region| (region.y, region.x, region.height, region.width))
        .collect()
}

// ---------------------------------------------------------------------------
// Local search over a (possibly incomplete) cache
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalVisualSearchResult {
    pub schema_version: u32,
    pub snapshot_id: String,
    pub query: String,
    #[serde(default)]
    pub scope: Option<FrameInterval>,
    pub coverage: IndexCoverage,
    pub partial: bool,
    pub target_uncovered: bool,
    pub search: VisualSearchResult,
}

impl LocalVisualSearchResult {
    pub fn candidates(&self) -> &[VisualSearchCandidate] {
        &self.search.candidates
    }

    pub fn len(&self) -> usize {
        self.search.len()
    }

    pub fn is_empty(&self) -> bool {
        self.search.is_empty()
    }
}

fn target_is_covered(analyzed_ranges: &[FrameInterval], target: FrameInterval) -> bool {
    analyzed_ranges
        .iter()
        .any(|range| range.start_frame <= target.start_frame && range.end_frame >= target.end_frame)
}

/// Search the analyzed portion of a cache entry. When `target` is not yet
/// analyzed, this returns a partial result over available overlapping shots
/// with `target_uncovered = true` instead of blocking; absent shots stay empty.
pub fn search_local_index(
    cache: &VisualIndexCache,
    key: &VisualIndexCacheKey,
    query: &str,
    target: Option<FrameInterval>,
    limit: usize,
) -> Result<LocalVisualSearchResult, VisualIndexError> {
    cache.validate()?;
    let entry = cache.get(key).ok_or(VisualIndexError::CacheMiss)?;
    let coverage = entry.coverage()?;
    if let Some(target) = target {
        validate_interval_within(target, entry.total_frames, "target")?;
    }
    let target_uncovered = target.is_some_and(|target| {
        !target_is_covered(&coverage.analyzed_ranges, target)
    });
    let snapshot_id = format!("local-index-{}", &key.digest_hex()[..16]);
    let mut snapshot = VisualIndexSnapshot::new(snapshot_id.clone())
        .with_rate(entry.fps_num, entry.fps_den);
    for shot in &entry.shots {
        if let Some(target) = target {
            if let Some(clipped) = shot.to_visual_shot_clipped(target) {
                snapshot.shots.push(clipped);
            }
        } else {
            snapshot.shots.push(shot.to_visual_shot());
        }
    }
    let capped_limit = limit.min(MAX_VISUAL_SEARCH_CANDIDATES);
    let search = search_visual_index_with_options(
        &snapshot,
        query,
        VisualSearchOptions::new(capped_limit),
    );
    let partial = !coverage.complete;
    Ok(LocalVisualSearchResult {
        schema_version: LOCAL_VISUAL_INDEX_SCHEMA_VERSION,
        snapshot_id,
        query: query.to_owned(),
        scope: target,
        coverage,
        partial,
        target_uncovered,
        search,
    })
}
