//! T13-B：中文口播三种节奏策略的纯策略/规划层（不执行、不提交、不读项目）。
//!
//! 本模块在 T13-A 候选生成之上增加：
//! - 三种节奏策略，复用 [`SpeechRhythmMode`]：`natural`（自然）、`tight`
//!   （紧凑，即路线图的 compact 档）、`preserve_original`（保留原节奏）；
//!   策略选择仍由显式输入的 `candidate_input.mode` 指定，默认 `natural`。
//! - 依据调用者显式提供的说话人局部停顿分布（中位/P90/最小换气阈值/目标保留
//!   比例/置信度/句归属）与逐停顿上下文（普通/换气/静音/强调/演示/重录）计算
//!   每个停顿的目标保留量、压缩量与边界。不读取全局音频、模型、转写或文件。
//! - 边界安全校准：只在 T13-A 已判定为非保护、高置信且带安全窗口的停顿上
//!   进一步做“内部裁剪”，保留裁剪区前后的余量；每个源/时间线边界按 T29/T13-A
//!   的 `round(timeline_offset * speed)` / `round(source_offset / speed)` 双向
//!   精确往返检查，并可在策略允许的校准松弛（`calibration_slack_frames`）内
//!   移动边界到最近的精确帧。无余量、贴边、非整数往返、跨越锁定/保护/词/接缝
//!   区间时降级为 Review/Keep 并保留原边界，不输出可执行裁剪。
//! - 变速与复用片段：所有几何都按显式 `timing.clips` 的 clip 实例（clip_id、
//!   source_id、speed、源/时间线区间）独立计算；同一 source_id 的多个实例、
//!   相同文本的重复句不会合并或串用速度/取整结果。停顿不跨 clip 边界。
//! - 锁定区/保护区：复用 T13-A 的 clip/sentence/word 锁定与受保护标记、显式
//!   protected_ranges、录屏演示区间及逐停顿保护结果；任何命中保护集的停顿
//!   保持 Keep/原边界，零误删；并在规划层再次检查裁剪区间不与保护集/词区间/
//!   接缝点重叠。锁定区外相邻停顿仍可独立裁剪，不移动锁定区语义。
//! - 跨剪点字幕/叠画/音频锚点：调用者可显式提供 [`SpeechTimelineAnchor`]；
//!   规划结果按真实裁剪时长构造与 T29-B 相同语义的 [`SpeechTimelineProjection`]
//!   （SpanMap），字幕/叠画区间合并映射、音频毫秒锚点保留帧内毫秒余数。
//! - 词级候选原样透传 T13-A 结果（否定/数字/纠错/强调/重录/录屏依赖不因节奏
//!   策略被覆盖或额外删除）；节奏策略只调整停顿。
//! - 未知说话人/缺失分布时保守保留原停顿并记录 `missing_speaker_profiles`，
//!   不做激进删除。所有输入验证失败返回结构化 [`SpeechRhythmError`]。
//! - 本模块只输出计划（`executed_edits = 0`、`execution_performed = false`），
//!   不接真实执行、音频模型、API/Pi/Store，也不做听感评测；`swallowed_words`、
//!   `restored_pauses`、`candidate_to_execution_deviation` 是候选/规划层占位值。
//!
//! 策略规则（`d` 为停顿时间线帧数，`m` 为说话人中位，`p` 为 P90，`b` 为最小
//! 换气阈值，比例缺省时括号内为默认值；所有结果仍受安全窗口/余量约束）：
//! - `natural`：`d <= p` 保留；`d > p` 时目标保留
//!   `clamp(round(d * natural_ratio[0.75]), b, max(b, min(p, ceil(1.2*m))))`，
//!   只压显著冗余停顿并回到局部中位带上沿附近。
//! - `tight`（紧凑/compact）：`d <= b` 保留；否则目标保留
//!   `clamp(round(d * tight_ratio[0.45]), b, max(b, ceil(m/2)))`，在安全余量内
//!   更积极压缩，但不低于最小换气阈值，且不触碰演示/锁定/保护区。
//! - `preserve_original`：换气停顿始终保留；仅在
//!   `d > max(p, 2*m)`（明确冗余/故障）时压缩到
//!   `min(d, max(round(d * preserve_ratio[0.90]), max(p, 2*m), b))`。
//! - 优先级：锁定/保护/演示候选 > 上下文 demo/emphasis/retake > 缺失说话人分布
//!   （保守保留） > T13-A 原判定（Keep/Review） > 置信度下限/中等复核 >
//!   策略目标 > 两端余量与最小裁剪量 > 倍速精确往返校准 > 保护集/词/接缝复核。
//! - 安全取舍：`calibration_slack_frames = 0` 要求理想裁剪边界自身精确往返；在
//!   某些变速样例下 Natural 的理想边界恰好精确而 Tight 的边界不精确，Tight 会
//!   降级为 Review 并保留原停顿，因此该样例里去除了低于 Natural。这是安全优先的
//!   已知取舍，不构成三策略去除量在任意变速/松弛下的硬单调约束；默认松弛 2 可在
//!   余量内校准到最近精确边界。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::time::Rate;

use super::candidates::{
    SpeechCandidateAction, SpeechCandidateDecision, SpeechCandidateError, SpeechCandidateInput,
    SpeechCandidateKind, SpeechConfidence, SpeechConfidenceLevel, SpeechProtectionReason,
    SpeechReasonCode, SpeechRhythmMode, SpeechSafeWindow, WordActionCandidate,
    generate_speech_candidates,
};
use super::compile::{
    SpeechClipProjection, SpeechClipSegment, SpeechClipTiming, SpeechFrameRange, SpeechSpanMap,
    SpeechTimelineProjection, SpeechTimingSnapshot,
};
use super::edit_ir::{SpeechClip, SpeechJoin, SpeechSnapshot};

/// 规划模式标识。
pub const SPEECH_RHYTHM_SCHEMA_V1: &str = "cutline.speech.rhythm.v1";

const MAX_PROFILE_PAUSE_FRAMES: i64 = 1_000_000_000;
const MAX_POLICY_MARGIN_FRAMES: i64 = 1_000_000_000;
const MAX_MIN_TRIM_FRAMES: i64 = 1_000_000_000;
const MAX_CALIBRATION_SLACK_FRAMES: i64 = 64;
const DEFAULT_NATURAL_KEEP_RATIO: f32 = 0.75;
const DEFAULT_TIGHT_KEEP_RATIO: f32 = 0.45;
const DEFAULT_PRESERVE_KEEP_RATIO: f32 = 0.90;
const DEFAULT_CONFIDENCE_FLOOR: f32 = 0.65;
const DEFAULT_ADJUST_CONFIDENCE: f32 = 0.85;

fn default_natural_head_margin_frames() -> i64 {
    2
}
fn default_natural_tail_margin_frames() -> i64 {
    2
}
fn default_tight_head_margin_frames() -> i64 {
    1
}
fn default_tight_tail_margin_frames() -> i64 {
    1
}
fn default_preserve_head_margin_frames() -> i64 {
    3
}
fn default_preserve_tail_margin_frames() -> i64 {
    3
}
fn default_min_trim_frames() -> i64 {
    1
}
fn default_calibration_slack_frames() -> i64 {
    2
}
fn default_confidence_floor() -> f32 {
    DEFAULT_CONFIDENCE_FLOOR
}
fn default_adjust_confidence() -> f32 {
    DEFAULT_ADJUST_CONFIDENCE
}

// ---------------------------------------------------------------------------
// Public input types
// ---------------------------------------------------------------------------

/// 显式节奏规划输入。`candidate_input` 复用 T13-A/T29 的显式快照与候选输入，
/// 其中 `mode` 选择策略（`natural` / `tight` / `preserve_original`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechRhythmInput {
    pub candidate_input: SpeechCandidateInput,
    #[serde(default)]
    pub speakers: Vec<SpeechSpeakerProfile>,
    #[serde(default)]
    pub pause_contexts: Vec<SpeechPauseContext>,
    #[serde(default)]
    pub policy: SpeechRhythmPolicy,
    #[serde(default)]
    pub anchors: Vec<SpeechTimelineAnchor>,
}

/// 单个说话人的局部停顿分布。帧数为时间线帧；不隐式估计，全部由调用者显式给出。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechSpeakerProfile {
    pub speaker_id: String,
    /// 属于该说话人的句 ID（在显式 snapshot 中必须存在且全局唯一归属）。
    #[serde(default)]
    pub sentence_ids: Vec<String>,
    pub median_pause_frames: i64,
    pub p90_pause_frames: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_breath_frames: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub natural_keep_ratio: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tight_keep_ratio: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserve_keep_ratio: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
}

/// 停顿上下文类别。Demo/Emphasis/Retake 在所有策略下都保留原停顿。
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SpeechPauseContextKind {
    #[default]
    Normal,
    Breath,
    Silence,
    Emphasis,
    Demo,
    Retake,
}

impl SpeechPauseContextKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Breath => "breath",
            Self::Silence => "silence",
            Self::Emphasis => "emphasis",
            Self::Demo => "demo",
            Self::Retake => "retake",
        }
    }
}

/// 逐停顿显式上下文：说话人覆盖、上下文类别、局部置信度覆盖。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechPauseContext {
    pub pause_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_id: Option<String>,
    #[serde(default)]
    pub kind: SpeechPauseContextKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
}

/// 策略可配置余量与置信阈值。余量单位为时间线帧，均为裁剪区与停顿两端之间
/// 必须保留的最小帧数；不能超过停顿自身长度（否则降级 Review/Keep）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechRhythmPolicy {
    #[serde(default = "default_natural_head_margin_frames")]
    pub natural_head_margin_frames: i64,
    #[serde(default = "default_natural_tail_margin_frames")]
    pub natural_tail_margin_frames: i64,
    #[serde(default = "default_tight_head_margin_frames")]
    pub tight_head_margin_frames: i64,
    #[serde(default = "default_tight_tail_margin_frames")]
    pub tight_tail_margin_frames: i64,
    #[serde(default = "default_preserve_head_margin_frames")]
    pub preserve_head_margin_frames: i64,
    #[serde(default = "default_preserve_tail_margin_frames")]
    pub preserve_tail_margin_frames: i64,
    #[serde(default = "default_min_trim_frames")]
    pub min_trim_frames: i64,
    /// 允许边界校准移动的最大帧数；0 表示只接受理想边界且必须精确往返，
    /// 无法精确往返时会降级 Review（可能因此比放宽策略去除更少）。
    #[serde(default = "default_calibration_slack_frames")]
    pub calibration_slack_frames: i64,
    #[serde(default = "default_confidence_floor")]
    pub confidence_floor: f32,
    #[serde(default = "default_adjust_confidence")]
    pub adjust_confidence: f32,
}

impl Default for SpeechRhythmPolicy {
    fn default() -> Self {
        Self {
            natural_head_margin_frames: default_natural_head_margin_frames(),
            natural_tail_margin_frames: default_natural_tail_margin_frames(),
            tight_head_margin_frames: default_tight_head_margin_frames(),
            tight_tail_margin_frames: default_tight_tail_margin_frames(),
            preserve_head_margin_frames: default_preserve_head_margin_frames(),
            preserve_tail_margin_frames: default_preserve_tail_margin_frames(),
            min_trim_frames: default_min_trim_frames(),
            calibration_slack_frames: default_calibration_slack_frames(),
            confidence_floor: default_confidence_floor(),
            adjust_confidence: default_adjust_confidence(),
        }
    }
}

impl SpeechRhythmPolicy {
    fn margins_for(&self, mode: SpeechRhythmMode) -> (i64, i64) {
        match mode {
            SpeechRhythmMode::Natural => {
                (self.natural_head_margin_frames, self.natural_tail_margin_frames)
            }
            SpeechRhythmMode::Tight => (self.tight_head_margin_frames, self.tight_tail_margin_frames),
            SpeechRhythmMode::PreserveOriginal => (
                self.preserve_head_margin_frames,
                self.preserve_tail_margin_frames,
            ),
        }
    }
}

/// 显式字幕/叠画/音频锚点（父时间线坐标）。区间锚点用 `timeline_range`，
/// 毫秒点锚点用 `at_ms`（需要 `timing.rate`）；二者必须且只能提供一个。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechAnchorKind {
    Caption,
    Overlay,
    Audio,
}

impl SpeechAnchorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Caption => "caption",
            Self::Overlay => "overlay",
            Self::Audio => "audio",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechTimelineAnchor {
    pub id: String,
    pub kind: SpeechAnchorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline_range: Option<SpeechFrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<u32>,
}

// ---------------------------------------------------------------------------
// Public output types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechRhythmDecisionKind {
    Keep,
    Trim,
    Review,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechRhythmReasonCode {
    CandidateProtected,
    CandidateKept,
    CandidateReview,
    ContextDemo,
    ContextEmphasis,
    ContextRetake,
    LowConfidence,
    MediumConfidence,
    MissingSpeakerProfile,
    WithinRhythmBand,
    WithinMinBreath,
    WithinRhythmThreshold,
    PreserveOriginalKept,
    BreathPreserved,
    NaturalRedundantPauseTrim,
    TightPauseTrim,
    PreserveExtremeTrim,
    InsufficientMargin,
    NonIntegralRoundtrip,
    ProtectedOverlap,
    BoundaryCalibrated,
    SafeWindowUnavailable,
}

impl SpeechRhythmReasonCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CandidateProtected => "candidate_protected",
            Self::CandidateKept => "candidate_kept",
            Self::CandidateReview => "candidate_review",
            Self::ContextDemo => "context_demo",
            Self::ContextEmphasis => "context_emphasis",
            Self::ContextRetake => "context_retake",
            Self::LowConfidence => "low_confidence",
            Self::MediumConfidence => "medium_confidence",
            Self::MissingSpeakerProfile => "missing_speaker_profile",
            Self::WithinRhythmBand => "within_rhythm_band",
            Self::WithinMinBreath => "within_min_breath",
            Self::WithinRhythmThreshold => "within_rhythm_threshold",
            Self::PreserveOriginalKept => "preserve_original_kept",
            Self::BreathPreserved => "breath_preserved",
            Self::NaturalRedundantPauseTrim => "natural_redundant_pause_trim",
            Self::TightPauseTrim => "tight_pause_trim",
            Self::PreserveExtremeTrim => "preserve_extreme_trim",
            Self::InsufficientMargin => "insufficient_margin",
            Self::NonIntegralRoundtrip => "non_integral_roundtrip",
            Self::ProtectedOverlap => "protected_overlap",
            Self::BoundaryCalibrated => "boundary_calibrated",
            Self::SafeWindowUnavailable => "safe_window_unavailable",
        }
    }
}

impl fmt::Display for SpeechRhythmReasonCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 单个停顿的节奏决策（原/目标时长、裁剪区间、安全窗口、校准结果与理由）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeechRhythmDecision {
    pub decision_id: String,
    pub pause_id: String,
    pub base_candidate_id: String,
    pub base_decision: SpeechCandidateDecision,
    pub base_action: SpeechCandidateAction,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base_reason_codes: Vec<SpeechReasonCode>,
    pub kind: SpeechCandidateKind,
    pub clip_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sentence_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_id: Option<String>,
    pub strategy: SpeechRhythmMode,
    pub context: SpeechPauseContextKind,
    pub decision: SpeechRhythmDecisionKind,
    pub protected: bool,
    pub locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protection_reason: Option<SpeechProtectionReason>,
    /// 原停顿源区间（不随裁剪改变，供回溯/恢复参考）。
    pub source_range: SpeechFrameRange,
    /// 原停顿时间线区间（不随裁剪改变，供回溯/恢复参考）。
    pub timeline_range: SpeechFrameRange,
    pub original_keep_frames: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_keep_ms: Option<u32>,
    pub target_keep_frames: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_keep_ms: Option<u32>,
    pub removed_frames: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_source_range: Option<SpeechFrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_timeline_range: Option<SpeechFrameRange>,
    /// 保留的停顿区间（无裁剪时为原区间；裁剪时为至多两段）。
    pub remaining_timeline_ranges: Vec<SpeechFrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_median_pause_frames: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_p90_pause_frames: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_min_breath_frames: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_keep_ratio: Option<f32>,
    pub head_margin_frames: i64,
    pub tail_margin_frames: i64,
    /// 裁剪区之前的保留帧数（仅 Trim 有意义，其余为 0）。
    pub kept_head_frames: i64,
    /// 裁剪区之后的保留帧数（仅 Trim 有意义，其余为 0）。
    pub kept_tail_frames: i64,
    pub calibrated: bool,
    pub calibration_start_shift_frames: i64,
    pub calibration_end_shift_frames: i64,
    pub confidence: SpeechConfidence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safe_window: Option<SpeechSafeWindow>,
    /// 仅表示“计划可执行”，不表示已执行；本轮不提交任何编辑。
    pub executable: bool,
    pub review_required: bool,
    pub reason_codes: Vec<SpeechRhythmReasonCode>,
    pub explanation: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SpeechRhythmSummary {
    pub total_pauses: usize,
    pub keep_decisions: usize,
    pub trim_decisions: usize,
    pub review_decisions: usize,
    pub protected_pause_count: usize,
    pub locked_pause_count: usize,
    pub demo_pause_count: usize,
    pub calibrated_trims: usize,
    pub removed_timeline_frames: i64,
    pub removed_source_frames: i64,
    pub cross_clip_trims: usize,
    pub cross_seam_trims: usize,
    /// 候选/规划层保护集误删统计（不涉及真实音频测量）。
    pub protected_set_false_deletes: usize,
    pub protected_pause_false_trims: usize,
    pub missing_speaker_profiles: usize,
    pub missing_speaker_pause_ids: Vec<String>,
    pub word_candidates: usize,
    pub word_keep_candidates: usize,
    pub word_delete_candidates: usize,
    pub word_review_candidates: usize,
    pub projection_anchor_count: usize,
    pub dropped_anchor_count: usize,
    /// 规划层固定为 false：本轮不执行任何编辑。
    pub execution_performed: bool,
    /// 以下均为未执行/未测量的规划层占位值，恒为 0。
    pub executed_edits: usize,
    pub swallowed_words: usize,
    pub restored_pauses: usize,
    pub candidate_to_execution_deviation: usize,
    pub decisions_by_reason: BTreeMap<SpeechRhythmReasonCode, usize>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeechRhythmClipSummary {
    pub clip_id: String,
    pub source_id: String,
    pub speed: f32,
    pub parent_timeline_range: SpeechFrameRange,
    pub parent_source_range: SpeechFrameRange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_timeline_range: Option<SpeechFrameRange>,
    pub trim_count: usize,
    pub removed_timeline_frames: i64,
    pub protected_pause_count: usize,
    pub result_segment_count: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeechRhythmSeamProjection {
    pub join_id: String,
    pub parent_timeline_frame: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_timeline_frame: Option<i64>,
    pub crosses_adjustment: bool,
    pub protected: bool,
    pub locked: bool,
    pub dropped: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeechAnchorProjection {
    pub anchor_id: String,
    pub kind: SpeechAnchorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_range: Option<SpeechFrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_ms: Option<u32>,
    pub result_ranges: Vec<SpeechFrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_point_frame: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_ms: Option<u32>,
    pub removed_overlap_frames: i64,
    pub duration_shift_frames: i64,
    pub dropped: bool,
}

/// T13-B 纯规划输出。包含每个停顿的决策、透传的词级候选、每 clip 摘要、
/// 接缝投影、锚点投影与纯 SpanMap 时间线投影；不包含任何已执行操作。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeechRhythmPlan {
    pub schema_version: String,
    pub strategy: SpeechRhythmMode,
    pub project_id: String,
    pub snapshot_id: String,
    pub revision_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<Rate>,
    pub decisions: Vec<SpeechRhythmDecision>,
    pub word_candidates: Vec<WordActionCandidate>,
    pub clip_summaries: Vec<SpeechRhythmClipSummary>,
    pub seam_projections: Vec<SpeechRhythmSeamProjection>,
    pub anchor_projections: Vec<SpeechAnchorProjection>,
    pub timeline_projection: SpeechTimelineProjection,
    pub summary: SpeechRhythmSummary,
}

impl SpeechRhythmPlan {
    /// 把父时间线区间投影到规划结果（已合并因裁剪而合拢的区间）。
    pub fn project_ranges(&self, parent_range: SpeechFrameRange) -> Vec<SpeechFrameRange> {
        self.timeline_projection.project_ranges(parent_range)
    }

    pub fn project_range(&self, parent_range: SpeechFrameRange) -> Option<SpeechFrameRange> {
        self.timeline_projection.project_range(parent_range)
    }

    pub fn project_point(&self, parent_frame: i64) -> Option<i64> {
        self.timeline_projection.project_point(parent_frame)
    }

    pub fn project_ms(&self, at_ms: u32) -> Option<u32> {
        self.rate
            .and_then(|rate| self.timeline_projection.project_ms(rate, at_ms))
    }

    pub fn decision_for_pause(&self, pause_id: &str) -> Option<&SpeechRhythmDecision> {
        self.decisions
            .iter()
            .find(|decision| decision.pause_id == pause_id)
    }

    pub fn anchor_projection(&self, anchor_id: &str) -> Option<&SpeechAnchorProjection> {
        self.anchor_projections
            .iter()
            .find(|anchor| anchor.anchor_id == anchor_id)
    }

    pub fn to_json_value(&self) -> Result<Value, serde_json::Error> {
        serde_json::to_value(self)
    }

    pub fn to_json_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    pub fn to_pretty_json_string(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// 稳定紧凑的纯文本摘要（顺序由排序后的决策/锚点决定，无时间戳/随机数）。
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let schema = escape_text_field(&self.schema_version);
        let project = escape_text_field(&self.project_id);
        let snapshot = escape_text_field(&self.snapshot_id);
        let revision = escape_text_field(&self.revision_id);
        let _ = writeln!(
            out,
            "schema={} strategy={} project={} snapshot={} revision={} pauses={} keep={} trim={} review={} removed_timeline_frames={} calibrated_trims={} protected_set_false_deletes={} missing_profiles={} anchors={} executed=false",
            schema,
            self.strategy.as_str(),
            project,
            snapshot,
            revision,
            self.summary.total_pauses,
            self.summary.keep_decisions,
            self.summary.trim_decisions,
            self.summary.review_decisions,
            self.summary.removed_timeline_frames,
            self.summary.calibrated_trims,
            self.summary.protected_set_false_deletes,
            self.summary.missing_speaker_profiles,
            self.summary.projection_anchor_count,
        );
        for decision in &self.decisions {
            let reasons = decision
                .reason_codes
                .iter()
                .map(|reason| reason.as_str())
                .collect::<Vec<_>>()
                .join(",");
            let decision_id = escape_text_field(&decision.decision_id);
            let pause_id = escape_text_field(&decision.pause_id);
            let clip_id = escape_text_field(&decision.clip_id);
            let speaker = decision
                .speaker_id
                .as_deref()
                .map(escape_text_field)
                .unwrap_or_else(|| "-".to_string());
            let _ = writeln!(
                out,
                "{} pause={} clip={} speaker={} strategy={} context={} decision={:?} protected={} locked={} original_frames={} target_frames={} removed_frames={} calibrated={} executable={} review={} reasons={}",
                decision_id,
                pause_id,
                clip_id,
                speaker,
                decision.strategy.as_str(),
                decision.context.as_str(),
                decision.decision,
                decision.protected,
                decision.locked,
                decision.original_keep_frames,
                decision.target_keep_frames,
                decision.removed_frames,
                decision.calibrated,
                decision.executable,
                decision.review_required,
                reasons,
            );
        }
        for anchor in &self.anchor_projections {
            let ranges = anchor
                .result_ranges
                .iter()
                .map(|range| format!("{}..{}", range.start_frame, range.end_frame))
                .collect::<Vec<_>>()
                .join(",");
            let anchor_id = escape_text_field(&anchor.anchor_id);
            let _ = writeln!(
                out,
                "anchor={} kind={} dropped={} shift_frames={} result_ranges=[{}] result_point={} result_ms={}",
                anchor_id,
                anchor.kind.as_str(),
                anchor.dropped,
                anchor.duration_shift_frames,
                ranges,
                anchor
                    .result_point_frame
                    .map(|frame| frame.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                anchor
                    .result_ms
                    .map(|ms| ms.to_string())
                    .unwrap_or_else(|| "-".to_string()),
            );
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Structured errors
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechRhythmErrorCode {
    InvalidInput,
    CandidateInputInvalid,
    MissingRate,
    UnknownSpeaker,
    UnknownSentence,
    UnknownPause,
    DuplicateId,
    InvalidProfile,
    InvalidPolicy,
    InvalidAnchor,
}

impl SpeechRhythmErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::CandidateInputInvalid => "candidate_input_invalid",
            Self::MissingRate => "missing_rate",
            Self::UnknownSpeaker => "unknown_speaker",
            Self::UnknownSentence => "unknown_sentence",
            Self::UnknownPause => "unknown_pause",
            Self::DuplicateId => "duplicate_id",
            Self::InvalidProfile => "invalid_profile",
            Self::InvalidPolicy => "invalid_policy",
            Self::InvalidAnchor => "invalid_anchor",
        }
    }
}

impl fmt::Display for SpeechRhythmErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeechRhythmError {
    pub code: SpeechRhythmErrorCode,
    pub path: String,
    pub message: String,
    pub context: Value,
}

impl SpeechRhythmError {
    pub fn new(
        code: SpeechRhythmErrorCode,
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

impl fmt::Display for SpeechRhythmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at {}: {}", self.code, self.path, self.message)
    }
}

impl std::error::Error for SpeechRhythmError {}

fn rhythm_error(
    code: SpeechRhythmErrorCode,
    path: impl Into<String>,
    message: impl Into<String>,
) -> SpeechRhythmError {
    SpeechRhythmError::new(code, path, message)
}

fn map_candidate_error(error: SpeechCandidateError) -> SpeechRhythmError {
    rhythm_error(
        SpeechRhythmErrorCode::CandidateInputInvalid,
        error.path.clone(),
        error.message.clone(),
    )
    .with_context(json!({
        "candidate_code": error.code.as_str(),
        "candidate_path": error.path,
        "candidate_message": error.message,
        "candidate_context": error.context,
        "reason": "candidate_input_invalid",
    }))
}

// ---------------------------------------------------------------------------
// Internal validated model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ValidatedSpeaker {
    profile: SpeechSpeakerProfile,
    min_breath_frames: i64,
}

#[derive(Clone, Debug)]
struct ValidatedContext {
    kind: SpeechPauseContextKind,
    speaker_id: Option<String>,
    confidence: Option<f32>,
}

enum TargetOutcome {
    Keep(SpeechRhythmReasonCode),
    Aim {
        target_keep_frames: i64,
        trim_reason: SpeechRhythmReasonCode,
    },
}

#[derive(Clone, Copy, Debug)]
struct Calibration {
    timeline_range: SpeechFrameRange,
    source_range: SpeechFrameRange,
    calibrated: bool,
    start_shift: i64,
    end_shift: i64,
}

enum CalibrationFailure {
    InsufficientMargin,
    NoExactBoundary,
    ProtectedOverlap,
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// 生成 T13-B 纯节奏规划。不修改输入，不执行/提交编辑，不读取项目或外部资源。
pub fn generate_speech_rhythm_plan(
    input: &SpeechRhythmInput,
) -> Result<SpeechRhythmPlan, SpeechRhythmError> {
    let strategy = input.candidate_input.mode;
    validate_policy(&input.policy)?;
    validate_input_identifiers(&input.candidate_input)?;

    // T13-A 只原生接受 natural；这里以 natural 生成基础候选（保持原契约不变），
    // 再由节奏层对停顿应用三种策略。
    let mut natural_input = input.candidate_input.clone();
    natural_input.mode = SpeechRhythmMode::Natural;
    let base_report = generate_speech_candidates(&natural_input).map_err(map_candidate_error)?;

    let timing = &input.candidate_input.timing;
    let snapshot = &input.candidate_input.snapshot;
    let rate = timing.rate;
    let parent_total_frames = timing
        .clips
        .last()
        .map(|clip| clip.timeline_end_frame)
        .unwrap_or(0);
    let clip_by_id: HashMap<&str, &SpeechClipTiming> = timing
        .clips
        .iter()
        .map(|clip| (clip.id.as_str(), clip))
        .collect();

    let (speakers, sentence_to_speaker) = validate_speakers(input, snapshot)?;
    let contexts = validate_pause_contexts(input, &speakers)?;
    validate_anchors(input, rate, parent_total_frames)?;

    let protection = collect_protection_ranges(input, snapshot, timing);

    let mut pause_candidates: Vec<&WordActionCandidate> = base_report
        .candidates
        .iter()
        .filter(|candidate| candidate.pause_id.is_some())
        .collect();
    pause_candidates.sort_by(|a, b| {
        let a_range = a.timeline_range;
        let b_range = b.timeline_range;
        let a_start = a_range.map(|range| range.start_frame).unwrap_or(i64::MAX);
        let b_start = b_range.map(|range| range.start_frame).unwrap_or(i64::MAX);
        let a_end = a_range.map(|range| range.end_frame).unwrap_or(i64::MAX);
        let b_end = b_range.map(|range| range.end_frame).unwrap_or(i64::MAX);
        a_start
            .cmp(&b_start)
            .then_with(|| a_end.cmp(&b_end))
            .then_with(|| a.pause_id.cmp(&b.pause_id))
            .then_with(|| a.candidate_id.cmp(&b.candidate_id))
    });

    let mut decisions: Vec<SpeechRhythmDecision> = Vec::with_capacity(pause_candidates.len());
    let mut missing_speaker_pause_ids: Vec<String> = Vec::new();

    for base in pause_candidates {
        let pause_id = base.pause_id.clone().ok_or_else(|| {
            rhythm_error(
                SpeechRhythmErrorCode::InvalidInput,
                "$.candidate_input.pauses",
                "停顿候选缺少 pause_id",
            )
        })?;
        let clip_id = base.clip_id.clone().ok_or_else(|| {
            rhythm_error(
                SpeechRhythmErrorCode::InvalidInput,
                "$.candidate_input.pauses",
                format!("停顿 {pause_id} 的候选缺少 clip_id"),
            )
        })?;
        let source_range = base.source_range.ok_or_else(|| {
            rhythm_error(
                SpeechRhythmErrorCode::InvalidInput,
                "$.candidate_input.pauses",
                format!("停顿 {pause_id} 的候选缺少源区间"),
            )
        })?;
        let timeline_range = base.timeline_range.ok_or_else(|| {
            rhythm_error(
                SpeechRhythmErrorCode::InvalidInput,
                "$.candidate_input.pauses",
                format!("停顿 {pause_id} 的候选缺少时间线区间"),
            )
        })?;
        let clip = clip_by_id.get(clip_id.as_str()).copied().ok_or_else(|| {
            rhythm_error(
                SpeechRhythmErrorCode::InvalidInput,
                "$.candidate_input.timing.clips",
                format!("找不到停顿 {pause_id} 所属片段 {clip_id}"),
            )
        })?;
        let original_frames = timeline_range
            .checked_len()
            .filter(|&len| len > 0)
            .ok_or_else(|| {
                rhythm_error(
                    SpeechRhythmErrorCode::InvalidInput,
                    "$.candidate_input.pauses",
                    format!("停顿 {pause_id} 的时间线区间为空或溢出"),
                )
            })?;

        let context = contexts.get(&pause_id);
        let context_kind = context
            .map(|ctx| ctx.kind)
            .unwrap_or(SpeechPauseContextKind::Normal);
        let sentence_id = base.sentence_id.clone();
        let speaker_id = context
            .and_then(|ctx| ctx.speaker_id.clone())
            .or_else(|| {
                sentence_id
                    .as_ref()
                    .and_then(|sid| sentence_to_speaker.get(sid).cloned())
            });
        let speaker = speaker_id.as_ref().and_then(|id| speakers.get(id));
        if speaker.is_none() {
            missing_speaker_pause_ids.push(pause_id.clone());
        }

        let mut score = base.confidence.score.clamp(0.0, 1.0);
        if let Some(conf) = context.and_then(|ctx| ctx.confidence) {
            score = score.min(conf);
        }
        if let Some(profile_conf) = speaker.and_then(|sp| sp.profile.confidence) {
            score = score.min(profile_conf);
        }
        score = score.clamp(0.0, 1.0);
        let confidence = SpeechConfidence {
            score,
            level: rhythm_confidence_level(score),
        };

        let original_keep_ms = rate.and_then(|rate| range_duration_ms(rate, timeline_range));
        let (head_margin, tail_margin) = input.policy.margins_for(strategy);
        let (profile_median, profile_p90, profile_min_breath) = match speaker {
            Some(sp) => (
                Some(sp.profile.median_pause_frames),
                Some(sp.profile.p90_pause_frames),
                Some(sp.min_breath_frames),
            ),
            None => (None, None, None),
        };

        let mut decision = SpeechRhythmDecision {
            decision_id: String::new(),
            pause_id: pause_id.clone(),
            base_candidate_id: base.candidate_id.clone(),
            base_decision: base.decision,
            base_action: base.action,
            base_reason_codes: base.reason_codes.clone(),
            kind: base.kind,
            clip_id: clip_id.clone(),
            source_id: Some(clip.source_id.clone()),
            sentence_id: sentence_id.clone(),
            speaker_id: speaker_id.clone(),
            strategy,
            context: context_kind,
            decision: SpeechRhythmDecisionKind::Keep,
            protected: base.protected,
            locked: base
                .protection
                .as_ref()
                .is_some_and(|protection| protection.locked),
            protection_reason: base.protection.as_ref().map(|p| p.reason),
            source_range,
            timeline_range,
            original_keep_frames: original_frames,
            original_keep_ms,
            target_keep_frames: original_frames,
            target_keep_ms: original_keep_ms,
            removed_frames: 0,
            removed_ms: None,
            removed_source_range: None,
            removed_timeline_range: None,
            remaining_timeline_ranges: vec![timeline_range],
            speaker_median_pause_frames: profile_median,
            speaker_p90_pause_frames: profile_p90,
            speaker_min_breath_frames: profile_min_breath,
            target_keep_ratio: Some(1.0),
            head_margin_frames: head_margin,
            tail_margin_frames: tail_margin,
            kept_head_frames: 0,
            kept_tail_frames: 0,
            calibrated: false,
            calibration_start_shift_frames: 0,
            calibration_end_shift_frames: 0,
            confidence,
            safe_window: None,
            executable: false,
            review_required: false,
            reason_codes: Vec::new(),
            explanation: String::new(),
        };

        let context_keep_reason = match context_kind {
            SpeechPauseContextKind::Demo => Some(SpeechRhythmReasonCode::ContextDemo),
            SpeechPauseContextKind::Emphasis => Some(SpeechRhythmReasonCode::ContextEmphasis),
            SpeechPauseContextKind::Retake => Some(SpeechRhythmReasonCode::ContextRetake),
            SpeechPauseContextKind::Normal
            | SpeechPauseContextKind::Breath
            | SpeechPauseContextKind::Silence => None,
        };

        let mut reasons: Vec<SpeechRhythmReasonCode> = Vec::new();
        let mut decision_kind = SpeechRhythmDecisionKind::Keep;
        let mut review_required = false;
        let mut explanation = String::new();

        if base.protected {
            reasons.push(SpeechRhythmReasonCode::CandidateProtected);
            if context_kind == SpeechPauseContextKind::Demo {
                reasons.push(SpeechRhythmReasonCode::ContextDemo);
            }
            explanation = "停顿候选命中锁定/保护区或录屏保护，保持原停顿，不裁剪".to_string();
        } else if let Some(context_reason) = context_keep_reason {
            reasons.push(context_reason);
            explanation = format!(
                "停顿上下文为 {}，所有策略都保留原停顿与节奏",
                context_kind.as_str()
            );
        } else if speaker.is_none() {
            reasons.push(SpeechRhythmReasonCode::MissingSpeakerProfile);
            explanation = "缺少显式说话人局部停顿分布，保守保留原停顿并记录缺失".to_string();
        } else if base.decision == SpeechCandidateDecision::Keep {
            if score < input.policy.confidence_floor {
                reasons.push(SpeechRhythmReasonCode::LowConfidence);
                explanation = "停顿置信度低于保守下限，保留原停顿".to_string();
            } else {
                reasons.push(SpeechRhythmReasonCode::CandidateKept);
                explanation = "T13-A 候选已判定保留，节奏层不覆盖".to_string();
            }
        } else if base.decision == SpeechCandidateDecision::Review {
            decision_kind = SpeechRhythmDecisionKind::Review;
            review_required = true;
            reasons.push(SpeechRhythmReasonCode::CandidateReview);
            if base.safe_window.is_none()
                && base.reason_codes.iter().any(|reason| {
                    matches!(
                        reason,
                        SpeechReasonCode::SafeWindowUnavailable
                            | SpeechReasonCode::EdgeZeroMargin
                            | SpeechReasonCode::NoSourceMargin
                            | SpeechReasonCode::SpeedBoundary
                    )
                })
            {
                reasons.push(SpeechRhythmReasonCode::SafeWindowUnavailable);
            }
            explanation = "T13-A 候选需人工复核，节奏层保留原边界且不自动裁剪".to_string();
        } else if base.decision == SpeechCandidateDecision::Delete {
            let safe_ok = base.action == SpeechCandidateAction::PauseTrim
                && base.safe_window.as_ref().is_some_and(|window| {
                    window.executable && window.roundtrip_exact && !window.zero_margin
                });
            if !safe_ok {
                decision_kind = SpeechRhythmDecisionKind::Review;
                review_required = true;
                reasons.push(SpeechRhythmReasonCode::SafeWindowUnavailable);
                explanation = "停顿缺少可用安全窗口，节奏层不自动裁剪，保留原边界待复核"
                    .to_string();
            } else if score < input.policy.confidence_floor {
                reasons.push(SpeechRhythmReasonCode::LowConfidence);
                explanation = "有效置信度（停顿/上下文/说话人分布）低于保守下限，保留原停顿"
                    .to_string();
            } else if score < input.policy.adjust_confidence {
                decision_kind = SpeechRhythmDecisionKind::Review;
                review_required = true;
                reasons.push(SpeechRhythmReasonCode::MediumConfidence);
                explanation = "有效置信度中等，保留原边界并转人工复核，不自动裁剪".to_string();
            } else if let Some(profile) = speaker {
                let outcome = evaluate_target(
                    strategy,
                    context_kind,
                    original_frames,
                    profile,
                    &input.policy,
                );
                match outcome {
                    TargetOutcome::Keep(reason) => {
                        reasons.push(reason);
                        explanation = keep_explanation(reason, profile, original_frames);
                    }
                    TargetOutcome::Aim {
                        target_keep_frames,
                        trim_reason,
                    } => {
                        let margin_sum = i128::from(head_margin) + i128::from(tail_margin);
                        if margin_sum >= i128::from(original_frames) {
                            decision_kind = SpeechRhythmDecisionKind::Review;
                            review_required = true;
                            reasons.push(SpeechRhythmReasonCode::InsufficientMargin);
                            explanation = "策略目标需要裁剪，但停顿两端安全余量不小于停顿长度，保留原边界待复核".to_string();
                        } else {
                            let margin_sum = margin_sum as i64;
                            let keep_target = target_keep_frames.max(margin_sum).min(original_frames);
                            let desired_removed = original_frames.saturating_sub(keep_target);
                            if desired_removed < input.policy.min_trim_frames {
                                if keep_target == target_keep_frames {
                                    reasons.push(SpeechRhythmReasonCode::WithinRhythmThreshold);
                                    explanation = "与目标保留量差异小于最小裁剪帧数，保留原停顿"
                                        .to_string();
                                } else {
                                    decision_kind = SpeechRhythmDecisionKind::Review;
                                    review_required = true;
                                    reasons.push(SpeechRhythmReasonCode::InsufficientMargin);
                                    explanation = "两端安全余量吃掉可用裁剪空间，保留原边界待复核"
                                        .to_string();
                                }
                            } else {
                                // 拆分保留头部/尾部余量。
                                let mut keep_head = (keep_target / 2).max(head_margin);
                                let mut keep_tail = keep_target - keep_head;
                                if keep_tail < tail_margin {
                                    keep_tail = tail_margin;
                                    keep_head = keep_target - keep_tail;
                                }
                                if keep_head < head_margin || keep_tail < tail_margin {
                                    decision_kind = SpeechRhythmDecisionKind::Review;
                                    review_required = true;
                                    reasons.push(SpeechRhythmReasonCode::InsufficientMargin);
                                    explanation = "无法在停顿两端同时满足安全余量，保留原边界待复核"
                                        .to_string();
                                } else {
                                    let ideal_start = timeline_range.start_frame + keep_head;
                                    let ideal_end = timeline_range.end_frame - keep_tail;
                                    match calibrate_boundaries(
                                        clip,
                                        timeline_range,
                                        source_range,
                                        ideal_start,
                                        ideal_end,
                                        head_margin,
                                        tail_margin,
                                        input.policy.min_trim_frames,
                                        input.policy.calibration_slack_frames,
                                        &protection.forbidden_timeline,
                                        protection.forbidden_source_for(&clip_id),
                                    ) {
                                        Ok(cal) => {
                                            let removed_timeline = cal.timeline_range;
                                            let removed_source = cal.source_range;
                                            let removed_frames = removed_timeline
                                                .checked_len()
                                                .filter(|&len| len > 0)
                                                .ok_or_else(|| {
                                                    rhythm_error(
                                                        SpeechRhythmErrorCode::InvalidInput,
                                                        "$.candidate_input.pauses",
                                                        format!("停顿 {pause_id} 校准后的裁剪长度无效"),
                                                    )
                                                })?;
                                            let removed_ms = rate.and_then(|rate| {
                                                range_duration_ms(rate, removed_timeline)
                                            });
                                            let target_keep_frames =
                                                original_frames - removed_frames;
                                            let target_keep_ms = match (original_keep_ms, removed_ms) {
                                                (Some(orig), Some(removed)) => {
                                                    orig.checked_sub(removed)
                                                }
                                                _ => None,
                                            };
                                            let mut remaining = Vec::new();
                                            if removed_timeline.start_frame > timeline_range.start_frame {
                                                remaining.push(SpeechFrameRange::new(
                                                    timeline_range.start_frame,
                                                    removed_timeline.start_frame,
                                                ));
                                            }
                                            if removed_timeline.end_frame < timeline_range.end_frame {
                                                remaining.push(SpeechFrameRange::new(
                                                    removed_timeline.end_frame,
                                                    timeline_range.end_frame,
                                                ));
                                            }
                                            let source_margin_before = removed_source
                                                .start_frame
                                                .checked_sub(clip.source_in_frame)
                                                .ok_or_else(|| {
                                                    rhythm_error(
                                                        SpeechRhythmErrorCode::InvalidInput,
                                                        "$.candidate_input.timing.clips",
                                                        "裁剪源区间余量溢出",
                                                    )
                                                })?;
                                            let source_margin_after = clip
                                                .source_out_frame
                                                .checked_sub(removed_source.end_frame)
                                                .ok_or_else(|| {
                                                    rhythm_error(
                                                        SpeechRhythmErrorCode::InvalidInput,
                                                        "$.candidate_input.timing.clips",
                                                        "裁剪源区间余量溢出",
                                                    )
                                                })?;
                                            let timeline_margin_before = removed_timeline
                                                .start_frame
                                                .checked_sub(clip.timeline_start_frame)
                                                .ok_or_else(|| {
                                                    rhythm_error(
                                                        SpeechRhythmErrorCode::InvalidInput,
                                                        "$.candidate_input.timing.clips",
                                                        "裁剪时间线余量溢出",
                                                    )
                                                })?;
                                            let timeline_margin_after = clip
                                                .timeline_end_frame
                                                .checked_sub(removed_timeline.end_frame)
                                                .ok_or_else(|| {
                                                    rhythm_error(
                                                        SpeechRhythmErrorCode::InvalidInput,
                                                        "$.candidate_input.timing.clips",
                                                        "裁剪时间线余量溢出",
                                                    )
                                                })?;
                                            let zero_margin = source_margin_before == 0
                                                || source_margin_after == 0
                                                || timeline_margin_before == 0
                                                || timeline_margin_after == 0;
                                            if zero_margin {
                                                decision_kind = SpeechRhythmDecisionKind::Review;
                                                review_required = true;
                                                reasons.push(SpeechRhythmReasonCode::InsufficientMargin);
                                                explanation = "校准后裁剪区间贴到片段边界，保留原边界待复核"
                                                    .to_string();
                                            } else {
                                                let safe_window = SpeechSafeWindow {
                                                    clip_id: clip_id.clone(),
                                                    source_id: Some(clip.source_id.clone()),
                                                    source_range: removed_source,
                                                    timeline_range: removed_timeline,
                                                    speed: clip.speed,
                                                    roundtrip_exact: true,
                                                    source_margin_before_frames: source_margin_before,
                                                    source_margin_after_frames: source_margin_after,
                                                    timeline_margin_before_frames:
                                                        timeline_margin_before,
                                                    timeline_margin_after_frames:
                                                        timeline_margin_after,
                                                    touches_clip_start: false,
                                                    touches_clip_end: false,
                                                    touches_timeline_start: false,
                                                    touches_timeline_end: false,
                                                    zero_margin: false,
                                                    executable: true,
                                                };
                                                decision_kind = SpeechRhythmDecisionKind::Trim;
                                                decision.decision = decision_kind;
                                                decision.target_keep_frames = target_keep_frames;
                                                decision.target_keep_ms = target_keep_ms;
                                                decision.target_keep_ratio = if original_frames > 0 {
                                                    Some(
                                                        target_keep_frames as f32
                                                            / original_frames as f32,
                                                    )
                                                } else {
                                                    None
                                                };
                                                decision.removed_frames = removed_frames;
                                                decision.removed_ms = removed_ms;
                                                decision.removed_source_range =
                                                    Some(removed_source);
                                                decision.removed_timeline_range =
                                                    Some(removed_timeline);
                                                decision.remaining_timeline_ranges = remaining;
                                                decision.kept_head_frames =
                                                    removed_timeline.start_frame
                                                        - timeline_range.start_frame;
                                                decision.kept_tail_frames =
                                                    timeline_range.end_frame
                                                        - removed_timeline.end_frame;
                                                decision.calibrated = cal.calibrated;
                                                decision.calibration_start_shift_frames =
                                                    cal.start_shift;
                                                decision.calibration_end_shift_frames = cal.end_shift;
                                                decision.safe_window = Some(safe_window);
                                                decision.executable = true;
                                                decision.review_required = false;
                                                reasons.push(trim_reason);
                                                if cal.calibrated {
                                                    reasons.push(SpeechRhythmReasonCode::BoundaryCalibrated);
                                                }
                                                explanation = format!(
                                                    "按 {} 策略与说话人局部停顿分布裁剪冗余停顿 {} 帧（含边界校准={}），已通过源/时间线精确往返与保护集检查",
                                                    strategy.as_str(),
                                                    removed_frames,
                                                    cal.calibrated
                                                );
                                            }
                                        }
                                        Err(CalibrationFailure::ProtectedOverlap) => {
                                            decision_kind = SpeechRhythmDecisionKind::Keep;
                                            decision.protected = true;
                                            reasons.push(SpeechRhythmReasonCode::ProtectedOverlap);
                                            explanation = "裁剪区间会触及锁定/保护/词区间或接缝，保守保留原停顿"
                                                .to_string();
                                        }
                                        Err(CalibrationFailure::InsufficientMargin) => {
                                            decision_kind = SpeechRhythmDecisionKind::Review;
                                            review_required = true;
                                            reasons.push(SpeechRhythmReasonCode::InsufficientMargin);
                                            explanation = "没有满足前后余量的裁剪区间，保留原边界待复核"
                                                .to_string();
                                        }
                                        Err(CalibrationFailure::NoExactBoundary) => {
                                            decision_kind = SpeechRhythmDecisionKind::Review;
                                            review_required = true;
                                            reasons.push(SpeechRhythmReasonCode::NonIntegralRoundtrip);
                                            explanation = "当前倍速下无法在余量内找到精确往返的裁剪边界，保留原边界待复核"
                                                .to_string();
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                reasons.push(SpeechRhythmReasonCode::MissingSpeakerProfile);
                explanation = "缺少显式说话人局部停顿分布，保守保留原停顿".to_string();
            }
        }

        // 未进入 Trim 的分支保持原边界、原目标时长与不可执行状态。
        if decision_kind != SpeechRhythmDecisionKind::Trim {
            decision.decision = decision_kind;
            decision.executable = false;
            decision.review_required = review_required;
            decision.safe_window = None;
            decision.calibrated = false;
            decision.calibration_start_shift_frames = 0;
            decision.calibration_end_shift_frames = 0;
            decision.removed_frames = 0;
            decision.removed_ms = None;
            decision.removed_source_range = None;
            decision.removed_timeline_range = None;
            decision.target_keep_frames = original_frames;
            decision.target_keep_ms = original_keep_ms;
            decision.target_keep_ratio = Some(1.0);
            decision.remaining_timeline_ranges = vec![timeline_range];
            decision.kept_head_frames = 0;
            decision.kept_tail_frames = 0;
        }
        sort_dedup_reasons(&mut reasons);
        decision.reason_codes = reasons;
        decision.explanation = explanation.trim().to_string();
        if decision.explanation.trim().is_empty() {
            decision.explanation = "按节奏策略与安全窗口规则处理".to_string();
        }
        decisions.push(decision);
    }

    // 稳定排序并赋予确定性 ID。
    decisions.sort_by(|a, b| {
        a.timeline_range
            .start_frame
            .cmp(&b.timeline_range.start_frame)
            .then_with(|| a.timeline_range.end_frame.cmp(&b.timeline_range.end_frame))
            .then_with(|| a.pause_id.cmp(&b.pause_id))
            .then_with(|| a.clip_id.cmp(&b.clip_id))
            .then_with(|| a.base_candidate_id.cmp(&b.base_candidate_id))
    });
    for (index, decision) in decisions.iter_mut().enumerate() {
        decision.decision_id = format!("rhythm-{:04}", index + 1);
    }

    let word_candidates: Vec<WordActionCandidate> = base_report
        .candidates
        .iter()
        .filter(|candidate| candidate.pause_id.is_none())
        .cloned()
        .collect();

    let mut removal_ranges: Vec<SpeechFrameRange> = decisions
        .iter()
        .filter(|decision| decision.decision == SpeechRhythmDecisionKind::Trim)
        .filter_map(|decision| decision.removed_timeline_range)
        .collect();
    removal_ranges.sort_by_key(|range| (range.start_frame, range.end_frame));

    let timeline_projection = build_rhythm_projection(timing, &removal_ranges)?;

    let mut anchor_projections = Vec::with_capacity(input.anchors.len());
    for (anchor_index, anchor) in input.anchors.iter().enumerate() {
        let projection = if let Some(parent_range) = anchor.timeline_range {
            let result_ranges = timeline_projection.project_ranges(parent_range);
            let parent_len = parent_range.len();
            let result_len: i64 = result_ranges
                .iter()
                .fold(0i64, |total, range| total.saturating_add(range.len()));
            let removed_overlap = parent_len.saturating_sub(result_len);
            SpeechAnchorProjection {
                anchor_id: anchor.id.clone(),
                kind: anchor.kind,
                parent_range: Some(parent_range),
                parent_ms: None,
                dropped: result_ranges.is_empty(),
                result_ranges,
                result_point_frame: None,
                result_ms: None,
                removed_overlap_frames: removed_overlap,
                duration_shift_frames: removed_overlap,
            }
        } else {
            let at_ms = anchor.at_ms.unwrap_or(0);
            let rate = rate.ok_or_else(|| {
                rhythm_error(
                    SpeechRhythmErrorCode::MissingRate,
                    format!("$.anchors[{anchor_index}].at_ms"),
                    "毫秒音频锚点需要 timing.rate 才能投影",
                )
            })?;
            let parent_frame = cue_frame_at(rate, at_ms);
            let result_point_frame =
                parent_frame.and_then(|frame| timeline_projection.project_point(frame));
            let result_ms = timeline_projection.project_ms(rate, at_ms);
            SpeechAnchorProjection {
                anchor_id: anchor.id.clone(),
                kind: anchor.kind,
                parent_range: None,
                parent_ms: Some(at_ms),
                dropped: result_ms.is_none(),
                result_ranges: Vec::new(),
                result_point_frame,
                result_ms,
                removed_overlap_frames: 0,
                duration_shift_frames: 0,
            }
        };
        anchor_projections.push(projection);
    }

    let mut seam_projections: Vec<SpeechRhythmSeamProjection> = Vec::new();
    let snapshot_join_by_id: HashMap<&str, &SpeechJoin> = snapshot
        .joins
        .iter()
        .map(|join| (join.id.as_str(), join))
        .collect();
    let mut timing_joins: Vec<&super::compile::SpeechJoinTiming> = timing.joins.iter().collect();
    timing_joins.sort_by(|a, b| {
        a.timeline_frame
            .cmp(&b.timeline_frame)
            .then_with(|| a.id.cmp(&b.id))
    });
    for join in timing_joins {
        let result_timeline_frame = timeline_projection.project_point(join.timeline_frame);
        let crosses_adjustment = removal_ranges.iter().any(|range| {
            range.start_frame <= join.timeline_frame && join.timeline_frame < range.end_frame
        });
        let snapshot_join = snapshot_join_by_id.get(join.id.as_str());
        seam_projections.push(SpeechRhythmSeamProjection {
            join_id: join.id.clone(),
            parent_timeline_frame: join.timeline_frame,
            result_timeline_frame,
            crosses_adjustment,
            protected: snapshot_join.is_some_and(|join| join.protected),
            locked: snapshot_join.is_some_and(|join| join.locked),
            dropped: result_timeline_frame.is_none(),
        });
    }

    let mut clip_summaries = Vec::with_capacity(timing.clips.len());
    for clip in &timing.clips {
        let clip_projection = timeline_projection
            .clips
            .iter()
            .find(|projection| projection.clip_id == clip.id);
        let clip_decisions: Vec<&SpeechRhythmDecision> = decisions
            .iter()
            .filter(|decision| decision.clip_id == clip.id)
            .collect();
        let trim_count = clip_decisions
            .iter()
            .filter(|decision| decision.decision == SpeechRhythmDecisionKind::Trim)
            .count();
        let removed_timeline_frames = clip_decisions
            .iter()
            .filter(|decision| decision.decision == SpeechRhythmDecisionKind::Trim)
            .fold(0i64, |total, decision| {
                total.saturating_add(decision.removed_frames)
            });
        let protected_pause_count = clip_decisions
            .iter()
            .filter(|decision| decision.protected)
            .count();
        clip_summaries.push(SpeechRhythmClipSummary {
            clip_id: clip.id.clone(),
            source_id: clip.source_id.clone(),
            speed: clip.speed,
            parent_timeline_range: SpeechFrameRange::new(
                clip.timeline_start_frame,
                clip.timeline_end_frame,
            ),
            parent_source_range: SpeechFrameRange::new(
                clip.source_in_frame,
                clip.source_out_frame,
            ),
            result_timeline_range: clip_projection.and_then(|p| p.result_timeline_range),
            trim_count,
            removed_timeline_frames,
            protected_pause_count,
            result_segment_count: clip_projection.map(|p| p.segments.len()).unwrap_or(0),
        });
    }

    // 汇总与保护集误删核对。
    let mut summary = SpeechRhythmSummary {
        total_pauses: decisions.len(),
        protected_set_false_deletes: 0,
        protected_pause_false_trims: 0,
        execution_performed: false,
        executed_edits: 0,
        swallowed_words: 0,
        restored_pauses: 0,
        candidate_to_execution_deviation: 0,
        projection_anchor_count: anchor_projections.len(),
        dropped_anchor_count: anchor_projections
            .iter()
            .filter(|anchor| anchor.dropped)
            .count(),
        ..SpeechRhythmSummary::default()
    };
    for decision in &decisions {
        match decision.decision {
            SpeechRhythmDecisionKind::Keep => summary.keep_decisions += 1,
            SpeechRhythmDecisionKind::Trim => summary.trim_decisions += 1,
            SpeechRhythmDecisionKind::Review => summary.review_decisions += 1,
        }
        if decision.protected {
            summary.protected_pause_count += 1;
        }
        if decision.locked {
            summary.locked_pause_count += 1;
        }
        if decision.kind == SpeechCandidateKind::DemoPause
            || decision.context == SpeechPauseContextKind::Demo
        {
            summary.demo_pause_count += 1;
        }
        if decision.decision == SpeechRhythmDecisionKind::Trim {
            if decision.calibrated {
                summary.calibrated_trims += 1;
            }
            summary.removed_timeline_frames = summary
                .removed_timeline_frames
                .saturating_add(decision.removed_frames);
            if let Some(range) = decision.removed_source_range {
                summary.removed_source_frames = summary
                    .removed_source_frames
                    .saturating_add(range.len());
            }
            let clip = clip_by_id.get(decision.clip_id.as_str()).copied();
            let crosses_clip = clip.is_none_or(|clip| {
                decision.removed_timeline_range.is_some_and(|range| {
                    range.start_frame < clip.timeline_start_frame
                        || range.end_frame > clip.timeline_end_frame
                }) || decision.removed_source_range.is_some_and(|range| {
                    range.start_frame < clip.source_in_frame
                        || range.end_frame > clip.source_out_frame
                })
            });
            if crosses_clip {
                summary.cross_clip_trims += 1;
            }
            let hits_protected = decision
                .removed_timeline_range
                .is_some_and(|range| overlaps_any(range, &protection.protected_timeline));
            let base_was_protected = decision.protected;
            if hits_protected || base_was_protected {
                summary.protected_set_false_deletes += 1;
                summary.protected_pause_false_trims += 1;
            }
        }
        let mut counted: HashSet<SpeechRhythmReasonCode> = HashSet::new();
        for reason in &decision.reason_codes {
            if counted.insert(*reason) {
                *summary.decisions_by_reason.entry(*reason).or_insert(0) += 1;
            }
        }
    }
    for join in &timing.joins {
        if removal_ranges.iter().any(|range| {
            range.start_frame <= join.timeline_frame && join.timeline_frame < range.end_frame
        }) {
            summary.cross_seam_trims += 1;
        }
    }
    missing_speaker_pause_ids.sort();
    missing_speaker_pause_ids.dedup();
    summary.missing_speaker_profiles = missing_speaker_pause_ids.len();
    summary.missing_speaker_pause_ids = missing_speaker_pause_ids;

    summary.word_candidates = word_candidates.len();
    for candidate in &word_candidates {
        match candidate.decision {
            SpeechCandidateDecision::Keep => summary.word_keep_candidates += 1,
            SpeechCandidateDecision::Delete => {
                summary.word_delete_candidates += 1;
                let hits_protected = candidate.protected
                    || candidate
                        .timeline_range
                        .is_some_and(|range| overlaps_any(range, &protection.protected_timeline));
                if hits_protected {
                    summary.protected_set_false_deletes += 1;
                }
            }
            SpeechCandidateDecision::Review => summary.word_review_candidates += 1,
        }
    }

    Ok(SpeechRhythmPlan {
        schema_version: SPEECH_RHYTHM_SCHEMA_V1.to_string(),
        strategy,
        project_id: base_report.project_id.clone(),
        snapshot_id: base_report.snapshot_id.clone(),
        revision_id: base_report.revision_id.clone(),
        rate,
        decisions,
        word_candidates,
        clip_summaries,
        seam_projections,
        anchor_projections,
        timeline_projection,
        summary,
    })
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

fn validate_no_control_chars(
    value: &str,
    path: &str,
    kind: &str,
    code: SpeechRhythmErrorCode,
) -> Result<(), SpeechRhythmError> {
    if let Some(control) = value.chars().find(|ch| ch.is_control()) {
        return Err(
            rhythm_error(
                code,
                path,
                format!(
                    "{kind} ID 不能包含控制字符（U+{:04X}）：{value:?}",
                    u32::from(control)
                ),
            )
            .with_context(json!({
                "kind": kind,
                "reason": "control_character",
                "codepoint": u32::from(control),
            })),
        );
    }
    Ok(())
}

fn validate_non_empty_trimmed(
    value: &str,
    path: &str,
    code: SpeechRhythmErrorCode,
    kind: &str,
) -> Result<(), SpeechRhythmError> {
    if value.trim().is_empty() {
        return Err(
            rhythm_error(code, path, format!("{kind} ID 不能为空"))
                .with_context(json!({"kind": kind, "reason": "empty_id"})),
        );
    }
    validate_no_control_chars(value, path, kind, code)?;
    if value != value.trim() {
        return Err(
            rhythm_error(code, path, format!("{kind} ID 不能包含首尾空白：{value:?}"))
                .with_context(json!({"kind": kind, "reason": "padded_id"})),
        );
    }
    Ok(())
}

/// 校验候选输入内所有参与规划/输出/投影的显式 ID 不含控制字符（C0/C1/Cc）。
/// 在调用 T13-A 候选生成前执行，避免带换行的 ID 进入计划或纯文本输出。
fn validate_input_identifiers(input: &SpeechCandidateInput) -> Result<(), SpeechRhythmError> {
    let code = SpeechRhythmErrorCode::InvalidInput;
    let check = |value: &str, path: &str, kind: &str| {
        validate_no_control_chars(value, path, kind, code)
    };
    let snapshot = &input.snapshot;
    let timing = &input.timing;
    check(&snapshot.project_id, "$.candidate_input.snapshot.project_id", "project")?;
    check(&snapshot.snapshot_id, "$.candidate_input.snapshot.snapshot_id", "snapshot")?;
    check(&snapshot.revision_id, "$.candidate_input.snapshot.revision_id", "revision")?;
    check(&timing.project_id, "$.candidate_input.timing.project_id", "project")?;
    check(&timing.snapshot_id, "$.candidate_input.timing.snapshot_id", "snapshot")?;
    check(&timing.revision_id, "$.candidate_input.timing.revision_id", "revision")?;
    if let Some(current) = timing.current_revision_id.as_deref() {
        check(
            current,
            "$.candidate_input.timing.current_revision_id",
            "revision",
        )?;
    }
    for (clip_index, clip) in snapshot.clips.iter().enumerate() {
        check(
            &clip.id,
            &format!("$.candidate_input.snapshot.clips[{clip_index}].id"),
            "clip",
        )?;
        for (sentence_index, sentence) in clip.sentences.iter().enumerate() {
            check(
                &sentence.id,
                &format!(
                    "$.candidate_input.snapshot.clips[{clip_index}].sentences[{sentence_index}].id"
                ),
                "sentence",
            )?;
            for (word_index, word) in sentence.words.iter().enumerate() {
                check(
                    &word.id,
                    &format!(
                        "$.candidate_input.snapshot.clips[{clip_index}].sentences[{sentence_index}].words[{word_index}].id"
                    ),
                    "word",
                )?;
            }
        }
    }
    for (index, join) in snapshot.joins.iter().enumerate() {
        check(&join.id, &format!("$.candidate_input.snapshot.joins[{index}].id"), "join")?;
    }
    for (index, shot) in snapshot.shots.iter().enumerate() {
        check(&shot.id, &format!("$.candidate_input.snapshot.shots[{index}].id"), "shot")?;
    }
    for (clip_index, clip) in timing.clips.iter().enumerate() {
        check(
            &clip.id,
            &format!("$.candidate_input.timing.clips[{clip_index}].id"),
            "clip",
        )?;
        check(
            &clip.source_id,
            &format!("$.candidate_input.timing.clips[{clip_index}].source_id"),
            "source",
        )?;
        for (sentence_index, sentence) in clip.sentences.iter().enumerate() {
            check(
                &sentence.id,
                &format!(
                    "$.candidate_input.timing.clips[{clip_index}].sentences[{sentence_index}].id"
                ),
                "sentence",
            )?;
            for (word_index, word) in sentence.words.iter().enumerate() {
                check(
                    &word.id,
                    &format!(
                        "$.candidate_input.timing.clips[{clip_index}].sentences[{sentence_index}].words[{word_index}].id"
                    ),
                    "word",
                )?;
            }
        }
    }
    for (index, join) in timing.joins.iter().enumerate() {
        check(&join.id, &format!("$.candidate_input.timing.joins[{index}].id"), "join")?;
    }
    for (index, shot) in timing.shots.iter().enumerate() {
        check(&shot.id, &format!("$.candidate_input.timing.shots[{index}].id"), "shot")?;
        check(
            &shot.asset_id,
            &format!("$.candidate_input.timing.shots[{index}].asset_id"),
            "source",
        )?;
    }
    for (index, word) in input.words.iter().enumerate() {
        check(&word.id, &format!("$.candidate_input.words[{index}].id"), "word")?;
    }
    for (index, pause) in input.pauses.iter().enumerate() {
        check(&pause.id, &format!("$.candidate_input.pauses[{index}].id"), "pause")?;
        if let Some(sentence_id) = pause.sentence_id.as_deref() {
            check(
                sentence_id,
                &format!("$.candidate_input.pauses[{index}].sentence_id"),
                "sentence",
            )?;
        }
    }
    for (index, demo) in input.recording_demo_ranges.iter().enumerate() {
        check(
            &demo.id,
            &format!("$.candidate_input.recording_demo_ranges[{index}].id"),
            "recording_demo_range",
        )?;
    }
    for (index, range) in input.protected_ranges.iter().enumerate() {
        check(
            &range.id,
            &format!("$.candidate_input.protected_ranges[{index}].id"),
            "protected_range",
        )?;
        for (word_index, word_id) in range.word_ids.iter().enumerate() {
            check(
                word_id,
                &format!("$.candidate_input.protected_ranges[{index}].word_ids[{word_index}]"),
                "word",
            )?;
        }
        for (sentence_index, sentence_id) in range.sentence_ids.iter().enumerate() {
            check(
                sentence_id,
                &format!(
                    "$.candidate_input.protected_ranges[{index}].sentence_ids[{sentence_index}]"
                ),
                "sentence",
            )?;
        }
    }
    Ok(())
}

fn validate_confidence_value(
    value: f32,
    path: &str,
    code: SpeechRhythmErrorCode,
) -> Result<(), SpeechRhythmError> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(
            rhythm_error(code, path, format!("置信度必须为 0..=1 的有限值，实际 {value}"))
                .with_context(json!({"reason": "invalid_confidence", "value": value.to_string()})),
        );
    }
    Ok(())
}

fn validate_ratio_value(
    value: f32,
    path: &str,
    code: SpeechRhythmErrorCode,
) -> Result<(), SpeechRhythmError> {
    if !value.is_finite() || value <= 0.0 || value > 1.0 {
        return Err(
            rhythm_error(
                code,
                path,
                format!("目标保留比例必须在 (0, 1] 且有限，实际 {value}"),
            )
            .with_context(json!({"reason": "invalid_keep_ratio", "value": value.to_string()})),
        );
    }
    Ok(())
}

fn validate_policy(policy: &SpeechRhythmPolicy) -> Result<(), SpeechRhythmError> {
    for (name, value) in [
        ("natural_head_margin_frames", policy.natural_head_margin_frames),
        ("natural_tail_margin_frames", policy.natural_tail_margin_frames),
        ("tight_head_margin_frames", policy.tight_head_margin_frames),
        ("tight_tail_margin_frames", policy.tight_tail_margin_frames),
        ("preserve_head_margin_frames", policy.preserve_head_margin_frames),
        ("preserve_tail_margin_frames", policy.preserve_tail_margin_frames),
    ] {
        if !(0..=MAX_POLICY_MARGIN_FRAMES).contains(&value) {
            return Err(
                rhythm_error(
                    SpeechRhythmErrorCode::InvalidPolicy,
                    format!("$.policy.{name}"),
                    format!("安全余量必须在 0..={MAX_POLICY_MARGIN_FRAMES} 帧内，实际 {value}"),
                )
                .with_context(json!({"field": name, "value": value, "reason": "margin_out_of_range"})),
            );
        }
    }
    if !(1..=MAX_MIN_TRIM_FRAMES).contains(&policy.min_trim_frames) {
        return Err(
            rhythm_error(
                SpeechRhythmErrorCode::InvalidPolicy,
                "$.policy.min_trim_frames",
                format!(
                    "最小裁剪帧数必须在 1..={MAX_MIN_TRIM_FRAMES} 内，实际 {}",
                    policy.min_trim_frames
                ),
            )
            .with_context(json!({
                "field": "min_trim_frames",
                "value": policy.min_trim_frames,
                "reason": "min_trim_out_of_range",
            })),
        );
    }
    if !(0..=MAX_CALIBRATION_SLACK_FRAMES).contains(&policy.calibration_slack_frames) {
        return Err(
            rhythm_error(
                SpeechRhythmErrorCode::InvalidPolicy,
                "$.policy.calibration_slack_frames",
                format!(
                    "边界校准松弛必须在 0..={MAX_CALIBRATION_SLACK_FRAMES} 帧内，实际 {}",
                    policy.calibration_slack_frames
                ),
            )
            .with_context(json!({
                "field": "calibration_slack_frames",
                "value": policy.calibration_slack_frames,
                "reason": "calibration_slack_out_of_range",
            })),
        );
    }
    validate_confidence_value(
        policy.confidence_floor,
        "$.policy.confidence_floor",
        SpeechRhythmErrorCode::InvalidPolicy,
    )?;
    validate_confidence_value(
        policy.adjust_confidence,
        "$.policy.adjust_confidence",
        SpeechRhythmErrorCode::InvalidPolicy,
    )?;
    if policy.confidence_floor > policy.adjust_confidence {
        return Err(
            rhythm_error(
                SpeechRhythmErrorCode::InvalidPolicy,
                "$.policy.confidence_floor",
                format!(
                    "confidence_floor ({}) 不能大于 adjust_confidence ({})",
                    policy.confidence_floor, policy.adjust_confidence
                ),
            )
            .with_context(json!({"reason": "confidence_threshold_order"})),
        );
    }
    Ok(())
}

fn validate_speakers(
    input: &SpeechRhythmInput,
    snapshot: &SpeechSnapshot,
) -> Result<(HashMap<String, ValidatedSpeaker>, HashMap<String, String>), SpeechRhythmError> {
    let mut known_sentences: HashSet<&str> = HashSet::new();
    for clip in &snapshot.clips {
        for sentence in &clip.sentences {
            known_sentences.insert(sentence.id.as_str());
        }
    }
    let mut speakers: HashMap<String, ValidatedSpeaker> = HashMap::new();
    let mut sentence_to_speaker: HashMap<String, String> = HashMap::new();
    for (index, profile) in input.speakers.iter().enumerate() {
        let base_path = format!("$.speakers[{index}]");
        validate_non_empty_trimmed(
            &profile.speaker_id,
            &format!("{base_path}.speaker_id"),
            SpeechRhythmErrorCode::InvalidProfile,
            "speaker",
        )?;
        if speakers.contains_key(&profile.speaker_id) {
            return Err(
                rhythm_error(
                    SpeechRhythmErrorCode::DuplicateId,
                    format!("{base_path}.speaker_id"),
                    format!("说话人 ID 重复：{}", profile.speaker_id),
                )
                .with_context(json!({"kind": "speaker", "id": profile.speaker_id})),
            );
        }
        if profile.median_pause_frames <= 0
            || profile.median_pause_frames > MAX_PROFILE_PAUSE_FRAMES
        {
            return Err(
                rhythm_error(
                    SpeechRhythmErrorCode::InvalidProfile,
                    format!("{base_path}.median_pause_frames"),
                    format!(
                        "median_pause_frames 必须在 1..={MAX_PROFILE_PAUSE_FRAMES} 内，实际 {}",
                        profile.median_pause_frames
                    ),
                )
                .with_context(json!({
                    "field": "median_pause_frames",
                    "value": profile.median_pause_frames,
                })),
            );
        }
        if profile.p90_pause_frames < profile.median_pause_frames
            || profile.p90_pause_frames > MAX_PROFILE_PAUSE_FRAMES
        {
            return Err(
                rhythm_error(
                    SpeechRhythmErrorCode::InvalidProfile,
                    format!("{base_path}.p90_pause_frames"),
                    format!(
                        "p90_pause_frames 必须 >= median_pause_frames 且 <= {MAX_PROFILE_PAUSE_FRAMES}，实际 {}（median {}）",
                        profile.p90_pause_frames, profile.median_pause_frames
                    ),
                )
                .with_context(json!({
                    "field": "p90_pause_frames",
                    "value": profile.p90_pause_frames,
                    "median": profile.median_pause_frames,
                })),
            );
        }
        let min_breath = match profile.min_breath_frames {
            Some(value) => {
                if value < 0 || value > profile.p90_pause_frames {
                    return Err(
                        rhythm_error(
                            SpeechRhythmErrorCode::InvalidProfile,
                            format!("{base_path}.min_breath_frames"),
                            format!(
                                "min_breath_frames 必须在 0..={} 内，实际 {value}",
                                profile.p90_pause_frames
                            ),
                        )
                        .with_context(json!({"field": "min_breath_frames", "value": value})),
                    );
                }
                value
            }
            None => (profile.median_pause_frames / 2).max(1),
        };
        for (field, value) in [
            ("natural_keep_ratio", profile.natural_keep_ratio),
            ("tight_keep_ratio", profile.tight_keep_ratio),
            ("preserve_keep_ratio", profile.preserve_keep_ratio),
        ] {
            if let Some(ratio) = value {
                validate_ratio_value(
                    ratio,
                    &format!("{base_path}.{field}"),
                    SpeechRhythmErrorCode::InvalidProfile,
                )?;
            }
        }
        if let Some(confidence) = profile.confidence {
            validate_confidence_value(
                confidence,
                &format!("{base_path}.confidence"),
                SpeechRhythmErrorCode::InvalidProfile,
            )?;
        }
        let mut seen_local: HashSet<&str> = HashSet::new();
        for (sentence_index, sentence_id) in profile.sentence_ids.iter().enumerate() {
            let path = format!("{base_path}.sentence_ids[{sentence_index}]");
            validate_non_empty_trimmed(
                sentence_id,
                &path,
                SpeechRhythmErrorCode::InvalidProfile,
                "sentence",
            )?;
            if !known_sentences.contains(sentence_id.as_str()) {
                return Err(
                    rhythm_error(
                        SpeechRhythmErrorCode::UnknownSentence,
                        path,
                        format!(
                            "说话人 {} 引用了快照中不存在的句 {sentence_id}",
                            profile.speaker_id
                        ),
                    )
                    .with_context(json!({"kind": "sentence", "id": sentence_id})),
                );
            }
            if !seen_local.insert(sentence_id.as_str()) {
                return Err(
                    rhythm_error(
                        SpeechRhythmErrorCode::DuplicateId,
                        path,
                        format!("说话人 {} 的句 ID 重复：{sentence_id}", profile.speaker_id),
                    )
                    .with_context(json!({"kind": "sentence", "id": sentence_id})),
                );
            }
            if sentence_to_speaker
                .insert(sentence_id.clone(), profile.speaker_id.clone())
                .is_some()
            {
                return Err(
                    rhythm_error(
                        SpeechRhythmErrorCode::DuplicateId,
                        path,
                        format!("句 {sentence_id} 被多个说话人分配"),
                    )
                    .with_context(json!({"kind": "sentence", "id": sentence_id})),
                );
            }
        }
        speakers.insert(
            profile.speaker_id.clone(),
            ValidatedSpeaker {
                profile: profile.clone(),
                min_breath_frames: min_breath,
            },
        );
    }
    Ok((speakers, sentence_to_speaker))
}

fn validate_pause_contexts(
    input: &SpeechRhythmInput,
    speakers: &HashMap<String, ValidatedSpeaker>,
) -> Result<HashMap<String, ValidatedContext>, SpeechRhythmError> {
    let known_pauses: HashSet<&str> = input
        .candidate_input
        .pauses
        .iter()
        .map(|pause| pause.id.as_str())
        .collect();
    let mut contexts: HashMap<String, ValidatedContext> = HashMap::new();
    for (index, context) in input.pause_contexts.iter().enumerate() {
        let base_path = format!("$.pause_contexts[{index}]");
        validate_non_empty_trimmed(
            &context.pause_id,
            &format!("{base_path}.pause_id"),
            SpeechRhythmErrorCode::InvalidInput,
            "pause",
        )?;
        if !known_pauses.contains(context.pause_id.as_str()) {
            return Err(
                rhythm_error(
                    SpeechRhythmErrorCode::UnknownPause,
                    format!("{base_path}.pause_id"),
                    format!("上下文引用了不存在的停顿 {}", context.pause_id),
                )
                .with_context(json!({"kind": "pause", "id": context.pause_id})),
            );
        }
        if contexts.contains_key(&context.pause_id) {
            return Err(
                rhythm_error(
                    SpeechRhythmErrorCode::DuplicateId,
                    format!("{base_path}.pause_id"),
                    format!("停顿 {} 的上下文重复", context.pause_id),
                )
                .with_context(json!({"kind": "pause_context", "id": context.pause_id})),
            );
        }
        if let Some(speaker_id) = context.speaker_id.as_deref() {
            validate_non_empty_trimmed(
                speaker_id,
                &format!("{base_path}.speaker_id"),
                SpeechRhythmErrorCode::InvalidInput,
                "speaker",
            )?;
            if !speakers.contains_key(speaker_id) {
                return Err(
                    rhythm_error(
                        SpeechRhythmErrorCode::UnknownSpeaker,
                        format!("{base_path}.speaker_id"),
                        format!("停顿 {} 引用了未知说话人 {speaker_id}", context.pause_id),
                    )
                    .with_context(json!({"kind": "speaker", "id": speaker_id})),
                );
            }
        }
        if let Some(confidence) = context.confidence {
            validate_confidence_value(
                confidence,
                &format!("{base_path}.confidence"),
                SpeechRhythmErrorCode::InvalidInput,
            )?;
        }
        contexts.insert(
            context.pause_id.clone(),
            ValidatedContext {
                kind: context.kind,
                speaker_id: context.speaker_id.clone(),
                confidence: context.confidence,
            },
        );
    }
    Ok(contexts)
}

fn validate_anchors(
    input: &SpeechRhythmInput,
    rate: Option<Rate>,
    parent_total_frames: i64,
) -> Result<(), SpeechRhythmError> {
    let mut seen: HashSet<&str> = HashSet::new();
    for (index, anchor) in input.anchors.iter().enumerate() {
        let base_path = format!("$.anchors[{index}]");
        validate_non_empty_trimmed(
            &anchor.id,
            &format!("{base_path}.id"),
            SpeechRhythmErrorCode::InvalidAnchor,
            "anchor",
        )?;
        if !seen.insert(anchor.id.as_str()) {
            return Err(
                rhythm_error(
                    SpeechRhythmErrorCode::DuplicateId,
                    format!("{base_path}.id"),
                    format!("锚点 ID 重复：{}", anchor.id),
                )
                .with_context(json!({"kind": "anchor", "id": anchor.id})),
            );
        }
        match (anchor.timeline_range, anchor.at_ms) {
            (Some(range), None) => {
                if range.is_empty()
                    || range.start_frame < 0
                    || range.end_frame > parent_total_frames
                {
                    return Err(
                        rhythm_error(
                            SpeechRhythmErrorCode::InvalidAnchor,
                            format!("{base_path}.timeline_range"),
                            format!(
                                "锚点 {} 的时间线区间 [{}, {}) 无效或超出父时间线 0..{}",
                                anchor.id,
                                range.start_frame,
                                range.end_frame,
                                parent_total_frames
                            ),
                        )
                        .with_context(json!({
                            "kind": "anchor",
                            "id": anchor.id,
                            "parent_total_frames": parent_total_frames,
                            "range": [range.start_frame, range.end_frame],
                        })),
                    );
                }
            }
            (None, Some(at_ms)) => {
                let Some(rate) = rate else {
                    return Err(
                        rhythm_error(
                            SpeechRhythmErrorCode::MissingRate,
                            format!("{base_path}.at_ms"),
                            format!("毫秒锚点 {} 需要 timing.rate 才能投影", anchor.id),
                        )
                        .with_context(json!({
                            "kind": "anchor",
                            "id": anchor.id,
                            "at_ms": at_ms,
                            "reason": "missing_rate",
                        })),
                    );
                };
                if !rate_is_project_representable(rate) {
                    return Err(
                        rhythm_error(
                            SpeechRhythmErrorCode::MissingRate,
                            format!("{base_path}.at_ms"),
                            format!("timing.rate 无效，无法投影毫秒锚点 {}", anchor.id),
                        )
                        .with_context(
                            json!({"kind": "anchor", "id": anchor.id, "reason": "invalid_rate"}),
                        ),
                    );
                }
                let Some(frame) = cue_frame_at(rate, at_ms) else {
                    return Err(
                        rhythm_error(
                            SpeechRhythmErrorCode::InvalidAnchor,
                            format!("{base_path}.at_ms"),
                            format!("毫秒锚点 {}={at_ms}ms 换算溢出", anchor.id),
                        )
                        .with_context(json!({"kind": "anchor", "id": anchor.id, "at_ms": at_ms})),
                    );
                };
                if frame < 0 || frame >= parent_total_frames {
                    return Err(
                        rhythm_error(
                            SpeechRhythmErrorCode::InvalidAnchor,
                            format!("{base_path}.at_ms"),
                            format!(
                                "毫秒锚点 {}={at_ms}ms 落到帧 {frame}，超出父时间线 0..{parent_total_frames}",
                                anchor.id
                            ),
                        )
                        .with_context(json!({
                            "kind": "anchor",
                            "id": anchor.id,
                            "frame": frame,
                            "parent_total_frames": parent_total_frames,
                        })),
                    );
                }
            }
            (Some(_), Some(_)) => {
                return Err(
                    rhythm_error(
                        SpeechRhythmErrorCode::InvalidAnchor,
                        &base_path,
                        format!("锚点 {} 不能同时提供 timeline_range 与 at_ms", anchor.id),
                    )
                    .with_context(json!({
                        "kind": "anchor",
                        "id": anchor.id,
                        "reason": "ambiguous_anchor",
                    })),
                );
            }
            (None, None) => {
                return Err(
                    rhythm_error(
                        SpeechRhythmErrorCode::InvalidAnchor,
                        &base_path,
                        format!("锚点 {} 必须提供 timeline_range 或 at_ms 之一", anchor.id),
                    )
                    .with_context(json!({
                        "kind": "anchor",
                        "id": anchor.id,
                        "reason": "empty_anchor",
                    })),
                );
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Protection / interval collection
// ---------------------------------------------------------------------------

struct ProtectionRanges {
    protected_timeline: Vec<SpeechFrameRange>,
    forbidden_timeline: Vec<SpeechFrameRange>,
    /// 按键为 clip_id：源帧坐标在复用同一素材的不同 clip 实例间不可全局共享，
    /// 锁定 clip/词只禁止其所属实例的源裁剪，不能误伤复用同源区间的其他实例。
    forbidden_source_by_clip: HashMap<String, Vec<SpeechFrameRange>>,
}

impl ProtectionRanges {
    fn forbidden_source_for(&self, clip_id: &str) -> &[SpeechFrameRange] {
        self.forbidden_source_by_clip
            .get(clip_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

fn collect_protection_ranges(
    input: &SpeechRhythmInput,
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
) -> ProtectionRanges {
    let mut protected_timeline: Vec<SpeechFrameRange> = Vec::new();
    let mut forbidden_timeline: Vec<SpeechFrameRange> = Vec::new();
    let mut forbidden_source_by_clip: HashMap<String, Vec<SpeechFrameRange>> = HashMap::new();

    let snapshot_clip_by_id: HashMap<&str, &SpeechClip> = snapshot
        .clips
        .iter()
        .map(|clip| (clip.id.as_str(), clip))
        .collect();
    let mut word_timeline: HashMap<&str, SpeechFrameRange> = HashMap::new();
    let mut word_source: HashMap<&str, (&str, SpeechFrameRange)> = HashMap::new();
    let mut sentence_span: HashMap<&str, SpeechFrameRange> = HashMap::new();
    let mut sentence_source_span: HashMap<&str, (&str, SpeechFrameRange)> = HashMap::new();

    for timing_clip in &timing.clips {
        let mut word_ranges: Vec<SpeechFrameRange> = Vec::new();
        let mut clip_source_blocked: Vec<SpeechFrameRange> = Vec::new();
        for sentence in &timing_clip.sentences {
            let mut span: Option<SpeechFrameRange> = None;
            let mut source_span: Option<SpeechFrameRange> = None;
            for word in &sentence.words {
                let timeline =
                    SpeechFrameRange::new(word.timeline_start_frame, word.timeline_end_frame);
                let source =
                    SpeechFrameRange::new(word.source_start_frame, word.source_end_frame);
                word_timeline.insert(word.id.as_str(), timeline);
                word_source.insert(word.id.as_str(), (timing_clip.id.as_str(), source));
                word_ranges.push(timeline);
                clip_source_blocked.push(source);
                span = Some(match span {
                    Some(existing) => SpeechFrameRange::new(
                        existing.start_frame.min(timeline.start_frame),
                        existing.end_frame.max(timeline.end_frame),
                    ),
                    None => timeline,
                });
                source_span = Some(match source_span {
                    Some(existing) => SpeechFrameRange::new(
                        existing.start_frame.min(source.start_frame),
                        existing.end_frame.max(source.end_frame),
                    ),
                    None => source,
                });
            }
            if let Some(span) = span {
                sentence_span.insert(sentence.id.as_str(), span);
            }
            if let Some(span) = source_span {
                sentence_source_span
                    .insert(sentence.id.as_str(), (timing_clip.id.as_str(), span));
            }
        }
        forbidden_timeline.extend(word_ranges);
        if let Some(snapshot_clip) = snapshot_clip_by_id.get(timing_clip.id.as_str())
            && (snapshot_clip.locked || snapshot_clip.protected)
        {
            let clip_timeline = SpeechFrameRange::new(
                timing_clip.timeline_start_frame,
                timing_clip.timeline_end_frame,
            );
            protected_timeline.push(clip_timeline);
            clip_source_blocked.push(SpeechFrameRange::new(
                timing_clip.source_in_frame,
                timing_clip.source_out_frame,
            ));
        }
        forbidden_source_by_clip.insert(timing_clip.id.clone(), clip_source_blocked);
    }

    // 显式 sentence/word 锁定或保护（按 snapshot 中的选择器映射到 timing 区间）。
    for snapshot_clip in &snapshot.clips {
        for sentence in &snapshot_clip.sentences {
            if sentence.locked || sentence.protected {
                if let Some(span) = sentence_span.get(sentence.id.as_str()) {
                    protected_timeline.push(*span);
                }
                if let Some((clip_id, source_span)) =
                    sentence_source_span.get(sentence.id.as_str())
                    && let Some(blocked) = forbidden_source_by_clip.get_mut(*clip_id)
                {
                    blocked.push(*source_span);
                }
            }
            for word in &sentence.words {
                if word.locked || word.protected {
                    if let Some(range) = word_timeline.get(word.id.as_str()) {
                        protected_timeline.push(*range);
                    }
                    if let Some((clip_id, source_range)) = word_source.get(word.id.as_str())
                        && let Some(blocked) = forbidden_source_by_clip.get_mut(*clip_id)
                    {
                        blocked.push(*source_range);
                    }
                }
            }
        }
    }

    // 显式 protected_ranges：范围 + 选中的词/句。
    for range in &input.candidate_input.protected_ranges {
        if let (Some(start), Some(end)) = (range.timeline_start_frame, range.timeline_end_frame)
            && start < end
        {
            protected_timeline.push(SpeechFrameRange::new(start, end));
        }
        for word_id in &range.word_ids {
            if let Some(span) = word_timeline.get(word_id.as_str()) {
                protected_timeline.push(*span);
            }
            if let Some((clip_id, source_range)) = word_source.get(word_id.as_str())
                && let Some(blocked) = forbidden_source_by_clip.get_mut(*clip_id)
            {
                blocked.push(*source_range);
            }
        }
        for sentence_id in &range.sentence_ids {
            if let Some(span) = sentence_span.get(sentence_id.as_str()) {
                protected_timeline.push(*span);
            }
            if let Some((clip_id, source_span)) = sentence_source_span.get(sentence_id.as_str())
                && let Some(blocked) = forbidden_source_by_clip.get_mut(*clip_id)
            {
                blocked.push(*source_span);
            }
        }
    }

    // 录屏/演示区间。
    for demo in &input.candidate_input.recording_demo_ranges {
        let range = SpeechFrameRange::new(demo.timeline_start_frame, demo.timeline_end_frame);
        if !range.is_empty() {
            protected_timeline.push(range);
        }
    }

    // 接缝点作为禁止裁剪点（避免任何裁剪跨接缝）。
    for join in &timing.joins {
        forbidden_timeline.push(SpeechFrameRange::new(
            join.timeline_frame,
            join.timeline_frame.saturating_add(1),
        ));
    }

    forbidden_timeline.extend(protected_timeline.iter().copied());
    protected_timeline.sort_by_key(|range| (range.start_frame, range.end_frame));
    protected_timeline.dedup();
    forbidden_timeline.sort_by_key(|range| (range.start_frame, range.end_frame));
    forbidden_timeline.dedup();
    for ranges in forbidden_source_by_clip.values_mut() {
        ranges.sort_by_key(|range| (range.start_frame, range.end_frame));
        ranges.dedup();
    }

    ProtectionRanges {
        protected_timeline,
        forbidden_timeline,
        forbidden_source_by_clip,
    }
}

fn overlaps_any(range: SpeechFrameRange, blocked: &[SpeechFrameRange]) -> bool {
    blocked.iter().any(|other| {
        range.start_frame < other.end_frame && other.start_frame < range.end_frame
    })
}

// ---------------------------------------------------------------------------
// Strategy targets
// ---------------------------------------------------------------------------

fn evaluate_target(
    strategy: SpeechRhythmMode,
    context: SpeechPauseContextKind,
    original_frames: i64,
    speaker: &ValidatedSpeaker,
    _policy: &SpeechRhythmPolicy,
) -> TargetOutcome {
    let profile = &speaker.profile;
    let median = profile.median_pause_frames;
    let p90 = profile.p90_pause_frames;
    let min_breath = speaker.min_breath_frames;

    match strategy {
        SpeechRhythmMode::Natural => {
            if original_frames <= p90 {
                return TargetOutcome::Keep(SpeechRhythmReasonCode::WithinRhythmBand);
            }
            let ratio = profile
                .natural_keep_ratio
                .unwrap_or(DEFAULT_NATURAL_KEEP_RATIO);
            let band_cap = ceil_div_mul(median, 6, 5)
                .map(|value| value.min(p90))
                .unwrap_or(p90)
                .max(min_breath);
            let ratio_target = round_ratio(original_frames, ratio);
            let target = ratio_target
                .clamp(min_breath, band_cap.max(min_breath))
                .min(original_frames);
            if target >= original_frames {
                TargetOutcome::Keep(SpeechRhythmReasonCode::WithinRhythmBand)
            } else {
                TargetOutcome::Aim {
                    target_keep_frames: target,
                    trim_reason: SpeechRhythmReasonCode::NaturalRedundantPauseTrim,
                }
            }
        }
        SpeechRhythmMode::Tight => {
            let ratio = profile
                .tight_keep_ratio
                .unwrap_or(DEFAULT_TIGHT_KEEP_RATIO);
            let cap = ceil_div_mul(median, 1, 2)
                .unwrap_or(median)
                .max(min_breath);
            let ratio_target = round_ratio(original_frames, ratio);
            let target = ratio_target
                .clamp(min_breath.min(original_frames), cap.max(min_breath))
                .min(original_frames);
            if original_frames <= min_breath {
                TargetOutcome::Keep(SpeechRhythmReasonCode::WithinMinBreath)
            } else if target >= original_frames {
                TargetOutcome::Keep(SpeechRhythmReasonCode::WithinRhythmThreshold)
            } else {
                TargetOutcome::Aim {
                    target_keep_frames: target,
                    trim_reason: SpeechRhythmReasonCode::TightPauseTrim,
                }
            }
        }
        SpeechRhythmMode::PreserveOriginal => {
            if context == SpeechPauseContextKind::Breath {
                return TargetOutcome::Keep(SpeechRhythmReasonCode::BreathPreserved);
            }
            let extreme_threshold = median
                .saturating_mul(2)
                .max(p90)
                .min(MAX_PROFILE_PAUSE_FRAMES.saturating_mul(2));
            if original_frames <= extreme_threshold {
                return TargetOutcome::Keep(SpeechRhythmReasonCode::PreserveOriginalKept);
            }
            let ratio = profile
                .preserve_keep_ratio
                .unwrap_or(DEFAULT_PRESERVE_KEEP_RATIO);
            let ratio_target = round_ratio(original_frames, ratio);
            let target = ratio_target
                .max(extreme_threshold)
                .max(min_breath)
                .min(original_frames);
            if target >= original_frames {
                TargetOutcome::Keep(SpeechRhythmReasonCode::PreserveOriginalKept)
            } else {
                TargetOutcome::Aim {
                    target_keep_frames: target,
                    trim_reason: SpeechRhythmReasonCode::PreserveExtremeTrim,
                }
            }
        }
    }
}

fn keep_explanation(
    reason: SpeechRhythmReasonCode,
    speaker: &ValidatedSpeaker,
    original_frames: i64,
) -> String {
    let profile = &speaker.profile;
    match reason {
        SpeechRhythmReasonCode::WithinRhythmBand => format!(
            "停顿 {original_frames} 帧未超过说话人局部 P90（{} 帧）与自然节奏区间，保留",
            profile.p90_pause_frames
        ),
        SpeechRhythmReasonCode::WithinMinBreath => format!(
            "停顿 {original_frames} 帧不超过最小换气阈值（{} 帧），紧凑策略也保留",
            speaker.min_breath_frames
        ),
        SpeechRhythmReasonCode::WithinRhythmThreshold => format!(
            "策略目标保留量不小于停顿原长（{original_frames} 帧），无需裁剪，保留原停顿"
        ),
        SpeechRhythmReasonCode::BreathPreserved => "保留原节奏策略不裁剪换气停顿".to_string(),
        SpeechRhythmReasonCode::PreserveOriginalKept => format!(
            "停顿 {original_frames} 帧未达到明确冗余/故障阈值（max(P90, 2*中位)），保留原节奏"
        ),
        _ => "按局部停顿分布保留原停顿".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Boundary calibration
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn calibrate_boundaries(
    clip: &SpeechClipTiming,
    pause_timeline: SpeechFrameRange,
    pause_source: SpeechFrameRange,
    ideal_start: i64,
    ideal_end: i64,
    head_margin: i64,
    tail_margin: i64,
    min_trim_frames: i64,
    slack: i64,
    forbidden_timeline: &[SpeechFrameRange],
    forbidden_source: &[SpeechFrameRange],
) -> Result<Calibration, CalibrationFailure> {
    let mut deltas: Vec<i64> = Vec::new();
    for delta in 0..=slack {
        if delta == 0 {
            deltas.push(0);
        } else {
            deltas.push(-delta);
            deltas.push(delta);
        }
    }
    let mut saw_geometric = false;
    let mut saw_protected_block = false;
    let mut best: Option<(i64, i64, i64, i64, Calibration)> = None;

    for start_delta in &deltas {
        let Some(start) = ideal_start.checked_add(*start_delta) else {
            continue;
        };
        if start < pause_timeline.start_frame.saturating_add(head_margin) {
            continue;
        }
        for end_delta in &deltas {
            let Some(end) = ideal_end.checked_add(*end_delta) else {
                continue;
            };
            if end > pause_timeline.end_frame.saturating_sub(tail_margin) {
                continue;
            }
            if end <= start || end - start < min_trim_frames.max(1) {
                continue;
            }
            saw_geometric = true;
            let candidate_timeline = SpeechFrameRange::new(start, end);
            if overlaps_any(candidate_timeline, forbidden_timeline) {
                saw_protected_block = true;
                continue;
            }
            let Some(source_start) = map_timeline_boundary(clip, start) else {
                continue;
            };
            let Some(source_end) = map_timeline_boundary(clip, end) else {
                continue;
            };
            let candidate_source = SpeechFrameRange::new(source_start, source_end);
            if candidate_source.is_empty()
                || source_start < clip.source_in_frame
                || source_end > clip.source_out_frame
                || !pause_source.contains_range(candidate_source)
            {
                continue;
            }
            if overlaps_any(candidate_source, forbidden_source) {
                saw_protected_block = true;
                continue;
            }
            let cost = start_delta.abs().saturating_add(end_delta.abs());
            let del_len = candidate_timeline.len();
            let calibration = Calibration {
                timeline_range: candidate_timeline,
                source_range: candidate_source,
                calibrated: start != ideal_start || end != ideal_end,
                start_shift: start - ideal_start,
                end_shift: end - ideal_end,
            };
            let key = (cost, del_len, start, end);
            let replace = match &best {
                None => true,
                Some((best_cost, best_len, best_start, best_end, _)) => {
                    key < (*best_cost, *best_len, *best_start, *best_end)
                }
            };
            if replace {
                best = Some((key.0, key.1, key.2, key.3, calibration));
            }
        }
    }
    if let Some((_, _, _, _, calibration)) = best {
        return Ok(calibration);
    }
    if saw_protected_block {
        Err(CalibrationFailure::ProtectedOverlap)
    } else if saw_geometric {
        Err(CalibrationFailure::NoExactBoundary)
    } else {
        Err(CalibrationFailure::InsufficientMargin)
    }
}

fn map_timeline_boundary(clip: &SpeechClipTiming, timeline_frame: i64) -> Option<i64> {
    let timeline_offset = timeline_frame.checked_sub(clip.timeline_start_frame)?;
    if timeline_offset < 0 {
        return None;
    }
    let source_offset = checked_source_offset_for_timeline(timeline_offset, clip.speed)?;
    let back = checked_timeline_offset_for_source(source_offset, clip.speed)?;
    if back != timeline_offset {
        return None;
    }
    clip.source_in_frame.checked_add(source_offset)
}

// ---------------------------------------------------------------------------
// Projection build (same no-insertion SpanMap semantics as T29-B)
// ---------------------------------------------------------------------------

fn build_rhythm_projection(
    timing: &SpeechTimingSnapshot,
    removals: &[SpeechFrameRange],
) -> Result<SpeechTimelineProjection, SpeechRhythmError> {
    let parent_total_frames = timing
        .clips
        .last()
        .map(|clip| clip.timeline_end_frame)
        .unwrap_or(0);
    let mut sorted = removals.to_vec();
    sorted.sort_by_key(|range| (range.start_frame, range.end_frame));
    let mut merged: Vec<SpeechFrameRange> = Vec::new();
    for range in sorted {
        if range.is_empty() {
            continue;
        }
        if range.start_frame < 0 || range.end_frame > parent_total_frames {
            return Err(rhythm_error(
                SpeechRhythmErrorCode::InvalidInput,
                "$.timeline_projection",
                format!(
                    "裁剪区间 [{}, {}) 超出父时间线 0..{parent_total_frames}",
                    range.start_frame, range.end_frame
                ),
            ));
        }
        if let Some(last) = merged.last_mut()
            && range.start_frame <= last.end_frame
        {
            last.end_frame = last.end_frame.max(range.end_frame);
        } else {
            merged.push(range);
        }
    }

    let mut span_maps: Vec<SpeechSpanMap> = Vec::new();
    let mut parent_cursor = 0i64;
    let mut result_cursor = 0i64;
    for removal in &merged {
        if removal.start_frame > parent_cursor {
            let len = removal.start_frame - parent_cursor;
            let result_end = result_cursor.checked_add(len).ok_or_else(|| {
                rhythm_error(
                    SpeechRhythmErrorCode::InvalidInput,
                    "$.timeline_projection",
                    "结果时间线溢出",
                )
            })?;
            span_maps.push(SpeechSpanMap {
                parent_range: SpeechFrameRange::new(parent_cursor, removal.start_frame),
                result_range: SpeechFrameRange::new(result_cursor, result_end),
            });
            result_cursor = result_end;
        }
        parent_cursor = removal.end_frame;
    }
    if parent_cursor < parent_total_frames {
        let len = parent_total_frames - parent_cursor;
        let result_end = result_cursor.checked_add(len).ok_or_else(|| {
            rhythm_error(
                SpeechRhythmErrorCode::InvalidInput,
                "$.timeline_projection",
                "结果时间线溢出",
            )
        })?;
        span_maps.push(SpeechSpanMap {
            parent_range: SpeechFrameRange::new(parent_cursor, parent_total_frames),
            result_range: SpeechFrameRange::new(result_cursor, result_end),
        });
        result_cursor = result_end;
    }

    let mut clips: Vec<SpeechClipProjection> = Vec::with_capacity(timing.clips.len());
    for clip in &timing.clips {
        let parent_timeline =
            SpeechFrameRange::new(clip.timeline_start_frame, clip.timeline_end_frame);
        let parent_source = SpeechFrameRange::new(clip.source_in_frame, clip.source_out_frame);
        let mut segments: Vec<SpeechClipSegment> = Vec::new();
        for span in &span_maps {
            let start = clip.timeline_start_frame.max(span.parent_range.start_frame);
            let end = clip.timeline_end_frame.min(span.parent_range.end_frame);
            if start >= end {
                continue;
            }
            let parent_offset_start = start
                .checked_sub(span.parent_range.start_frame)
                .ok_or_else(|| {
                    rhythm_error(
                        SpeechRhythmErrorCode::InvalidInput,
                        "$.timeline_projection",
                        "投影偏移溢出",
                    )
                })?;
            let parent_offset_end = end
                .checked_sub(span.parent_range.start_frame)
                .ok_or_else(|| {
                    rhythm_error(
                        SpeechRhythmErrorCode::InvalidInput,
                        "$.timeline_projection",
                        "投影偏移溢出",
                    )
                })?;
            let result_start = span
                .result_range
                .start_frame
                .checked_add(parent_offset_start)
                .ok_or_else(|| {
                    rhythm_error(
                        SpeechRhythmErrorCode::InvalidInput,
                        "$.timeline_projection",
                        "投影结果溢出",
                    )
                })?;
            let result_end = span
                .result_range
                .start_frame
                .checked_add(parent_offset_end)
                .ok_or_else(|| {
                    rhythm_error(
                        SpeechRhythmErrorCode::InvalidInput,
                        "$.timeline_projection",
                        "投影结果溢出",
                    )
                })?;
            let source_range = if start == clip.timeline_start_frame
                && end == clip.timeline_end_frame
            {
                parent_source
            } else {
                let start_offset = start
                    .checked_sub(clip.timeline_start_frame)
                    .ok_or_else(|| {
                        rhythm_error(
                            SpeechRhythmErrorCode::InvalidInput,
                            "$.timeline_projection",
                            "投影源区间溢出",
                        )
                    })?;
                let end_offset = end
                    .checked_sub(clip.timeline_start_frame)
                    .ok_or_else(|| {
                        rhythm_error(
                            SpeechRhythmErrorCode::InvalidInput,
                            "$.timeline_projection",
                            "投影源区间溢出",
                        )
                    })?;
                let source_start_offset =
                    checked_source_offset_for_timeline(start_offset, clip.speed).ok_or_else(|| {
                        rhythm_error(
                            SpeechRhythmErrorCode::InvalidInput,
                            "$.timeline_projection",
                            "投影源区间取整溢出",
                        )
                    })?;
                let source_end_offset =
                    checked_source_offset_for_timeline(end_offset, clip.speed).ok_or_else(|| {
                        rhythm_error(
                            SpeechRhythmErrorCode::InvalidInput,
                            "$.timeline_projection",
                            "投影源区间取整溢出",
                        )
                    })?;
                let raw_start = clip
                    .source_in_frame
                    .checked_add(source_start_offset)
                    .ok_or_else(|| {
                        rhythm_error(
                            SpeechRhythmErrorCode::InvalidInput,
                            "$.timeline_projection",
                            "投影源区间溢出",
                        )
                    })?;
                let raw_end = clip
                    .source_in_frame
                    .checked_add(source_end_offset)
                    .ok_or_else(|| {
                        rhythm_error(
                            SpeechRhythmErrorCode::InvalidInput,
                            "$.timeline_projection",
                            "投影源区间溢出",
                        )
                    })?;
                let source_start = raw_start.clamp(clip.source_in_frame, clip.source_out_frame);
                let source_end = raw_end.clamp(source_start, clip.source_out_frame);
                SpeechFrameRange::new(source_start, source_end)
            };
            if source_range.is_empty() {
                continue;
            }
            segments.push(SpeechClipSegment {
                source_range,
                parent_timeline_range: SpeechFrameRange::new(start, end),
                result_timeline_range: SpeechFrameRange::new(result_start, result_end),
                speed: clip.speed,
            });
        }
        let result_timeline_range = if segments.is_empty() {
            None
        } else {
            let first = segments
                .iter()
                .map(|segment| segment.result_timeline_range.start_frame)
                .min()
                .unwrap_or(0);
            let last = segments
                .iter()
                .map(|segment| segment.result_timeline_range.end_frame)
                .max()
                .unwrap_or(0);
            Some(SpeechFrameRange::new(first, last))
        };
        clips.push(SpeechClipProjection {
            clip_id: clip.id.clone(),
            source_id: clip.source_id.clone(),
            speed: clip.speed,
            parent_timeline_range: parent_timeline,
            parent_source_range: parent_source,
            segments,
            result_timeline_range,
        });
    }

    Ok(SpeechTimelineProjection {
        parent_total_frames,
        result_total_frames: result_cursor,
        parent_removed_ranges: merged,
        span_maps,
        inserted_segments: Vec::new(),
        clips,
    })
}

// ---------------------------------------------------------------------------
// Small deterministic math / message helpers
// ---------------------------------------------------------------------------

fn rhythm_confidence_level(score: f32) -> SpeechConfidenceLevel {
    if score >= 0.85 {
        SpeechConfidenceLevel::High
    } else if score >= 0.65 {
        SpeechConfidenceLevel::Medium
    } else {
        SpeechConfidenceLevel::Low
    }
}

fn sort_dedup_reasons(reasons: &mut Vec<SpeechRhythmReasonCode>) {
    reasons.sort();
    reasons.dedup();
}

/// 纯文本输出兜底：即使用户手工构造/反序列化出带控制字符的字段，也不允许
/// 伪造新行或注入终端控制序列；换行/回车/制表转为可见转义，其余控制字符
/// 输出 `\u{...}`。
fn escape_text_field(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if control.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", u32::from(control));
            }
            other => out.push(other),
        }
    }
    out
}

fn round_ratio(frames: i64, ratio: f32) -> i64 {
    if frames <= 0 || !ratio.is_finite() || ratio <= 0.0 {
        return 0;
    }
    let value = (frames as f64 * f64::from(ratio)).round();
    if !value.is_finite() || value <= 0.0 {
        0
    } else if value >= i64::MAX as f64 {
        i64::MAX
    } else {
        value as i64
    }
}

fn ceil_div_mul(value: i64, num: i64, den: i64) -> Option<i64> {
    if value < 0 || num < 0 || den <= 0 {
        return None;
    }
    let numerator = i128::from(value).checked_mul(i128::from(num))?;
    let adjusted = numerator.checked_add(i128::from(den) - 1)?;
    i64::try_from(adjusted / i128::from(den)).ok()
}

fn rate_is_project_representable(rate: Rate) -> bool {
    if rate.num == 0 || rate.den == 0 {
        return false;
    }
    let (mut a, mut b) = (rate.num, rate.den);
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    let (num, den) = (rate.num / a, rate.den / a);
    matches!(
        (num, den),
        (1..=120, 1) | (24000 | 30000 | 60000 | 120000, 1001)
    )
}

fn checked_round_f64_to_i64(value: f64) -> Option<i64> {
    const I64_MIN_AS_F64: f64 = -9_223_372_036_854_775_808.0;
    const I64_MAX_EXCLUSIVE_AS_F64: f64 = 9_223_372_036_854_775_808.0;
    if !value.is_finite() {
        return None;
    }
    let rounded = value.round();
    if !rounded.is_finite()
        || rounded < I64_MIN_AS_F64
        || rounded >= I64_MAX_EXCLUSIVE_AS_F64
    {
        return None;
    }
    Some(rounded as i64)
}

fn checked_timeline_offset_for_source(source_offset: i64, speed: f32) -> Option<i64> {
    if !speed.is_finite() || speed <= 0.0 {
        return None;
    }
    if (speed - 1.0).abs() < 1e-4 {
        return Some(source_offset);
    }
    checked_round_f64_to_i64(source_offset as f64 / f64::from(speed))
}

fn checked_source_offset_for_timeline(timeline_offset: i64, speed: f32) -> Option<i64> {
    if !speed.is_finite() || speed <= 0.0 {
        return None;
    }
    if (speed - 1.0).abs() < 1e-4 {
        return Some(timeline_offset);
    }
    checked_round_f64_to_i64(timeline_offset as f64 * f64::from(speed))
}

fn cue_frame_at(rate: Rate, time: u32) -> Option<i64> {
    if !rate_is_project_representable(rate) {
        return None;
    }
    let numerator = (2i128 * i128::from(time) + 1) * i128::from(rate.num) - 1;
    let denominator = 2000i128 * i128::from(rate.den);
    i64::try_from(numerator / denominator).ok()
}

fn frame_to_ms(rate: Rate, frame: i64) -> Option<u32> {
    if !rate_is_project_representable(rate) || frame < 0 {
        return None;
    }
    let n = i128::from(rate.num);
    let value = (i128::from(frame) * 1000 * i128::from(rate.den) + n / 2) / n;
    u32::try_from(value).ok()
}

fn range_duration_ms(rate: Rate, range: SpeechFrameRange) -> Option<u32> {
    if range.is_empty() {
        return None;
    }
    let start = frame_to_ms(rate, range.start_frame)?;
    let end = frame_to_ms(rate, range.end_frame)?;
    end.checked_sub(start)
}
