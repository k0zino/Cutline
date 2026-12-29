//! T14-A：纯函数、显式输入的接缝风险报告。
//!
//! 本模块只做结构化报告：不读取 `Project`/`Store`/文件，不调用 FFmpeg 或外部音频工具，
//! 不修改输入。所有时间线/源区间均为左闭右开整数帧；音频窗口为毫秒。
//! C05 的版本记录桥接、剪前剪后试听、安全修正试验与 HTTP 入口在 `review::mod`
//! 与 `review::audition` 中实现；匿名投票统计仍不在本轮范围。
//!
//! 关键契约：
//! - `audio: None`、空音频分析或缺少所需分析时，必须报告缺失项并把该接缝视为
//!   `unknown`（需试听），不能默认判为 `low`/`none`。
//! - 锁定/保护区命中接缝时原样保留，只给“保留原样”或“需人工解锁/手动处理”，
//!   不提供自动修改或绕过锁定区的修复建议。
//! - 没有真实试听/投票时 `confirmed_by_human` 默认 `false`，报告不会自动标为已确认。
//! - `top_risks(limit)`/`text_summary()` 给文本客户端风险最高的三处；稳定排序为
//!   风险级别（high > medium > unknown > low > none）→ `score` 降序 →
//!   `timeline_frame` 升序 → `seam_id` 字典序。
//! - 错误为结构化 `SeamReportError`；无效输入不返回部分报告，极值坐标不 panic。

use std::{
    collections::{HashMap, HashSet},
    fmt,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Schema identifier written into every [`SeamReviewReport`].
pub const SEAM_REVIEW_SCHEMA_VERSION: &str = "cutline.seam_review.v1";
/// Default number of top risks returned for text-only clients.
pub const DEFAULT_TOP_RISKS: usize = 3;
pub const MAX_IDENTIFIER_CHARS: usize = 128;
pub const MAX_REVIEW_CLIPS: usize = 256;
pub const MAX_REVIEW_SEAMS: usize = 4096;
pub const MAX_REVIEW_WORDS_PER_CLIP: usize = 8192;
pub const MAX_PROTECTED_RANGES: usize = 256;
pub const MAX_AUDIO_MEASUREMENTS: usize = 4096;
pub const MAX_SILENCE_WINDOWS: usize = 4096;
pub const MAX_REVIEW_SECONDS: i64 = 1800;
pub const MIN_SPEED: f32 = 0.25;
pub const MAX_SPEED: f32 = 4.0;
/// Minimum healthy silent window (milliseconds) around a seam.
pub const MIN_SAFE_PAUSE_MS: u32 = 120;
/// Minimum healthy pause margin in frames (0 is high risk, 1 is medium, >= 2 ok).
pub const MIN_SAFE_PAUSE_MARGIN_FRAMES: i64 = 2;
/// Peak above -1 dBFS is a warning; at/above 0 dBFS is clipping.
pub const PEAK_WARN_DB: f32 = -1.0;
pub const PEAK_CLIP_DB: f32 = 0.0;
/// Loudness difference across a seam above 3 LU warns, above 6 LU is high risk.
pub const LOUDNESS_JUMP_WARN_LU: f32 = 3.0;
pub const LOUDNESS_JUMP_HIGH_LU: f32 = 6.0;
/// Confidence below 0.65 is a warning; below 0.35 is high risk.
pub const WORD_CONFIDENCE_MIN: f32 = 0.65;
pub const WORD_CONFIDENCE_CRITICAL: f32 = 0.35;
pub const MAX_EVIDENCE_CHARS: usize = 240;
pub const MAX_WORD_PREVIEW_CHARS: usize = 24;
pub const MAX_EVIDENCE_WORDS_PER_SEAM: usize = 8;

fn default_speed() -> f32 {
    1.0
}

// ---------------------------------------------------------------------------
// Input types (explicit, serde deny_unknown_fields)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamRate {
    pub num: u32,
    pub den: u32,
}

impl SeamRate {
    pub const fn new(num: u32, den: u32) -> Self {
        Self { num, den }
    }

    /// Same legal project rate domain as `time::Rate::parse`: after gcd reduction
    /// `1..=120 / 1` or `24000|30000|60000|120000 / 1001`.
    pub fn is_valid(self) -> bool {
        if self.num == 0 || self.den == 0 {
            return false;
        }
        let (mut a, mut b) = (self.num, self.den);
        while b != 0 {
            let remainder = a % b;
            a = b;
            b = remainder;
        }
        let (num, den) = (self.num / a, self.den / a);
        matches!((num, den), (1..=120, 1) | (24000 | 30000 | 60000 | 120000, 1001))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamFrameRange {
    pub start_frame: i64,
    pub end_frame: i64,
}

impl SeamFrameRange {
    pub const fn new(start_frame: i64, end_frame: i64) -> Self {
        Self {
            start_frame,
            end_frame,
        }
    }

    pub const fn checked_len(self) -> Option<i64> {
        self.end_frame.checked_sub(self.start_frame)
    }

    pub const fn is_empty(self) -> bool {
        self.end_frame <= self.start_frame
    }

    pub const fn contains_range(self, other: Self) -> bool {
        self.start_frame <= other.start_frame && other.end_frame <= self.end_frame
    }

    pub const fn contains_frame(self, frame: i64) -> bool {
        self.start_frame <= frame && frame < self.end_frame
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamMsRange {
    pub start_ms: u32,
    pub end_ms: u32,
}

impl SeamMsRange {
    pub const fn new(start_ms: u32, end_ms: u32) -> Self {
        Self { start_ms, end_ms }
    }

    pub const fn len_ms(self) -> u32 {
        self.end_ms.saturating_sub(self.start_ms)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamReviewInput {
    /// Revision being reviewed. Required, non-empty, trimmed, <= 128 chars.
    pub revision_id: String,
    /// Optional transcript/index snapshot ID associated with this revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    /// Optional client/requester label echoed in the report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_for: Option<String>,
    /// Sequence frame rate. Required for frame↔millisecond audio alignment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<SeamRate>,
    /// Adjacent clip instances in main-track order. Source/timeline ranges are
    /// left-closed right-open integer frames.
    #[serde(default)]
    pub clips: Vec<SeamClipInput>,
    /// Seams to review. An empty list is a valid (empty) report.
    #[serde(default)]
    pub seams: Vec<SeamInput>,
    /// Audio analysis near seams. `None` means the host cannot provide audio
    /// analysis: it is reported as missing and never treated as safe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<SeamAudioInput>,
    /// Optional prior human review / vote record. Never inferred by the report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_review: Option<SeamPriorReviewInput>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamClipInput {
    pub id: String,
    pub source_id: String,
    pub source_range: SeamFrameRange,
    pub timeline_range: SeamFrameRange,
    #[serde(default = "default_speed")]
    pub speed: f32,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub protected: bool,
    /// Timeline-frame protected ranges within this clip.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_ranges: Vec<SeamFrameRange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<SeamWordInput>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamWordInput {
    pub id: String,
    #[serde(default)]
    pub text: String,
    /// Source range; `None` means the word boundary is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SeamFrameRange>,
    /// Timeline range; `None` means the word boundary is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline: Option<SeamFrameRange>,
    /// Optional word-boundary confidence in `0.0..=1.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub protected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeamKind {
    RemoveWords,
    RestorePause,
    Manual,
    PauseTrim,
}

impl SeamKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RemoveWords => "remove_words",
            Self::RestorePause => "restore_pause",
            Self::Manual => "manual",
            Self::PauseTrim => "pause_trim",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamInput {
    pub id: String,
    pub kind: SeamKind,
    /// Seam location in the reviewed timeline.
    pub timeline_frame: i64,
    /// Adjacent clip instance IDs (must exist in `clips` when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_clip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_clip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_source: Option<String>,
    /// Left exclusive source boundary and right inclusive source boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_source_frame: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right_source_frame: Option<i64>,
    /// Original removed source range for `remove_words`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_source_range: Option<SeamFrameRange>,
    /// Source range to restore (or already restored) for `restore_pause`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_source_range: Option<SeamFrameRange>,
    /// Original available source range that can cover the restored gap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recoverable_source_range: Option<SeamFrameRange>,
    /// Whether a requested restore was already applied/recovered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovered: Option<bool>,
    /// Whether original breath/source material is available at this join.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breath_available: Option<bool>,
    /// Explicit restore speed; defaults to the left/right clip speed when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_speed: Option<f32>,
    /// Other seam IDs this seam refers to (e.g. the seam a restore came from).
    /// Every ID must exist in `seams`; self-reference is rejected. Multi-seam
    /// cycles (A→B→A) are allowed as informational references: evaluation stays
    /// per-seam and a cycle never mutates input or other seams' choices.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_seam_ids: Vec<String>,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub protected: bool,
    /// Timeline-frame protected ranges attached directly to this seam.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_ranges: Vec<SeamFrameRange>,
    /// Free-form user/analyzer note; sanitized and truncated in output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamAudioInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    /// Analysis window duration in milliseconds. `0` with no measurements is
    /// treated as an empty analysis (missing evidence, risk unknown).
    #[serde(default)]
    pub start_ms: u32,
    #[serde(default)]
    pub duration_ms: u32,
    /// Optional total sample count; checked against `sample_rate` and `duration_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_samples: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness_lufs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_db: Option<f32>,
    /// Silence windows in absolute timeline milliseconds within the analysis window.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub silence_windows_ms: Vec<SeamMsRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub word_boundary_confidence: Option<f32>,
    /// Optional per-seam measurements near each seam.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seams: Vec<SeamAudioMeasurement>,
}

impl Default for SeamAudioInput {
    fn default() -> Self {
        Self {
            sample_rate: None,
            start_ms: 0,
            duration_ms: 0,
            total_samples: None,
            loudness_lufs: None,
            peak_db: None,
            silence_windows_ms: Vec::new(),
            word_boundary_confidence: None,
            seams: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamAudioMeasurement {
    pub seam_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_start_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_end_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub silence_gap_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_margin_frames: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_db: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pop_db: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pop_detected: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness_before_lufs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness_after_lufs: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness_jump_lu: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub word_boundary_confidence: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breath_available: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamPriorReviewInput {
    /// Explicit human confirmation claim. The report never sets this on its own.
    #[serde(default)]
    pub confirmed_by_human: bool,
    /// Explicit human verification claim. Only recorded when provided.
    #[serde(default)]
    pub human_verified: bool,
    /// Whether the human actually listened to this revision.
    #[serde(default)]
    pub listened: bool,
    /// Number of real listening votes recorded for this revision (0/omitted = none).
    #[serde(default)]
    pub real_vote_count: u32,
    /// Revision the prior review refers to; stale reviews do not confirm a newer revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

// ---------------------------------------------------------------------------
// Output types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    High,
    Medium,
    Low,
    None,
    Unknown,
}

impl RiskLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
            Self::None => "none",
            Self::Unknown => "unknown",
        }
    }

    /// Ranking used for top-risk ordering and factor aggregation:
    /// `high > medium > unknown > low > none`.
    pub const fn severity_rank(self) -> u8 {
        match self {
            Self::High => 4,
            Self::Medium => 3,
            Self::Unknown => 2,
            Self::Low => 1,
            Self::None => 0,
        }
    }

    /// Explainable score weight for one risk factor.
    pub const fn score_weight(self) -> i32 {
        match self {
            Self::High => 50,
            Self::Medium => 25,
            Self::Unknown => 20,
            Self::Low => 10,
            Self::None => 0,
        }
    }
}

impl fmt::Display for RiskLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskFactorCode {
    AudioAnalysisMissing,
    AudioAnalysisIncomplete,
    MissingWordBoundary,
    IncompleteWordBoundary,
    MissingWordBoundaryConfidence,
    LowWordBoundaryConfidence,
    CrossSeamWord,
    TimelineSourceMappingMismatch,
    SpeedAlignmentMismatch,
    SourceRangeOutOfClip,
    SourceMismatch,
    SourceBoundaryMismatch,
    RestoreCrossSource,
    RestoreRangeMissing,
    RecoverableRangeMissing,
    RecoverableRangeInsufficient,
    RestoreNonIntegralFrame,
    NoBreathAvailable,
    BreathAvailabilityUnknown,
    MissingAdjacentClip,
    ZeroSourceMargin,
    DeletedWordAtClipEdge,
    NoSafeWindow,
    ZeroSilenceGap,
    ShortPause,
    ZeroPauseMargin,
    ShortPauseMargin,
    PeakClipping,
    PeakNearClipping,
    PopDetected,
    PopSuspect,
    LoudnessJump,
    LockedRegion,
    ProtectedRegion,
    SourceRangeMissing,
    ProtectedRangeMappingUnknown,
    AudioWindowCoverageUnknown,
    MeasurementWindowNotCoveringSeam,
    AudioSampleRateMissing,
    LoudnessEvidenceConflict,
}

impl RiskFactorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AudioAnalysisMissing => "audio_analysis_missing",
            Self::AudioAnalysisIncomplete => "audio_analysis_incomplete",
            Self::MissingWordBoundary => "missing_word_boundary",
            Self::IncompleteWordBoundary => "incomplete_word_boundary",
            Self::MissingWordBoundaryConfidence => "missing_word_boundary_confidence",
            Self::LowWordBoundaryConfidence => "low_word_boundary_confidence",
            Self::CrossSeamWord => "cross_seam_word",
            Self::TimelineSourceMappingMismatch => "timeline_source_mapping_mismatch",
            Self::SpeedAlignmentMismatch => "speed_alignment_mismatch",
            Self::SourceRangeOutOfClip => "source_range_out_of_clip",
            Self::SourceMismatch => "source_mismatch",
            Self::SourceBoundaryMismatch => "source_boundary_mismatch",
            Self::RestoreCrossSource => "restore_cross_source",
            Self::RestoreRangeMissing => "restore_range_missing",
            Self::RecoverableRangeMissing => "recoverable_range_missing",
            Self::RecoverableRangeInsufficient => "recoverable_range_insufficient",
            Self::RestoreNonIntegralFrame => "restore_non_integral_frame",
            Self::NoBreathAvailable => "no_breath_available",
            Self::BreathAvailabilityUnknown => "breath_availability_unknown",
            Self::MissingAdjacentClip => "missing_adjacent_clip",
            Self::ZeroSourceMargin => "zero_source_margin",
            Self::DeletedWordAtClipEdge => "deleted_word_at_clip_edge",
            Self::NoSafeWindow => "no_safe_window",
            Self::ZeroSilenceGap => "zero_silence_gap",
            Self::ShortPause => "short_pause",
            Self::ZeroPauseMargin => "zero_pause_margin",
            Self::ShortPauseMargin => "short_pause_margin",
            Self::PeakClipping => "peak_clipping",
            Self::PeakNearClipping => "peak_near_clipping",
            Self::PopDetected => "pop_detected",
            Self::PopSuspect => "pop_suspect",
            Self::LoudnessJump => "loudness_jump",
            Self::LockedRegion => "locked_region",
            Self::ProtectedRegion => "protected_region",
            Self::SourceRangeMissing => "source_range_missing",
            Self::ProtectedRangeMappingUnknown => "protected_range_mapping_unknown",
            Self::AudioWindowCoverageUnknown => "audio_window_coverage_unknown",
            Self::MeasurementWindowNotCoveringSeam => "measurement_window_not_covering_seam",
            Self::AudioSampleRateMissing => "audio_sample_rate_missing",
            Self::LoudnessEvidenceConflict => "loudness_evidence_conflict",
        }
    }
}

impl fmt::Display for RiskFactorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissingInputCode {
    AudioUnavailable,
    AudioAnalysisEmpty,
    AudioAnalysisIncomplete,
    AudioSampleRateMissing,
    SequenceRateMissing,
    AdjacentClipMissing,
    WordBoundaryMissing,
    WordBoundaryConfidenceMissing,
    SourceRangeMissing,
    RestoreRangeMissing,
    RecoverableRangeMissing,
    RecoverableRangeInsufficient,
    BreathAvailabilityMissing,
    PauseMeasurementMissing,
    PeakMeasurementMissing,
    LoudnessJumpMeasurementMissing,
    ListeningNotDone,
    HumanConfirmationMissing,
    NoRealVotes,
    PriorReviewStale,
    MeasurementWindowNotCoveringSeam,
}

impl MissingInputCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AudioUnavailable => "audio_unavailable",
            Self::AudioAnalysisEmpty => "audio_analysis_empty",
            Self::AudioAnalysisIncomplete => "audio_analysis_incomplete",
            Self::AudioSampleRateMissing => "audio_sample_rate_missing",
            Self::SequenceRateMissing => "sequence_rate_missing",
            Self::AdjacentClipMissing => "adjacent_clip_missing",
            Self::WordBoundaryMissing => "word_boundary_missing",
            Self::WordBoundaryConfidenceMissing => "word_boundary_confidence_missing",
            Self::SourceRangeMissing => "source_range_missing",
            Self::RestoreRangeMissing => "restore_range_missing",
            Self::RecoverableRangeMissing => "recoverable_range_missing",
            Self::RecoverableRangeInsufficient => "recoverable_range_insufficient",
            Self::BreathAvailabilityMissing => "breath_availability_missing",
            Self::PauseMeasurementMissing => "pause_measurement_missing",
            Self::PeakMeasurementMissing => "peak_measurement_missing",
            Self::LoudnessJumpMeasurementMissing => "loudness_jump_measurement_missing",
            Self::ListeningNotDone => "listening_not_done",
            Self::HumanConfirmationMissing => "human_confirmation_missing",
            Self::NoRealVotes => "no_real_votes",
            Self::PriorReviewStale => "prior_review_stale",
            Self::MeasurementWindowNotCoveringSeam => "measurement_window_not_covering_seam",
        }
    }
}

impl fmt::Display for MissingInputCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixCode {
    KeepAsIs,
    ManualUnlockAndReview,
    ManualListeningReview,
    ProvideAudioAnalysis,
    KeepLongerExpression,
    WidenSourceMargin,
    RestoreMorePause,
    RecalibrateWordBoundaries,
    RecheckTimelineMapping,
    ReduceSeamGain,
    AddShortFade,
    RebalanceGainAcrossSeam,
    RejectUnsafeRestore,
    ProvideAdjacentClipContext,
}

impl FixCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::KeepAsIs => "keep_as_is",
            Self::ManualUnlockAndReview => "manual_unlock_and_review",
            Self::ManualListeningReview => "manual_listening_review",
            Self::ProvideAudioAnalysis => "provide_audio_analysis",
            Self::KeepLongerExpression => "keep_longer_expression",
            Self::WidenSourceMargin => "widen_source_margin",
            Self::RestoreMorePause => "restore_more_pause",
            Self::RecalibrateWordBoundaries => "recalibrate_word_boundaries",
            Self::RecheckTimelineMapping => "recheck_timeline_mapping",
            Self::ReduceSeamGain => "reduce_seam_gain",
            Self::AddShortFade => "add_short_fade",
            Self::RebalanceGainAcrossSeam => "rebalance_gain_across_seam",
            Self::RejectUnsafeRestore => "reject_unsafe_restore",
            Self::ProvideAdjacentClipContext => "provide_adjacent_clip_context",
        }
    }
}

impl fmt::Display for FixCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeamReportErrorCode {
    InvalidJson,
    InvalidIdentifier,
    InvalidRate,
    InvalidFrameRange,
    InvalidTimeline,
    InvalidSpeed,
    InvalidValue,
    InvalidAudio,
    AudioTimingInconsistent,
    DuplicateClipId,
    DuplicateSeamId,
    DuplicateWordId,
    DuplicateAudioMeasurement,
    UnknownClip,
    UnknownSeam,
    UnknownRelatedSeam,
    TooManyItems,
}

impl SeamReportErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidJson => "invalid_json",
            Self::InvalidIdentifier => "invalid_identifier",
            Self::InvalidRate => "invalid_rate",
            Self::InvalidFrameRange => "invalid_frame_range",
            Self::InvalidTimeline => "invalid_timeline",
            Self::InvalidSpeed => "invalid_speed",
            Self::InvalidValue => "invalid_value",
            Self::InvalidAudio => "invalid_audio",
            Self::AudioTimingInconsistent => "audio_timing_inconsistent",
            Self::DuplicateClipId => "duplicate_clip_id",
            Self::DuplicateSeamId => "duplicate_seam_id",
            Self::DuplicateWordId => "duplicate_word_id",
            Self::DuplicateAudioMeasurement => "duplicate_audio_measurement",
            Self::UnknownClip => "unknown_clip",
            Self::UnknownSeam => "unknown_seam",
            Self::UnknownRelatedSeam => "unknown_related_seam",
            Self::TooManyItems => "too_many_items",
        }
    }
}

impl fmt::Display for SeamReportErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamReportError {
    pub code: SeamReportErrorCode,
    pub path: String,
    pub message: String,
    pub context: Value,
}

impl SeamReportError {
    pub fn new(
        code: SeamReportErrorCode,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            path: path.into(),
            message: message.into(),
            context: Value::Object(serde_json::Map::new()),
        }
    }

    pub fn with_context(mut self, context: Value) -> Self {
        self.context = context;
        self
    }
}

impl fmt::Display for SeamReportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at {}: {}", self.code, self.path, self.message)
    }
}

impl std::error::Error for SeamReportError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmationStatus {
    Unconfirmed,
    DeclaredWithoutEvidence,
    StaleReview,
    ConfirmedByHuman,
}

impl ConfirmationStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unconfirmed => "unconfirmed",
            Self::DeclaredWithoutEvidence => "declared_without_evidence",
            Self::StaleReview => "stale_review",
            Self::ConfirmedByHuman => "confirmed_by_human",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamConfirmation {
    /// Effective confirmation: explicit claim plus listening/vote evidence plus
    /// matching revision. Never inferred from automatic analysis.
    pub confirmed_by_human: bool,
    pub human_verified: bool,
    pub listened: bool,
    /// Raw explicit input claims, recorded without being promoted to confirmed.
    pub declared_confirmed_by_human: bool,
    pub declared_human_verified: bool,
    pub real_vote_count: u32,
    pub has_real_votes: bool,
    pub stale: bool,
    pub status: ConfirmationStatus,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MissingItem {
    pub code: MissingInputCode,
    pub seam_id: Option<String>,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskFactor {
    pub code: RiskFactorCode,
    pub severity: RiskLevel,
    pub evidence: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoreContribution {
    pub code: RiskFactorCode,
    pub severity: RiskLevel,
    pub points: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeasibleFix {
    pub code: FixCode,
    pub description: String,
    pub expected_effect: String,
    pub requires_human: bool,
    pub risk: RiskLevel,
    pub blocked_by_protection: bool,
}

/// Locked/protected state for one seam.
///
/// `locked`/`protected` indicate an actual intersection with a lock or protected
/// region. `preserved_as_is` is true only when such a region is hit (the report
/// preserves it as-is); `auto_modification_allowed` is false only when the
/// protection blocks automatic modification (true for unprotected seams means no
/// protection obstacle; T14-A still never executes modifications).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectedOrLocked {
    pub locked: bool,
    pub protected: bool,
    pub preserved_as_is: bool,
    pub auto_modification_allowed: bool,
    pub manual_action_required: bool,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipEvidence {
    pub id: String,
    pub source_id: String,
    pub source_range: SeamFrameRange,
    pub timeline_range: SeamFrameRange,
    pub speed: f32,
    pub locked: bool,
    pub protected: bool,
    pub protected_ranges: Vec<SeamFrameRange>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WordEvidence {
    pub word_id: String,
    pub text_preview: String,
    pub source: Option<SeamFrameRange>,
    pub timeline: Option<SeamFrameRange>,
    pub confidence: Option<f32>,
    pub locked: bool,
    pub protected: bool,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClipGeometryCheck {
    pub clip_id: String,
    pub source_frames: i64,
    pub timeline_frames: i64,
    pub speed: f32,
    pub expected_timeline_frames: Option<i64>,
    pub duration_matches_speed: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeedCheckEvidence {
    pub target: String,
    pub speed: f32,
    pub source_frames: Option<i64>,
    pub exact_timeline_frames: Option<f64>,
    pub rounded_timeline_frames: Option<i64>,
    pub roundtrip_source_frames: Option<i64>,
    pub aligned: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioEvidenceSource {
    PerSeam,
    GlobalOnly,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioEvidence {
    pub source: AudioEvidenceSource,
    pub sample_rate: Option<u32>,
    pub analysis_start_ms: u32,
    pub analysis_duration_ms: u32,
    pub seam_timeline_ms: Option<u32>,
    pub overlapping_silence_windows_ms: Vec<SeamMsRange>,
    pub silence_gap_ms: Option<u32>,
    pub pause_margin_frames: Option<i64>,
    pub peak_db: Option<f32>,
    pub pop_db: Option<f32>,
    pub pop_detected: Option<bool>,
    pub loudness_before_lufs: Option<f32>,
    pub loudness_after_lufs: Option<f32>,
    /// Effective absolute jump: max(explicit jump, |after - before|).
    pub loudness_jump_lu: Option<f32>,
    pub reported_loudness_jump_lu: Option<f32>,
    pub before_after_loudness_difference_lu: Option<f32>,
    /// Both explicit jump and before/after difference were provided but disagree by > 0.5 LU.
    pub loudness_evidence_conflict: bool,
    pub word_boundary_confidence: Option<f32>,
    pub breath_available: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectionEvidence {
    pub seam_locked: bool,
    pub seam_protected: bool,
    pub locked_clips: Vec<String>,
    pub protected_clips: Vec<String>,
    pub protected_ranges: Vec<SeamFrameRange>,
    /// Closed-open timeline intervals actually affected by this seam.
    pub affected_timeline_ranges: Vec<SeamFrameRange>,
    /// Provided protected ranges intersecting an affected timeline interval.
    pub intersecting_protected_ranges: Vec<SeamFrameRange>,
    pub protected_words: Vec<String>,
    pub intersects_locked: bool,
    pub intersects_protected: bool,
    /// True when protection interval mapping is ambiguous or incomplete.
    pub mapping_unknown: bool,
    /// True when affected timeline ranges cover all possible mapping/protected windows.
    pub mapping_complete: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamEvidence {
    pub left_clip: Option<ClipEvidence>,
    pub right_clip: Option<ClipEvidence>,
    pub left_source: Option<String>,
    pub right_source: Option<String>,
    pub left_source_frame: Option<i64>,
    pub right_source_frame: Option<i64>,
    pub effective_source_range: Option<SeamFrameRange>,
    pub removed_source_range: Option<SeamFrameRange>,
    pub restored_source_range: Option<SeamFrameRange>,
    pub recoverable_source_range: Option<SeamFrameRange>,
    pub recovered: Option<bool>,
    pub source_margin_before_frames: Option<i64>,
    pub source_margin_after_frames: Option<i64>,
    pub adjacent_clips_flush: bool,
    pub seam_timeline_ms: Option<u32>,
    /// Effective breath availability (false wins over true when sources conflict).
    pub breath_available: Option<bool>,
    pub clip_geometry: Vec<ClipGeometryCheck>,
    pub speed_checks: Vec<SpeedCheckEvidence>,
    pub word_evidence: Vec<WordEvidence>,
    pub audio: Option<AudioEvidence>,
    pub protection: ProtectionEvidence,
    pub related_seam_ids: Vec<String>,
    pub user_evidence: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamRisk {
    pub seam_id: String,
    pub kind: SeamKind,
    pub timeline_frame: i64,
    pub left_clip: Option<String>,
    pub right_clip: Option<String>,
    pub risk_level: RiskLevel,
    pub score: i32,
    pub score_breakdown: Vec<ScoreContribution>,
    pub risk_factors: Vec<RiskFactor>,
    pub evidence: SeamEvidence,
    pub missing_items: Vec<MissingItem>,
    pub feasible_fixes: Vec<FeasibleFix>,
    pub protected_or_locked: ProtectedOrLocked,
    pub confirmed_by_human: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TopRiskRef {
    pub rank: usize,
    pub seam_id: String,
    pub kind: SeamKind,
    pub timeline_frame: i64,
    pub risk_level: RiskLevel,
    pub score: i32,
    pub primary_reason_code: Option<RiskFactorCode>,
    pub primary_evidence: String,
    pub top_factor_codes: Vec<RiskFactorCode>,
    pub missing_items: Vec<MissingInputCode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamReviewSummary {
    pub total_seams: usize,
    pub high_risk: usize,
    pub medium_risk: usize,
    pub unknown_risk: usize,
    pub low_risk: usize,
    pub none_risk: usize,
    pub protected_or_locked: usize,
    pub requires_listening: bool,
    pub confirmed_by_human: bool,
    pub headline: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeamReviewReport {
    pub schema_version: String,
    pub revision_id: String,
    pub snapshot_id: Option<String>,
    pub generated_for: Option<String>,
    pub rate: Option<SeamRate>,
    pub summary: SeamReviewSummary,
    pub seams: Vec<SeamRisk>,
    /// Default top risks (at most [`DEFAULT_TOP_RISKS`], stable ordering).
    pub top_risks: Vec<TopRiskRef>,
    pub missing_inputs: Vec<MissingItem>,
    pub confirmation: SeamConfirmation,
}

// ---------------------------------------------------------------------------
// Public pure API
// ---------------------------------------------------------------------------

/// Parse a JSON request and build a seam review report. Invalid JSON is mapped to a
/// structured [`SeamReportError`]. Unknown fields are rejected by `deny_unknown_fields`.
pub fn parse_seam_review_input_json(raw: &str) -> Result<SeamReviewInput, SeamReportError> {
    serde_json::from_str(raw).map_err(|error| {
        SeamReportError::new(
            SeamReportErrorCode::InvalidJson,
            "$",
            format!("接缝复核输入 JSON 解析失败：{error}"),
        )
        .with_context(json!({"line": error.line(), "column": error.column()}))
    })
}

/// Build a deterministic structured report from explicit input. Pure, no I/O, no
/// mutation; invalid input returns an error and never a partial report.
pub fn build_seam_report(input: &SeamReviewInput) -> Result<SeamReviewReport, SeamReportError> {
    validate_input(input)?;
    let confirmation = build_confirmation(input);
    let clip_map: HashMap<&str, &SeamClipInput> = input
        .clips
        .iter()
        .map(|clip| (clip.id.as_str(), clip))
        .collect();

    let mut missing_inputs = global_missing_items(input, &confirmation);
    let mut seams = Vec::with_capacity(input.seams.len());
    for seam in &input.seams {
        let risk = evaluate_seam(input, seam, &confirmation, &clip_map);
        push_missing_unique(&mut missing_inputs, &risk.missing_items);
        seams.push(risk);
    }

    let top_risks = compute_top_risks(&seams, DEFAULT_TOP_RISKS);
    let summary = build_summary(&seams, &confirmation, input.seams.is_empty());
    Ok(SeamReviewReport {
        schema_version: SEAM_REVIEW_SCHEMA_VERSION.to_owned(),
        revision_id: input.revision_id.clone(),
        snapshot_id: input.snapshot_id.clone(),
        generated_for: input.generated_for.clone(),
        rate: input.rate,
        summary,
        seams,
        top_risks,
        missing_inputs,
        confirmation,
    })
}

/// Review one seam by ID. Validates the whole explicit input (all references/IDs),
/// then returns just that seam's risk using the same batch evaluation.
pub fn review_seam(input: &SeamReviewInput, seam_id: &str) -> Result<SeamRisk, SeamReportError> {
    let report = build_seam_report(input)?;
    report
        .seams
        .into_iter()
        .find(|seam| seam.seam_id == seam_id)
        .ok_or_else(|| {
            SeamReportError::new(
                SeamReportErrorCode::UnknownSeam,
                "$.seam_id",
                format!("找不到要复核的接缝：{seam_id}"),
            )
            .with_context(json!({"seam": seam_id}))
        })
}

impl SeamReviewReport {
    /// Stable top-risk list copy for a caller-supplied limit. `limit == 0` returns
    /// empty; `limit` larger than seam count returns all seams.
    pub fn top_risks(&self, limit: usize) -> Vec<TopRiskRef> {
        compute_top_risks(&self.seams, limit)
    }

    /// Default top three (<= 3) risk references.
    pub fn top_risks_default(&self) -> Vec<TopRiskRef> {
        self.top_risks(DEFAULT_TOP_RISKS)
    }

    pub fn top_risk_seams(&self, limit: usize) -> Vec<&SeamRisk> {
        let mut seams: Vec<&SeamRisk> = self.seams.iter().collect();
        sort_seams_for_top(&mut seams);
        seams.into_iter().take(limit).collect()
    }

    /// Stable full seam ordering shared with `top_risks`:
    /// risk level (high > medium > unknown > low > none), score descending,
    /// timeline frame ascending, then seam id lexicographically.
    pub fn ordered_seams(&self) -> Vec<&SeamRisk> {
        let mut seams: Vec<&SeamRisk> = self.seams.iter().collect();
        sort_seams_for_top(&mut seams);
        seams
    }

    /// Look up one seam in a built report without recomputing risk.
    pub fn seam_by_id(&self, seam_id: &str) -> Option<&SeamRisk> {
        self.seams.iter().find(|seam| seam.seam_id == seam_id)
    }

    /// Compact report for text-only clients: confirmation state, missing inputs,
    /// and the riskiest three seams (ID, timeline frame, level, evidence, missing).
    pub fn text_summary(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Cutline seam review {} revision={} snapshot={}\n",
            sanitize_display(&self.schema_version, 64),
            sanitize_display(&self.revision_id, 128),
            self.snapshot_id
                .as_deref()
                .map(|id| sanitize_display(id, 128))
                .unwrap_or_else(|| "-".to_owned())
        ));
        out.push_str(&format!(
            "summary: seams={} high={} medium={} unknown={} low={} none={} protected_or_locked={} confirmed={} requires_listening={}\n",
            self.summary.total_seams,
            self.summary.high_risk,
            self.summary.medium_risk,
            self.summary.unknown_risk,
            self.summary.low_risk,
            self.summary.none_risk,
            self.summary.protected_or_locked,
            self.summary.confirmed_by_human,
            self.summary.requires_listening
        ));
        out.push_str(&format!(
            "confirmation: status={} confirmed={} human_verified={} listened={} real_votes={} note={}\n",
            self.confirmation.status.as_str(),
            self.confirmation.confirmed_by_human,
            self.confirmation.human_verified,
            self.confirmation.listened,
            self.confirmation.real_vote_count,
            sanitize_display(&self.confirmation.note, 160)
        ));
        let missing_codes = unique_missing_codes(&self.missing_inputs);
        out.push_str("missing_inputs: ");
        if missing_codes.is_empty() {
            out.push_str("none");
        } else {
            out.push_str(
                &missing_codes
                    .iter()
                    .map(|code| code.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
        out.push('\n');
        let top = compute_top_risks(&self.seams, DEFAULT_TOP_RISKS);
        out.push_str(&format!("top_risks ({}):\n", top.len()));
        if top.is_empty() {
            out.push_str("none\n");
        } else {
            for item in &top {
                let missing = if item.missing_items.is_empty() {
                    "none".to_owned()
                } else {
                    item.missing_items
                        .iter()
                        .map(|code| code.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                };
                out.push_str(&format!(
                    "{}. seam={} kind={} frame={} risk={} score={} evidence={} missing={}\n",
                    item.rank,
                    sanitize_display(&item.seam_id, 128),
                    item.kind.as_str(),
                    item.timeline_frame,
                    item.risk_level.as_str(),
                    item.score,
                    sanitize_display(&item.primary_evidence, 160),
                    missing
                ));
            }
        }
        out
    }

    /// Full compact text rendering: summary/top risks plus one line per seam.
    /// Contains no full transcript word list and no raw audio buffers.
    pub fn to_text(&self) -> String {
        let mut out = self.text_summary();
        out.push_str("seams:\n");
        if self.seams.is_empty() {
            out.push_str("none\n");
            return out;
        }
        for seam in &self.seams {
            let factor_codes = seam
                .risk_factors
                .iter()
                .take(6)
                .map(|factor| factor.code.as_str())
                .collect::<Vec<_>>()
                .join(",");
            let fix_codes = seam
                .feasible_fixes
                .iter()
                .map(|fix| fix.code.as_str())
                .collect::<Vec<_>>()
                .join(",");
            let missing_codes = {
                let mut codes = Vec::new();
                for item in &seam.missing_items {
                    if !codes.contains(&item.code) {
                        codes.push(item.code);
                    }
                }
                codes
                    .iter()
                    .map(|code| code.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            };
            out.push_str(&format!(
                "- seam={} kind={} frame={} risk={} score={} protected_or_locked={} factors=[{}] fixes=[{}] missing=[{}]\n",
                sanitize_display(&seam.seam_id, 128),
                seam.kind.as_str(),
                seam.timeline_frame,
                seam.risk_level.as_str(),
                seam.score,
                seam.protected_or_locked.locked || seam.protected_or_locked.protected,
                factor_codes,
                fix_codes,
                missing_codes
            ));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

fn report_error(
    code: SeamReportErrorCode,
    path: impl Into<String>,
    message: impl Into<String>,
    context: Value,
) -> SeamReportError {
    SeamReportError::new(code, path, message).with_context(context)
}

fn validate_identifier(value: &str, path: &str, kind: &str) -> Result<(), SeamReportError> {
    if value.trim().is_empty() {
        return Err(report_error(
            SeamReportErrorCode::InvalidIdentifier,
            path,
            format!("{kind} ID 不能为空"),
            json!({"kind": kind, "reason": "empty_id"}),
        ));
    }
    if value != value.trim() {
        return Err(report_error(
            SeamReportErrorCode::InvalidIdentifier,
            path,
            format!("{kind} ID 不能包含首尾空白：{value:?}"),
            json!({"kind": kind, "reason": "padded_id"}),
        ));
    }
    if value.chars().count() > MAX_IDENTIFIER_CHARS {
        return Err(report_error(
            SeamReportErrorCode::InvalidIdentifier,
            path,
            format!("{kind} ID 超过 {MAX_IDENTIFIER_CHARS} 个字符"),
            json!({
                "kind": kind,
                "reason": "too_long",
                "length": value.chars().count(),
                "max": MAX_IDENTIFIER_CHARS,
            }),
        ));
    }
    if value.chars().any(is_unsafe_display_char) {
        return Err(report_error(
            SeamReportErrorCode::InvalidIdentifier,
            path,
            format!("{kind} ID 不能包含控制字符或 Unicode 格式/Bidi 控制符"),
            json!({"kind": kind, "reason": "control_character"}),
        ));
    }
    Ok(())
}

fn validate_optional_identifier(
    value: Option<&str>,
    path: &str,
    kind: &str,
) -> Result<(), SeamReportError> {
    if let Some(value) = value {
        validate_identifier(value, path, kind)?;
    }
    Ok(())
}

fn validate_positive_range(range: &SeamFrameRange, path: &str, kind: &str) -> Result<i64, SeamReportError> {
    if range.start_frame < 0 {
        return Err(report_error(
            SeamReportErrorCode::InvalidFrameRange,
            format!("{path}.start_frame"),
            format!("{kind} 起点不能为负：{}", range.start_frame),
            json!({"kind": kind, "start_frame": range.start_frame, "reason": "negative_start"}),
        ));
    }
    if range.end_frame <= range.start_frame {
        return Err(report_error(
            SeamReportErrorCode::InvalidFrameRange,
            format!("{path}.end_frame"),
            format!(
                "{kind} 区间必须满足 start < end：{}..{}",
                range.start_frame, range.end_frame
            ),
            json!({
                "kind": kind,
                "start_frame": range.start_frame,
                "end_frame": range.end_frame,
                "reason": "empty_or_reversed",
            }),
        ));
    }
    range.checked_len().ok_or_else(|| {
        report_error(
            SeamReportErrorCode::InvalidFrameRange,
            path,
            format!("{kind} 区间长度溢出"),
            json!({
                "kind": kind,
                "start_frame": range.start_frame,
                "end_frame": range.end_frame,
                "reason": "length_overflow",
            }),
        )
    })
}

/// Seam ranges may be empty (`start == end`) to represent a missing restore/removed
/// range; negative or reversed ranges are structural errors.
fn validate_seam_range(range: &SeamFrameRange, path: &str, kind: &str) -> Result<(), SeamReportError> {
    if range.start_frame < 0 {
        return Err(report_error(
            SeamReportErrorCode::InvalidFrameRange,
            format!("{path}.start_frame"),
            format!("{kind} 起点不能为负：{}", range.start_frame),
            json!({"kind": kind, "start_frame": range.start_frame, "reason": "negative_start"}),
        ));
    }
    if range.end_frame < range.start_frame {
        return Err(report_error(
            SeamReportErrorCode::InvalidFrameRange,
            format!("{path}.end_frame"),
            format!(
                "{kind} 区间不能反向：{}..{}",
                range.start_frame, range.end_frame
            ),
            json!({
                "kind": kind,
                "start_frame": range.start_frame,
                "end_frame": range.end_frame,
                "reason": "reversed",
            }),
        ));
    }
    if range.checked_len().is_none() {
        return Err(report_error(
            SeamReportErrorCode::InvalidFrameRange,
            path,
            format!("{kind} 区间长度溢出"),
            json!({"kind": kind, "reason": "length_overflow"}),
        ));
    }
    Ok(())
}

fn validate_speed(speed: f32, path: &str, kind: &str) -> Result<(), SeamReportError> {
    if !speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&speed) {
        return Err(report_error(
            SeamReportErrorCode::InvalidSpeed,
            path,
            format!(
                "{kind} 倍速无效：{speed}（允许 {MIN_SPEED}–{MAX_SPEED} 的有限值）"
            ),
            json!({
                "kind": kind,
                "speed": speed.to_string(),
                "min": MIN_SPEED,
                "max": MAX_SPEED,
                "reason": "invalid_speed",
            }),
        ));
    }
    Ok(())
}

fn validate_confidence(value: Option<f32>, path: &str) -> Result<(), SeamReportError> {
    if let Some(confidence) = value {
        if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
            return Err(report_error(
                SeamReportErrorCode::InvalidValue,
                path,
                format!("置信度须在 0.0–1.0 之间：{confidence}"),
                json!({"value": confidence.to_string(), "reason": "confidence_out_of_range"}),
            ));
        }
    }
    Ok(())
}

fn validate_finite_optional(value: Option<f32>, path: &str, field: &str) -> Result<(), SeamReportError> {
    if let Some(value) = value {
        if !value.is_finite() {
            return Err(report_error(
                SeamReportErrorCode::InvalidAudio,
                path,
                format!("{field} 必须是有限数值"),
                json!({"field": field, "value": value.to_string(), "reason": "non_finite"}),
            ));
        }
    }
    Ok(())
}

fn validate_input(input: &SeamReviewInput) -> Result<(), SeamReportError> {
    validate_identifier(&input.revision_id, "$.revision_id", "revision")?;
    validate_optional_identifier(input.snapshot_id.as_deref(), "$.snapshot_id", "snapshot")?;
    validate_optional_identifier(input.generated_for.as_deref(), "$.generated_for", "generated_for")?;

    let max_frames = if let Some(rate) = input.rate {
        if !rate.is_valid() {
            return Err(report_error(
                SeamReportErrorCode::InvalidRate,
                "$.rate",
                "帧率无效：约分后须为 1–120/1 或 24000|30000|60000|120000/1001，且分子分母为正",
                json!({
                    "num": rate.num,
                    "den": rate.den,
                    "reason": "invalid_rate",
                }),
            ));
        }
        Some(max_frames_for_rate(rate))
    } else {
        None
    };

    if input.clips.len() > MAX_REVIEW_CLIPS {
        return Err(report_error(
            SeamReportErrorCode::TooManyItems,
            "$.clips",
            format!("片段数 {} 超过上限 {}", input.clips.len(), MAX_REVIEW_CLIPS),
            json!({"count": input.clips.len(), "max": MAX_REVIEW_CLIPS, "kind": "clips"}),
        ));
    }

    let mut clip_ids: HashMap<&str, usize> = HashMap::new();
    let mut word_ids: HashSet<&str> = HashSet::new();
    for (clip_index, clip) in input.clips.iter().enumerate() {
        let base = format!("$.clips[{clip_index}]");
        validate_identifier(&clip.id, &format!("{base}.id"), "clip")?;
        validate_identifier(&clip.source_id, &format!("{base}.source_id"), "source")?;
        if clip_ids.insert(clip.id.as_str(), clip_index).is_some() {
            return Err(report_error(
                SeamReportErrorCode::DuplicateClipId,
                format!("{base}.id"),
                format!("片段 ID 重复：{}", clip.id),
                json!({"kind": "clip", "id": clip.id, "reason": "duplicate_id"}),
            ));
        }
        validate_positive_range(&clip.source_range, &format!("{base}.source_range"), "clip.source")?;
        let timeline_len = validate_positive_range(
            &clip.timeline_range,
            &format!("{base}.timeline_range"),
            "clip.timeline",
        )?;
        let _ = timeline_len;
        if let Some(max_frames) = max_frames {
            if clip.timeline_range.end_frame > max_frames {
                return Err(report_error(
                    SeamReportErrorCode::InvalidTimeline,
                    format!("{base}.timeline_range.end_frame"),
                    format!(
                        "片段 {} 时间线终点 {} 超过 {} 秒上限（{} 帧）",
                        clip.id, clip.timeline_range.end_frame, MAX_REVIEW_SECONDS, max_frames
                    ),
                    json!({
                        "kind": "clip",
                        "clip": clip.id,
                        "end_frame": clip.timeline_range.end_frame,
                        "max_frames": max_frames,
                        "reason": "timeline_out_of_range",
                    }),
                ));
            }
        }
        validate_speed(clip.speed, &format!("{base}.speed"), "clip")?;
        if clip.protected_ranges.len() > MAX_PROTECTED_RANGES {
            return Err(report_error(
                SeamReportErrorCode::TooManyItems,
                format!("{base}.protected_ranges"),
                format!("保护区数量超过上限 {MAX_PROTECTED_RANGES}"),
                json!({"count": clip.protected_ranges.len(), "max": MAX_PROTECTED_RANGES}),
            ));
        }
        for (range_index, range) in clip.protected_ranges.iter().enumerate() {
            validate_positive_range(
                range,
                &format!("{base}.protected_ranges[{range_index}]"),
                "protected_range",
            )?;
        }
        if clip.words.len() > MAX_REVIEW_WORDS_PER_CLIP {
            return Err(report_error(
                SeamReportErrorCode::TooManyItems,
                format!("{base}.words"),
                format!("词数量超过上限 {MAX_REVIEW_WORDS_PER_CLIP}"),
                json!({"count": clip.words.len(), "max": MAX_REVIEW_WORDS_PER_CLIP}),
            ));
        }
        for (word_index, word) in clip.words.iter().enumerate() {
            let word_base = format!("{base}.words[{word_index}]");
            validate_identifier(&word.id, &format!("{word_base}.id"), "word")?;
            if !word_ids.insert(word.id.as_str()) {
                return Err(report_error(
                    SeamReportErrorCode::DuplicateWordId,
                    format!("{word_base}.id"),
                    format!("词 ID 重复：{}", word.id),
                    json!({"kind": "word", "id": word.id, "reason": "duplicate_id"}),
                ));
            }
            if let Some(source) = word.source {
                validate_positive_range(&source, &format!("{word_base}.source"), "word.source")?;
            }
            if let Some(timeline) = word.timeline {
                validate_positive_range(&timeline, &format!("{word_base}.timeline"), "word.timeline")?;
            }
            validate_confidence(word.confidence, &format!("{word_base}.confidence"))?;
        }
    }

    if input.seams.len() > MAX_REVIEW_SEAMS {
        return Err(report_error(
            SeamReportErrorCode::TooManyItems,
            "$.seams",
            format!("接缝数 {} 超过上限 {}", input.seams.len(), MAX_REVIEW_SEAMS),
            json!({"count": input.seams.len(), "max": MAX_REVIEW_SEAMS, "kind": "seams"}),
        ));
    }

    // Pass A: seam IDs and duplicates.
    let mut seam_ids: HashSet<&str> = HashSet::new();
    for (seam_index, seam) in input.seams.iter().enumerate() {
        validate_identifier(&seam.id, &format!("$.seams[{seam_index}].id"), "seam")?;
        if !seam_ids.insert(seam.id.as_str()) {
            return Err(report_error(
                SeamReportErrorCode::DuplicateSeamId,
                format!("$.seams[{seam_index}].id"),
                format!("接缝 ID 重复：{}", seam.id),
                json!({"kind": "seam", "id": seam.id, "reason": "duplicate_id"}),
            ));
        }
    }

    // Pass B: seam references, geometry and protection.
    for (seam_index, seam) in input.seams.iter().enumerate() {
        let base = format!("$.seams[{seam_index}]");
        if seam.timeline_frame < 0 {
            return Err(report_error(
                SeamReportErrorCode::InvalidTimeline,
                format!("{base}.timeline_frame"),
                format!("接缝 {} 的时间线帧不能为负：{}", seam.id, seam.timeline_frame),
                json!({
                    "kind": "seam",
                    "seam": seam.id,
                    "timeline_frame": seam.timeline_frame,
                    "reason": "negative_timeline_frame",
                }),
            ));
        }
        if let Some(max_frames) = max_frames {
            if seam.timeline_frame > max_frames {
                return Err(report_error(
                    SeamReportErrorCode::InvalidTimeline,
                    format!("{base}.timeline_frame"),
                    format!(
                        "接缝 {} 的时间线帧 {} 超过 {} 秒上限（{} 帧）",
                        seam.id, seam.timeline_frame, MAX_REVIEW_SECONDS, max_frames
                    ),
                    json!({
                        "kind": "seam",
                        "seam": seam.id,
                        "timeline_frame": seam.timeline_frame,
                        "max_frames": max_frames,
                        "reason": "timeline_out_of_range",
                    }),
                ));
            }
        }
        if let Some(clip_id) = seam.left_clip.as_deref() {
            validate_identifier(clip_id, &format!("{base}.left_clip"), "clip")?;
            if !clip_ids.contains_key(clip_id) {
                return Err(report_error(
                    SeamReportErrorCode::UnknownClip,
                    format!("{base}.left_clip"),
                    format!("接缝 {} 关联的左侧片段不存在：{clip_id}", seam.id),
                    json!({"kind": "clip", "id": clip_id, "seam": seam.id, "side": "left"}),
                ));
            }
        }
        if let Some(clip_id) = seam.right_clip.as_deref() {
            validate_identifier(clip_id, &format!("{base}.right_clip"), "clip")?;
            if !clip_ids.contains_key(clip_id) {
                return Err(report_error(
                    SeamReportErrorCode::UnknownClip,
                    format!("{base}.right_clip"),
                    format!("接缝 {} 关联的右侧片段不存在：{clip_id}", seam.id),
                    json!({"kind": "clip", "id": clip_id, "seam": seam.id, "side": "right"}),
                ));
            }
        }
        // The seam frame must lie within or on the boundary of at least one
        // referenced clip timeline range (closed-endpoints for boundary cuts).
        let mut referenced_clips: Vec<&SeamClipInput> = Vec::new();
        for clip_id in [
            seam.left_clip.as_deref(),
            seam.right_clip.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(&clip_index) = clip_ids.get(clip_id) {
                let clip = &input.clips[clip_index];
                if !referenced_clips.iter().any(|existing| existing.id == clip.id) {
                    referenced_clips.push(clip);
                }
            }
        }
        if !referenced_clips.is_empty() {
            let in_range = referenced_clips.iter().any(|clip| {
                seam.timeline_frame >= clip.timeline_range.start_frame
                    && seam.timeline_frame <= clip.timeline_range.end_frame
            });
            if !in_range {
                return Err(report_error(
                    SeamReportErrorCode::InvalidTimeline,
                    format!("{base}.timeline_frame"),
                    format!(
                        "接缝 {} 的时间线帧 {} 超出关联片段时间线范围",
                        seam.id, seam.timeline_frame
                    ),
                    json!({
                        "kind": "seam",
                        "seam": seam.id,
                        "timeline_frame": seam.timeline_frame,
                        "clips": referenced_clips.iter().map(|clip| json!({
                            "id": clip.id,
                            "start_frame": clip.timeline_range.start_frame,
                            "end_frame": clip.timeline_range.end_frame,
                        })).collect::<Vec<_>>(),
                        "reason": "seam_frame_outside_clip_timeline",
                    }),
                ));
            }
        }
        validate_optional_identifier(seam.left_source.as_deref(), &format!("{base}.left_source"), "source")?;
        validate_optional_identifier(seam.right_source.as_deref(), &format!("{base}.right_source"), "source")?;
        if let Some(frame) = seam.left_source_frame {
            if frame < 0 {
                return Err(report_error(
                    SeamReportErrorCode::InvalidFrameRange,
                    format!("{base}.left_source_frame"),
                    format!("接缝 {} 左侧源帧不能为负：{frame}", seam.id),
                    json!({"kind": "seam", "seam": seam.id, "frame": frame, "reason": "negative_source_frame"}),
                ));
            }
        }
        if let Some(frame) = seam.right_source_frame {
            if frame < 0 {
                return Err(report_error(
                    SeamReportErrorCode::InvalidFrameRange,
                    format!("{base}.right_source_frame"),
                    format!("接缝 {} 右侧源帧不能为负：{frame}", seam.id),
                    json!({"kind": "seam", "seam": seam.id, "frame": frame, "reason": "negative_source_frame"}),
                ));
            }
        }
        if let (Some(left), Some(right)) = (seam.left_source_frame, seam.right_source_frame) {
            if left > right {
                return Err(report_error(
                    SeamReportErrorCode::InvalidFrameRange,
                    format!("{base}.right_source_frame"),
                    format!(
                        "接缝 {} 的源边界反向：left_source_frame {} > right_source_frame {}",
                        seam.id, left, right
                    ),
                    json!({
                        "kind": "seam",
                        "seam": seam.id,
                        "left_source_frame": left,
                        "right_source_frame": right,
                        "reason": "reversed_source_boundary",
                    }),
                ));
            }
        }
        for (field, range) in [
            ("removed_source_range", seam.removed_source_range),
            ("restored_source_range", seam.restored_source_range),
            ("recoverable_source_range", seam.recoverable_source_range),
        ] {
            if let Some(range) = range {
                validate_seam_range(&range, &format!("{base}.{field}"), field)?;
            }
        }
        if let Some(speed) = seam.restore_speed {
            validate_speed(speed, &format!("{base}.restore_speed"), "restore")?;
        }
        if seam.protected_ranges.len() > MAX_PROTECTED_RANGES {
            return Err(report_error(
                SeamReportErrorCode::TooManyItems,
                format!("{base}.protected_ranges"),
                format!("保护区数量超过上限 {MAX_PROTECTED_RANGES}"),
                json!({"count": seam.protected_ranges.len(), "max": MAX_PROTECTED_RANGES}),
            ));
        }
        for (range_index, range) in seam.protected_ranges.iter().enumerate() {
            validate_positive_range(
                range,
                &format!("{base}.protected_ranges[{range_index}]"),
                "protected_range",
            )?;
        }
        for (related_index, related) in seam.related_seam_ids.iter().enumerate() {
            validate_identifier(
                related,
                &format!("{base}.related_seam_ids[{related_index}]"),
                "related_seam",
            )?;
            if !seam_ids.contains(related.as_str()) {
                return Err(report_error(
                    SeamReportErrorCode::UnknownRelatedSeam,
                    format!("{base}.related_seam_ids[{related_index}]"),
                    format!("接缝 {} 关联的接缝不存在：{related}", seam.id),
                    json!({
                        "kind": "seam",
                        "seam": seam.id,
                        "related": related,
                        "reason": "unknown_related_seam",
                    }),
                ));
            }
            if related == &seam.id {
                return Err(report_error(
                    SeamReportErrorCode::InvalidValue,
                    format!("{base}.related_seam_ids[{related_index}]"),
                    format!("接缝 {} 不能关联自身", seam.id),
                    json!({"kind": "seam", "seam": seam.id, "reason": "self_reference"}),
                ));
            }
        }
    }

    validate_audio(input)?;
    validate_prior_review(input)?;
    Ok(())
}

fn validate_audio(input: &SeamReviewInput) -> Result<(), SeamReportError> {
    let Some(audio) = input.audio.as_ref() else {
        return Ok(());
    };
    if let Some(sample_rate) = audio.sample_rate {
        if sample_rate == 0 || sample_rate > 768_000 {
            return Err(report_error(
                SeamReportErrorCode::InvalidAudio,
                "$.audio.sample_rate",
                format!("音频采样率无效：{sample_rate}（须为 1–768000 Hz）"),
                json!({"sample_rate": sample_rate, "reason": "invalid_sample_rate"}),
            ));
        }
    }
    let window_start = u64::from(audio.start_ms);
    let window_end = window_start + u64::from(audio.duration_ms);
    if let Some(samples) = audio.total_samples
        && let Some(sample_rate) = audio.sample_rate
    {
        let expected = u128::from(audio.duration_ms) * u128::from(sample_rate) / 1000;
        let tolerance = (u128::from(sample_rate) / 1000).max(1) + 1;
        let actual = u128::from(samples);
        if actual.abs_diff(expected) > tolerance {
            return Err(report_error(
                SeamReportErrorCode::AudioTimingInconsistent,
                "$.audio.total_samples",
                format!(
                    "音频样本数 {samples} 与 duration_ms {} / sample_rate {} 不一致（期望约 {expected}）",
                    audio.duration_ms, sample_rate
                ),
                json!({
                    "total_samples": samples,
                    "duration_ms": audio.duration_ms,
                    "sample_rate": sample_rate,
                    "expected_samples": expected.to_string(),
                    "tolerance": tolerance.to_string(),
                    "reason": "sample_count_duration_mismatch",
                }),
            ));
        }
    }
    validate_finite_optional(audio.loudness_lufs, "$.audio.loudness_lufs", "loudness_lufs")?;
    validate_finite_optional(audio.peak_db, "$.audio.peak_db", "peak_db")?;
    validate_confidence(
        audio.word_boundary_confidence,
        "$.audio.word_boundary_confidence",
    )?;
    if audio.silence_windows_ms.len() > MAX_SILENCE_WINDOWS {
        return Err(report_error(
            SeamReportErrorCode::TooManyItems,
            "$.audio.silence_windows_ms",
            format!("静音窗口数超过上限 {MAX_SILENCE_WINDOWS}"),
            json!({"count": audio.silence_windows_ms.len(), "max": MAX_SILENCE_WINDOWS}),
        ));
    }
    for (index, window) in audio.silence_windows_ms.iter().enumerate() {
        let path = format!("$.audio.silence_windows_ms[{index}]");
        if window.start_ms >= window.end_ms {
            return Err(report_error(
                SeamReportErrorCode::InvalidAudio,
                path,
                format!("静音窗口必须满足 start_ms < end_ms：{}..{}", window.start_ms, window.end_ms),
                json!({
                    "start_ms": window.start_ms,
                    "end_ms": window.end_ms,
                    "reason": "empty_or_reversed_window",
                }),
            ));
        }
        if audio.duration_ms == 0 {
            return Err(report_error(
                SeamReportErrorCode::InvalidAudio,
                path,
                "duration_ms 为 0 时不能提供静音窗口",
                json!({"reason": "zero_duration_with_window"}),
            ));
        }
        if u64::from(window.start_ms) < window_start || u64::from(window.end_ms) > window_end {
            return Err(report_error(
                SeamReportErrorCode::InvalidAudio,
                path,
                "静音窗口超出音频分析时间范围",
                json!({
                    "window": [window.start_ms, window.end_ms],
                    "analysis_range": [window_start, window_end],
                    "reason": "window_out_of_analysis_range",
                }),
            ));
        }
    }
    if audio.seams.len() > MAX_AUDIO_MEASUREMENTS {
        return Err(report_error(
            SeamReportErrorCode::TooManyItems,
            "$.audio.seams",
            format!("接缝音频测量数超过上限 {MAX_AUDIO_MEASUREMENTS}"),
            json!({"count": audio.seams.len(), "max": MAX_AUDIO_MEASUREMENTS}),
        ));
    }
    let seam_ids: HashSet<&str> = input.seams.iter().map(|seam| seam.id.as_str()).collect();
    let mut measured_seams: HashSet<&str> = HashSet::new();
    for (index, measurement) in audio.seams.iter().enumerate() {
        let base = format!("$.audio.seams[{index}]");
        validate_identifier(&measurement.seam_id, &format!("{base}.seam_id"), "seam")?;
        if !seam_ids.contains(measurement.seam_id.as_str()) {
            return Err(report_error(
                SeamReportErrorCode::UnknownSeam,
                format!("{base}.seam_id"),
                format!("音频测量关联的接缝不存在：{}", measurement.seam_id),
                json!({"kind": "seam", "id": measurement.seam_id, "reason": "unknown_seam"}),
            ));
        }
        if !measured_seams.insert(measurement.seam_id.as_str()) {
            return Err(report_error(
                SeamReportErrorCode::DuplicateAudioMeasurement,
                format!("{base}.seam_id"),
                format!("接缝 {} 有重复的音频测量", measurement.seam_id),
                json!({"kind": "seam", "id": measurement.seam_id, "reason": "duplicate_measurement"}),
            ));
        }
        match (measurement.window_start_ms, measurement.window_end_ms) {
            (Some(start), Some(end)) => {
                if start >= end {
                    return Err(report_error(
                        SeamReportErrorCode::InvalidAudio,
                        format!("{base}.window_end_ms"),
                        format!("接缝音频窗口必须满足 start_ms < end_ms：{start}..{end}"),
                        json!({
                            "seam": measurement.seam_id,
                            "start_ms": start,
                            "end_ms": end,
                            "reason": "empty_or_reversed_window",
                        }),
                    ));
                }
                if audio.duration_ms == 0 {
                    return Err(report_error(
                        SeamReportErrorCode::InvalidAudio,
                        format!("{base}.window_start_ms"),
                        "duration_ms 为 0 时不能提供接缝音频窗口",
                        json!({"seam": measurement.seam_id, "reason": "zero_duration_with_window"}),
                    ));
                }
                if u64::from(start) < window_start || u64::from(end) > window_end {
                    return Err(report_error(
                        SeamReportErrorCode::InvalidAudio,
                        format!("{base}.window_start_ms"),
                        "接缝音频窗口超出音频分析时间范围",
                        json!({
                            "seam": measurement.seam_id,
                            "window": [start, end],
                            "analysis_range": [window_start, window_end],
                            "reason": "window_out_of_analysis_range",
                        }),
                    ));
                }
            }
            (None, None) => {}
            _ => {
                return Err(report_error(
                    SeamReportErrorCode::InvalidAudio,
                    base,
                    "接缝音频窗口的 window_start_ms 与 window_end_ms 必须同时提供",
                    json!({"seam": measurement.seam_id, "reason": "partial_window"}),
                ));
            }
        }
        for (field, value) in [
            ("peak_db", measurement.peak_db),
            ("pop_db", measurement.pop_db),
            ("loudness_before_lufs", measurement.loudness_before_lufs),
            ("loudness_after_lufs", measurement.loudness_after_lufs),
            ("loudness_jump_lu", measurement.loudness_jump_lu),
        ] {
            validate_finite_optional(value, &format!("{base}.{field}"), field)?;
        }
        validate_confidence(
            measurement.word_boundary_confidence,
            &format!("{base}.word_boundary_confidence"),
        )?;
    }
    if audio.duration_ms == 0 && !audio_is_empty(audio) {
        return Err(report_error(
            SeamReportErrorCode::InvalidAudio,
            "$.audio.duration_ms",
            "duration_ms 为 0 时不能携带响度/峰值/置信度/静音窗口/接缝测量；空分析请仅传空输入",
            json!({
                "duration_ms": 0,
                "reason": "zero_duration_with_measurements",
            }),
        ));
    }
    Ok(())
}

fn validate_prior_review(input: &SeamReviewInput) -> Result<(), SeamReportError> {
    let Some(prior) = input.prior_review.as_ref() else {
        return Ok(());
    };
    validate_optional_identifier(
        prior.reviewed_revision.as_deref(),
        "$.prior_review.reviewed_revision",
        "reviewed_revision",
    )?;
    validate_optional_identifier(prior.reviewer.as_deref(), "$.prior_review.reviewer", "reviewer")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Time/frame helpers (same rounding rule as T29-B/project)
// ---------------------------------------------------------------------------

const SPEED_EPSILON: f32 = 1e-4;

fn max_frames_for_rate(rate: SeamRate) -> i64 {
    let value = i64::from(MAX_REVIEW_SECONDS) * i64::from(rate.num) / i64::from(rate.den);
    value.max(0)
}

fn frame_to_ms(rate: SeamRate, frame: i64) -> Option<u32> {
    if !rate.is_valid() || frame < 0 {
        return None;
    }
    let n = i128::from(rate.num);
    let value = (i128::from(frame) * 1000 * i128::from(rate.den) + n / 2) / n;
    u32::try_from(value).ok()
}

fn checked_round_f64_to_i64(value: f64) -> Option<i64> {
    const I64_MIN_AS_F64: f64 = -9_223_372_036_854_775_808.0;
    const I64_MAX_EXCLUSIVE_AS_F64: f64 = 9_223_372_036_854_775_808.0;
    if !value.is_finite() {
        return None;
    }
    let rounded = value.round();
    if !rounded.is_finite() || rounded < I64_MIN_AS_F64 || rounded >= I64_MAX_EXCLUSIVE_AS_F64 {
        return None;
    }
    Some(rounded as i64)
}

fn approx_speed_one(speed: f32) -> bool {
    (speed - 1.0).abs() < SPEED_EPSILON
}

fn checked_project_duration_frames(source_frames: i64, speed: f32) -> Option<i64> {
    if !speed.is_finite() || speed <= 0.0 {
        return None;
    }
    if approx_speed_one(speed) {
        return Some(source_frames);
    }
    let duration = checked_round_f64_to_i64(source_frames as f64 / f64::from(speed))?;
    Some(duration.max(1))
}

fn checked_timeline_offset_for_source(source_offset: i64, speed: f32) -> Option<i64> {
    if !speed.is_finite() || speed <= 0.0 {
        return None;
    }
    if approx_speed_one(speed) {
        return Some(source_offset);
    }
    checked_round_f64_to_i64(source_offset as f64 / f64::from(speed))
}

fn checked_source_offset_for_timeline(timeline_offset: i64, speed: f32) -> Option<i64> {
    if !speed.is_finite() || speed <= 0.0 {
        return None;
    }
    if approx_speed_one(speed) {
        return Some(timeline_offset);
    }
    checked_round_f64_to_i64(timeline_offset as f64 * f64::from(speed))
}

// ---------------------------------------------------------------------------
// Sanitization / collectors
// ---------------------------------------------------------------------------

/// Cc controls plus Unicode format/bidi controls (Cf) that could spoof or
/// inject text/JSON rendering. Common intervening ranges are covered explicitly.
fn is_unsafe_display_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{00AD}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{06DD}'
                | '\u{070F}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08E2}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{110BD}'
                | '\u{110CD}'
                | '\u{13430}'..='\u{1343F}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0001}'
                | '\u{E0020}'..='\u{E007F}'
        )
}

fn sanitize_display(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;
    for ch in raw.chars() {
        let ch = if is_unsafe_display_char(ch) { ' ' } else { ch };
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }
    let trimmed = out.trim();
    if truncated {
        let mut result: String = trimmed.chars().take(max_chars).collect();
        result.push('…');
        result
    } else {
        trimmed.to_owned()
    }
}

fn push_missing_unique(target: &mut Vec<MissingItem>, items: &[MissingItem]) {
    for item in items {
        if !target.iter().any(|existing| {
            existing.code == item.code
                && existing.seam_id == item.seam_id
                && existing.detail == item.detail
        }) {
            target.push(item.clone());
        }
    }
}

fn unique_missing_codes(items: &[MissingItem]) -> Vec<MissingInputCode> {
    let mut codes: Vec<MissingInputCode> = Vec::new();
    for item in items {
        if !codes.contains(&item.code) {
            codes.push(item.code);
        }
    }
    codes.sort();
    codes
}

#[derive(Default)]
struct Factors {
    items: Vec<RiskFactor>,
}

impl Factors {
    fn add(
        &mut self,
        code: RiskFactorCode,
        severity: RiskLevel,
        evidence: impl Into<String>,
        message: impl Into<String>,
    ) {
        let evidence = sanitize_display(&evidence.into(), MAX_EVIDENCE_CHARS);
        let message = sanitize_display(&message.into(), MAX_EVIDENCE_CHARS);
        if let Some(existing) = self.items.iter_mut().find(|factor| factor.code == code) {
            if severity.severity_rank() > existing.severity.severity_rank() {
                existing.severity = severity;
            }
            if !evidence.is_empty() && !existing.evidence.contains(&evidence) {
                let merged = format!("{}; {}", existing.evidence, evidence);
                existing.evidence = sanitize_display(&merged, MAX_EVIDENCE_CHARS);
            }
            if existing.message.is_empty() {
                existing.message = message;
            }
        } else {
            self.items.push(RiskFactor {
                code,
                severity,
                evidence,
                message,
            });
        }
    }

    fn finish(mut self) -> Vec<RiskFactor> {
        self.items.sort_by(|a, b| {
            b.severity
                .severity_rank()
                .cmp(&a.severity.severity_rank())
                .then_with(|| a.code.as_str().cmp(b.code.as_str()))
        });
        self.items
    }
}

struct Missings {
    items: Vec<MissingItem>,
}

impl Missings {
    fn new() -> Self {
        Self { items: Vec::new() }
    }

    fn add(&mut self, seam_id: Option<&str>, code: MissingInputCode, detail: impl Into<String>) {
        let detail = sanitize_display(&detail.into(), MAX_EVIDENCE_CHARS);
        let seam_id = seam_id.map(str::to_owned);
        if !self
            .items
            .iter()
            .any(|item| item.code == code && item.seam_id == seam_id && item.detail == detail)
        {
            self.items.push(MissingItem {
                code,
                seam_id,
                detail,
            });
        }
    }
}

struct Fixes {
    items: Vec<FeasibleFix>,
}

impl Fixes {
    fn new() -> Self {
        Self { items: Vec::new() }
    }

    fn add(
        &mut self,
        code: FixCode,
        description: &str,
        expected_effect: &str,
        requires_human: bool,
        risk: RiskLevel,
        blocked_by_protection: bool,
    ) {
        if self.items.iter().any(|fix| fix.code == code) {
            return;
        }
        self.items.push(FeasibleFix {
            code,
            description: sanitize_display(description, MAX_EVIDENCE_CHARS),
            expected_effect: sanitize_display(expected_effect, MAX_EVIDENCE_CHARS),
            requires_human,
            risk,
            blocked_by_protection,
        });
    }
}

fn clip_evidence(clip: &SeamClipInput) -> ClipEvidence {
    ClipEvidence {
        id: clip.id.clone(),
        source_id: clip.source_id.clone(),
        source_range: clip.source_range,
        timeline_range: clip.timeline_range,
        speed: clip.speed,
        locked: clip.locked,
        protected: clip.protected,
        protected_ranges: clip.protected_ranges.clone(),
    }
}

/// Closed-open interval intersection: any frame covered by both ranges.
fn ranges_intersect(a: SeamFrameRange, b: SeamFrameRange) -> bool {
    a.start_frame < b.end_frame && b.start_frame < a.end_frame
}

/// A seam boundary point affects the first frame at `timeline_frame` in the
/// reviewed timeline (closed-open `[frame, frame + 1)`).
fn seam_point_interval(timeline_frame: i64) -> Option<SeamFrameRange> {
    timeline_frame
        .checked_add(1)
        .filter(|end| *end > timeline_frame)
        .map(|end| SeamFrameRange::new(timeline_frame, end))
}

fn map_source_frame_to_timeline(clip: &SeamClipInput, source_frame: i64) -> Option<i64> {
    let source_offset = source_frame.checked_sub(clip.source_range.start_frame)?;
    if source_offset < 0 || source_offset > clip.source_range.checked_len()? {
        return None;
    }
    let timeline_offset = checked_timeline_offset_for_source(source_offset, clip.speed)?;
    clip.timeline_range.start_frame.checked_add(timeline_offset)
}

fn audio_is_empty(audio: &SeamAudioInput) -> bool {
    audio.loudness_lufs.is_none()
        && audio.peak_db.is_none()
        && audio.silence_windows_ms.is_empty()
        && audio.word_boundary_confidence.is_none()
        && audio.total_samples.is_none()
        && audio.seams.is_empty()
}

// ---------------------------------------------------------------------------
// Confirmation and global missing inputs
// ---------------------------------------------------------------------------

fn build_confirmation(input: &SeamReviewInput) -> SeamConfirmation {
    let prior = input.prior_review.as_ref();
    let declared_confirmed = prior.is_some_and(|p| p.confirmed_by_human);
    let declared_verified = prior.is_some_and(|p| p.human_verified);
    // reviewed_revision MUST be explicitly present and equal to the current
    // revision. Missing reviewed_revision is never treated as matching: prior
    // confirmation/listening/votes are stale and cannot confirm this revision.
    let revision_matches = prior
        .and_then(|p| p.reviewed_revision.as_deref())
        .is_some_and(|revision| revision == input.revision_id);
    let stale = prior.is_some() && !revision_matches;
    let listened = prior.is_some_and(|p| p.listened) && revision_matches;
    let real_vote_count = prior.map_or(0, |p| p.real_vote_count);
    let has_real_votes = real_vote_count > 0 && revision_matches;
    let confirmed_by_human =
        declared_confirmed && revision_matches && (listened || has_real_votes);
    let human_verified = declared_verified && confirmed_by_human;
    let status = if stale {
        ConfirmationStatus::StaleReview
    } else if confirmed_by_human {
        ConfirmationStatus::ConfirmedByHuman
    } else if declared_confirmed || declared_verified {
        ConfirmationStatus::DeclaredWithoutEvidence
    } else {
        ConfirmationStatus::Unconfirmed
    };
    let mut note = String::new();
    if stale {
        if prior.is_some_and(|p| p.reviewed_revision.is_none()) {
            note.push_str("既有复核缺少 reviewed_revision，按失效处理；");
        } else {
            note.push_str("既有复核版本与当前版本不一致，旧确认/试听/投票失效；");
        }
    }
    if !listened {
        note.push_str("未试听；");
    }
    if !confirmed_by_human {
        note.push_str("未确认（未验证）；");
    }
    if real_vote_count == 0 {
        note.push_str("没有真实投票记录（no_real_votes）；");
    } else if !has_real_votes && stale {
        note.push_str("既有投票属于旧版本，不可用于当前版本；");
    } else {
        note.push_str(&format!("已记录 {} 条真实投票但不等同于自动确认；", real_vote_count));
    }
    if declared_confirmed && !confirmed_by_human {
        note.push_str("输入声明了人工确认但缺少有效试听/投票或版本不匹配，仅原样记录声明；");
    }
    if note.ends_with('；') {
        note.pop();
    }
    let note = sanitize_display(&note, 240);
    SeamConfirmation {
        confirmed_by_human,
        human_verified,
        listened,
        declared_confirmed_by_human: declared_confirmed,
        declared_human_verified: declared_verified,
        real_vote_count,
        has_real_votes,
        stale,
        status,
        note,
    }
}

fn global_missing_items(input: &SeamReviewInput, confirmation: &SeamConfirmation) -> Vec<MissingItem> {
    let mut items = Vec::new();
    let mut add = |code: MissingInputCode, detail: &str| {
        items.push(MissingItem {
            code,
            seam_id: None,
            detail: sanitize_display(detail, MAX_EVIDENCE_CHARS),
        });
    };
    if input.rate.is_none() {
        add(
            MissingInputCode::SequenceRateMissing,
            "未提供序列帧率；帧与毫秒音频窗口无法换算",
        );
    }
    match input.audio.as_ref() {
        None => add(
            MissingInputCode::AudioUnavailable,
            "未提供音频输入（宿主可能无音频分析能力）；不能默认判为无风险",
        ),
        Some(audio) => {
            if audio_is_empty(audio) {
                add(
                    MissingInputCode::AudioAnalysisEmpty,
                    "音频分析为空（无时长/响度/峰值/静音窗口/接缝测量）",
                );
            }
            if audio.sample_rate.is_none() && audio.total_samples.is_some() {
                add(
                    MissingInputCode::AudioSampleRateMissing,
                    "提供了 total_samples 但缺少 sample_rate，无法核对音频样本与时间",
                );
            }
        }
    }
    if !confirmation.listened {
        add(MissingInputCode::ListeningNotDone, "尚未人工试听当前版本");
    }
    if !confirmation.confirmed_by_human {
        add(
            MissingInputCode::HumanConfirmationMissing,
            "没有有效的显式人工确认；自动分析不能代替试听",
        );
    }
    if !confirmation.has_real_votes {
        add(
            MissingInputCode::NoRealVotes,
            "没有真实投票记录（no_real_votes）；不能推断通过或确认",
        );
    }
    if confirmation.stale {
        add(
            MissingInputCode::PriorReviewStale,
            "既有复核记录指向的版本与当前 revision_id 不一致",
        );
    }
    items
}

// ---------------------------------------------------------------------------
// Per-seam evaluation
// ---------------------------------------------------------------------------

fn evaluate_seam(
    input: &SeamReviewInput,
    seam: &SeamInput,
    confirmation: &SeamConfirmation,
    clip_map: &HashMap<&str, &SeamClipInput>,
) -> SeamRisk {
    let seam_id = seam.id.as_str();
    let left = seam
        .left_clip
        .as_deref()
        .and_then(|id| clip_map.get(id).copied());
    let right = seam
        .right_clip
        .as_deref()
        .and_then(|id| clip_map.get(id).copied());
    let same_clip = matches!((left, right), (Some(l), Some(r)) if l.id == r.id);

    let audio = input.audio.as_ref();
    let measurement = audio.and_then(|a| a.seams.iter().find(|m| m.seam_id == seam.id));
    let audio_confidence = measurement
        .and_then(|m| m.word_boundary_confidence)
        .or_else(|| audio.and_then(|a| a.word_boundary_confidence));

    let mut factors = Factors::default();
    let mut missings = Missings::new();

    // --- Adjacent clip presence / seam boundary ---
    if left.is_none() || right.is_none() {
        factors.add(
            RiskFactorCode::MissingAdjacentClip,
            RiskLevel::Medium,
            format!(
                "left_clip={:?} right_clip={:?}",
                seam.left_clip.as_deref(),
                seam.right_clip.as_deref()
            ),
            "接缝缺少左侧或右侧相邻片段信息，无法核对边界与源映射",
        );
        missings.add(
            Some(seam_id),
            MissingInputCode::AdjacentClipMissing,
            "接缝缺少左/右相邻片段引用",
        );
    }
    let mut adjacent_flush = false;
    if let (Some(l), Some(r)) = (left, right) {
        if !(matches!(seam.kind, SeamKind::RemoveWords | SeamKind::PauseTrim) && same_clip) {
            let flush = l.timeline_range.end_frame == seam.timeline_frame
                && r.timeline_range.start_frame == seam.timeline_frame
                && l.timeline_range.end_frame == r.timeline_range.start_frame;
            adjacent_flush = flush;
            if !flush {
                factors.add(
                    RiskFactorCode::TimelineSourceMappingMismatch,
                    RiskLevel::High,
                    format!(
                        "seam frame {} vs left {} end {} / right {} start {}",
                        seam.timeline_frame,
                        l.id,
                        l.timeline_range.end_frame,
                        r.id,
                        r.timeline_range.start_frame
                    ),
                    "接缝时间线帧与相邻片段边界不吻合，时间线/源映射不一致",
                );
            }
        }
    }

    // --- Clip source/timeline duration vs speed ---
    let mut clip_geometry = Vec::new();
    let mut speed_checks = Vec::new();
    let mut seen_clips: Vec<&str> = Vec::new();
    for clip in [left, right].into_iter().flatten() {
        if seen_clips.contains(&clip.id.as_str()) {
            continue;
        }
        seen_clips.push(clip.id.as_str());
        let source_frames = clip.source_range.checked_len().unwrap_or(0);
        let timeline_frames = clip.timeline_range.checked_len().unwrap_or(0);
        let expected = checked_project_duration_frames(source_frames, clip.speed);
        let aligned = expected == Some(timeline_frames);
        clip_geometry.push(ClipGeometryCheck {
            clip_id: clip.id.clone(),
            source_frames,
            timeline_frames,
            speed: clip.speed,
            expected_timeline_frames: expected,
            duration_matches_speed: Some(aligned),
        });
        speed_checks.push(SpeedCheckEvidence {
            target: format!("clip:{}", clip.id),
            speed: clip.speed,
            source_frames: Some(source_frames),
            exact_timeline_frames: Some(source_frames as f64 / f64::from(clip.speed)),
            rounded_timeline_frames: expected,
            roundtrip_source_frames: expected
                .and_then(|duration| checked_round_f64_to_i64(duration as f64 * f64::from(clip.speed))),
            aligned,
        });
        if !aligned {
            factors.add(
                RiskFactorCode::SpeedAlignmentMismatch,
                RiskLevel::High,
                format!(
                    "clip {} source {}f @{}x expects {:?} timeline frames, got {}",
                    clip.id, source_frames, clip.speed, expected, timeline_frames
                ),
                "片段在变速取整规则下时间线时长不一致，接缝可能不对齐",
            );
        }
    }

    // --- Sources and source boundaries ---
    let left_source = seam
        .left_source
        .clone()
        .or_else(|| left.map(|clip| clip.source_id.clone()));
    let right_source = seam
        .right_source
        .clone()
        .or_else(|| right.map(|clip| clip.source_id.clone()));
    if let (Some(declared), Some(clip)) = (seam.left_source.as_deref(), left)
        && declared != clip.source_id
    {
        factors.add(
            RiskFactorCode::SourceMismatch,
            RiskLevel::High,
            format!(
                "left_source {} != left clip {} source {}",
                declared, clip.id, clip.source_id
            ),
            "接缝声明的左侧来源与左侧片段来源不一致",
        );
    }
    if let (Some(declared), Some(clip)) = (seam.right_source.as_deref(), right)
        && declared != clip.source_id
    {
        factors.add(
            RiskFactorCode::SourceMismatch,
            RiskLevel::High,
            format!(
                "right_source {} != right clip {} source {}",
                declared, clip.id, clip.source_id
            ),
            "接缝声明的右侧来源与右侧片段来源不一致",
        );
    }
    if seam.kind == SeamKind::RestorePause
        && let (Some(ls), Some(rs)) = (&left_source, &right_source)
        && ls != rs
    {
        factors.add(
            RiskFactorCode::RestoreCrossSource,
            RiskLevel::High,
            format!("left_source={ls} right_source={rs}"),
            "恢复接缝跨越不同来源片段，无法从单一原始素材恢复停顿",
        );
    } else if matches!(seam.kind, SeamKind::RemoveWords | SeamKind::PauseTrim)
        && let (Some(ls), Some(rs)) = (&left_source, &right_source)
        && ls != rs
    {
        factors.add(
            RiskFactorCode::SourceMismatch,
            RiskLevel::High,
            format!("left_source={ls} right_source={rs}"),
            "删除词接缝两侧来源不一致",
        );
    }
    if let (Some(clip), Some(frame)) = (left, seam.left_source_frame) {
        if seam.kind == SeamKind::RestorePause
            || (matches!(seam.kind, SeamKind::RemoveWords | SeamKind::PauseTrim) && !same_clip)
        {
            if clip.source_range.end_frame != frame {
                factors.add(
                    RiskFactorCode::SourceBoundaryMismatch,
                    RiskLevel::High,
                    format!(
                        "left clip {} source_end {} != left_source_frame {}",
                        clip.id, clip.source_range.end_frame, frame
                    ),
                    "接缝左侧源边界与左侧片段源出点不吻合",
                );
            }
        }
    }
    if let (Some(clip), Some(frame)) = (right, seam.right_source_frame) {
        if seam.kind == SeamKind::RestorePause
            || (matches!(seam.kind, SeamKind::RemoveWords | SeamKind::PauseTrim) && !same_clip)
        {
            if clip.source_range.start_frame != frame {
                factors.add(
                    RiskFactorCode::SourceBoundaryMismatch,
                    RiskLevel::High,
                    format!(
                        "right clip {} source_start {} != right_source_frame {}",
                        clip.id, clip.source_range.start_frame, frame
                    ),
                    "接缝右侧源边界与右侧片段源入点不吻合",
                );
            }
        }
    }

    // --- Effective removed/restored source range ---
    let gap_from_frames = match (seam.left_source_frame, seam.right_source_frame) {
        (Some(l), Some(r)) if r > l => Some(SeamFrameRange::new(l, r)),
        _ => None,
    };
    let nonempty = |range: Option<SeamFrameRange>| range.filter(|range| range.end_frame > range.start_frame);
    let removed_range = nonempty(seam.removed_source_range);
    let restored_range = nonempty(seam.restored_source_range);
    let restored_explicit_empty =
        seam.restored_source_range.is_some_and(|range| range.end_frame <= range.start_frame);
    let effective_range = match seam.kind {
        SeamKind::RemoveWords | SeamKind::PauseTrim => {
            removed_range.or(restored_range).or(gap_from_frames)
        }
        SeamKind::RestorePause => {
            if restored_explicit_empty {
                // Explicit empty restored range is an error-like risk, never a
                // silent fallback to the left/right source-frame gap.
                None
            } else {
                restored_range.or(removed_range).or(gap_from_frames)
            }
        }
        SeamKind::Manual => restored_range.or(removed_range).or(gap_from_frames),
    };

    let mut source_margin_before = None;
    let mut source_margin_after = None;

    match seam.kind {
        SeamKind::RemoveWords | SeamKind::PauseTrim => {
            if let Some(range) = effective_range {
                let containing = [left, right]
                    .into_iter()
                    .flatten()
                    .find(|clip| clip.source_range.contains_range(range));
                if let Some(clip) = containing {
                    let before = range.start_frame.checked_sub(clip.source_range.start_frame);
                    let after = clip.source_range.end_frame.checked_sub(range.end_frame);
                    source_margin_before = before;
                    source_margin_after = after;
                    if before == Some(0) || after == Some(0) {
                        factors.add(
                            RiskFactorCode::DeletedWordAtClipEdge,
                            RiskLevel::High,
                            format!(
                                "range {}..{} touches clip {} source edge {}..{}",
                                range.start_frame,
                                range.end_frame,
                                clip.id,
                                clip.source_range.start_frame,
                                clip.source_range.end_frame
                            ),
                            "删除词边界贴在片段源边缘，没有可调整的源余量",
                        );
                    }
                    if before == Some(0) || after == Some(0) {
                        factors.add(
                            RiskFactorCode::ZeroSourceMargin,
                            RiskLevel::High,
                            format!(
                                "before={:?} after={:?} clip={}",
                                before, after, clip.id
                            ),
                            "接缝一侧源余量为 0，缺少安全窗口/可恢复余量",
                        );
                        factors.add(
                            RiskFactorCode::NoSafeWindow,
                            RiskLevel::High,
                            format!("deleted range {}..{} at clip edge", range.start_frame, range.end_frame),
                            "删除边界贴边，没有安全剪点窗口",
                        );
                    } else if before.is_some_and(|value| value < 0) || after.is_some_and(|value| value < 0) {
                        factors.add(
                            RiskFactorCode::SourceRangeOutOfClip,
                            RiskLevel::High,
                            format!("range {}..{} outside clip {}", range.start_frame, range.end_frame, clip.id),
                            "删除区间落在关联片段源区间之外",
                        );
                    }
                    if !approx_speed_one(clip.speed) {
                        for (label, boundary) in [
                            ("removed_range.start", range.start_frame),
                            ("removed_range.end", range.end_frame),
                        ] {
                            let offset = boundary.checked_sub(clip.source_range.start_frame);
                            let timeline_offset = offset.and_then(|offset| {
                                checked_timeline_offset_for_source(offset, clip.speed)
                            });
                            let roundtrip = timeline_offset
                                .and_then(|offset| checked_source_offset_for_timeline(offset, clip.speed))
                                .and_then(|offset| clip.source_range.start_frame.checked_add(offset));
                            let aligned = offset.is_some()
                                && timeline_offset.is_some()
                                && roundtrip == Some(boundary);
                            speed_checks.push(SpeedCheckEvidence {
                                target: format!("{label}@{}", clip.id),
                                speed: clip.speed,
                                source_frames: None,
                                exact_timeline_frames: offset
                                    .map(|offset| offset as f64 / f64::from(clip.speed)),
                                rounded_timeline_frames: timeline_offset,
                                roundtrip_source_frames: roundtrip,
                                aligned,
                            });
                            if !aligned {
                                factors.add(
                                    RiskFactorCode::SpeedAlignmentMismatch,
                                    RiskLevel::High,
                                    format!(
                                        "clip {} {} boundary {} @{}x -> timeline {:?} -> roundtrip {:?}",
                                        clip.id, label, boundary, clip.speed, timeline_offset, roundtrip
                                    ),
                                    "变速后删除词边界无法按 project 取整规则往返，接缝非对齐",
                                );
                            }
                        }
                    }
                } else if same_clip {
                    factors.add(
                        RiskFactorCode::SourceRangeOutOfClip,
                        RiskLevel::High,
                        format!("range {}..{} outside clip", range.start_frame, range.end_frame),
                        "删除区间不在同一片段源区间内",
                    );
                } else {
                    let left_end = left.map(|clip| clip.source_range.end_frame);
                    let right_start = right.map(|clip| clip.source_range.start_frame);
                    let between = left_end.is_some_and(|end| end <= range.start_frame)
                        && right_start.is_some_and(|start| range.end_frame <= start);
                    if !between {
                        factors.add(
                            RiskFactorCode::SourceRangeOutOfClip,
                            RiskLevel::High,
                            format!(
                                "range {}..{} not inside clips or between left_end={:?} right_start={:?}",
                                range.start_frame, range.end_frame, left_end, right_start
                            ),
                            "删除区间既不落在片段源区间内，也不位于相邻片段源边界之间",
                        );
                    }
                }
            } else {
                factors.add(
                    RiskFactorCode::SourceRangeMissing,
                    RiskLevel::Unknown,
                    "removed_source_range/restored_source_range/left+right_source_frame all missing",
                    "删除词接缝缺少被删源区间，无法核对余量与映射",
                );
                missings.add(
                    Some(seam_id),
                    MissingInputCode::SourceRangeMissing,
                    "缺少 removed_source_range 或左右源边界",
                );
            }
        }
        SeamKind::RestorePause => {
            let restore_range = if restored_explicit_empty {
                None
            } else {
                restored_range.or(gap_from_frames)
            };
            match restore_range {
                None => {
                    let evidence_detail = if restored_explicit_empty {
                        format!(
                            "explicit restored_source_range={:?} is empty (start==end); left_source_frame={:?} right_source_frame={:?}",
                            seam.restored_source_range,
                            seam.left_source_frame,
                            seam.right_source_frame
                        )
                    } else {
                        format!(
                            "restored_source_range={:?} left_source_frame={:?} right_source_frame={:?}",
                            seam.restored_source_range,
                            seam.left_source_frame,
                            seam.right_source_frame
                        )
                    };
                    factors.add(
                        RiskFactorCode::RestoreRangeMissing,
                        RiskLevel::High,
                        evidence_detail,
                        "恢复接缝缺少可恢复源区间或区间为空",
                    );
                    missings.add(
                        Some(seam_id),
                        MissingInputCode::RestoreRangeMissing,
                        if restored_explicit_empty {
                            "显式 restored_source_range 为空（start==end），不回退到边界缺口"
                        } else {
                            "缺少 restored_source_range 或有效的左右源边界缺口"
                        },
                    );
                    if nonempty(seam.recoverable_source_range).is_none() {
                        factors.add(
                            RiskFactorCode::RecoverableRangeMissing,
                            RiskLevel::High,
                            format!(
                                "recoverable_source_range={:?}",
                                seam.recoverable_source_range
                            ),
                            "恢复接缝缺少原始可恢复范围（或范围为空）",
                        );
                        missings.add(
                            Some(seam_id),
                            MissingInputCode::RecoverableRangeMissing,
                            "缺少非空 recoverable_source_range",
                        );
                    }
                }
                Some(range) => {
                    match nonempty(seam.recoverable_source_range) {
                        None => {
                            factors.add(
                                RiskFactorCode::RecoverableRangeMissing,
                                RiskLevel::High,
                                format!(
                                    "recoverable_source_range={:?} for restored {}..{}",
                                    seam.recoverable_source_range, range.start_frame, range.end_frame
                                ),
                                "恢复接缝缺少原始可恢复范围（或范围为空）",
                            );
                            missings.add(
                                Some(seam_id),
                                MissingInputCode::RecoverableRangeMissing,
                                "缺少非空 recoverable_source_range",
                            );
                        }
                        Some(recoverable) => {
                            if !recoverable.contains_range(range) {
                                factors.add(
                                    RiskFactorCode::RecoverableRangeInsufficient,
                                    RiskLevel::High,
                                    format!(
                                        "recoverable {}..{} does not cover restored {}..{}",
                                        recoverable.start_frame,
                                        recoverable.end_frame,
                                        range.start_frame,
                                        range.end_frame
                                    ),
                                    "原始可恢复范围未覆盖要恢复的缺口",
                                );
                                missings.add(
                                    Some(seam_id),
                                    MissingInputCode::RecoverableRangeInsufficient,
                                    "recoverable_source_range 未覆盖 restored 缺口",
                                );
                            }
                        }
                    }
                    let left_speed = left.map(|clip| clip.speed);
                    let right_speed = right.map(|clip| clip.speed);
                    if seam.restore_speed.is_none()
                        && let (Some(ls), Some(rs)) = (left_speed, right_speed)
                        && (ls - rs).abs() > SPEED_EPSILON
                    {
                        factors.add(
                            RiskFactorCode::SpeedAlignmentMismatch,
                            RiskLevel::Medium,
                            format!("left speed {} != right speed {} without restore_speed", ls, rs),
                            "左右片段倍速不同且未显式给出 restore_speed，恢复时长存在歧义",
                        );
                    }
                    let speed = seam
                        .restore_speed
                        .or(left_speed)
                        .or(right_speed)
                        .unwrap_or(1.0);
                    let source_frames = range.checked_len().unwrap_or(0);
                    let exact = source_frames as f64 / f64::from(speed);
                    let rounded = checked_round_f64_to_i64(exact).filter(|&duration| duration >= 1);
                    let roundtrip =
                        rounded.and_then(|duration| checked_round_f64_to_i64(duration as f64 * f64::from(speed)));
                    let aligned = rounded.is_some() && roundtrip == Some(source_frames);
                    speed_checks.push(SpeedCheckEvidence {
                        target: "restored_range".to_owned(),
                        speed,
                        source_frames: Some(source_frames),
                        exact_timeline_frames: Some(exact),
                        rounded_timeline_frames: rounded,
                        roundtrip_source_frames: roundtrip,
                        aligned,
                    });
                    if !aligned {
                        factors.add(
                            RiskFactorCode::RestoreNonIntegralFrame,
                            RiskLevel::High,
                            format!(
                                "restore source {} frames @{}x -> exact {} -> rounded {:?} -> roundtrip {:?}",
                                source_frames, speed, exact, rounded, roundtrip
                            ),
                            "恢复源长度在倍速取整后无法精确往返为整数时间线帧",
                        );
                    }
                }
            }
        }
        SeamKind::Manual => {}
    }

    // --- Word boundary / mapping / cross-seam / confidence analysis ---
    let mut word_candidates: Vec<(u8, WordEvidence)> = Vec::new();
    let mut fallback_words: Vec<WordEvidence> = Vec::new();
    let mut confidence_values: Vec<f32> = Vec::new();
    let mut missing_confidence_words: Vec<String> = Vec::new();
    let mut analyzed_word_clips: Vec<&str> = Vec::new();
    if let Some(confidence) = audio_confidence {
        confidence_values.push(confidence);
    }

    for clip in [left, right].into_iter().flatten() {
        if analyzed_word_clips.contains(&clip.id.as_str()) {
            continue;
        }
        analyzed_word_clips.push(clip.id.as_str());
        if clip.words.is_empty() {
            factors.add(
                RiskFactorCode::MissingWordBoundary,
                RiskLevel::High,
                format!("clip {} has 0 words", clip.id),
                "相邻片段缺少词边界数据，无法验证切点未截字",
            );
            missings.add(
                Some(seam_id),
                MissingInputCode::WordBoundaryMissing,
                format!("片段 {} 缺少词边界", clip.id),
            );
            continue;
        }
        // Clip-local fallback words for evidence (bounded).
        for word in clip.words.iter().take(2) {
            if fallback_words.len() < 4 {
                fallback_words.push(WordEvidence {
                    word_id: word.id.clone(),
                    text_preview: sanitize_display(&word.text, MAX_WORD_PREVIEW_CHARS),
                    source: word.source,
                    timeline: word.timeline,
                    confidence: word.confidence,
                    locked: word.locked,
                    protected: word.protected,
                    notes: Vec::new(),
                });
            }
        }
        for word in &clip.words {
            let mut notes: Vec<String> = Vec::new();
            let mut issue = false;
            if word.source.is_none() {
                notes.push("missing_source_range".to_owned());
                issue = true;
                factors.add(
                    RiskFactorCode::IncompleteWordBoundary,
                    RiskLevel::Medium,
                    format!("word {} in clip {} has no source range", word.id, clip.id),
                    "词边界不完整：缺少源区间",
                );
                missings.add(
                    Some(seam_id),
                    MissingInputCode::WordBoundaryMissing,
                    format!("词 {} 缺少源区间", word.id),
                );
            }
            if word.timeline.is_none() {
                notes.push("missing_timeline_range".to_owned());
                issue = true;
                factors.add(
                    RiskFactorCode::IncompleteWordBoundary,
                    RiskLevel::Medium,
                    format!("word {} in clip {} has no timeline range", word.id, clip.id),
                    "词边界不完整：缺少时间线区间",
                );
                missings.add(
                    Some(seam_id),
                    MissingInputCode::WordBoundaryMissing,
                    format!("词 {} 缺少时间线区间", word.id),
                );
            }
            if let Some(source) = word.source {
                if !(clip.source_range.start_frame <= source.start_frame
                    && source.end_frame <= clip.source_range.end_frame)
                {
                    notes.push("source_out_of_clip".to_owned());
                    issue = true;
                    factors.add(
                        RiskFactorCode::TimelineSourceMappingMismatch,
                        RiskLevel::High,
                        format!(
                            "word {} source {}..{} outside clip {} source {}..{}",
                            word.id,
                            source.start_frame,
                            source.end_frame,
                            clip.id,
                            clip.source_range.start_frame,
                            clip.source_range.end_frame
                        ),
                        "词源区间超出所属片段源区间，时间线/源映射不一致",
                    );
                }
            }
            if let Some(timeline) = word.timeline {
                if !(clip.timeline_range.start_frame <= timeline.start_frame
                    && timeline.end_frame <= clip.timeline_range.end_frame)
                {
                    notes.push("timeline_out_of_clip".to_owned());
                    issue = true;
                    factors.add(
                        RiskFactorCode::TimelineSourceMappingMismatch,
                        RiskLevel::High,
                        format!(
                            "word {} timeline {}..{} outside clip {} timeline {}..{}",
                            word.id,
                            timeline.start_frame,
                            timeline.end_frame,
                            clip.id,
                            clip.timeline_range.start_frame,
                            clip.timeline_range.end_frame
                        ),
                        "词时间线区间超出所属片段，时间线/源映射不一致",
                    );
                }
            }
            if let (Some(source), Some(timeline)) = (word.source, word.timeline) {
                let expected_start = source
                    .start_frame
                    .checked_sub(clip.source_range.start_frame)
                    .and_then(|offset| checked_timeline_offset_for_source(offset, clip.speed))
                    .and_then(|offset| clip.timeline_range.start_frame.checked_add(offset));
                let expected_end = source
                    .end_frame
                    .checked_sub(clip.source_range.start_frame)
                    .and_then(|offset| checked_timeline_offset_for_source(offset, clip.speed))
                    .and_then(|offset| clip.timeline_range.start_frame.checked_add(offset));
                if expected_start != Some(timeline.start_frame)
                    || expected_end != Some(timeline.end_frame)
                {
                    notes.push("mapping_mismatch".to_owned());
                    issue = true;
                    factors.add(
                        RiskFactorCode::TimelineSourceMappingMismatch,
                        RiskLevel::High,
                        format!(
                            "word {} source {}..{} @{}x expects timeline {:?}..{:?}, got {}..{}",
                            word.id,
                            source.start_frame,
                            source.end_frame,
                            clip.speed,
                            expected_start,
                            expected_end,
                            timeline.start_frame,
                            timeline.end_frame
                        ),
                        "词源区间按片段倍速/取整规则映射到的时间线区间不一致",
                    );
                }
            }
            let mut crosses_source = false;
            if let Some(source) = word.source {
                let mut boundaries: Vec<i64> = Vec::new();
                if let Some(range) = effective_range {
                    boundaries.push(range.start_frame);
                    boundaries.push(range.end_frame);
                }
                if let Some(frame) = seam.left_source_frame {
                    boundaries.push(frame);
                }
                if let Some(frame) = seam.right_source_frame {
                    boundaries.push(frame);
                }
                for boundary in boundaries {
                    if source.start_frame < boundary && boundary < source.end_frame {
                        crosses_source = true;
                        break;
                    }
                }
                if !crosses_source && let Some(range) = effective_range {
                    let overlaps = source.start_frame < range.end_frame && range.start_frame < source.end_frame;
                    let contained =
                        range.start_frame <= source.start_frame && source.end_frame <= range.end_frame;
                    if overlaps && !contained {
                        crosses_source = true;
                    }
                }
            }
            let crosses_timeline = word
                .timeline
                .is_some_and(|timeline| timeline.start_frame < seam.timeline_frame && seam.timeline_frame < timeline.end_frame);
            if crosses_timeline {
                notes.push("crosses_timeline_seam".to_owned());
                issue = true;
                factors.add(
                    RiskFactorCode::CrossSeamWord,
                    RiskLevel::High,
                    format!(
                        "word {} timeline {}..{} crosses seam frame {}",
                        word.id,
                        word.timeline.unwrap().start_frame,
                        word.timeline.unwrap().end_frame,
                        seam.timeline_frame
                    ),
                    "词跨越时间线接缝，可能截字或吞音",
                );
            }
            if crosses_source {
                notes.push("crosses_source_seam".to_owned());
                issue = true;
                factors.add(
                    RiskFactorCode::CrossSeamWord,
                    RiskLevel::High,
                    format!(
                        "word {} source {:?} crosses seam source boundary/range",
                        word.id, word.source
                    ),
                    "词源区间跨越接缝/删除/恢复源边界，可能截字",
                );
            }
            if let Some(confidence) = word.confidence {
                confidence_values.push(confidence);
                if confidence < WORD_CONFIDENCE_CRITICAL {
                    notes.push("low_confidence".to_owned());
                    issue = true;
                    factors.add(
                        RiskFactorCode::LowWordBoundaryConfidence,
                        RiskLevel::High,
                        format!(
                            "word {} confidence {:.3} < {:.2}",
                            word.id, confidence, WORD_CONFIDENCE_CRITICAL
                        ),
                        "词边界置信度很低，切点不可靠",
                    );
                } else if confidence < WORD_CONFIDENCE_MIN {
                    notes.push("low_confidence".to_owned());
                    issue = true;
                    factors.add(
                        RiskFactorCode::LowWordBoundaryConfidence,
                        RiskLevel::Medium,
                        format!(
                            "word {} confidence {:.3} < {:.2}",
                            word.id, confidence, WORD_CONFIDENCE_MIN
                        ),
                        "词边界置信度偏低，建议复核",
                    );
                }
            } else {
                missing_confidence_words.push(word.id.clone());
                notes.push("missing_confidence".to_owned());
            }
            let near_seam = word.timeline.is_some_and(|timeline| {
                timeline.start_frame <= seam.timeline_frame && seam.timeline_frame <= timeline.end_frame
            }) || word.source.is_some_and(|source| {
                effective_range.is_some_and(|range| {
                    source.end_frame >= range.start_frame && range.end_frame >= source.start_frame
                })
            });
            if (issue || near_seam || word.locked || word.protected)
                && word_candidates.len() < MAX_EVIDENCE_WORDS_PER_SEAM
            {
                let priority = if issue {
                    0
                } else if near_seam {
                    1
                } else {
                    2
                };
                word_candidates.push((
                    priority,
                    WordEvidence {
                        word_id: word.id.clone(),
                        text_preview: sanitize_display(&word.text, MAX_WORD_PREVIEW_CHARS),
                        source: word.source,
                        timeline: word.timeline,
                        confidence: word.confidence,
                        locked: word.locked,
                        protected: word.protected,
                        notes,
                    },
                ));
            }
        }
    }
    word_candidates.sort_by_key(|(priority, _)| *priority);
    let mut word_evidence: Vec<WordEvidence> = Vec::new();
    let mut seen_word_ids: HashSet<String> = HashSet::new();
    for (_, word) in word_candidates {
        if seen_word_ids.insert(word.word_id.clone()) {
            word_evidence.push(word);
        }
        if word_evidence.len() >= MAX_EVIDENCE_WORDS_PER_SEAM {
            break;
        }
    }
    for fallback in fallback_words {
        if word_evidence.len() >= MAX_EVIDENCE_WORDS_PER_SEAM {
            break;
        }
        if seen_word_ids.insert(fallback.word_id.clone()) {
            word_evidence.push(fallback);
        }
    }

    // Confidence status / unknown.
    if !missing_confidence_words.is_empty() {
        let preview = missing_confidence_words
            .iter()
            .take(4)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        missings.add(
            Some(seam_id),
            MissingInputCode::WordBoundaryConfidenceMissing,
            format!(
                "{} word(s) missing confidence: {}",
                missing_confidence_words.len(),
                preview
            ),
        );
        factors.add(
            RiskFactorCode::MissingWordBoundaryConfidence,
            RiskLevel::Unknown,
            format!(
                "{} word(s) missing confidence: {}",
                missing_confidence_words.len(),
                preview
            ),
            "存在缺失置信度的词边界，不能判定为无风险；需补齐或人工试听",
        );
    }
    if confidence_values.is_empty() {
        missings.add(
            Some(seam_id),
            MissingInputCode::WordBoundaryConfidenceMissing,
            "词边界与音频分析均未提供置信度",
        );
        factors.add(
            RiskFactorCode::MissingWordBoundaryConfidence,
            RiskLevel::Unknown,
            "confidence=missing",
            "缺少词边界置信度证据，需人工试听确认切点",
        );
    } else {
        let min_confidence = confidence_values
            .iter()
            .copied()
            .fold(f32::INFINITY, f32::min);
        if min_confidence < WORD_CONFIDENCE_CRITICAL {
            factors.add(
                RiskFactorCode::LowWordBoundaryConfidence,
                RiskLevel::High,
                format!(
                    "min confidence {:.3} < {:.2} ({} values)",
                    min_confidence,
                    WORD_CONFIDENCE_CRITICAL,
                    confidence_values.len()
                ),
                "词边界最低置信度很低，切点不可靠",
            );
        } else if min_confidence < WORD_CONFIDENCE_MIN {
            factors.add(
                RiskFactorCode::LowWordBoundaryConfidence,
                RiskLevel::Medium,
                format!(
                    "min confidence {:.3} < {:.2} ({} values)",
                    min_confidence,
                    WORD_CONFIDENCE_MIN,
                    confidence_values.len()
                ),
                "词边界最低置信度偏低，建议复核",
            );
        }
    }

    // --- Audio evidence and thresholds ---
    let mut audio_evidence: Option<AudioEvidence> = None;
    let measurement_breath = measurement.and_then(|m| m.breath_available);
    // Any explicit false wins over true; only all-None is unknown.
    let effective_breath = if seam.breath_available == Some(false) || measurement_breath == Some(false)
    {
        Some(false)
    } else if seam.breath_available == Some(true) || measurement_breath == Some(true) {
        Some(true)
    } else {
        None
    };
    if audio.is_some()
        && let Some(sample_rate_missing) = audio
            .as_ref()
            .filter(|audio| audio.sample_rate.is_none() && audio.total_samples.is_some())
    {
        missings.add(
            Some(seam_id),
            MissingInputCode::AudioSampleRateMissing,
            "提供了 total_samples 但缺少 sample_rate，无法核对音频样本与时间",
        );
        factors.add(
            RiskFactorCode::AudioSampleRateMissing,
            RiskLevel::Unknown,
            format!(
                "total_samples={} sample_rate=null",
                sample_rate_missing.total_samples.unwrap_or(0)
            ),
            "缺少采样率，无法核对音频样本与时间；不能判定为无风险",
        );
    }
    match audio {
        None => {
            missings.add(
                Some(seam_id),
                MissingInputCode::AudioUnavailable,
                "未提供音频输入（audio=null）；宿主可能无音频分析能力",
            );
            factors.add(
                RiskFactorCode::AudioAnalysisMissing,
                RiskLevel::Unknown,
                "audio=null",
                "缺少有效音频输入/分析，需人工试听；不能默认判为安全或低风险",
            );
        }
        Some(audio) => {
            if audio_is_empty(audio) {
                missings.add(
                    Some(seam_id),
                    MissingInputCode::AudioAnalysisEmpty,
                    "音频分析为空（无时长/响度/峰值/静音窗口/接缝测量）",
                );
                factors.add(
                    RiskFactorCode::AudioAnalysisIncomplete,
                    RiskLevel::Unknown,
                    "audio=empty",
                    "音频分析为空，需人工试听；不能默认判为安全或低风险",
                );
            } else {
                let seam_ms = input
                    .rate
                    .and_then(|rate| frame_to_ms(rate, seam.timeline_frame));
                let audio_window_start = u64::from(audio.start_ms);
                let audio_window_end = audio_window_start + u64::from(audio.duration_ms);
                let local_window = measurement.and_then(|m| match (m.window_start_ms, m.window_end_ms) {
                    (Some(start), Some(end)) => Some((start, end)),
                    _ => None,
                });
                if seam_ms.is_none() {
                    missings.add(
                        Some(seam_id),
                        MissingInputCode::SequenceRateMissing,
                        "缺少有效帧率或时间线帧无法换算到毫秒，不能对齐音频静音窗口/覆盖接缝",
                    );
                    factors.add(
                        RiskFactorCode::AudioWindowCoverageUnknown,
                        RiskLevel::Unknown,
                        format!(
                            "seam_timeline_frame={} seam_timeline_ms=unknown",
                            seam.timeline_frame
                        ),
                        "无法把接缝时间线帧换算为毫秒，不能确认音频分析窗口覆盖接缝；保守按未知处理",
                    );
                } else if let Some(ms) = seam_ms {
                    let global_covers = audio_window_start <= u64::from(ms)
                        && u64::from(ms) < audio_window_end;
                    let local_covers = match local_window {
                        Some((start, end)) => {
                            u64::from(start) <= u64::from(ms) && u64::from(ms) < u64::from(end)
                        }
                        None => true,
                    };
                    if !global_covers || !local_covers {
                        let detail = format!(
                            "seam_timeline_ms={ms} global_window={}..{} local_window={:?}",
                            audio.start_ms,
                            audio_window_end,
                            local_window
                        );
                        missings.add(
                            Some(seam_id),
                            MissingInputCode::MeasurementWindowNotCoveringSeam,
                            detail.clone(),
                        );
                        factors.add(
                            RiskFactorCode::MeasurementWindowNotCoveringSeam,
                            RiskLevel::Unknown,
                            detail,
                            "音频分析窗口未覆盖接缝时间点，不能用该窗口证据判定接缝安全",
                        );
                    }
                }
                let overlapping_silence_windows: Vec<SeamMsRange> = match seam_ms {
                    Some(ms) => audio
                        .silence_windows_ms
                        .iter()
                        .copied()
                        .filter(|window| window.start_ms <= ms && ms < window.end_ms)
                        .collect(),
                    None => Vec::new(),
                };
                let global_silence_gap = if let Some(ms) = seam_ms {
                    if audio.silence_windows_ms.is_empty() {
                        None
                    } else if let Some(window) = audio
                        .silence_windows_ms
                        .iter()
                        .filter(|window| window.start_ms <= ms && ms < window.end_ms)
                        .min_by_key(|window| window.len_ms())
                    {
                        Some(window.len_ms())
                    } else {
                        Some(0)
                    }
                } else {
                    None
                };
                let silence_gap_ms = measurement
                    .and_then(|m| m.silence_gap_ms)
                    .or(global_silence_gap);
                let pause_margin_frames = measurement.and_then(|m| m.pause_margin_frames);
                let peak_db = measurement.and_then(|m| m.peak_db).or(audio.peak_db);
                let pop_db = measurement.and_then(|m| m.pop_db);
                let pop_detected = measurement.and_then(|m| m.pop_detected);
                let loudness_before = measurement.and_then(|m| m.loudness_before_lufs);
                let loudness_after = measurement.and_then(|m| m.loudness_after_lufs);
                let reported_loudness_jump =
                    measurement.and_then(|m| m.loudness_jump_lu).map(f32::abs);
                let before_after_loudness_difference = match (loudness_before, loudness_after) {
                    (Some(before), Some(after)) => Some((after - before).abs()),
                    _ => None,
                };
                // Never let an under-reported explicit jump hide a larger
                // before/after difference: take the max absolute difference.
                let loudness_jump = match (
                    reported_loudness_jump,
                    before_after_loudness_difference,
                ) {
                    (Some(reported), Some(before_after)) => Some(reported.max(before_after)),
                    (Some(reported), None) => Some(reported),
                    (None, Some(before_after)) => Some(before_after),
                    (None, None) => None,
                };
                let loudness_evidence_conflict = match (
                    reported_loudness_jump,
                    before_after_loudness_difference,
                ) {
                    (Some(reported), Some(before_after)) => (reported - before_after).abs() > 0.5,
                    _ => false,
                };
                // Any contradiction (> 0.5 LU) between explicit jump and
                // before/after difference gets an Unknown conflict factor,
                // regardless of which side is larger.
                if loudness_evidence_conflict
                    && let (Some(reported), Some(before_after)) =
                        (reported_loudness_jump, before_after_loudness_difference)
                {
                    factors.add(
                        RiskFactorCode::LoudnessEvidenceConflict,
                        RiskLevel::Unknown,
                        format!(
                            "reported_jump_lu={reported} before_after_diff_lu={before_after} effective={:.3}",
                            reported.max(before_after)
                        ),
                        "显式响度跳变与 before/after 差矛盾，已取较大值并按未知复核",
                    );
                }
                audio_evidence = Some(AudioEvidence {
                    source: if measurement.is_some() {
                        AudioEvidenceSource::PerSeam
                    } else {
                        AudioEvidenceSource::GlobalOnly
                    },
                    sample_rate: audio.sample_rate,
                    analysis_start_ms: audio.start_ms,
                    analysis_duration_ms: audio.duration_ms,
                    seam_timeline_ms: seam_ms,
                    overlapping_silence_windows_ms: overlapping_silence_windows,
                    silence_gap_ms,
                    pause_margin_frames,
                    peak_db,
                    pop_db,
                    pop_detected,
                    loudness_before_lufs: loudness_before,
                    loudness_after_lufs: loudness_after,
                    loudness_jump_lu: loudness_jump,
                    reported_loudness_jump_lu: reported_loudness_jump,
                    before_after_loudness_difference_lu: before_after_loudness_difference,
                    loudness_evidence_conflict,
                    word_boundary_confidence: audio_confidence,
                    breath_available: effective_breath,
                });

                let mut missing_required: Vec<&'static str> = Vec::new();
                if pause_margin_frames.is_none() && silence_gap_ms.is_none() {
                    if seam_ms.is_none() {
                        missings.add(
                            Some(seam_id),
                            MissingInputCode::SequenceRateMissing,
                            "缺少有效帧率或时间线帧无法换算到毫秒，不能对齐音频静音窗口/覆盖接缝",
                        );
                    }
                    missings.add(
                        Some(seam_id),
                        MissingInputCode::PauseMeasurementMissing,
                        "缺少接缝静音/停顿测量（silence_gap_ms / pause_margin_frames / 可对齐静音窗口）",
                    );
                    missing_required.push("pause_measurement");
                }
                if peak_db.is_none() {
                    missings.add(
                        Some(seam_id),
                        MissingInputCode::PeakMeasurementMissing,
                        "缺少接缝峰值/爆音测量（peak_db）",
                    );
                    missing_required.push("peak_measurement");
                }
                if loudness_jump.is_none() {
                    missings.add(
                        Some(seam_id),
                        MissingInputCode::LoudnessJumpMeasurementMissing,
                        "缺少接缝响度跳变测量（loudness_before/after 或 loudness_jump_lu）",
                    );
                    missing_required.push("loudness_jump_measurement");
                }
                if !missing_required.is_empty() {
                    let detail = format!("missing: {}", missing_required.join(","));
                    missings.add(
                        Some(seam_id),
                        MissingInputCode::AudioAnalysisIncomplete,
                        detail.clone(),
                    );
                    factors.add(
                        RiskFactorCode::AudioAnalysisIncomplete,
                        RiskLevel::Unknown,
                        detail,
                        "音频分析缺少必要测量项，需人工试听；未知风险不按低风险处理",
                    );
                }

                if let Some(margin) = pause_margin_frames {
                    if margin <= 0 {
                        factors.add(
                            RiskFactorCode::ZeroPauseMargin,
                            RiskLevel::High,
                            format!("pause_margin_frames={margin}"),
                            "接缝停顿余量为 0（或负），没有安全窗口",
                        );
                        factors.add(
                            RiskFactorCode::NoSafeWindow,
                            RiskLevel::High,
                            format!("pause_margin_frames={margin}"),
                            "停顿余量为零，没有安全试听/微调窗口",
                        );
                    } else if margin < MIN_SAFE_PAUSE_MARGIN_FRAMES {
                        factors.add(
                            RiskFactorCode::ShortPauseMargin,
                            RiskLevel::Low,
                            format!(
                                "pause_margin_frames={margin} < {MIN_SAFE_PAUSE_MARGIN_FRAMES}"
                            ),
                            "停顿余量低于安全阈值（1 帧），建议保留更多余量",
                        );
                    }
                }
                if let Some(gap) = silence_gap_ms {
                    if gap == 0 {
                        factors.add(
                            RiskFactorCode::ZeroSilenceGap,
                            RiskLevel::High,
                            "silence_gap_ms=0",
                            "接缝静音缝隙为 0 毫秒，切点直接贴发声",
                        );
                        factors.add(
                            RiskFactorCode::NoSafeWindow,
                            RiskLevel::High,
                            "silence_gap_ms=0",
                            "静音缝隙为零，没有安全窗口",
                        );
                    } else if gap < MIN_SAFE_PAUSE_MS {
                        factors.add(
                            RiskFactorCode::ShortPause,
                            RiskLevel::Medium,
                            format!("silence_gap_ms={gap} < {MIN_SAFE_PAUSE_MS}"),
                            "静音停顿短于安全阈值",
                        );
                    }
                }
                if let Some(peak) = peak_db {
                    if peak >= PEAK_CLIP_DB {
                        factors.add(
                            RiskFactorCode::PeakClipping,
                            RiskLevel::High,
                            format!("peak_db={peak} >= {PEAK_CLIP_DB}"),
                            "接缝峰值达到或超过 0 dBFS，可能削波/爆音",
                        );
                    } else if peak > PEAK_WARN_DB {
                        factors.add(
                            RiskFactorCode::PeakNearClipping,
                            RiskLevel::Medium,
                            format!("peak_db={peak} > {PEAK_WARN_DB}"),
                            "接缝峰值接近削波阈值",
                        );
                    }
                }
                if pop_detected == Some(true) {
                    factors.add(
                        RiskFactorCode::PopDetected,
                        RiskLevel::High,
                        "pop_detected=true",
                        "检测到接缝爆音/瞬态冲击",
                    );
                }
                if let Some(pop) = pop_db {
                    if pop >= PEAK_CLIP_DB {
                        factors.add(
                            RiskFactorCode::PopDetected,
                            RiskLevel::High,
                            format!("pop_db={pop} >= {PEAK_CLIP_DB}"),
                            "接缝爆音瞬态峰值达到或超过 0 dBFS",
                        );
                    } else if pop > PEAK_WARN_DB {
                        factors.add(
                            RiskFactorCode::PopSuspect,
                            RiskLevel::Medium,
                            format!("pop_db={pop} > {PEAK_WARN_DB}"),
                            "接缝瞬态峰值偏高，可能产生爆音",
                        );
                    }
                }
                if let Some(jump) = loudness_jump {
                    if jump > LOUDNESS_JUMP_HIGH_LU {
                        factors.add(
                            RiskFactorCode::LoudnessJump,
                            RiskLevel::High,
                            format!("loudness_jump_lu={jump} > {LOUDNESS_JUMP_HIGH_LU}"),
                            "接缝两侧响度跳变明显",
                        );
                    } else if jump > LOUDNESS_JUMP_WARN_LU {
                        factors.add(
                            RiskFactorCode::LoudnessJump,
                            RiskLevel::Medium,
                            format!("loudness_jump_lu={jump} > {LOUDNESS_JUMP_WARN_LU}"),
                            "接缝两侧响度差不低于告警阈值",
                        );
                    }
                }
            }
        }
    }

    // Breath availability. Any false source wins over true; all None is unknown.
    if effective_breath == Some(false) {
        let evidence_text = format!(
            "seam.breath_available={:?} measurement.breath_available={:?} effective=false",
            seam.breath_available, measurement_breath
        );
        factors.add(
            RiskFactorCode::NoBreathAvailable,
            RiskLevel::High,
            evidence_text,
            "原始换气/恢复素材不可用，无法安全恢复停顿",
        );
    } else if seam.kind == SeamKind::RestorePause && effective_breath.is_none() {
        missings.add(
            Some(seam_id),
            MissingInputCode::BreathAvailabilityMissing,
            "恢复接缝缺少 breath_available 证据",
        );
        factors.add(
            RiskFactorCode::BreathAvailabilityUnknown,
            RiskLevel::Unknown,
            "breath_available=missing",
            "恢复接缝缺少换气/可恢复性证据，需人工试听确认",
        );
    }

    // --- Protection / locking ---
    let mut locked_clips = Vec::new();
    let mut protected_clips = Vec::new();
    let mut protected_ranges: Vec<SeamFrameRange> = Vec::new();
    for clip in [left, right].into_iter().flatten() {
        if clip.locked && !locked_clips.contains(&clip.id) {
            locked_clips.push(clip.id.clone());
        }
        if clip.protected && !protected_clips.contains(&clip.id) {
            protected_clips.push(clip.id.clone());
        }
        for range in &clip.protected_ranges {
            if !protected_ranges.contains(range) {
                protected_ranges.push(*range);
            }
        }
    }
    for range in &seam.protected_ranges {
        if !protected_ranges.contains(range) {
            protected_ranges.push(*range);
        }
    }

    // Timeline frames actually affected by this seam, computed per kind:
    // remove_words maps the removed source interval through a containing clip
    // (plus boundary point); restore_pause covers the inserted timeline range;
    // manual seams cover the boundary point and referenced clip ranges.
    let mut affected_timeline_ranges: Vec<SeamFrameRange> = Vec::new();
    let mut protection_mapping_unknown = false;
    // `complete=false` means we cannot enumerate every possible affected range
    // (e.g. missing range/overflow), so any protected_ranges trigger conservative
    // protection. Ambiguous restore speed can still be complete when both clip
    // speeds are known and all candidate intervals are recorded.
    let mut protection_mapping_complete = true;
    let point_interval = seam_point_interval(seam.timeline_frame);
    match seam.kind {
        SeamKind::RemoveWords | SeamKind::PauseTrim => {
            if let Some(range) = effective_range {
                let containing = [left, right]
                    .into_iter()
                    .flatten()
                    .find(|clip| clip.source_range.contains_range(range));
                if let Some(clip) = containing {
                    let mapped_start = map_source_frame_to_timeline(clip, range.start_frame);
                    let mapped_end = map_source_frame_to_timeline(clip, range.end_frame);
                    match (mapped_start, mapped_end) {
                        (Some(start), Some(end)) if start < end => {
                            let mapped = SeamFrameRange::new(start, end);
                            if !affected_timeline_ranges.contains(&mapped) {
                                affected_timeline_ranges.push(mapped);
                            }
                        }
                        _ => {
                            protection_mapping_unknown = true;
                            protection_mapping_complete = false;
                        }
                    }
                } else {
                    let left_end = left.map(|clip| clip.source_range.end_frame);
                    let right_start = right.map(|clip| clip.source_range.start_frame);
                    let between = left_end.is_some_and(|end| end <= range.start_frame)
                        && right_start.is_some_and(|start| range.end_frame <= start);
                    if !between {
                        protection_mapping_unknown = true;
                        protection_mapping_complete = false;
                    }
                }
            } else {
                protection_mapping_unknown = true;
                protection_mapping_complete = false;
            }
            match point_interval {
                Some(point) => {
                    if !affected_timeline_ranges.contains(&point) {
                        affected_timeline_ranges.push(point);
                    }
                }
                None => {
                    protection_mapping_unknown = true;
                    protection_mapping_complete = false;
                }
            }
        }
        SeamKind::RestorePause => {
            let restore_range = if restored_explicit_empty {
                None
            } else {
                restored_range.or(gap_from_frames)
            };
            match restore_range {
                Some(range) => {
                    let left_speed = left.map(|clip| clip.speed);
                    let right_speed = right.map(|clip| clip.speed);
                    let mut candidate_speeds: Vec<f32> = Vec::new();
                    let mut ambiguous_speed = false;
                    let mut speed_complete = true;
                    match seam.restore_speed {
                        Some(speed) => candidate_speeds.push(speed),
                        None => match (left_speed, right_speed) {
                            (Some(ls), Some(rs)) => {
                                if (ls - rs).abs() > SPEED_EPSILON {
                                    ambiguous_speed = true;
                                    candidate_speeds.push(ls);
                                    candidate_speeds.push(rs);
                                } else {
                                    candidate_speeds.push(ls);
                                }
                            }
                            (Some(speed), None) | (None, Some(speed)) => {
                                ambiguous_speed = true;
                                speed_complete = false;
                                candidate_speeds.push(speed);
                            }
                            (None, None) => {
                                ambiguous_speed = true;
                                speed_complete = false;
                                candidate_speeds.push(1.0);
                            }
                        },
                    }
                    if ambiguous_speed {
                        protection_mapping_unknown = true;
                    }
                    if !speed_complete {
                        protection_mapping_complete = false;
                    }
                    let source_len = range.checked_len();
                    let mut any_candidate = false;
                    for speed in candidate_speeds {
                        let duration = source_len
                            .and_then(|source_frames| {
                                checked_round_f64_to_i64(source_frames as f64 / f64::from(speed))
                            })
                            .filter(|&duration| duration >= 1);
                        match duration.and_then(|duration| {
                            seam.timeline_frame.checked_add(duration)
                        }) {
                            Some(end) if end > seam.timeline_frame => {
                                let interval = SeamFrameRange::new(seam.timeline_frame, end);
                                if !affected_timeline_ranges.contains(&interval) {
                                    affected_timeline_ranges.push(interval);
                                }
                                any_candidate = true;
                            }
                            _ => {
                                protection_mapping_unknown = true;
                                protection_mapping_complete = false;
                            }
                        }
                    }
                    if !any_candidate {
                        protection_mapping_unknown = true;
                        protection_mapping_complete = false;
                        if let Some(point) = point_interval {
                            if !affected_timeline_ranges.contains(&point) {
                                affected_timeline_ranges.push(point);
                            }
                        }
                    }
                }
                None => {
                    protection_mapping_unknown = true;
                    protection_mapping_complete = false;
                    if let Some(point) = point_interval {
                        if !affected_timeline_ranges.contains(&point) {
                            affected_timeline_ranges.push(point);
                        }
                    }
                }
            }
        }
        SeamKind::Manual => {
            match point_interval {
                Some(point) => affected_timeline_ranges.push(point),
                None => {
                    protection_mapping_unknown = true;
                    protection_mapping_complete = false;
                }
            }
            for clip in [left, right].into_iter().flatten() {
                if !affected_timeline_ranges.contains(&clip.timeline_range) {
                    affected_timeline_ranges.push(clip.timeline_range);
                }
            }
        }
    }

    let mut protected_words = Vec::new();
    for clip in [left, right].into_iter().flatten() {
        for word in &clip.words {
            if !(word.locked || word.protected) {
                continue;
            }
            let overlaps = word.timeline.is_some_and(|timeline| {
                timeline.start_frame <= seam.timeline_frame && seam.timeline_frame < timeline.end_frame
            }) || word.timeline.is_some_and(|timeline| {
                affected_timeline_ranges
                    .iter()
                    .any(|impact| ranges_intersect(timeline, *impact))
            }) || word.source.is_some_and(|source| {
                effective_range.is_some_and(|range| {
                    source.start_frame < range.end_frame && range.start_frame < source.end_frame
                })
            }) || word.timeline.is_some_and(|timeline| {
                timeline.start_frame < seam.timeline_frame && seam.timeline_frame < timeline.end_frame
            });
            if overlaps && !protected_words.contains(&word.id) {
                protected_words.push(word.id.clone());
            }
        }
    }
    let mut intersecting_protected_ranges: Vec<SeamFrameRange> = Vec::new();
    for range in &protected_ranges {
        if affected_timeline_ranges
            .iter()
            .any(|impact| ranges_intersect(*range, *impact))
        {
            intersecting_protected_ranges.push(*range);
        }
    }
    let intersects_locked = seam.locked || !locked_clips.is_empty();
    let conservative_protected = protection_mapping_unknown
        && !protection_mapping_complete
        && !protected_ranges.is_empty();
    let intersects_protected = seam.protected
        || !protected_clips.is_empty()
        || !protected_words.is_empty()
        || !intersecting_protected_ranges.is_empty()
        || conservative_protected;
    if protection_mapping_unknown {
        factors.add(
            RiskFactorCode::ProtectedRangeMappingUnknown,
            RiskLevel::Unknown,
            format!(
                "kind={} affected_ranges=[{}] mapping_complete={} protected_ranges={} conservative_protected={}",
                seam.kind.as_str(),
                affected_timeline_ranges
                    .iter()
                    .map(|range| format!("{}..{}", range.start_frame, range.end_frame))
                    .collect::<Vec<_>>()
                    .join(","),
                protection_mapping_complete,
                protected_ranges.len(),
                conservative_protected
            ),
            "无法完整映射接缝实际影响的时间线区间；保护区核对按可能区间/保守未知处理",
        );
    }
    let protection_evidence = ProtectionEvidence {
        seam_locked: seam.locked,
        seam_protected: seam.protected,
        locked_clips: locked_clips.clone(),
        protected_clips: protected_clips.clone(),
        protected_ranges: protected_ranges.clone(),
        affected_timeline_ranges: affected_timeline_ranges.clone(),
        intersecting_protected_ranges: intersecting_protected_ranges.clone(),
        protected_words: protected_words.clone(),
        intersects_locked,
        intersects_protected,
        mapping_unknown: protection_mapping_unknown,
        mapping_complete: protection_mapping_complete,
    };
    let protected_or_locked = ProtectedOrLocked {
        locked: intersects_locked,
        protected: intersects_protected,
        preserved_as_is: intersects_locked || intersects_protected,
        auto_modification_allowed: !(intersects_locked || intersects_protected),
        manual_action_required: intersects_locked || intersects_protected,
        note: if intersects_locked || intersects_protected {
            "命中锁定/保护区：输入与取舍原样保留，禁止自动修改或绕过；需人工解锁/手动处理".to_owned()
        } else {
            "未命中锁定/保护区（无保护约束；报告本身仍不修改输入、不自动执行修改）".to_owned()
        },
    };
    if intersects_locked {
        factors.add(
            RiskFactorCode::LockedRegion,
            RiskLevel::High,
            format!(
                "seam_locked={} locked_clips=[{}]",
                seam.locked,
                locked_clips.join(",")
            ),
            "接缝命中锁定区：原样保留，不提供自动修改或绕过建议",
        );
    }
    if intersects_protected {
        factors.add(
            RiskFactorCode::ProtectedRegion,
            RiskLevel::High,
            format!(
                "seam_protected={} protected_clips=[{}] protected_ranges={} intersecting=[{}] affected_ranges={} protected_words=[{}] mapping_unknown={}",
                seam.protected,
                protected_clips.join(","),
                protected_ranges.len(),
                intersecting_protected_ranges
                    .iter()
                    .map(|range| format!("{}..{}", range.start_frame, range.end_frame))
                    .collect::<Vec<_>>()
                    .join(","),
                affected_timeline_ranges
                    .iter()
                    .map(|range| format!("{}..{}", range.start_frame, range.end_frame))
                    .collect::<Vec<_>>()
                    .join(","),
                protected_words.join(","),
                protection_mapping_unknown
            ),
            "接缝命中保护区：原样保留，需人工解锁后手动处理",
        );
    }

    // --- Listening / confirmation missing items (per seam) ---
    if !confirmation.listened {
        missings.add(
            Some(seam_id),
            MissingInputCode::ListeningNotDone,
            "尚未人工试听当前版本接缝",
        );
    }
    if !confirmation.confirmed_by_human {
        missings.add(
            Some(seam_id),
            MissingInputCode::HumanConfirmationMissing,
            "尚无有效的显式人工确认",
        );
    }
    if !confirmation.has_real_votes {
        missings.add(
            Some(seam_id),
            MissingInputCode::NoRealVotes,
            "没有真实投票记录（no_real_votes）；不能推断通过或确认",
        );
    }
    if confirmation.stale {
        missings.add(
            Some(seam_id),
            MissingInputCode::PriorReviewStale,
            "既有复核版本与当前版本不一致，旧确认/投票失效",
        );
    }

    // Finalize factors (sorted) and score.
    let risk_factors = factors.finish();
    let mut risk_level = RiskLevel::None;
    for factor in &risk_factors {
        if factor.severity.severity_rank() > risk_level.severity_rank() {
            risk_level = factor.severity;
        }
    }
    let mut score_breakdown = Vec::with_capacity(risk_factors.len());
    let mut score = 0i32;
    for factor in &risk_factors {
        let points = factor.severity.score_weight();
        score += points;
        score_breakdown.push(ScoreContribution {
            code: factor.code,
            severity: factor.severity,
            points,
        });
    }

    // --- Feasible fixes (never destructive for protected/locked seams) ---
    let mut fixes = Fixes::new();
    if intersects_locked || intersects_protected {
        fixes.add(
            FixCode::KeepAsIs,
            "保留原样：不修改锁定/保护区，也不改变其他接缝取舍",
            "维持锁定/保护区原貌，风险标记保留供人工查看",
            false,
            RiskLevel::Low,
            false,
        );
        fixes.add(
            FixCode::ManualUnlockAndReview,
            "需人工确认解除锁定/保护区后手动复听与处理；不自动修改或绕过锁定区",
            "由人决定是否解锁并手动复核，报告本身不执行任何修改",
            true,
            RiskLevel::Medium,
            true,
        );
    } else {
        let has = |code: RiskFactorCode| risk_factors.iter().any(|factor| factor.code == code);
        let audio_missing = has(RiskFactorCode::AudioAnalysisMissing)
            || has(RiskFactorCode::AudioAnalysisIncomplete)
            || has(RiskFactorCode::MissingWordBoundaryConfidence)
            || has(RiskFactorCode::BreathAvailabilityUnknown);
        if audio_missing {
            fixes.add(
                FixCode::ProvideAudioAnalysis,
                "提供相邻片段/接缝附近的音频分析后重新生成报告",
                "将未知风险转为可量化检查项",
                false,
                RiskLevel::Low,
                false,
            );
            fixes.add(
                FixCode::ManualListeningReview,
                "由人试听接缝上下文（该宿主可能无音频输入能力）",
                "获得真实听感证据并记录人工确认状态",
                true,
                RiskLevel::Low,
                false,
            );
        }
        if has(RiskFactorCode::NoSafeWindow)
            || has(RiskFactorCode::ZeroSourceMargin)
            || has(RiskFactorCode::DeletedWordAtClipEdge)
            || has(RiskFactorCode::ShortPause)
            || has(RiskFactorCode::ZeroSilenceGap)
            || has(RiskFactorCode::ZeroPauseMargin)
            || has(RiskFactorCode::ShortPauseMargin)
        {
            fixes.add(
                FixCode::WidenSourceMargin,
                "在安全范围内缩小删除范围或为接缝保留更多源余量",
                "扩大可微调/可恢复窗口，避免零余量贴边",
                false,
                RiskLevel::Medium,
                false,
            );
            fixes.add(
                FixCode::RestoreMorePause,
                "评估恢复更多原始停顿/换气（需要可恢复范围与换气证据）",
                "增加停顿余量，降低截字和吞音风险",
                false,
                RiskLevel::Medium,
                false,
            );
            fixes.add(
                FixCode::KeepLongerExpression,
                "保留更完整的原表达或撤销此次剪切",
                "用更完整的语句避免不安全剪点",
                true,
                RiskLevel::Low,
                false,
            );
        }
        if has(RiskFactorCode::MissingWordBoundary) || has(RiskFactorCode::IncompleteWordBoundary) {
            fixes.add(
                FixCode::RecalibrateWordBoundaries,
                "重新对齐词边界并补齐源/时间线区间",
                "获得完整词边界以验证切点",
                false,
                RiskLevel::Low,
                false,
            );
        }
        if has(RiskFactorCode::CrossSeamWord) || has(RiskFactorCode::LowWordBoundaryConfidence) {
            fixes.add(
                FixCode::RecalibrateWordBoundaries,
                "重新对齐词边界并核对置信度低的词",
                "避免切在词中或吞掉尾音",
                false,
                RiskLevel::Low,
                false,
            );
            fixes.add(
                FixCode::ManualListeningReview,
                "人工复听跨接缝/低置信度词的上下文",
                "确认语义与听感是否可接受",
                true,
                RiskLevel::Low,
                false,
            );
        }
        if has(RiskFactorCode::TimelineSourceMappingMismatch)
            || has(RiskFactorCode::SpeedAlignmentMismatch)
            || has(RiskFactorCode::SourceBoundaryMismatch)
            || has(RiskFactorCode::SourceRangeOutOfClip)
        {
            fixes.add(
                FixCode::RecheckTimelineMapping,
                "核对片段倍速、取整规则与源/时间线边界映射",
                "消除剪点错位与映射不一致",
                false,
                RiskLevel::Medium,
                false,
            );
        }
        if has(RiskFactorCode::PeakClipping)
            || has(RiskFactorCode::PeakNearClipping)
            || has(RiskFactorCode::PopDetected)
            || has(RiskFactorCode::PopSuspect)
        {
            fixes.add(
                FixCode::ReduceSeamGain,
                "检查并降低接缝附近增益/峰值，避免削波",
                "降低爆音与削波风险",
                false,
                RiskLevel::Medium,
                false,
            );
            fixes.add(
                FixCode::AddShortFade,
                "在安全余量内评估极短淡化",
                "平滑接缝瞬态，减轻爆音",
                false,
                RiskLevel::Low,
                false,
            );
        }
        if has(RiskFactorCode::LoudnessJump) {
            fixes.add(
                FixCode::RebalanceGainAcrossSeam,
                "检查接缝两侧响度并平衡增益",
                "减小响度跳变",
                false,
                RiskLevel::Medium,
                false,
            );
            fixes.add(
                FixCode::ManualListeningReview,
                "人工复听响度跳变是否影响听感",
                "确认是否需要进一步调整",
                true,
                RiskLevel::Low,
                false,
            );
        }
        if has(RiskFactorCode::RestoreRangeMissing)
            || has(RiskFactorCode::RecoverableRangeMissing)
            || has(RiskFactorCode::RecoverableRangeInsufficient)
            || has(RiskFactorCode::RestoreNonIntegralFrame)
            || has(RiskFactorCode::RestoreCrossSource)
            || has(RiskFactorCode::NoBreathAvailable)
            || has(RiskFactorCode::SourceMismatch)
        {
            fixes.add(
                FixCode::RejectUnsafeRestore,
                "保留原切/放弃不安全恢复，等待完整可恢复范围与同源换气证据",
                "避免恢复错源、跨源或非整数帧导致接缝错位",
                true,
                RiskLevel::Low,
                false,
            );
            fixes.add(
                FixCode::KeepAsIs,
                "暂保留当前接缝原样",
                "不改动现有取舍，等待人工复核",
                false,
                RiskLevel::Low,
                false,
            );
        }
        if has(RiskFactorCode::MissingAdjacentClip) {
            fixes.add(
                FixCode::ProvideAdjacentClipContext,
                "补齐接缝左右相邻片段引用与几何信息",
                "使边界/源映射可验证",
                false,
                RiskLevel::Low,
                false,
            );
        }
        if has(RiskFactorCode::SourceRangeMissing) {
            fixes.add(
                FixCode::ProvideAdjacentClipContext,
                "补齐被删/恢复源区间与左右源边界",
                "使余量与恢复范围可验证",
                false,
                RiskLevel::Low,
                false,
            );
        }
        if !confirmation.listened || !confirmation.confirmed_by_human {
            fixes.add(
                FixCode::ManualListeningReview,
                "按需由人试听成对上下文并记录真实反馈",
                "未真实试听前保持未确认状态",
                true,
                RiskLevel::Low,
                false,
            );
        }
        if fixes.items.is_empty() {
            fixes.add(
                FixCode::KeepAsIs,
                "保留当前接缝原样",
                "当前自动检查未见明确风险，仍待人工试听确认",
                false,
                RiskLevel::Low,
                false,
            );
        }
    }

    let evidence = SeamEvidence {
        left_clip: left.map(clip_evidence),
        right_clip: right.map(clip_evidence),
        left_source,
        right_source,
        left_source_frame: seam.left_source_frame,
        right_source_frame: seam.right_source_frame,
        effective_source_range: effective_range,
        removed_source_range: seam.removed_source_range,
        restored_source_range: seam.restored_source_range,
        recoverable_source_range: seam.recoverable_source_range,
        recovered: seam.recovered,
        source_margin_before_frames: source_margin_before,
        source_margin_after_frames: source_margin_after,
        adjacent_clips_flush: adjacent_flush,
        seam_timeline_ms: input
            .rate
            .and_then(|rate| frame_to_ms(rate, seam.timeline_frame)),
        breath_available: effective_breath,
        clip_geometry,
        speed_checks,
        word_evidence,
        audio: audio_evidence,
        protection: protection_evidence,
        related_seam_ids: seam.related_seam_ids.clone(),
        user_evidence: seam
            .evidence
            .as_deref()
            .map(|text| sanitize_display(text, MAX_EVIDENCE_CHARS)),
    };

    SeamRisk {
        seam_id: seam.id.clone(),
        kind: seam.kind,
        timeline_frame: seam.timeline_frame,
        left_clip: seam.left_clip.clone(),
        right_clip: seam.right_clip.clone(),
        risk_level,
        score,
        score_breakdown,
        risk_factors,
        evidence,
        missing_items: missings.items,
        feasible_fixes: fixes.items,
        protected_or_locked,
        confirmed_by_human: confirmation.confirmed_by_human,
    }
}

// ---------------------------------------------------------------------------
// Ordering, top risks, summary
// ---------------------------------------------------------------------------

fn sort_seams_for_top(seams: &mut Vec<&SeamRisk>) {
    seams.sort_by(|a, b| {
        b.risk_level
            .severity_rank()
            .cmp(&a.risk_level.severity_rank())
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| a.timeline_frame.cmp(&b.timeline_frame))
            .then_with(|| a.seam_id.cmp(&b.seam_id))
    });
}

fn compute_top_risks(seams: &[SeamRisk], limit: usize) -> Vec<TopRiskRef> {
    if limit == 0 {
        return Vec::new();
    }
    let mut ordered: Vec<&SeamRisk> = seams.iter().collect();
    sort_seams_for_top(&mut ordered);
    ordered
        .into_iter()
        .take(limit)
        .enumerate()
        .map(|(index, seam)| {
            let primary = seam.risk_factors.first();
            let primary_reason_code = primary.map(|factor| factor.code);
            let primary_evidence = if let Some(factor) = primary {
                sanitize_display(
                    &format!("{}: {}", factor.code.as_str(), factor.evidence),
                    160,
                )
            } else if seam.missing_items.is_empty() {
                "无风险因素".to_owned()
            } else {
                let codes = seam
                    .missing_items
                    .iter()
                    .map(|item| item.code.as_str())
                    .collect::<Vec<_>>();
                sanitize_display(&format!("missing: {}", codes.join(",")), 160)
            };
            let mut top_factor_codes = Vec::new();
            for factor in &seam.risk_factors {
                if top_factor_codes.len() >= 3 {
                    break;
                }
                if !top_factor_codes.contains(&factor.code) {
                    top_factor_codes.push(factor.code);
                }
            }
            let mut missing_items: Vec<MissingInputCode> =
                seam.missing_items.iter().map(|item| item.code).collect();
            missing_items.sort();
            missing_items.dedup();
            TopRiskRef {
                rank: index + 1,
                seam_id: seam.seam_id.clone(),
                kind: seam.kind,
                timeline_frame: seam.timeline_frame,
                risk_level: seam.risk_level,
                score: seam.score,
                primary_reason_code,
                primary_evidence,
                top_factor_codes,
                missing_items,
            }
        })
        .collect()
}

fn build_summary(
    seams: &[SeamRisk],
    confirmation: &SeamConfirmation,
    empty_input: bool,
) -> SeamReviewSummary {
    let mut high_risk = 0;
    let mut medium_risk = 0;
    let mut unknown_risk = 0;
    let mut low_risk = 0;
    let mut none_risk = 0;
    let mut protected_or_locked = 0;
    for seam in seams {
        match seam.risk_level {
            RiskLevel::High => high_risk += 1,
            RiskLevel::Medium => medium_risk += 1,
            RiskLevel::Unknown => unknown_risk += 1,
            RiskLevel::Low => low_risk += 1,
            RiskLevel::None => none_risk += 1,
        }
        if seam.protected_or_locked.locked || seam.protected_or_locked.protected {
            protected_or_locked += 1;
        }
    }
    let requires_listening = !confirmation.listened
        || unknown_risk > 0
        || high_risk > 0
        || medium_risk > 0;
    let headline = if empty_input {
        if confirmation.confirmed_by_human {
            "没有接缝需要审查；已记录显式人工确认".to_owned()
        } else {
            "没有接缝需要审查；未试听未确认，没有真实投票".to_owned()
        }
    } else if high_risk > 0 {
        if confirmation.confirmed_by_human {
            format!("发现 {high_risk} 个高风险接缝；已记录显式人工确认但风险仍需处理")
        } else {
            format!("发现 {high_risk} 个高风险接缝；未试听/未确认，需人工复核")
        }
    } else if medium_risk > 0 {
        if confirmation.confirmed_by_human {
            format!("发现 {medium_risk} 个中风险接缝；已记录显式人工确认")
        } else {
            format!("发现 {medium_risk} 个中风险接缝；未试听/未确认")
        }
    } else if unknown_risk > 0 {
        if confirmation.confirmed_by_human {
            format!("{unknown_risk} 个接缝缺少音频/边界证据；已记录显式人工确认")
        } else {
            format!("{unknown_risk} 个接缝缺少音频/边界证据；未试听/未确认，需人工试听")
        }
    } else if confirmation.confirmed_by_human {
        format!("{} 个接缝自动检查未见高风险；已记录显式人工确认", seams.len())
    } else {
        format!(
            "{} 个接缝自动检查未见高风险；未试听/未确认，没有真实投票",
            seams.len()
        )
    };
    SeamReviewSummary {
        total_seams: seams.len(),
        high_risk,
        medium_risk,
        unknown_risk,
        low_risk,
        none_risk,
        protected_or_locked,
        requires_listening,
        confirmed_by_human: confirmation.confirmed_by_human,
        headline: sanitize_display(&headline, 240),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_and_frame_conversion_follow_project_rules() {
        let ntsc = SeamRate::new(30000, 1001);
        assert!(ntsc.is_valid());
        assert!(SeamRate::new(50, 2).is_valid());
        assert!(SeamRate::new(60000, 2002).is_valid());
        assert!(!SeamRate::new(0, 1).is_valid());
        assert!(!SeamRate::new(25, 0).is_valid());
        assert!(SeamRate::new(23, 1).is_valid());
        assert!(!SeamRate::new(121, 1).is_valid());
        assert!(!SeamRate::new(24000, 999).is_valid());
        assert_eq!(frame_to_ms(SeamRate::new(25, 1), 25), Some(1000));
        assert_eq!(frame_to_ms(ntsc, 29), Some(968));
        assert_eq!(frame_to_ms(ntsc, 59), Some(1969));
        assert_eq!(frame_to_ms(ntsc, 60), Some(2002));
        assert_eq!(frame_to_ms(SeamRate::new(25, 1), -1), None);
    }

    #[test]
    fn threshold_constants_are_ordered_sensibly() {
        assert!(MIN_SAFE_PAUSE_MS > 0);
        assert!(MIN_SAFE_PAUSE_MARGIN_FRAMES >= 1);
        assert!(PEAK_WARN_DB < PEAK_CLIP_DB);
        assert!(LOUDNESS_JUMP_WARN_LU < LOUDNESS_JUMP_HIGH_LU);
        assert!(WORD_CONFIDENCE_CRITICAL < WORD_CONFIDENCE_MIN);
        assert!(RiskLevel::High.severity_rank() > RiskLevel::Medium.severity_rank());
        assert!(RiskLevel::Unknown.severity_rank() > RiskLevel::Low.severity_rank());
        assert!(RiskLevel::Low.severity_rank() > RiskLevel::None.severity_rank());
    }

    #[test]
    fn sanitize_replaces_controls_and_truncates_chinese_by_chars() {
        let raw = "第一行\n\t第二行\u{0007}" .to_owned() + &"中".repeat(40);
        let safe = sanitize_display(&raw, 12);
        assert!(!safe.chars().any(is_unsafe_display_char));
        assert!(safe.chars().count() <= 13);
        assert!(safe.ends_with('…'));
    }

    #[test]
    fn sanitize_removes_unicode_format_and_bidi_controls() {
        let raw = "a\u{202E}b\u{2066}c\u{2069}d\u{200E}e\u{202A}f\u{2028}g\u{FEFF}h";
        let safe = sanitize_display(raw, 64);
        assert_eq!(safe, "a b c d e f g h");
        assert!(!safe.contains('\u{202E}'));
        assert!(!safe.contains('\u{2066}'));
        assert!(!safe.contains('\u{2069}'));
        assert!(!safe.contains('\u{2028}'));
    }

    #[test]
    fn sanitize_covers_all_cf_ranges_and_keeps_cjk_emoji_vs() {
        let unsafe_chars = [
            '\u{0600}', '\u{0605}', '\u{06DD}', '\u{070F}', '\u{0890}', '\u{0891}',
            '\u{08E2}', '\u{110BD}', '\u{110CD}', '\u{13430}', '\u{1343F}', '\u{1BCA0}',
            '\u{1BCA3}', '\u{1D173}', '\u{1D17A}', '\u{2065}', '\u{FFF9}', '\u{FFFB}',
            '\u{E0001}', '\u{E0020}', '\u{E007F}',
        ];
        for ch in unsafe_chars {
            assert!(is_unsafe_display_char(ch), "expected unsafe: {ch:?}");
            let cleaned = sanitize_display(&format!("中{ch}文"), 32);
            assert_eq!(cleaned, "中 文");
        }
        let keep = "中文😀\u{FE0F}\u{FE0E}测试";
        assert_eq!(sanitize_display(keep, 64), keep);
        for ch in keep.chars() {
            assert!(!is_unsafe_display_char(ch), "normal char removed: {ch:?}");
        }
    }
}
