//! T13-A：中文口播取舍候选生成（纯契约层）。
//!
//! 本轮只做**候选生成**：接收调用者显式传入的只读
//! [`SpeechCandidateInput`]（T29 的 [`SpeechSnapshot`] + [`SpeechTimingSnapshot`]、
//! 词文本/置信度/角色提示、停顿窗口、录屏演示区间、显式保护区），输出可解释的
//! [`SpeechCandidateReport`]。本模块：
//! - 不读取真实转写、音频模型、外部 API 或项目存储；
//! - 不修改输入，不执行任何编辑，不接入 API/Pi/MCP/Store；
//! - 不实现 T13-B 的三种节奏策略（`tight`/`preserve_original` 返回
//!   `unsupported_mode`，只有自然模式 `natural` 可用）；
//! - 输出重录、强调、语气词/口头禅、数字纠错、演示停顿等类别的保留/删除/复核
//!   候选，带词句 ID、源/时间线帧区间、理由码、置信度、保护标记与安全窗口；
//! - 自然模式默认低置信保留；保护词、否定、数字、修正后金额、强调重复、录屏
//!   上下文与锁定/保护区永远不会生成删除候选；
//! - 安全窗口复用 T29-B 的帧取整与倍速往返规则（`round(source_offset / speed)`
//!   与 `round(timeline_offset * speed)`），无余量/贴边/变速边界不越界，输出
//!   `safe_window = None` 并保留或转人工复核；
//! - 提供纯转换辅助 [`WordActionCandidate::to_remove_words_edit`] 与
//!   [`SpeechCandidateReport::to_remove_words_request`]，只把决策为 `delete` 且带
//!   可执行安全窗口的词级候选转为 T29 `remove_words` 请求，不提交/执行；
//! - 报告中的 `executed_edits`、`swallowed_words`、`restored_pauses` 与
//!   `candidate_to_execution_deviation` 恒为 0：本轮没有真实执行层，不做音频
//!   吞字/恢复停顿测量，也不把这些候选级统计冒充实测听感。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::time::Rate;

use super::compile::{
    SpeechClipTiming, SpeechFrameRange, SpeechTimingSnapshot,
};
use super::edit_ir::{
    SPEECH_EDIT_SCHEMA_V1, SpeechClip, SpeechEdit, SpeechEditRequest, SpeechSnapshot,
};

/// Report schema identifier for the T13-A candidate-only layer.
pub const SPEECH_CANDIDATES_SCHEMA_V1: &str = "cutline.speech.candidates.v1";

const MIN_SPEED: f32 = 0.25;
const MAX_SPEED: f32 = 4.0;
const MAX_CLIPS: usize = 256;
const MAX_TRACKS: usize = 32;
const MAX_SECONDS: i64 = 1800;

/// Natural mode is the default; delete candidates require at least this score.
const DELETE_CONFIDENCE_THRESHOLD: f32 = 0.85;
/// Below this score a candidate is kept rather than sent to review.
const KEEP_CONFIDENCE_THRESHOLD: f32 = 0.65;
const EVIDENCE_MAX_CHARS: usize = 80;

const HESITATION_FILLERS: &[&str] = &["嗯", "呃", "额", "唔", "呣", "哼", "啊"];
const STRONG_FILLER_PHRASES: &[&str] = &[
    "就是说",
    "怎么说呢",
    "然后呢",
    "这个呢",
    "那个呢",
    "嗯哼",
    "呃那个",
    "嗯那个",
];
const AMBIGUOUS_FILLERS: &[&str] = &["这个", "那个", "然后", "其实", "就是"];
const RESPONSE_TONE_TOKENS: &[&str] = &["嗯", "啊", "哦", "噢", "哎", "唉", "嘿", "哈"];
const PARTICLE_TONE_TOKENS: &[&str] = &["啊", "哦", "噢", "呢", "吧", "嘛", "呀", "哇"];
const EMPHASIS_WORDS: &[&str] = &[
    "真的",
    "确实",
    "非常",
    "特别",
    "一定",
    "绝对",
    "实在",
    "很",
    "太",
    "超级",
    "极其",
    "当然",
    "必须",
    "千万",
    "万万",
    "永远",
];
const NEGATION_SINGLE_TOKENS: &[&str] = &["不", "没", "别", "未", "无", "非"];
/// Lexicalized words containing a negation character which are not negations.
const NON_NEGATION_WORDS: &[&str] = &[
    "不错", "不少", "不断", "不久", "不仅", "不但", "不只", "不过", "不管", "不论",
    "不妨", "不料", "不禁", "不单", "不免", "不由得", "不知不觉", "不同", "不时",
    "不已", "不堪", "不远万里",
    "没错", "没关系", "没事", "没准", "没准儿", "没意思", "没劲",
    "别人", "别的", "别处", "别样", "别致", "别扭", "别称", "别离", "别针", "别名",
    "别具", "别开", "别出", "别号", "别院",
    "未来",
];
const NEGATION_PHRASES: &[&str] = &[
    "无法", "无须", "无需", "无效", "无关", "无条件", "无意义", "无限制", "无必要",
    "无能力", "无资格", "无权限", "无可", "无从", "无故", "无端",
    "并非", "而非", "绝非",
];
/// Controlled prefixes for compound negation tokens (e.g. 无法理解/并非如此/
/// 无关紧要/无效操作/从来不/从未/绝非如此/并不是). Excludes lexicalized
/// non-negations such as 非常/无论/无奈/无数/未来/不错/别人.
const NEGATION_PREFIXES: &[&str] = &[
    "无法", "无关", "无效", "无须", "无需", "无从", "无可", "无故", "无端",
    "并非", "绝非", "而非", "并不", "并没", "并未", "并无",
    "从来不", "从不", "从未", "决不", "绝不", "毫不",
];
const CORRECTION_MARKERS: &[&str] = &[
    "不对",
    "错了",
    "错",
    "而是",
    "而非",
    "改成",
    "改为",
    "应该是",
    "应为",
    "纠正",
    "准确",
    "准确说",
    "其实是",
    "重新说",
    "说错",
    "不是",
];
const CORRECTIVE_MARKERS: &[&str] = &[
    "不对",
    "错了",
    "错",
    "而是",
    "而非",
    "改成",
    "改为",
    "应该是",
    "应为",
    "纠正",
    "准确",
    "准确说",
    "其实是",
    "重新说",
    "说错",
];
const DEMO_KEYWORDS: &[&str] = &["演示", "录屏", "屏幕"];
const NUMBER_CHARS: &[char] = &[
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '零', '〇', '一', '二', '三', '四',
    '五', '六', '七', '八', '九', '十', '百', '千', '万', '亿', '两', '半', '第', '点',
    '.', ',', '%', '％', '¥', '$', '￥', '负', '正', '之', '钟', '钱', '毛', '美', '元',
    '块', '角', '分', '比', '个', '位', '条', '张', '件', '套', '种', '层', '份', '成',
    '折', '斤', '米', '秒', '岁', '天', '周', '年', '月', '日', '次', '倍', '度', '号',
    '组', '排', '对', '双', '台', '只', '本', '页', '首', '段', '节', '章', '小', '时',
    '公', '克', '里', '人', '民', '币', '吨', '升', '毫', '厘', '寸', '尺', '丈', '亩',
    '约', '-', '+',
];
const NUMBER_UNIT_TOKENS: &[&str] = &[
    "元", "块", "角", "分", "钱", "毛", "万元", "亿元", "美元", "人民币", "欧元",
    "港币", "日元", "英镑", "澳元", "加元", "韩元", "卢布", "法郎", "%", "％",
    "百分比", "年", "月", "日", "天", "周", "个", "位", "条", "张", "件", "套", "种",
    "层", "份", "成", "折", "倍", "次", "秒", "分钟", "毫秒", "小时", "公斤", "千克",
    "克", "毫克", "斤", "吨", "升", "毫升", "公升", "米", "公里", "千米", "厘米",
    "毫米", "微米", "平方米", "立方米", "平方", "立方", "摄氏度", "华氏度", "英寸",
    "英尺", "英里", "海里", "磅", "盎司", "加仑", "公顷", "亩", "瓦", "千瓦", "兆瓦",
    "兆", "赫兹", "千赫", "兆赫", "欧", "欧姆", "伏", "伏特", "安", "安培", "帕",
    "千帕", "兆帕", "卡", "千卡", "大卡", "焦", "焦耳", "kg", "g", "mg", "km", "m",
    "cm", "mm", "ml", "l", "ms", "s", "h", "fps", "hz", "khz", "mhz", "w", "kw",
    "lb", "lbs", "oz", "ft", "in", "yd", "mi", "gal", "ha",
];
/// Conservative unit/currency/measure suffix markers. When a token contains a
/// number core plus one of these markers it is treated as a number/quantity
/// even if its full spelling is not in the whitelist above.
const NUMBER_UNIT_MARKERS: &[&str] = &[
    "平方米", "立方米", "平方公里", "平方英尺", "平方英寸", "平方英里", "平方", "立方",
    "摄氏度", "华氏度", "℃", "℉", "英寸", "英尺", "英里", "海里", "码", "磅", "盎司",
    "加仑", "品脱", "夸脱", "公顷", "亩", "英亩",
    "千瓦时", "千瓦", "兆瓦", "瓦", "千赫", "兆赫", "赫兹", "欧姆", "欧元", "港币",
    "日元", "英镑", "美元", "人民币", "澳元", "加元", "韩元", "卢布", "法郎",
    "卡路里", "千卡", "大卡", "焦耳", "焦", "公斤", "千克", "毫克", "克", "斤", "吨",
    "毫升", "公升", "升", "公里", "千米", "厘米", "毫米", "微米", "米", "寸", "尺",
    "丈", "里", "小时", "分钟", "毫秒", "微秒", "秒", "年", "月", "日", "天", "周",
    "岁", "度", "倍", "次", "元", "块", "毛", "角", "分", "钱", "个", "位", "条",
    "张", "件", "套", "种", "层", "份", "成", "折", "号", "组", "排", "双", "对",
    "台", "只", "本", "页", "首", "段", "节", "章", "伏特", "安培", "千帕", "兆帕",
    "焦耳", "卡", "%", "％",
    "kg", "mg", "g", "km", "cm", "mm", "ml", "ms", "us", "s", "h", "fps", "hz",
    "khz", "mhz", "kw", "mw", "w", "ohm", "lb", "lbs", "oz", "ft", "in", "yd", "mi",
    "gal", "ha", "°c", "°f",
];

// ---------------------------------------------------------------------------
// Public input types
// ---------------------------------------------------------------------------

/// Rhythm strategy selector. Only [`SpeechRhythmMode::Natural`] is implemented in
/// T13-A; the other T13-B modes are reserved and rejected with a structured
/// `unsupported_mode` error instead of being silently treated as natural.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechRhythmMode {
    #[default]
    Natural,
    Tight,
    PreserveOriginal,
}

impl SpeechRhythmMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Natural => "natural",
            Self::Tight => "tight",
            Self::PreserveOriginal => "preserve_original",
        }
    }
}

/// Explicit caller-supplied role/hint for one word. Hints can add protection or
/// evidence, but never override structural/textual protection rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechWordRole {
    Disfluency,
    Filler,
    Emphasis,
    Number,
    Negation,
    Restatement,
    Correction,
    Demo,
    Protected,
    Tone,
    Uncertain,
}

/// Caller-supplied surface text, confidence and hints for one snapshot word.
/// The structural timing/ranges still come from [`SpeechTimingSnapshot`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechCandidateWord {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<SpeechWordRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_hint: Option<bool>,
}

/// Explicit pause/silence window in timeline coordinates (and optionally source
/// coordinates; when omitted they are derived with T29 rounding rules).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechPauseWindow {
    pub id: String,
    pub timeline_start_frame: i64,
    pub timeline_end_frame: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_start_frame: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_end_frame: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    #[serde(default)]
    pub protected: bool,
    #[serde(default)]
    pub demo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sentence_id: Option<String>,
}

/// Explicit screen-recording/demo operation interval. Words and pauses which
/// overlap it are protected from deletion; the operation marker must survive.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechRecordingDemoRange {
    pub id: String,
    pub timeline_start_frame: i64,
    pub timeline_end_frame: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Explicit protected/locked selector: timeline range, word IDs, sentence IDs,
/// or any combination. At least one selector must be present.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechProtectedRange {
    pub id: String,
    #[serde(default)]
    pub locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub word_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sentence_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline_start_frame: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline_end_frame: Option<i64>,
}

/// Explicit input for T13-A candidate generation. The snapshot/timing pair is
/// the same contract used by T29-A/T29-B, so delete candidates can be converted
/// back into a valid `cutline.speech.v1` request without reading a project.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechCandidateInput {
    pub snapshot: SpeechSnapshot,
    pub timing: SpeechTimingSnapshot,
    #[serde(default)]
    pub words: Vec<SpeechCandidateWord>,
    #[serde(default)]
    pub pauses: Vec<SpeechPauseWindow>,
    #[serde(default)]
    pub recording_demo_ranges: Vec<SpeechRecordingDemoRange>,
    #[serde(default)]
    pub protected_ranges: Vec<SpeechProtectedRange>,
    #[serde(default)]
    pub mode: SpeechRhythmMode,
}

// ---------------------------------------------------------------------------
// Public output types
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechCandidateDecision {
    Keep,
    Delete,
    Review,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechCandidateAction {
    KeepWord,
    RemoveWords,
    PauseTrim,
    KeepPause,
    Review,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechCandidateKind {
    Restatement,
    Emphasis,
    Filler,
    Tone,
    Number,
    NumberCorrection,
    Negation,
    DemoPause,
    DemoContext,
    Pause,
    Protection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechReasonCode {
    RestatementIncomplete,
    RestatementDuplicate,
    RestatementProtected,
    FinalCompleteRestatement,
    EmphasisRepeat,
    EmphasisMarked,
    FillerCandidate,
    FillerHesitation,
    ToneResponseProtected,
    ToneParticleProtected,
    NegationProtected,
    NumberProtected,
    CorrectedAmountProtected,
    SupersededAmountProtected,
    CorrectionMarkerProtected,
    CorrectionRelationProtected,
    DemoPauseProtected,
    DemoContextProtected,
    RecordingOperationProtected,
    LockedProtected,
    SnapshotProtected,
    ExplicitRangeProtected,
    ProtectedContext,
    LowConfidence,
    AmbiguousContext,
    RedundantPause,
    NoSourceMargin,
    EdgeZeroMargin,
    SpeedBoundary,
    SafeWindowUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechProtectionReason {
    Locked,
    Protected,
    ExplicitRange,
    Negation,
    Number,
    SupersededAmount,
    CorrectedAmount,
    CorrectionMarker,
    CorrectionRelation,
    Emphasis,
    DemoContext,
    DemoPause,
    ToneResponse,
    ToneParticle,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeechProtection {
    pub reason: SpeechProtectionReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    pub locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechConfidenceLevel {
    High,
    Medium,
    Low,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeechConfidence {
    pub score: f32,
    pub level: SpeechConfidenceLevel,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeechEvidence {
    pub snippet: String,
    pub truncated: bool,
}

/// Executable deletion window in source and parent-timeline frames. `Some` is
/// emitted only for `delete` candidates with `remove_words`/`pause_trim`; all
/// boundaries were checked against clip ranges, speed round-trip and margins.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeechSafeWindow {
    pub clip_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    pub source_range: SpeechFrameRange,
    pub timeline_range: SpeechFrameRange,
    pub speed: f32,
    pub roundtrip_exact: bool,
    pub source_margin_before_frames: i64,
    pub source_margin_after_frames: i64,
    pub timeline_margin_before_frames: i64,
    pub timeline_margin_after_frames: i64,
    pub touches_clip_start: bool,
    pub touches_clip_end: bool,
    pub touches_timeline_start: bool,
    pub touches_timeline_end: bool,
    pub zero_margin: bool,
    pub executable: bool,
}

/// One keep/delete/review candidate for a word range or a pause.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WordActionCandidate {
    pub candidate_id: String,
    pub kind: SpeechCandidateKind,
    pub decision: SpeechCandidateDecision,
    pub action: SpeechCandidateAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sentence_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub word_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_word_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_word_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_range: Option<SpeechFrameRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline_range: Option<SpeechFrameRange>,
    pub reason_codes: Vec<SpeechReasonCode>,
    pub explanation: String,
    pub confidence: SpeechConfidence,
    pub protected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protection: Option<SpeechProtection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safe_window: Option<SpeechSafeWindow>,
    pub evidence: SpeechEvidence,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeechCandidateSummary {
    pub total_words: usize,
    pub total_candidates: usize,
    pub keep_candidates: usize,
    pub delete_candidates: usize,
    pub review_candidates: usize,
    pub protected_candidates: usize,
    pub protected_word_count: usize,
    /// Candidate-layer invariant: protected words/pauses never appear in delete
    /// candidates. This is checked against both word protections and protected
    /// pause candidates, not an audio measurement.
    pub protected_set_false_deletes: usize,
    pub low_confidence_deletes: usize,
    /// Candidate-only placeholder (no execution/audio measurement in T13-A).
    /// Always 0; see `execution_performed`.
    pub swallowed_words: usize,
    /// Candidate-only placeholder (no pause restoration is executed in T13-A).
    /// Always 0; see `execution_performed`.
    pub restored_pauses: usize,
    /// Candidate-only placeholder (no candidate is applied to a project).
    /// Always 0; see `execution_performed`.
    pub candidate_to_execution_deviation: usize,
    /// Candidate-only placeholder (no edit is executed in T13-A).
    /// Always 0; see `execution_performed`.
    pub executed_edits: usize,
    pub demo_pause_candidates: usize,
    pub demo_pause_deletes: usize,
    pub pause_trim_candidates: usize,
    /// Protected pause candidates (demo/locked/protected/sentence/range), all Keep.
    #[serde(default)]
    pub protected_pause_candidates: usize,
    pub delete_word_count: usize,
    /// Number of input main-track clips, used by conversion preflight checks.
    /// Legacy reports decoded from JSON without this field default to `0`, in
    /// which case `to_remove_words_request` cannot precheck the projected
    /// segment limit and skips that precheck (relying on T29 compile to reject
    /// e.g. `too_many_projected_segments`); new reports always populate it.
    #[serde(default)]
    pub source_clip_count: usize,
    /// Candidate-only layer: false means zero execution fields below are
    /// structural invariants, NOT measured audio/execution results.
    #[serde(default)]
    pub execution_performed: bool,
    pub candidates_by_kind: BTreeMap<SpeechCandidateKind, usize>,
    pub candidates_by_reason: BTreeMap<SpeechReasonCode, usize>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpeechCandidateReport {
    pub schema_version: String,
    /// Project ID from the explicit input snapshot. Kept optional/defaulted so
    /// older serialized reports without this field still deserialize.
    #[serde(default)]
    pub project_id: String,
    pub snapshot_id: String,
    pub revision_id: String,
    pub mode: SpeechRhythmMode,
    pub candidates: Vec<WordActionCandidate>,
    pub summary: SpeechCandidateSummary,
}

// ---------------------------------------------------------------------------
// Structured errors
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechCandidateErrorCode {
    InvalidInput,
    InvalidSnapshot,
    InvalidTiming,
    InvalidValue,
    InvalidRange,
    InvalidSpeed,
    InvalidRate,
    InvalidConfidence,
    DuplicateId,
    UnknownClip,
    UnknownWord,
    UnknownSentence,
    UnknownJoin,
    UnknownShot,
    MissingWordText,
    TimingMismatch,
    StaleSnapshot,
    UnsupportedMode,
    CandidateNotExecutable,
    RequestEnvelopeInvalid,
    ProjectionLimitExceeded,
}

impl SpeechCandidateErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::InvalidSnapshot => "invalid_snapshot",
            Self::InvalidTiming => "invalid_timing",
            Self::InvalidValue => "invalid_value",
            Self::InvalidRange => "invalid_range",
            Self::InvalidSpeed => "invalid_speed",
            Self::InvalidRate => "invalid_rate",
            Self::InvalidConfidence => "invalid_confidence",
            Self::DuplicateId => "duplicate_id",
            Self::UnknownClip => "unknown_clip",
            Self::UnknownWord => "unknown_word",
            Self::UnknownSentence => "unknown_sentence",
            Self::UnknownJoin => "unknown_join",
            Self::UnknownShot => "unknown_shot",
            Self::MissingWordText => "missing_word_text",
            Self::TimingMismatch => "timing_mismatch",
            Self::StaleSnapshot => "stale_snapshot",
            Self::UnsupportedMode => "unsupported_mode",
            Self::CandidateNotExecutable => "candidate_not_executable",
            Self::RequestEnvelopeInvalid => "request_envelope_invalid",
            Self::ProjectionLimitExceeded => "projection_limit_exceeded",
        }
    }
}

impl fmt::Display for SpeechCandidateErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeechCandidateError {
    pub code: SpeechCandidateErrorCode,
    pub path: String,
    pub message: String,
    pub context: Value,
}

impl SpeechCandidateError {
    pub fn new(
        code: SpeechCandidateErrorCode,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            path: path.into(),
            message: message.into(),
            context: Value::Object(Map::new()),
        }
    }

    pub fn with_context(mut self, context: Value) -> Self {
        self.context = context;
        self
    }
}

impl fmt::Display for SpeechCandidateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} at {}: {}", self.code, self.path, self.message)
    }
}

impl std::error::Error for SpeechCandidateError {}

fn candidate_error(
    code: SpeechCandidateErrorCode,
    path: impl Into<String>,
    message: impl Into<String>,
) -> SpeechCandidateError {
    SpeechCandidateError::new(code, path, message)
}

// ---------------------------------------------------------------------------
// Internal validated model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ValidatedClip {
    id: String,
    source_id: String,
    speed: f32,
    source_range: SpeechFrameRange,
    timeline_range: SpeechFrameRange,
    locked: bool,
    protected: bool,
}

#[derive(Clone, Debug)]
struct SentenceInfo {
    clip_idx: usize,
    sentence_id: String,
    word_indices: Vec<usize>,
    locked: bool,
    protected: bool,
    demo_context: bool,
}

#[derive(Clone, Debug)]
struct ProtectionMark {
    reason: SpeechProtectionReason,
    source_id: Option<String>,
    locked: bool,
    detail: Option<String>,
}

#[derive(Clone, Debug)]
struct FlatWord {
    clip_idx: usize,
    clip_id: String,
    sentence_id: String,
    word_id: String,
    source_range: SpeechFrameRange,
    timeline_range: SpeechFrameRange,
    text: String,
    norm: String,
    confidence: Option<f32>,
    roles: Vec<SpeechWordRole>,
    delete_hint: Option<bool>,
    protections: Vec<ProtectionMark>,
    is_number: bool,
    is_number_unit: bool,
    is_negation: bool,
    is_correction_marker: bool,
    is_corrected_amount: bool,
    is_superseded_amount: bool,
    in_correction_relation: bool,
    is_demo_context: bool,
    tone_reason: Option<SpeechProtectionReason>,
}

#[derive(Clone, Debug)]
struct PauseInfo {
    id: String,
    clip_idx: usize,
    timeline_range: SpeechFrameRange,
    source_range: SpeechFrameRange,
    confidence: Option<f32>,
    protected: bool,
    demo: bool,
    sentence_id: Option<String>,
}

#[derive(Clone, Debug)]
struct DemoRange {
    id: String,
    range: SpeechFrameRange,
}

#[derive(Clone, Debug)]
struct ProtectedRangeInfo {
    id: String,
    locked: bool,
    reason: Option<String>,
    word_ids: Vec<String>,
    sentence_ids: Vec<String>,
    timeline_range: Option<SpeechFrameRange>,
}

#[derive(Debug)]
struct ValidatedInput {
    project_id: String,
    snapshot_id: String,
    revision_id: String,
    clips: Vec<ValidatedClip>,
    sentences: Vec<SentenceInfo>,
    words: Vec<FlatWord>,
    pauses: Vec<PauseInfo>,
    demo_ranges: Vec<DemoRange>,
    protected_ranges: Vec<ProtectedRangeInfo>,
    word_by_id: HashMap<String, usize>,
    sentence_by_id: HashMap<String, usize>,
}

impl ValidatedInput {
    fn clip(&self, clip_idx: usize) -> &ValidatedClip {
        &self.clips[clip_idx]
    }
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Generate T13-A natural-mode speech edit candidates without mutating `input`.
pub fn generate_speech_candidates(
    input: &SpeechCandidateInput,
) -> Result<SpeechCandidateReport, SpeechCandidateError> {
    if input.mode != SpeechRhythmMode::Natural {
        return Err(candidate_error(
            SpeechCandidateErrorCode::UnsupportedMode,
            "$.mode",
            format!(
                "T13-A 只实现自然模式 natural；{} 属于 T13-B 节奏策略，尚未实现",
                input.mode.as_str()
            ),
        )
        .with_context(json!({
            "allowed": ["natural"],
            "actual": input.mode.as_str(),
            "reason": "t13_b_rhythm_modes_not_implemented",
        })));
    }
    let validated = validate_input(input)?;
    Ok(build_report(validated))
}

// ---------------------------------------------------------------------------
// Input validation
// ---------------------------------------------------------------------------

fn validate_input(input: &SpeechCandidateInput) -> Result<ValidatedInput, SpeechCandidateError> {
    let snapshot = &input.snapshot;
    let timing = &input.timing;

    validate_snapshot_envelope(snapshot)?;
    validate_timing_envelope(snapshot, timing)?;

    let mut all_ids: HashSet<String> = HashSet::new();
    let mut snapshot_word_locs: HashMap<String, (usize, usize, usize)> = HashMap::new();
    let mut snapshot_join_ids: HashSet<String> = HashSet::new();
    let mut snapshot_shot_ids: HashSet<String> = HashSet::new();

    // Snapshot IDs share one global namespace, matching T29-A.
    for (clip_idx, clip) in snapshot.clips.iter().enumerate() {
        validate_snapshot_id(
            &clip.id,
            &format!("$.snapshot.clips[{clip_idx}].id"),
            "clip",
        )?;
        insert_snapshot_global_id(
            &mut all_ids,
            &clip.id,
            "clip",
            &format!("$.snapshot.clips[{clip_idx}].id"),
        )?;
        for (sentence_idx, sentence) in clip.sentences.iter().enumerate() {
            validate_snapshot_id(
                &sentence.id,
                &format!("$.snapshot.clips[{clip_idx}].sentences[{sentence_idx}].id"),
                "sentence",
            )?;
            insert_snapshot_global_id(
                &mut all_ids,
                &sentence.id,
                "sentence",
                &format!("$.snapshot.clips[{clip_idx}].sentences[{sentence_idx}].id"),
            )?;
            for (word_idx, word) in sentence.words.iter().enumerate() {
                validate_snapshot_id(
                    &word.id,
                    &format!(
                        "$.snapshot.clips[{clip_idx}].sentences[{sentence_idx}].words[{word_idx}].id"
                    ),
                    "word",
                )?;
                insert_snapshot_global_id(
                    &mut all_ids,
                    &word.id,
                    "word",
                    &format!(
                        "$.snapshot.clips[{clip_idx}].sentences[{sentence_idx}].words[{word_idx}].id"
                    ),
                )?;
                snapshot_word_locs.insert(
                    word.id.clone(),
                    (clip_idx, sentence_idx, word_idx),
                );
            }
        }
    }
    for (join_idx, join) in snapshot.joins.iter().enumerate() {
        validate_snapshot_id(
            &join.id,
            &format!("$.snapshot.joins[{join_idx}].id"),
            "join",
        )?;
        insert_snapshot_global_id(
            &mut all_ids,
            &join.id,
            "join",
            &format!("$.snapshot.joins[{join_idx}].id"),
        )?;
        for (field, value) in [
            ("left_source", join.left_source.as_str()),
            ("right_source", join.right_source.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::InvalidSnapshot,
                    format!("$.snapshot.joins[{join_idx}].{field}"),
                    format!("索引快照 join {} 的 {field} 不能为空", join.id),
                )
                .with_context(json!({
                    "kind": "join",
                    "id": join.id,
                    "field": field,
                    "reason": "empty_source",
                })));
            }
            if value != value.trim() {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::InvalidSnapshot,
                    format!("$.snapshot.joins[{join_idx}].{field}"),
                    format!("索引快照 join {} 的 {field} 不能包含首尾空白", join.id),
                )
                .with_context(json!({
                    "kind": "join",
                    "id": join.id,
                    "field": field,
                    "reason": "padded_source",
                })));
            }
        }
        snapshot_join_ids.insert(join.id.clone());
    }
    for (shot_idx, shot) in snapshot.shots.iter().enumerate() {
        validate_snapshot_id(
            &shot.id,
            &format!("$.snapshot.shots[{shot_idx}].id"),
            "shot",
        )?;
        insert_snapshot_global_id(
            &mut all_ids,
            &shot.id,
            "shot",
            &format!("$.snapshot.shots[{shot_idx}].id"),
        )?;
        snapshot_shot_ids.insert(shot.id.clone());
    }

    if snapshot.clips.len() > MAX_CLIPS {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidTiming,
            "$.timing.clips",
            format!(
                "时序快照主轨片段数超过上限 {MAX_CLIPS}：{}",
                snapshot.clips.len()
            ),
        )
        .with_context(json!({
            "reason": "too_many_clips",
            "snapshot_clip_count": snapshot.clips.len(),
            "max_clips": MAX_CLIPS,
        })));
    }
    if timing.clips.len() != snapshot.clips.len() {
        return Err(candidate_error(
            SpeechCandidateErrorCode::TimingMismatch,
            "$.timing.clips",
            format!(
                "时序快照片段数量与索引快照不一致：{} != {}",
                timing.clips.len(),
                snapshot.clips.len()
            ),
        )
        .with_context(json!({
            "timing_clip_count": timing.clips.len(),
            "snapshot_clip_count": snapshot.clips.len(),
            "reason": "clip_count_mismatch",
        })));
    }
    if timing.clips.len() > MAX_CLIPS {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidTiming,
            "$.timing.clips",
            format!(
                "时序快照主轨片段数超过上限 {MAX_CLIPS}：{}",
                timing.clips.len()
            ),
        )
        .with_context(json!({
            "reason": "too_many_clips",
            "timing_clip_count": timing.clips.len(),
            "max_clips": MAX_CLIPS,
        })));
    }

    let mut timing_word_map: HashMap<String, super::compile::SpeechWordTiming> = HashMap::new();
    let mut timing_word_ids: HashSet<String> = HashSet::new();
    let mut timing_sentence_ids: HashSet<String> = HashSet::new();
    let mut timing_clip_ids: HashSet<String> = HashSet::new();
    let mut clips: Vec<ValidatedClip> = Vec::with_capacity(timing.clips.len());
    let mut previous_timeline_end = 0i64;

    for (index, (snapshot_clip, clip_timing)) in
        snapshot.clips.iter().zip(timing.clips.iter()).enumerate()
    {
        let clip_path = format!("$.timing.clips[{index}]");
        validate_timing_id(&clip_timing.id, &format!("{clip_path}.id"), "clip")?;
        if clip_timing.id != snapshot_clip.id {
            return Err(candidate_error(
                SpeechCandidateErrorCode::TimingMismatch,
                format!("{clip_path}.id"),
                format!(
                    "时序快照片段 ID 与索引快照不一致：{} != {}",
                    clip_timing.id, snapshot_clip.id
                ),
            )
            .with_context(json!({
                "timing_clip_id": clip_timing.id,
                "snapshot_clip_id": snapshot_clip.id,
                "index": index,
                "reason": "clip_id_mismatch",
            })));
        }
        if !timing_clip_ids.insert(clip_timing.id.clone()) {
            return Err(candidate_error(
                SpeechCandidateErrorCode::DuplicateId,
                format!("{clip_path}.id"),
                format!("时序快照片段 ID 重复：{}", clip_timing.id),
            )
            .with_context(json!({
                "kind": "clip",
                "id": clip_timing.id,
                "reason": "duplicate_id",
            })));
        }
        validate_timing_id(
            &clip_timing.source_id,
            &format!("{clip_path}.source_id"),
            "source",
        )?;
        validate_speed(&clip_timing.speed, &format!("{clip_path}.speed"), &clip_timing.id)?;
        validate_clip_timing(
            &clip_path,
            clip_timing,
            previous_timeline_end,
            &mut timing_sentence_ids,
            &mut timing_word_ids,
            &mut timing_word_map,
            snapshot_clip,
        )?;
        let source_range = SpeechFrameRange::new(
            clip_timing.source_in_frame,
            clip_timing.source_out_frame,
        );
        let timeline_range = SpeechFrameRange::new(
            clip_timing.timeline_start_frame,
            clip_timing.timeline_end_frame,
        );
        previous_timeline_end = clip_timing.timeline_end_frame;
        clips.push(ValidatedClip {
            id: clip_timing.id.clone(),
            source_id: clip_timing.source_id.clone(),
            speed: clip_timing.speed,
            source_range,
            timeline_range,
            locked: snapshot_clip.locked,
            protected: snapshot_clip.protected,
        });
    }

    let parent_total_frames = previous_timeline_end;
    if !clips.is_empty() && parent_total_frames <= 0 {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidTiming,
            "$.timing.clips",
            "主轨时间线总时长为空或无效",
        )
        .with_context(json!({
            "reason": "empty_parent_timeline",
            "parent_total_frames": parent_total_frames,
        })));
    }
    if let Some(rate) = timing.rate {
        let max_frames = rate.max_frames(MAX_SECONDS);
        if parent_total_frames > max_frames {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidTiming,
                "$.timing.clips",
                format!(
                    "主轨时间线 {parent_total_frames} 帧超过 {MAX_SECONDS} 秒上限（{max_frames} 帧）"
                ),
            )
            .with_context(json!({
                "reason": "timeline_too_long",
                "parent_total_frames": parent_total_frames,
                "max_frames": max_frames,
                "max_seconds": MAX_SECONDS,
                "rate": {"num": rate.num, "den": rate.den},
            })));
        }
    }

    // Every snapshot word needs timing geometry and explicit surface text.
    for word_id in snapshot_word_locs.keys() {
        if !timing_word_map.contains_key(word_id) {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidTiming,
                "$.timing.clips",
                format!("时序快照缺少词 {word_id} 的源/时间线区间"),
            )
            .with_context(json!({
                "kind": "word",
                "id": word_id,
                "reason": "missing_word_timing",
            })));
        }
    }

    validate_timing_joins(
        snapshot,
        timing,
        &snapshot_join_ids,
        parent_total_frames,
    )?;
    validate_timing_shots(snapshot, timing, &snapshot_shot_ids)?;

    // Validate explicit word text entries.
    let mut text_entries: HashMap<String, &SpeechCandidateWord> = HashMap::new();
    for (index, entry) in input.words.iter().enumerate() {
        let path = format!("$.words[{index}]");
        validate_text_id(&entry.id, &format!("{path}.id"), "word")?;
        if !snapshot_word_locs.contains_key(&entry.id) {
            return Err(candidate_error(
                SpeechCandidateErrorCode::UnknownWord,
                format!("{path}.id"),
                format!("找不到索引快照词：{}", entry.id),
            )
            .with_context(json!({"kind": "word", "id": entry.id})));
        }
        if text_entries.insert(entry.id.clone(), entry).is_some() {
            return Err(candidate_error(
                SpeechCandidateErrorCode::DuplicateId,
                format!("{path}.id"),
                format!("词文本条目 ID 重复：{}", entry.id),
            )
            .with_context(json!({
                "kind": "word_text",
                "id": entry.id,
                "reason": "duplicate_id",
            })));
        }
        if entry.text.trim().is_empty() {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidValue,
                format!("{path}.text"),
                format!("词 {} 的文本不能为空", entry.id),
            )
            .with_context(json!({"kind": "word", "id": entry.id, "reason": "empty_text"})));
        }
        if let Some(confidence) = entry.confidence {
            validate_confidence(&confidence, &format!("{path}.confidence"), &entry.id)?;
        }
    }
    for word_id in snapshot_word_locs.keys() {
        if !text_entries.contains_key(word_id) {
            return Err(candidate_error(
                SpeechCandidateErrorCode::MissingWordText,
                "$.words",
                format!("缺少词 {word_id} 的显式文本条目"),
            )
            .with_context(json!({
                "kind": "word",
                "id": word_id,
                "reason": "missing_word_text",
            })));
        }
    }

    // Build flat words and sentences in snapshot order.
    let mut words: Vec<FlatWord> = Vec::new();
    let mut sentences: Vec<SentenceInfo> = Vec::new();
    let mut word_by_id: HashMap<String, usize> = HashMap::new();
    let mut sentence_by_id: HashMap<String, usize> = HashMap::new();

    for (clip_idx, snapshot_clip) in snapshot.clips.iter().enumerate() {
        let clip = &clips[clip_idx];
        for (snapshot_sentence_idx, snapshot_sentence) in
            snapshot_clip.sentences.iter().enumerate()
        {
            let sentence_idx = sentences.len();
            let mut word_indices = Vec::with_capacity(snapshot_sentence.words.len());
            for (word_idx_in_sentence, snapshot_word) in
                snapshot_sentence.words.iter().enumerate()
            {
                let timing_word = timing_word_map
                    .get(&snapshot_word.id)
                    .expect("validated timing coverage");
                let entry = *text_entries
                    .get(&snapshot_word.id)
                    .expect("validated text coverage");
                let source_range = SpeechFrameRange::new(
                    timing_word.source_start_frame,
                    timing_word.source_end_frame,
                );
                let timeline_range = SpeechFrameRange::new(
                    timing_word.timeline_start_frame,
                    timing_word.timeline_end_frame,
                );
                let mut protections: Vec<ProtectionMark> = Vec::new();
                if snapshot_word.locked {
                    push_protection(
                        &mut protections,
                        ProtectionMark {
                            reason: SpeechProtectionReason::Locked,
                            source_id: Some(snapshot_word.id.clone()),
                            locked: true,
                            detail: Some("word_locked".to_string()),
                        },
                    );
                } else if snapshot_word.protected {
                    push_protection(
                        &mut protections,
                        ProtectionMark {
                            reason: SpeechProtectionReason::Protected,
                            source_id: Some(snapshot_word.id.clone()),
                            locked: false,
                            detail: Some("word_protected".to_string()),
                        },
                    );
                }
                if snapshot_sentence.locked {
                    push_protection(
                        &mut protections,
                        ProtectionMark {
                            reason: SpeechProtectionReason::Locked,
                            source_id: Some(snapshot_sentence.id.clone()),
                            locked: true,
                            detail: Some("sentence_locked".to_string()),
                        },
                    );
                } else if snapshot_sentence.protected {
                    push_protection(
                        &mut protections,
                        ProtectionMark {
                            reason: SpeechProtectionReason::Protected,
                            source_id: Some(snapshot_sentence.id.clone()),
                            locked: false,
                            detail: Some("sentence_protected".to_string()),
                        },
                    );
                }
                if snapshot_clip.locked {
                    push_protection(
                        &mut protections,
                        ProtectionMark {
                            reason: SpeechProtectionReason::Locked,
                            source_id: Some(snapshot_clip.id.clone()),
                            locked: true,
                            detail: Some("clip_locked".to_string()),
                        },
                    );
                } else if snapshot_clip.protected {
                    push_protection(
                        &mut protections,
                        ProtectionMark {
                            reason: SpeechProtectionReason::Protected,
                            source_id: Some(snapshot_clip.id.clone()),
                            locked: false,
                            detail: Some("clip_protected".to_string()),
                        },
                    );
                }
                if entry.roles.contains(&SpeechWordRole::Protected) {
                    push_protection(
                        &mut protections,
                        ProtectionMark {
                            reason: SpeechProtectionReason::Protected,
                            source_id: None,
                            locked: false,
                            detail: Some("role:protected".to_string()),
                        },
                    );
                }
                if entry.keep_hint == Some(true) {
                    push_protection(
                        &mut protections,
                        ProtectionMark {
                            reason: SpeechProtectionReason::Protected,
                            source_id: None,
                            locked: false,
                            detail: Some("keep_hint".to_string()),
                        },
                    );
                }
                let flat_idx = words.len();
                words.push(FlatWord {
                    clip_idx,
                    clip_id: clip.id.clone(),
                    sentence_id: snapshot_sentence.id.clone(),
                    word_id: snapshot_word.id.clone(),
                    source_range,
                    timeline_range,
                    text: entry.text.clone(),
                    norm: normalize_token(&entry.text),
                    confidence: entry.confidence,
                    roles: entry.roles.clone(),
                    delete_hint: entry.delete_hint,
                    protections,
                    is_number: false,
                    is_number_unit: false,
                    is_negation: false,
                    is_correction_marker: false,
                    is_corrected_amount: false,
                    is_superseded_amount: false,
                    in_correction_relation: false,
                    is_demo_context: false,
                    tone_reason: None,
                });
                word_by_id.insert(snapshot_word.id.clone(), flat_idx);
                word_indices.push(flat_idx);
                let _ = word_idx_in_sentence;
            }
            sentence_by_id.insert(snapshot_sentence.id.clone(), sentence_idx);
            sentences.push(SentenceInfo {
                clip_idx,
                sentence_id: snapshot_sentence.id.clone(),
                word_indices,
                locked: snapshot_sentence.locked,
                protected: snapshot_sentence.protected,
                demo_context: false,
            });
            let _ = snapshot_sentence_idx;
        }
    }

    let pauses = validate_pauses(
        input,
        &clips,
        &words,
        &sentences,
        &sentence_by_id,
        parent_total_frames,
        &mut all_ids,
    )?;
    let demo_ranges =
        validate_demo_ranges(input, parent_total_frames, &mut all_ids)?;
    let protected_ranges = validate_protected_ranges(
        input,
        &words,
        &word_by_id,
        &sentence_by_id,
        parent_total_frames,
        &mut all_ids,
    )?;

    // Expand explicit protected ranges onto words.
    for range in &protected_ranges {
        let mark = ProtectionMark {
            reason: if range.locked {
                SpeechProtectionReason::Locked
            } else {
                SpeechProtectionReason::ExplicitRange
            },
            source_id: Some(range.id.clone()),
            locked: range.locked,
            detail: range.reason.clone(),
        };
        if let Some(timeline_range) = range.timeline_range {
            for word in &mut words {
                if ranges_overlap(word.timeline_range, timeline_range) {
                    push_protection(&mut word.protections, mark.clone());
                }
            }
        }
        for word_id in &range.word_ids {
            if let Some(&idx) = word_by_id.get(word_id) {
                push_protection(&mut words[idx].protections, mark.clone());
            }
        }
        for sentence_id in &range.sentence_ids {
            if let Some(&sentence_idx) = sentence_by_id.get(sentence_id) {
                for &word_idx in &sentences[sentence_idx].word_indices {
                    push_protection(&mut words[word_idx].protections, mark.clone());
                }
            }
        }
    }

    Ok(ValidatedInput {
        project_id: snapshot.project_id.clone(),
        snapshot_id: snapshot.snapshot_id.clone(),
        revision_id: snapshot.revision_id.clone(),
        clips,
        sentences,
        words,
        pauses,
        demo_ranges,
        protected_ranges,
        word_by_id,
        sentence_by_id,
    })
}

fn validate_snapshot_envelope(snapshot: &SpeechSnapshot) -> Result<(), SpeechCandidateError> {
    for (field, value, path) in [
        ("snapshot_id", snapshot.snapshot_id.as_str(), "$.snapshot.snapshot_id"),
        ("project_id", snapshot.project_id.as_str(), "$.snapshot.project_id"),
        ("revision_id", snapshot.revision_id.as_str(), "$.snapshot.revision_id"),
    ] {
        if value.trim().is_empty() {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidSnapshot,
                path,
                format!("snapshot.{field} 不能为空"),
            )
            .with_context(json!({"field": field, "reason": "empty_field"})));
        }
        if value != value.trim() {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidSnapshot,
                path,
                format!("snapshot.{field} 不能包含首尾空白"),
            )
            .with_context(json!({"field": field, "reason": "padded_field"})));
        }
    }
    Ok(())
}

fn validate_timing_envelope(
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
) -> Result<(), SpeechCandidateError> {
    for (field, value, path) in [
        ("snapshot_id", timing.snapshot_id.as_str(), "$.timing.snapshot_id"),
        ("project_id", timing.project_id.as_str(), "$.timing.project_id"),
        ("revision_id", timing.revision_id.as_str(), "$.timing.revision_id"),
    ] {
        if value.trim().is_empty() {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidTiming,
                path,
                format!("timing.{field} 不能为空"),
            )
            .with_context(json!({"field": field, "reason": "must_be_non_empty"})));
        }
        if value != value.trim() {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidTiming,
                path,
                format!("timing.{field} 不能包含首尾空白"),
            )
            .with_context(json!({"field": field, "reason": "must_not_have_surrounding_whitespace"})));
        }
    }
    if timing.project_id != snapshot.project_id {
        return Err(candidate_error(
            SpeechCandidateErrorCode::TimingMismatch,
            "$.timing.project_id",
            format!(
                "时序快照 project_id 不匹配：{} != {}",
                timing.project_id, snapshot.project_id
            ),
        )
        .with_context(json!({
            "timing_project_id": timing.project_id,
            "snapshot_project_id": snapshot.project_id,
            "reason": "project_id_mismatch",
        })));
    }
    if timing.snapshot_id != snapshot.snapshot_id {
        return Err(candidate_error(
            SpeechCandidateErrorCode::TimingMismatch,
            "$.timing.snapshot_id",
            format!(
                "时序快照 snapshot_id 不一致：{} != {}",
                timing.snapshot_id, snapshot.snapshot_id
            ),
        )
        .with_context(json!({
            "timing_snapshot_id": timing.snapshot_id,
            "snapshot_id": snapshot.snapshot_id,
            "reason": "snapshot_id_mismatch",
        })));
    }
    if timing.revision_id != snapshot.revision_id {
        return Err(candidate_error(
            SpeechCandidateErrorCode::TimingMismatch,
            "$.timing.revision_id",
            format!(
                "时序快照 revision_id 不一致：{} != {}",
                timing.revision_id, snapshot.revision_id
            ),
        )
        .with_context(json!({
            "timing_revision_id": timing.revision_id,
            "snapshot_revision_id": snapshot.revision_id,
            "reason": "revision_mismatch",
        })));
    }
    if let Some(current) = timing.current_revision_id.as_deref() {
        if current.trim().is_empty() || current != current.trim() {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidTiming,
                "$.timing.current_revision_id",
                "timing.current_revision_id 不能为空或包含首尾空白",
            )
            .with_context(json!({
                "field": "current_revision_id",
                "reason": "invalid_identifier",
            })));
        }
        if current != timing.revision_id {
            return Err(candidate_error(
                SpeechCandidateErrorCode::StaleSnapshot,
                "$.timing.current_revision_id",
                format!(
                    "索引快照已过期：当前版本 {current} 不是快照版本 {}",
                    timing.revision_id
                ),
            )
            .with_context(json!({
                "snapshot_revision": timing.revision_id,
                "current_revision": current,
                "reason": "snapshot_expired",
            })));
        }
    }
    if let Some(rate) = timing.rate {
        if rate.num == 0 || rate.den == 0 {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidRate,
                "$.timing.rate",
                "timing.rate 的分子和分母都必须大于 0",
            )
            .with_context(json!({
                "num": rate.num,
                "den": rate.den,
                "reason": "zero_component",
            })));
        }
        if !rate_is_project_representable(rate) {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidRate,
                "$.timing.rate",
                "timing.rate 无效：约分后须为 1–120/1 或 24000|30000|60000|120000/1001",
            )
            .with_context(json!({
                "num": rate.num,
                "den": rate.den,
                "reason": "not_in_project_rate_domain",
            })));
        }
    }
    Ok(())
}

fn validate_clip_timing(
    clip_path: &str,
    clip_timing: &SpeechClipTiming,
    previous_timeline_end: i64,
    timing_sentence_ids: &mut HashSet<String>,
    timing_word_ids: &mut HashSet<String>,
    timing_word_map: &mut HashMap<String, super::compile::SpeechWordTiming>,
    snapshot_clip: &SpeechClip,
) -> Result<(), SpeechCandidateError> {
    if clip_timing.source_in_frame < 0
        || clip_timing.source_in_frame >= clip_timing.source_out_frame
    {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidRange,
            format!("{clip_path}.source_in_frame"),
            format!("片段 {} 的源区间无效", clip_timing.id),
        )
        .with_context(json!({
            "clip": clip_timing.id,
            "source_in_frame": clip_timing.source_in_frame,
            "source_out_frame": clip_timing.source_out_frame,
            "reason": "invalid_source_range",
        })));
    }
    if clip_timing.timeline_start_frame < 0
        || clip_timing.timeline_end_frame <= clip_timing.timeline_start_frame
    {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidRange,
            format!("{clip_path}.timeline_start_frame"),
            format!("片段 {} 的时间线区间无效", clip_timing.id),
        )
        .with_context(json!({
            "clip": clip_timing.id,
            "timeline_start_frame": clip_timing.timeline_start_frame,
            "timeline_end_frame": clip_timing.timeline_end_frame,
            "reason": "invalid_timeline_range",
        })));
    }
    if clip_timing.timeline_start_frame != previous_timeline_end {
        return Err(candidate_error(
            SpeechCandidateErrorCode::TimingMismatch,
            format!("{clip_path}.timeline_start_frame"),
            format!(
                "片段 {} 的时间线起点 {} 与上一片段终点 {} 不连续",
                clip_timing.id, clip_timing.timeline_start_frame, previous_timeline_end
            ),
        )
        .with_context(json!({
            "clip": clip_timing.id,
            "expected_start_frame": previous_timeline_end,
            "actual_start_frame": clip_timing.timeline_start_frame,
            "reason": "non_contiguous_timeline",
        })));
    }
    let source_range = SpeechFrameRange::new(
        clip_timing.source_in_frame,
        clip_timing.source_out_frame,
    );
    let timeline_range = SpeechFrameRange::new(
        clip_timing.timeline_start_frame,
        clip_timing.timeline_end_frame,
    );
    let Some(source_len) = source_range.checked_len().filter(|&len| len > 0) else {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidRange,
            format!("{clip_path}.source_in_frame"),
            format!("片段 {} 的源区间长度溢出或无效", clip_timing.id),
        )
        .with_context(json!({
            "clip": clip_timing.id,
            "reason": "invalid_source_range",
        })));
    };
    let Some(timeline_len) = timeline_range.checked_len().filter(|&len| len > 0) else {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidRange,
            format!("{clip_path}.timeline_start_frame"),
            format!("片段 {} 的时间线区间长度溢出或无效", clip_timing.id),
        )
        .with_context(json!({
            "clip": clip_timing.id,
            "reason": "invalid_timeline_range",
        })));
    };
    let Some(computed_duration) =
        checked_project_duration_frames(source_len, clip_timing.speed)
    else {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidTiming,
            format!("{clip_path}.timeline_end_frame"),
            format!(
                "片段 {} 的源长度 {} 在 {} 倍速下计算时间线时长溢出",
                clip_timing.id, source_len, clip_timing.speed
            ),
        )
        .with_context(json!({
            "clip": clip_timing.id,
            "source_frames": source_len,
            "speed": clip_timing.speed,
            "reason": "clip_duration_overflow",
        })));
    };
    if timeline_len != computed_duration {
        return Err(candidate_error(
            SpeechCandidateErrorCode::TimingMismatch,
            format!("{clip_path}.timeline_end_frame"),
            format!(
                "片段 {} 时间线长度 {} 与源长度/倍速计算值 {} 不一致",
                clip_timing.id, timeline_len, computed_duration
            ),
        )
        .with_context(json!({
            "clip": clip_timing.id,
            "provided_duration_frames": timeline_len,
            "computed_duration_frames": computed_duration,
            "source_frames": source_len,
            "speed": clip_timing.speed,
            "reason": "timeline_duration_mismatch",
        })));
    }

    for (sentence_index, sentence_timing) in clip_timing.sentences.iter().enumerate() {
        let sentence_path = format!("{clip_path}.sentences[{sentence_index}]");
        validate_timing_id(
            &sentence_timing.id,
            &format!("{sentence_path}.id"),
            "sentence",
        )?;
        if !timing_sentence_ids.insert(sentence_timing.id.clone()) {
            return Err(candidate_error(
                SpeechCandidateErrorCode::DuplicateId,
                format!("{sentence_path}.id"),
                format!("时序快照句 ID 重复：{}", sentence_timing.id),
            )
            .with_context(json!({
                "kind": "sentence",
                "id": sentence_timing.id,
                "reason": "duplicate_id",
            })));
        }
        let Some(snapshot_sentence) = snapshot_clip
            .sentences
            .iter()
            .find(|sentence| sentence.id == sentence_timing.id)
        else {
            return Err(candidate_error(
                SpeechCandidateErrorCode::TimingMismatch,
                format!("{sentence_path}.id"),
                format!(
                    "时序快照句 {} 不属于索引快照片段 {}",
                    sentence_timing.id, snapshot_clip.id
                ),
            )
            .with_context(json!({
                "clip": snapshot_clip.id,
                "sentence": sentence_timing.id,
                "reason": "sentence_not_in_snapshot_clip",
            })));
        };
        let mut previous_snapshot_word_index: Option<usize> = None;
        let mut previous_source_end: Option<i64> = None;
        let mut previous_timeline_end: Option<i64> = None;
        for (word_index, word_timing) in sentence_timing.words.iter().enumerate() {
            let word_path = format!("{sentence_path}.words[{word_index}]");
            validate_timing_id(
                &word_timing.id,
                &format!("{word_path}.id"),
                "word",
            )?;
            if !timing_word_ids.insert(word_timing.id.clone()) {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::DuplicateId,
                    format!("{word_path}.id"),
                    format!("时序快照词 ID 重复：{}", word_timing.id),
                )
                .with_context(json!({
                    "kind": "word",
                    "id": word_timing.id,
                    "reason": "duplicate_id",
                })));
            }
            let Some(snapshot_word_index) = snapshot_sentence
                .words
                .iter()
                .position(|word| word.id == word_timing.id)
            else {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::TimingMismatch,
                    format!("{word_path}.id"),
                    format!(
                        "时序快照词 {} 不属于索引快照句 {}",
                        word_timing.id, snapshot_sentence.id
                    ),
                )
                .with_context(json!({
                    "clip": snapshot_clip.id,
                    "sentence": snapshot_sentence.id,
                    "word": word_timing.id,
                    "reason": "word_not_in_snapshot_sentence",
                })));
            };
            if let Some(previous) = previous_snapshot_word_index
                && snapshot_word_index <= previous
            {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::InvalidTiming,
                    format!("{word_path}.id"),
                    format!("时序快照词序与索引快照不一致：{}", word_timing.id),
                )
                .with_context(json!({
                    "clip": snapshot_clip.id,
                    "sentence": snapshot_sentence.id,
                    "word": word_timing.id,
                    "reason": "word_order_mismatch",
                })));
            }
            previous_snapshot_word_index = Some(snapshot_word_index);

            let source = SpeechFrameRange::new(
                word_timing.source_start_frame,
                word_timing.source_end_frame,
            );
            let timeline = SpeechFrameRange::new(
                word_timing.timeline_start_frame,
                word_timing.timeline_end_frame,
            );
            if source.is_empty() || !source_range.contains_range(source) {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::InvalidRange,
                    format!("{word_path}.source_start_frame"),
                    format!("词 {} 的源区间无效或超出片段源区间", word_timing.id),
                )
                .with_context(json!({
                    "clip": snapshot_clip.id,
                    "sentence": snapshot_sentence.id,
                    "word": word_timing.id,
                    "source_range": [source.start_frame, source.end_frame],
                    "clip_source_range": [source_range.start_frame, source_range.end_frame],
                    "reason": "word_source_out_of_clip",
                })));
            }
            if timeline.is_empty() || !timeline_range.contains_range(timeline) {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::InvalidRange,
                    format!("{word_path}.timeline_start_frame"),
                    format!("词 {} 的时间线区间无效或超出片段区间", word_timing.id),
                )
                .with_context(json!({
                    "clip": snapshot_clip.id,
                    "sentence": snapshot_sentence.id,
                    "word": word_timing.id,
                    "timeline_range": [timeline.start_frame, timeline.end_frame],
                    "clip_timeline_range": [timeline_range.start_frame, timeline_range.end_frame],
                    "reason": "word_timeline_out_of_clip",
                })));
            }
            let expected_start = source
                .start_frame
                .checked_sub(source_range.start_frame)
                .and_then(|offset| {
                    checked_timeline_offset_for_source(offset, clip_timing.speed)
                })
                .and_then(|offset| timeline_range.start_frame.checked_add(offset))
                .ok_or_else(|| {
                    candidate_error(
                        SpeechCandidateErrorCode::InvalidTiming,
                        format!("{word_path}.timeline_start_frame"),
                        format!("词 {} 的时间线起点计算溢出", word_timing.id),
                    )
                    .with_context(json!({
                        "clip": snapshot_clip.id,
                        "sentence": snapshot_sentence.id,
                        "word": word_timing.id,
                        "source_start_frame": source.start_frame,
                        "speed": clip_timing.speed,
                        "reason": "word_timeline_overflow",
                    }))
                })?;
            let expected_end = source
                .end_frame
                .checked_sub(source_range.start_frame)
                .and_then(|offset| {
                    checked_timeline_offset_for_source(offset, clip_timing.speed)
                })
                .and_then(|offset| timeline_range.start_frame.checked_add(offset))
                .ok_or_else(|| {
                    candidate_error(
                        SpeechCandidateErrorCode::InvalidTiming,
                        format!("{word_path}.timeline_end_frame"),
                        format!("词 {} 的时间线终点计算溢出", word_timing.id),
                    )
                    .with_context(json!({
                        "clip": snapshot_clip.id,
                        "sentence": snapshot_sentence.id,
                        "word": word_timing.id,
                        "source_end_frame": source.end_frame,
                        "speed": clip_timing.speed,
                        "reason": "word_timeline_overflow",
                    }))
                })?;
            if timeline.start_frame != expected_start || timeline.end_frame != expected_end {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::TimingMismatch,
                    format!("{word_path}.timeline_start_frame"),
                    format!(
                        "词 {} 的时间线区间与源区间/倍速计算值不一致",
                        word_timing.id
                    ),
                )
                .with_context(json!({
                    "clip": snapshot_clip.id,
                    "sentence": snapshot_sentence.id,
                    "word": word_timing.id,
                    "provided_timeline_range": [timeline.start_frame, timeline.end_frame],
                    "computed_timeline_range": [expected_start, expected_end],
                    "speed": clip_timing.speed,
                    "reason": "word_timeline_mismatch",
                })));
            }
            if let Some(previous_end) = previous_source_end
                && source.start_frame < previous_end
            {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::InvalidRange,
                    format!("{word_path}.source_start_frame"),
                    format!("词 {} 的源区间与前一词重叠或乱序", word_timing.id),
                )
                .with_context(json!({
                    "clip": snapshot_clip.id,
                    "sentence": snapshot_sentence.id,
                    "word": word_timing.id,
                    "previous_source_end": previous_end,
                    "source_start": source.start_frame,
                    "reason": "word_source_overlap",
                })));
            }
            if let Some(previous_end) = previous_timeline_end
                && timeline.start_frame < previous_end
            {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::InvalidRange,
                    format!("{word_path}.timeline_start_frame"),
                    format!("词 {} 的时间线区间与前一词重叠或乱序", word_timing.id),
                )
                .with_context(json!({
                    "clip": snapshot_clip.id,
                    "sentence": snapshot_sentence.id,
                    "word": word_timing.id,
                    "previous_timeline_end": previous_end,
                    "timeline_start": timeline.start_frame,
                    "reason": "word_timeline_overlap",
                })));
            }
            previous_source_end = Some(source.end_frame);
            previous_timeline_end = Some(timeline.end_frame);
            timing_word_map.insert(word_timing.id.clone(), word_timing.clone());
        }
    }
    Ok(())
}

fn validate_timing_joins(
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
    snapshot_join_ids: &HashSet<String>,
    parent_total_frames: i64,
) -> Result<(), SpeechCandidateError> {
    let mut seen: HashSet<String> = HashSet::new();
    for (index, join) in timing.joins.iter().enumerate() {
        let path = format!("$.timing.joins[{index}]");
        validate_timing_id(&join.id, &format!("{path}.id"), "join")?;
        if !seen.insert(join.id.clone()) {
            return Err(candidate_error(
                SpeechCandidateErrorCode::DuplicateId,
                format!("{path}.id"),
                format!("时序快照接缝 ID 重复：{}", join.id),
            )
            .with_context(json!({
                "kind": "join",
                "id": join.id,
                "reason": "duplicate_id",
            })));
        }
        if !snapshot_join_ids.contains(&join.id) {
            return Err(candidate_error(
                SpeechCandidateErrorCode::UnknownJoin,
                format!("{path}.id"),
                format!("时序快照接缝 {} 不在索引快照中", join.id),
            )
            .with_context(json!({"kind": "join", "id": join.id})));
        }
        if join.timeline_frame < 0 || join.timeline_frame > parent_total_frames {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidRange,
                format!("{path}.timeline_frame"),
                format!(
                    "接缝 {} 的时间线位置 {} 超出父时间线 0..{}",
                    join.id, join.timeline_frame, parent_total_frames
                ),
            )
            .with_context(json!({
                "kind": "join",
                "id": join.id,
                "timeline_frame": join.timeline_frame,
                "parent_total_frames": parent_total_frames,
                "reason": "join_timeline_out_of_range",
            })));
        }
        if join.left_source_frame < 0 || join.right_source_frame <= join.left_source_frame {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidRange,
                format!("{path}.left_source_frame"),
                format!("接缝 {} 的左右源边界无效", join.id),
            )
            .with_context(json!({
                "kind": "join",
                "id": join.id,
                "left_source_frame": join.left_source_frame,
                "right_source_frame": join.right_source_frame,
                "reason": "invalid_join_source_gap",
            })));
        }
        if join.recoverable_source_start_frame < 0 || join.recoverable_source_end_frame < 0 {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidRange,
                format!("{path}.recoverable_source_start_frame"),
                format!("接缝 {} 的可恢复源区间为负", join.id),
            )
            .with_context(json!({
                "kind": "join",
                "id": join.id,
                "reason": "negative_recoverable_range",
            })));
        }
        let recoverable = SpeechFrameRange::new(
            join.recoverable_source_start_frame,
            join.recoverable_source_end_frame,
        );
        let restored = SpeechFrameRange::new(join.left_source_frame, join.right_source_frame);
        if recoverable.is_empty() || !recoverable.contains_range(restored) {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidRange,
                format!("{path}.recoverable_source_end_frame"),
                format!(
                    "接缝 {} 的可恢复源区间未覆盖缺口 {}..{}",
                    join.id, restored.start_frame, restored.end_frame
                ),
            )
            .with_context(json!({
                "kind": "join",
                "id": join.id,
                "recoverable_source_range": [recoverable.start_frame, recoverable.end_frame],
                "required_gap": [restored.start_frame, restored.end_frame],
                "reason": "recoverable_range_does_not_cover_gap",
            })));
        }
        validate_speed(
            &join.restore_speed,
            &format!("{path}.restore_speed"),
            &join.id,
        )?;
    }
    let _ = snapshot;
    Ok(())
}

fn validate_timing_shots(
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
    snapshot_shot_ids: &HashSet<String>,
) -> Result<(), SpeechCandidateError> {
    let mut seen: HashSet<String> = HashSet::new();
    for (index, shot) in timing.shots.iter().enumerate() {
        let path = format!("$.timing.shots[{index}]");
        validate_timing_id(&shot.id, &format!("{path}.id"), "shot")?;
        if !seen.insert(shot.id.clone()) {
            return Err(candidate_error(
                SpeechCandidateErrorCode::DuplicateId,
                format!("{path}.id"),
                format!("时序快照镜头 ID 重复：{}", shot.id),
            )
            .with_context(json!({
                "kind": "shot",
                "id": shot.id,
                "reason": "duplicate_id",
            })));
        }
        if !snapshot_shot_ids.contains(&shot.id) {
            return Err(candidate_error(
                SpeechCandidateErrorCode::UnknownShot,
                format!("{path}.id"),
                format!("时序快照镜头 {} 不在索引快照中", shot.id),
            )
            .with_context(json!({"kind": "shot", "id": shot.id})));
        }
        validate_timing_id(
            &shot.asset_id,
            &format!("{path}.asset_id"),
            "shot_asset",
        )?;
        if shot.source_in_frame < 0 || shot.source_in_frame >= shot.source_out_frame {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidRange,
                format!("{path}.source_in_frame"),
                format!("镜头 {} 的源区间无效", shot.id),
            )
            .with_context(json!({
                "kind": "shot",
                "id": shot.id,
                "reason": "invalid_source_range",
            })));
        }
        validate_speed(&shot.speed, &format!("{path}.speed"), &shot.id)?;
        if shot.track == 0 || shot.track > MAX_TRACKS {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidRange,
                format!("{path}.track"),
                format!(
                    "镜头 {} 的轨道号 {} 无效（允许 1–{MAX_TRACKS}）",
                    shot.id, shot.track
                ),
            )
            .with_context(json!({
                "kind": "shot",
                "id": shot.id,
                "track": shot.track,
                "max_track": MAX_TRACKS,
                "reason": "invalid_track",
            })));
        }
    }
    let _ = snapshot;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_pauses(
    input: &SpeechCandidateInput,
    clips: &[ValidatedClip],
    words: &[FlatWord],
    sentences: &[SentenceInfo],
    sentence_by_id: &HashMap<String, usize>,
    parent_total_frames: i64,
    all_ids: &mut HashSet<String>,
) -> Result<Vec<PauseInfo>, SpeechCandidateError> {
    let mut pauses: Vec<PauseInfo> = Vec::with_capacity(input.pauses.len());
    let mut pause_ids: HashSet<String> = HashSet::new();
    for (index, pause) in input.pauses.iter().enumerate() {
        let path = format!("$.pauses[{index}]");
        validate_extra_id(&pause.id, &format!("{path}.id"), "pause", all_ids)?;
        if !pause_ids.insert(pause.id.clone()) {
            return Err(candidate_error(
                SpeechCandidateErrorCode::DuplicateId,
                format!("{path}.id"),
                format!("停顿 ID 重复：{}", pause.id),
            )
            .with_context(json!({"kind": "pause", "id": pause.id, "reason": "duplicate_id"})));
        }
        let timeline_range =
            SpeechFrameRange::new(pause.timeline_start_frame, pause.timeline_end_frame);
        if timeline_range.is_empty() || timeline_range.start_frame < 0 {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidRange,
                format!("{path}.timeline_start_frame"),
                format!("停顿 {} 的时间线区间无效", pause.id),
            )
            .with_context(json!({
                "kind": "pause",
                "id": pause.id,
                "timeline_range": [timeline_range.start_frame, timeline_range.end_frame],
                "reason": "invalid_pause_range",
            })));
        }
        if timeline_range.end_frame > parent_total_frames {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidRange,
                format!("{path}.timeline_end_frame"),
                format!(
                    "停顿 {} 超出父时间线 0..{}",
                    pause.id, parent_total_frames
                ),
            )
            .with_context(json!({
                "kind": "pause",
                "id": pause.id,
                "timeline_end_frame": timeline_range.end_frame,
                "parent_total_frames": parent_total_frames,
                "reason": "pause_out_of_timeline",
            })));
        }
        let Some(clip_idx) = clips.iter().position(|clip| {
            clip.timeline_range.contains_range(timeline_range)
        }) else {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidRange,
                format!("{path}.timeline_start_frame"),
                format!("停顿 {} 不在任何单个主轨片段时间线区间内", pause.id),
            )
            .with_context(json!({
                "kind": "pause",
                "id": pause.id,
                "timeline_range": [timeline_range.start_frame, timeline_range.end_frame],
                "reason": "pause_out_of_clip",
            })));
        };
        let clip = &clips[clip_idx];
        for word in words.iter().filter(|word| word.clip_idx == clip_idx) {
            if ranges_overlap(word.timeline_range, timeline_range) {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::InvalidRange,
                    format!("{path}.timeline_start_frame"),
                    format!("停顿 {} 与词 {} 的时间线区间重叠", pause.id, word.word_id),
                )
                .with_context(json!({
                    "kind": "pause",
                    "id": pause.id,
                    "word": word.word_id,
                    "timeline_range": [timeline_range.start_frame, timeline_range.end_frame],
                    "word_timeline_range": [word.timeline_range.start_frame, word.timeline_range.end_frame],
                    "reason": "pause_overlaps_word",
                })));
            }
        }
        if let Some(existing) = pauses
            .iter()
            .find(|existing| ranges_overlap(existing.timeline_range, timeline_range))
        {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidRange,
                format!("{path}.timeline_start_frame"),
                format!(
                    "停顿 {} 与已有停顿 {} 的时间线区间重叠",
                    pause.id, existing.id
                ),
            )
            .with_context(json!({
                "kind": "pause",
                "id": pause.id,
                "existing_pause_id": existing.id,
                "timeline_range": [timeline_range.start_frame, timeline_range.end_frame],
                "existing_timeline_range": [
                    existing.timeline_range.start_frame,
                    existing.timeline_range.end_frame,
                ],
                "reason": "pause_overlap",
            })));
        }
        let source_range = match (pause.source_start_frame, pause.source_end_frame) {
            (Some(start), Some(end)) => {
                let range = SpeechFrameRange::new(start, end);
                if start < 0 || end <= start {
                    return Err(candidate_error(
                        SpeechCandidateErrorCode::InvalidRange,
                        format!("{path}.source_start_frame"),
                        format!("停顿 {} 的源区间无效", pause.id),
                    )
                    .with_context(json!({
                        "kind": "pause",
                        "id": pause.id,
                        "source_range": [start, end],
                        "reason": "invalid_pause_source_range",
                    })));
                }
                if !clip.source_range.contains_range(range) {
                    return Err(candidate_error(
                        SpeechCandidateErrorCode::InvalidRange,
                        format!("{path}.source_start_frame"),
                        format!("停顿 {} 的源区间超出片段源区间", pause.id),
                    )
                    .with_context(json!({
                        "kind": "pause",
                        "id": pause.id,
                        "source_range": [start, end],
                        "clip_source_range": [clip.source_range.start_frame, clip.source_range.end_frame],
                        "reason": "pause_source_out_of_clip",
                    })));
                }
                let expected_timeline_start = range
                    .start_frame
                    .checked_sub(clip.source_range.start_frame)
                    .and_then(|offset| checked_timeline_offset_for_source(offset, clip.speed))
                    .and_then(|offset| clip.timeline_range.start_frame.checked_add(offset))
                    .ok_or_else(|| {
                        candidate_error(
                            SpeechCandidateErrorCode::InvalidTiming,
                            format!("{path}.source_start_frame"),
                            format!("停顿 {} 的时间线起点换算溢出", pause.id),
                        )
                        .with_context(json!({
                            "kind": "pause",
                            "id": pause.id,
                            "reason": "pause_timeline_overflow",
                        }))
                    })?;
                let expected_timeline_end = range
                    .end_frame
                    .checked_sub(clip.source_range.start_frame)
                    .and_then(|offset| checked_timeline_offset_for_source(offset, clip.speed))
                    .and_then(|offset| clip.timeline_range.start_frame.checked_add(offset))
                    .ok_or_else(|| {
                        candidate_error(
                            SpeechCandidateErrorCode::InvalidTiming,
                            format!("{path}.source_end_frame"),
                            format!("停顿 {} 的时间线终点换算溢出", pause.id),
                        )
                        .with_context(json!({
                            "kind": "pause",
                            "id": pause.id,
                            "reason": "pause_timeline_overflow",
                        }))
                    })?;
                if expected_timeline_start != timeline_range.start_frame
                    || expected_timeline_end != timeline_range.end_frame
                {
                    return Err(candidate_error(
                        SpeechCandidateErrorCode::TimingMismatch,
                        format!("{path}.timeline_start_frame"),
                        format!("停顿 {} 的源/时间线区间与片段倍速不一致", pause.id),
                    )
                    .with_context(json!({
                        "kind": "pause",
                        "id": pause.id,
                        "provided_timeline_range": [timeline_range.start_frame, timeline_range.end_frame],
                        "computed_timeline_range": [expected_timeline_start, expected_timeline_end],
                        "speed": clip.speed,
                        "reason": "pause_timeline_mismatch",
                    })));
                }
                range
            }
            (None, None) => {
                let start = timeline_range
                    .start_frame
                    .checked_sub(clip.timeline_range.start_frame)
                    .and_then(|offset| checked_source_offset_for_timeline(offset, clip.speed))
                    .and_then(|offset| clip.source_range.start_frame.checked_add(offset))
                    .ok_or_else(|| {
                        candidate_error(
                            SpeechCandidateErrorCode::InvalidTiming,
                            format!("{path}.timeline_start_frame"),
                            format!("停顿 {} 的源区间换算溢出", pause.id),
                        )
                        .with_context(json!({
                            "kind": "pause",
                            "id": pause.id,
                            "reason": "pause_source_overflow",
                        }))
                    })?;
                let end = timeline_range
                    .end_frame
                    .checked_sub(clip.timeline_range.start_frame)
                    .and_then(|offset| checked_source_offset_for_timeline(offset, clip.speed))
                    .and_then(|offset| clip.source_range.start_frame.checked_add(offset))
                    .ok_or_else(|| {
                        candidate_error(
                            SpeechCandidateErrorCode::InvalidTiming,
                            format!("{path}.timeline_end_frame"),
                            format!("停顿 {} 的源区间终点换算溢出", pause.id),
                        )
                        .with_context(json!({
                            "kind": "pause",
                            "id": pause.id,
                            "reason": "pause_source_overflow",
                        }))
                    })?;
                let range = SpeechFrameRange::new(start, end);
                if range.is_empty() {
                    return Err(candidate_error(
                        SpeechCandidateErrorCode::InvalidRange,
                        format!("{path}.timeline_start_frame"),
                        format!(
                            "停顿 {} 在 {} 倍速下推导出的源区间为空：[{}, {})",
                            pause.id, clip.speed, start, end
                        ),
                    )
                    .with_context(json!({
                        "kind": "pause",
                        "id": pause.id,
                        "source_range": [start, end],
                        "speed": clip.speed,
                        "timeline_range": [timeline_range.start_frame, timeline_range.end_frame],
                        "reason": "empty_derived_source_range",
                    })));
                }
                if !clip.source_range.contains_range(range) {
                    return Err(candidate_error(
                        SpeechCandidateErrorCode::InvalidRange,
                        format!("{path}.source_start_frame"),
                        format!("停顿 {} 推算出的源区间超出片段源区间", pause.id),
                    )
                    .with_context(json!({
                        "kind": "pause",
                        "id": pause.id,
                        "source_range": [start, end],
                        "clip_source_range": [clip.source_range.start_frame, clip.source_range.end_frame],
                        "reason": "pause_source_out_of_clip",
                    })));
                }
                range
            }
            _ => {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::InvalidRange,
                    format!("{path}.source_start_frame"),
                    format!("停顿 {} 的源区间必须同时提供起点和终点", pause.id),
                )
                .with_context(json!({
                    "kind": "pause",
                    "id": pause.id,
                    "reason": "partial_source_range",
                })));
            }
        };
        if let Some(confidence) = pause.confidence {
            validate_confidence(&confidence, &format!("{path}.confidence"), &pause.id)?;
        }
        if let Some(sentence_id) = pause.sentence_id.as_deref() {
            validate_text_id(sentence_id, &format!("{path}.sentence_id"), "sentence")?;
            let Some(&sentence_idx) = sentence_by_id.get(sentence_id) else {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::UnknownSentence,
                    format!("{path}.sentence_id"),
                    format!("找不到停顿关联句：{sentence_id}"),
                )
                .with_context(json!({"kind": "sentence", "id": sentence_id})));
            };
            if sentences[sentence_idx].clip_idx != clip_idx {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::InvalidValue,
                    format!("{path}.sentence_id"),
                    format!("停顿 {} 关联句 {sentence_id} 不在同一片段", pause.id),
                )
                .with_context(json!({
                    "kind": "pause",
                    "id": pause.id,
                    "sentence": sentence_id,
                    "reason": "pause_sentence_clip_mismatch",
                })));
            }
        }
        pauses.push(PauseInfo {
            id: pause.id.clone(),
            clip_idx,
            timeline_range,
            source_range,
            confidence: pause.confidence,
            protected: pause.protected,
            demo: pause.demo,
            sentence_id: pause.sentence_id.clone(),
        });
    }
    Ok(pauses)
}

fn validate_demo_ranges(
    input: &SpeechCandidateInput,
    parent_total_frames: i64,
    all_ids: &mut HashSet<String>,
) -> Result<Vec<DemoRange>, SpeechCandidateError> {
    let mut ranges = Vec::with_capacity(input.recording_demo_ranges.len());
    let mut seen: HashSet<String> = HashSet::new();
    for (index, demo) in input.recording_demo_ranges.iter().enumerate() {
        let path = format!("$.recording_demo_ranges[{index}]");
        validate_extra_id(&demo.id, &format!("{path}.id"), "recording_demo_range", all_ids)?;
        if !seen.insert(demo.id.clone()) {
            return Err(candidate_error(
                SpeechCandidateErrorCode::DuplicateId,
                format!("{path}.id"),
                format!("录屏演示区间 ID 重复：{}", demo.id),
            )
            .with_context(json!({
                "kind": "recording_demo_range",
                "id": demo.id,
                "reason": "duplicate_id",
            })));
        }
        let range = SpeechFrameRange::new(demo.timeline_start_frame, demo.timeline_end_frame);
        if range.is_empty() || range.start_frame < 0 || range.end_frame > parent_total_frames {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidRange,
                format!("{path}.timeline_start_frame"),
                format!("录屏演示区间 {} 的时间线区间无效或超出父时间线", demo.id),
            )
            .with_context(json!({
                "kind": "recording_demo_range",
                "id": demo.id,
                "timeline_range": [range.start_frame, range.end_frame],
                "parent_total_frames": parent_total_frames,
                "reason": "invalid_demo_range",
            })));
        }
        let _ = &demo.label;
        ranges.push(DemoRange {
            id: demo.id.clone(),
            range,
        });
    }
    Ok(ranges)
}

fn validate_protected_ranges(
    input: &SpeechCandidateInput,
    words: &[FlatWord],
    word_by_id: &HashMap<String, usize>,
    sentence_by_id: &HashMap<String, usize>,
    parent_total_frames: i64,
    all_ids: &mut HashSet<String>,
) -> Result<Vec<ProtectedRangeInfo>, SpeechCandidateError> {
    let mut ranges = Vec::with_capacity(input.protected_ranges.len());
    let mut seen: HashSet<String> = HashSet::new();
    for (index, range) in input.protected_ranges.iter().enumerate() {
        let path = format!("$.protected_ranges[{index}]");
        validate_extra_id(&range.id, &format!("{path}.id"), "protected_range", all_ids)?;
        if !seen.insert(range.id.clone()) {
            return Err(candidate_error(
                SpeechCandidateErrorCode::DuplicateId,
                format!("{path}.id"),
                format!("保护区 ID 重复：{}", range.id),
            )
            .with_context(json!({
                "kind": "protected_range",
                "id": range.id,
                "reason": "duplicate_id",
            })));
        }
        if range.word_ids.is_empty()
            && range.sentence_ids.is_empty()
            && range.timeline_start_frame.is_none()
            && range.timeline_end_frame.is_none()
        {
            return Err(candidate_error(
                SpeechCandidateErrorCode::InvalidValue,
                format!("{path}.id"),
                format!("保护区 {} 至少需要一个时间线区间、词 ID 或句 ID 选择器", range.id),
            )
            .with_context(json!({
                "kind": "protected_range",
                "id": range.id,
                "reason": "empty_protected_selector",
            })));
        }
        let timeline_range = match (
            range.timeline_start_frame,
            range.timeline_end_frame,
        ) {
            (Some(start), Some(end)) => {
                let timeline_range = SpeechFrameRange::new(start, end);
                if timeline_range.is_empty()
                    || start < 0
                    || end > parent_total_frames
                {
                    return Err(candidate_error(
                        SpeechCandidateErrorCode::InvalidRange,
                        format!("{path}.timeline_start_frame"),
                        format!("保护区 {} 的时间线区间无效或超出父时间线", range.id),
                    )
                    .with_context(json!({
                        "kind": "protected_range",
                        "id": range.id,
                        "timeline_range": [start, end],
                        "parent_total_frames": parent_total_frames,
                        "reason": "invalid_protected_range",
                    })));
                }
                Some(timeline_range)
            }
            (None, None) => None,
            _ => {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::InvalidRange,
                    format!("{path}.timeline_start_frame"),
                    format!("保护区 {} 的时间线区间必须同时提供起点和终点", range.id),
                )
                .with_context(json!({
                    "kind": "protected_range",
                    "id": range.id,
                    "reason": "partial_timeline_range",
                })));
            }
        };
        for (word_index, word_id) in range.word_ids.iter().enumerate() {
            validate_text_id(
                word_id,
                &format!("{path}.word_ids[{word_index}]"),
                "word",
            )?;
            if !word_by_id.contains_key(word_id) {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::UnknownWord,
                    format!("{path}.word_ids[{word_index}]"),
                    format!("找不到保护区引用的词：{word_id}"),
                )
                .with_context(json!({"kind": "word", "id": word_id})));
            }
        }
        for (sentence_index, sentence_id) in range.sentence_ids.iter().enumerate() {
            validate_text_id(
                sentence_id,
                &format!("{path}.sentence_ids[{sentence_index}]"),
                "sentence",
            )?;
            if !sentence_by_id.contains_key(sentence_id) {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::UnknownSentence,
                    format!("{path}.sentence_ids[{sentence_index}]"),
                    format!("找不到保护区引用的句：{sentence_id}"),
                )
                .with_context(json!({"kind": "sentence", "id": sentence_id})));
            }
        }
        let _ = words;
        ranges.push(ProtectedRangeInfo {
            id: range.id.clone(),
            locked: range.locked,
            reason: range.reason.clone(),
            word_ids: range.word_ids.clone(),
            sentence_ids: range.sentence_ids.clone(),
            timeline_range,
        });
    }
    Ok(ranges)
}

fn validate_snapshot_id(
    value: &str,
    path: &str,
    kind: &str,
) -> Result<(), SpeechCandidateError> {
    if value.trim().is_empty() {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidSnapshot,
            path,
            format!("索引快照 {kind} ID 不能为空"),
        )
        .with_context(json!({"kind": kind, "id": value, "reason": "empty_id"})));
    }
    if value != value.trim() {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidSnapshot,
            path,
            format!("索引快照 {kind} ID 不能包含首尾空白：{value:?}"),
        )
        .with_context(json!({"kind": kind, "id": value, "reason": "padded_id"})));
    }
    Ok(())
}

fn insert_snapshot_global_id(
    seen: &mut HashSet<String>,
    id: &str,
    kind: &str,
    path: &str,
) -> Result<(), SpeechCandidateError> {
    if !seen.insert(id.to_string()) {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidSnapshot,
            path,
            format!("索引快照 ID 冲突：{kind} {id} 与已有对象同名"),
        )
        .with_context(json!({
            "kind": kind,
            "id": id,
            "reason": "duplicate_id",
        })));
    }
    Ok(())
}

fn validate_timing_id(
    value: &str,
    path: &str,
    kind: &str,
) -> Result<(), SpeechCandidateError> {
    if value.trim().is_empty() {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidTiming,
            path,
            format!("时序快照 {kind} ID 不能为空"),
        )
        .with_context(json!({"kind": kind, "id": value, "reason": "empty_id"})));
    }
    if value != value.trim() {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidTiming,
            path,
            format!("时序快照 {kind} ID 不能包含首尾空白：{value:?}"),
        )
        .with_context(json!({"kind": kind, "id": value, "reason": "padded_id"})));
    }
    Ok(())
}

fn validate_text_id(
    value: &str,
    path: &str,
    kind: &str,
) -> Result<(), SpeechCandidateError> {
    if value.trim().is_empty() {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidValue,
            path,
            format!("{kind} ID 不能为空"),
        )
        .with_context(json!({"kind": kind, "id": value, "reason": "empty_id"})));
    }
    if value != value.trim() {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidValue,
            path,
            format!("{kind} ID 不能包含首尾空白：{value:?}"),
        )
        .with_context(json!({"kind": kind, "id": value, "reason": "padded_id"})));
    }
    Ok(())
}

fn validate_extra_id(
    value: &str,
    path: &str,
    kind: &str,
    all_ids: &mut HashSet<String>,
) -> Result<(), SpeechCandidateError> {
    validate_text_id(value, path, kind)?;
    if !all_ids.insert(value.to_string()) {
        return Err(candidate_error(
            SpeechCandidateErrorCode::DuplicateId,
            path,
            format!("{kind} ID 与已有对象冲突或重复：{value}"),
        )
        .with_context(json!({
            "kind": kind,
            "id": value,
            "reason": "duplicate_id",
        })));
    }
    Ok(())
}

fn validate_speed(
    speed: &f32,
    path: &str,
    id: &str,
) -> Result<(), SpeechCandidateError> {
    if !speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(speed) {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidSpeed,
            path,
            format!("{id} 的倍速无效：{speed}（允许 {MIN_SPEED}–{MAX_SPEED}）"),
        )
        .with_context(json!({
            "id": id,
            "speed": speed,
            "min": MIN_SPEED,
            "max": MAX_SPEED,
            "reason": "invalid_speed",
        })));
    }
    Ok(())
}

fn validate_confidence(
    confidence: &f32,
    path: &str,
    id: &str,
) -> Result<(), SpeechCandidateError> {
    if !confidence.is_finite() || !(0.0..=1.0).contains(confidence) {
        return Err(candidate_error(
            SpeechCandidateErrorCode::InvalidConfidence,
            path,
            format!("{id} 的置信度无效：{confidence}（允许 0..=1）"),
        )
        .with_context(json!({
            "id": id,
            "confidence": confidence,
            "reason": "invalid_confidence",
        })));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Candidate generation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct SafeWindowBlock {
    reason: SpeechReasonCode,
    detail: &'static str,
}

#[derive(Clone, Copy, Debug)]
struct RepeatEvent {
    sentence_idx: usize,
    kind: RepeatEventKind,
}

#[derive(Clone, Copy, Debug)]
enum RepeatEventKind {
    Emphasis {
        first_flat: usize,
        last_flat: usize,
    },
    Restatement {
        old_start: usize,
        old_end: usize,
        final_start: usize,
        final_end: usize,
        pattern: RestatementPattern,
    },
}

#[derive(Clone, Copy, Debug)]
enum RestatementPattern {
    IncompletePrefix {
        ambiguous_single: bool,
        has_disfluency_role: bool,
        leading_emphasis: bool,
    },
    DuplicateComplete {
        has_disfluency_role: bool,
        leading_emphasis: bool,
    },
}

fn build_report(mut validated: ValidatedInput) -> SpeechCandidateReport {
    annotate_semantics(&mut validated);
    let repeat_events = collect_repeat_events(&validated);

    // Emphasis repeat protection must be attached before candidate decisions.
    for event in &repeat_events {
        if let RepeatEventKind::Emphasis {
            first_flat,
            last_flat,
        } = event.kind
        {
            for word_idx in first_flat..=last_flat {
                push_protection(
                    &mut validated.words[word_idx].protections,
                    ProtectionMark {
                        reason: SpeechProtectionReason::Emphasis,
                        source_id: None,
                        locked: false,
                        detail: Some("emphasis_repeat".to_string()),
                    },
                );
            }
        }
    }

    let mut builder = CandidateBuilder::new(&validated);
    builder.process_emphasis_and_roles(&repeat_events);
    builder.process_restatements(&repeat_events);
    builder.process_tone_and_fillers();
    builder.process_remaining_protected();
    builder.process_pauses(&validated);

    let mut candidates = builder.drafts;
    candidates.sort_by(|a, b| {
        let a_start = a.timeline_range.map(|range| range.start_frame).unwrap_or(i64::MAX);
        let b_start = b.timeline_range.map(|range| range.start_frame).unwrap_or(i64::MAX);
        let a_end = a.timeline_range.map(|range| range.end_frame).unwrap_or(i64::MAX);
        let b_end = b.timeline_range.map(|range| range.end_frame).unwrap_or(i64::MAX);
        a_start
            .cmp(&b_start)
            .then_with(|| a_end.cmp(&b_end))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.decision.cmp(&b.decision))
            .then_with(|| a.pause_id.cmp(&b.pause_id))
            .then_with(|| a.word_ids.cmp(&b.word_ids))
    });
    for (index, candidate) in candidates.iter_mut().enumerate() {
        candidate.candidate_id = format!("cand-{:04}", index + 1);
    }

    let summary = summarize_report(&validated, &candidates);
    SpeechCandidateReport {
        schema_version: SPEECH_CANDIDATES_SCHEMA_V1.to_string(),
        project_id: validated.project_id.clone(),
        snapshot_id: validated.snapshot_id.clone(),
        revision_id: validated.revision_id.clone(),
        mode: SpeechRhythmMode::Natural,
        candidates,
        summary,
    }
}

fn annotate_semantics(validated: &mut ValidatedInput) {
    let demo_timeline_ranges: Vec<(String, SpeechFrameRange)> = validated
        .demo_ranges
        .iter()
        .map(|demo| (demo.id.clone(), demo.range))
        .collect();
    let sentence_count = validated.sentences.len();
    for sentence_idx in 0..sentence_count {
        let word_indices = validated.sentences[sentence_idx].word_indices.clone();
        let mut demo_context = validated.sentences[sentence_idx].demo_context;
        let mut demo_source_id: Option<String> = None;
        for &word_idx in &word_indices {
            let word = &validated.words[word_idx];
            if word.roles.contains(&SpeechWordRole::Demo)
                || is_demo_keyword(&word.norm)
            {
                demo_context = true;
            }
            for (demo_id, range) in &demo_timeline_ranges {
                if ranges_overlap(word.timeline_range, *range) {
                    demo_context = true;
                    if demo_source_id.is_none() {
                        demo_source_id = Some(demo_id.clone());
                    }
                }
            }
        }
        validated.sentences[sentence_idx].demo_context = demo_context;
        if demo_context {
            for &word_idx in &word_indices {
                validated.words[word_idx].is_demo_context = true;
            }
        }

        // Numeric / negation / correction markers.
        let mut number_positions: Vec<usize> = Vec::new();
        let mut marker_positions: Vec<usize> = Vec::new();
        for (pos, &word_idx) in word_indices.iter().enumerate() {
            let word = &mut validated.words[word_idx];
            let norm = word.norm.clone();
            let number_text = is_number_token(&norm);
            let number_unit = is_number_unit_token(&norm);
            let negation_text = is_negation_token(&norm);
            let correction_text = is_correction_marker(&norm);
            let role_number = word.roles.contains(&SpeechWordRole::Number);
            let role_negation = word.roles.contains(&SpeechWordRole::Negation);
            let role_correction = word.roles.contains(&SpeechWordRole::Correction);
            word.is_number = number_text || role_number;
            word.is_number_unit = number_unit;
            word.is_negation = negation_text || role_negation;
            word.is_correction_marker = correction_text || role_correction;
            if word.is_number {
                number_positions.push(pos);
            }
            if word.is_correction_marker {
                marker_positions.push(pos);
            }
        }
        let correction_relation =
            !number_positions.is_empty() && !marker_positions.is_empty();
        if correction_relation {
            if number_positions.len() >= 2 {
                let last_pos = *number_positions.last().unwrap_or(&0);
                for &pos in &number_positions {
                    let word_idx = word_indices[pos];
                    if pos == last_pos {
                        validated.words[word_idx].is_corrected_amount = true;
                    } else {
                        validated.words[word_idx].is_superseded_amount = true;
                    }
                }
            } else if let Some(&pos) = number_positions.last() {
                let has_corrective = marker_positions.iter().any(|&marker_pos| {
                    let marker_idx = word_indices[marker_pos];
                    let marker = &validated.words[marker_idx];
                    is_corrective_marker_token(&marker.norm)
                        || marker.roles.contains(&SpeechWordRole::Correction)
                });
                if has_corrective {
                    validated.words[word_indices[pos]].is_corrected_amount = true;
                }
            }
            for &pos in &number_positions {
                let word_idx = word_indices[pos];
                validated.words[word_idx].in_correction_relation = true;
            }
            for &pos in &marker_positions {
                let word_idx = word_indices[pos];
                validated.words[word_idx].in_correction_relation = true;
            }
            for &word_idx in &word_indices {
                if validated.words[word_idx].is_negation {
                    validated.words[word_idx].in_correction_relation = true;
                }
            }
        }

        // Tone/response particles at sentence boundaries.
        let nonempty_positions: Vec<usize> = word_indices
            .iter()
            .enumerate()
            .filter(|(_, word_idx)| !validated.words[**word_idx].norm.is_empty())
            .map(|(pos, _)| pos)
            .collect();
        let first_nonempty = nonempty_positions.first().copied();
        let last_nonempty = nonempty_positions.last().copied();
        let nonempty_count = nonempty_positions.len();
        for (pos, &word_idx) in word_indices.iter().enumerate() {
            let norm = validated.words[word_idx].norm.clone();
            let role_tone = validated.words[word_idx]
                .roles
                .contains(&SpeechWordRole::Tone);
            let mut tone_reason = None;
            if role_tone {
                tone_reason = Some(SpeechProtectionReason::ToneResponse);
            } else if is_tone_token(&norm)
                && (Some(pos) == first_nonempty
                    || Some(pos) == last_nonempty
                    || nonempty_count <= 1)
            {
                if is_tone_particle(&norm)
                    && (Some(pos) == last_nonempty || nonempty_count <= 1)
                {
                    tone_reason = Some(SpeechProtectionReason::ToneParticle);
                } else {
                    tone_reason = Some(SpeechProtectionReason::ToneResponse);
                }
            } else if is_tone_particle(&norm) && Some(pos) == last_nonempty {
                tone_reason = Some(SpeechProtectionReason::ToneParticle);
            }
            if let Some(reason) = tone_reason {
                validated.words[word_idx].tone_reason = Some(reason);
            }
        }
        let _ = demo_source_id;
    }

    // Convert semantic flags into protection marks (idempotent dedupe).
    for word in &mut validated.words {
        if word.is_negation {
            push_protection(
                &mut word.protections,
                ProtectionMark {
                    reason: SpeechProtectionReason::Negation,
                    source_id: None,
                    locked: false,
                    detail: Some("text_negation".to_string()),
                },
            );
        }
        if word.is_number || word.is_number_unit {
            push_protection(
                &mut word.protections,
                ProtectionMark {
                    reason: SpeechProtectionReason::Number,
                    source_id: None,
                    locked: false,
                    detail: Some("number_or_unit".to_string()),
                },
            );
        }
        if word.is_corrected_amount {
            push_protection(
                &mut word.protections,
                ProtectionMark {
                    reason: SpeechProtectionReason::CorrectedAmount,
                    source_id: None,
                    locked: false,
                    detail: Some("corrected_amount".to_string()),
                },
            );
        }
        if word.is_superseded_amount {
            push_protection(
                &mut word.protections,
                ProtectionMark {
                    reason: SpeechProtectionReason::SupersededAmount,
                    source_id: None,
                    locked: false,
                    detail: Some("superseded_amount".to_string()),
                },
            );
        }
        if word.is_correction_marker {
            push_protection(
                &mut word.protections,
                ProtectionMark {
                    reason: SpeechProtectionReason::CorrectionMarker,
                    source_id: None,
                    locked: false,
                    detail: Some("correction_marker".to_string()),
                },
            );
        }
        if word.in_correction_relation {
            push_protection(
                &mut word.protections,
                ProtectionMark {
                    reason: SpeechProtectionReason::CorrectionRelation,
                    source_id: None,
                    locked: false,
                    detail: Some("correction_relation".to_string()),
                },
            );
        }
        if word.is_demo_context {
            push_protection(
                &mut word.protections,
                ProtectionMark {
                    reason: SpeechProtectionReason::DemoContext,
                    source_id: None,
                    locked: false,
                    detail: Some("recording_demo_context".to_string()),
                },
            );
        }
        if let Some(tone_reason) = word.tone_reason {
            push_protection(
                &mut word.protections,
                ProtectionMark {
                    reason: tone_reason,
                    source_id: None,
                    locked: false,
                    detail: Some("tone_or_response".to_string()),
                },
            );
        }
        if word.roles.contains(&SpeechWordRole::Emphasis) {
            push_protection(
                &mut word.protections,
                ProtectionMark {
                    reason: SpeechProtectionReason::Emphasis,
                    source_id: None,
                    locked: false,
                    detail: Some("role:emphasis".to_string()),
                },
            );
        }
    }
}

fn collect_repeat_events(validated: &ValidatedInput) -> Vec<RepeatEvent> {
    let mut events = Vec::new();
    for (sentence_idx, sentence) in validated.sentences.iter().enumerate() {
        let word_indices = &sentence.word_indices;
        let mut seq: Vec<usize> = Vec::new();
        for &flat in word_indices {
            if !validated.words[flat].norm.is_empty() {
                seq.push(flat);
            }
        }
        let mut i = 0usize;
        while i < seq.len() {
            let remaining = seq.len().saturating_sub(i);
            // Support long repeated prefixes/restatements (e.g. 5+ words), not
            // only short 1-4 word blocks.
            let max_len = remaining / 2;
            let mut found_len = 0usize;
            for len in (1..=max_len).rev() {
                let mut matches = true;
                for k in 0..len {
                    if validated.words[seq[i + k]].norm != validated.words[seq[i + len + k]].norm {
                        matches = false;
                        break;
                    }
                }
                if matches {
                    found_len = len;
                    break;
                }
            }
            if found_len == 0 {
                i += 1;
                continue;
            }
            let len = found_len;
            let first_flat = seq[i];
            let first_end_flat = seq[i + len - 1];
            let second_flat = seq[i + len];
            let block_has_explicit_emphasis_role = (0..len).any(|k| {
                validated.words[seq[i + k]]
                    .roles
                    .contains(&SpeechWordRole::Emphasis)
            });
            let block_all_emphasis = (0..len).all(|k| {
                let word = &validated.words[seq[i + k]];
                is_emphasis_word(&word.norm)
                    || word.roles.contains(&SpeechWordRole::Emphasis)
            });
            let is_emphasis = (len == 1
                && (is_emphasis_word(&validated.words[first_flat].norm)
                    || validated.words[first_flat]
                        .roles
                        .contains(&SpeechWordRole::Emphasis)))
                || (len > 1 && (block_all_emphasis || block_has_explicit_emphasis_role));
            if is_emphasis {
                let mut end_seq = i + 2 * len;
                if len == 1 {
                    while end_seq < seq.len()
                        && validated.words[seq[end_seq]].norm
                            == validated.words[seq[i]].norm
                    {
                        end_seq += 1;
                    }
                }
                let last_flat = seq[end_seq - 1];
                events.push(RepeatEvent {
                    sentence_idx,
                    kind: RepeatEventKind::Emphasis {
                        first_flat,
                        last_flat,
                    },
                });
                i = end_seq;
                continue;
            }
            let continuation = i + 2 * len < seq.len();
            let has_disfluency_role = (0..len).any(|k| {
                let word = &validated.words[seq[i + k]];
                word.roles.contains(&SpeechWordRole::Disfluency)
                    || word.roles.contains(&SpeechWordRole::Restatement)
            });
            // Multi-word repeated block starting with an emphasis word (e.g.
            // 非常重要/真的很重要/真的 很 重要) is likely deliberate emphasis,
            // not a retake. Without explicit Disfluency/Restatement role it must
            // not auto-delete; keep ordinary blocks like 未来 非常 不错 ... as
            // normal restatements (leading token is not an emphasis word).
            let leading_emphasis = len > 1
                && !has_disfluency_role
                && (is_emphasis_word(&validated.words[first_flat].norm)
                    || validated.words[first_flat]
                        .roles
                        .contains(&SpeechWordRole::Emphasis));
            let pattern = if continuation {
                RestatementPattern::IncompletePrefix {
                    ambiguous_single: len == 1,
                    has_disfluency_role,
                    leading_emphasis,
                }
            } else {
                RestatementPattern::DuplicateComplete {
                    has_disfluency_role,
                    leading_emphasis,
                }
            };
            let final_start = second_flat;
            let final_end = *word_indices
                .last()
                .unwrap_or(&(second_flat.max(first_end_flat)));
            events.push(RepeatEvent {
                sentence_idx,
                kind: RepeatEventKind::Restatement {
                    old_start: first_flat,
                    old_end: first_end_flat,
                    final_start,
                    final_end,
                    pattern,
                },
            });
            break;
        }
    }
    events
}

struct CandidateBuilder<'a> {
    validated: &'a ValidatedInput,
    assigned: Vec<bool>,
    drafts: Vec<WordActionCandidate>,
}

impl<'a> CandidateBuilder<'a> {
    fn new(validated: &'a ValidatedInput) -> Self {
        Self {
            validated,
            assigned: vec![false; validated.words.len()],
            drafts: Vec::new(),
        }
    }

    fn process_emphasis_and_roles(&mut self, events: &[RepeatEvent]) {
        for event in events {
            if let RepeatEventKind::Emphasis {
                first_flat,
                last_flat,
            } = event.kind
            {
                if self.any_assigned(first_flat, last_flat) {
                    continue;
                }
                let reason_codes = vec![SpeechReasonCode::EmphasisRepeat];
                let candidate = self.forced_keep_word_candidate(
                    SpeechCandidateKind::Emphasis,
                    first_flat,
                    last_flat,
                    reason_codes,
                    0.95,
                    "重复强调受保护，保留两次重读及上下文",
                );
                self.mark_assigned(first_flat, last_flat);
                self.drafts.push(candidate);
            }
        }
        for word_idx in 0..self.validated.words.len() {
            if self.assigned[word_idx] {
                continue;
            }
            if self.validated.words[word_idx]
                .roles
                .contains(&SpeechWordRole::Emphasis)
            {
                let candidate = self.forced_keep_word_candidate(
                    SpeechCandidateKind::Emphasis,
                    word_idx,
                    word_idx,
                    vec![SpeechReasonCode::EmphasisMarked],
                    0.95,
                    "显式强调词受保护，保留重读",
                );
                self.assigned[word_idx] = true;
                self.drafts.push(candidate);
            }
        }
        let _ = &self.validated.sentences;
    }

    fn restatement_final_score(&self, final_start: usize, final_end: usize) -> (f32, bool) {
        let mut explicit_min: Option<f32> = None;
        let mut uncertain = false;
        for idx in final_start..=final_end {
            let word = &self.validated.words[idx];
            if let Some(confidence) = word.confidence {
                explicit_min = Some(explicit_min.map_or(confidence, |min| min.min(confidence)));
            }
            if word.roles.contains(&SpeechWordRole::Uncertain) {
                uncertain = true;
            }
        }
        let mut score = explicit_min.unwrap_or(0.95);
        if uncertain {
            score = score.min(0.50);
        }
        let score = score.clamp(0.0, 1.0);
        let low = uncertain
            || score < KEEP_CONFIDENCE_THRESHOLD
            || explicit_min.is_some_and(|value| value < KEEP_CONFIDENCE_THRESHOLD);
        (score, low)
    }

    fn process_restatements(&mut self, events: &[RepeatEvent]) {
        for event in events {
            let RepeatEventKind::Restatement {
                old_start,
                old_end,
                final_start,
                final_end,
                pattern,
            } = event.kind
            else {
                continue;
            };
            let _ = event.sentence_idx;
            let (final_score, final_low) = self.restatement_final_score(final_start, final_end);
            if !self.any_assigned(old_start, old_end) {
                let (base_score, reasons) = match pattern {
                    RestatementPattern::IncompletePrefix {
                        ambiguous_single,
                        has_disfluency_role,
                        leading_emphasis,
                    } => {
                        if leading_emphasis {
                            let score = if has_disfluency_role { 0.94 } else { 0.72 };
                            (
                                score,
                                vec![
                                    SpeechReasonCode::RestatementIncomplete,
                                    SpeechReasonCode::AmbiguousContext,
                                ],
                            )
                        } else if ambiguous_single {
                            let score = if has_disfluency_role { 0.90 } else { 0.72 };
                            (
                                score,
                                vec![
                                    SpeechReasonCode::RestatementIncomplete,
                                    SpeechReasonCode::AmbiguousContext,
                                ],
                            )
                        } else {
                            let score = if has_disfluency_role { 0.94 } else { 0.90 };
                            (score, vec![SpeechReasonCode::RestatementIncomplete])
                        }
                    }
                    RestatementPattern::DuplicateComplete {
                        has_disfluency_role,
                        leading_emphasis,
                    } => {
                        let score = if has_disfluency_role {
                            0.92
                        } else if leading_emphasis {
                            0.72
                        } else {
                            0.78
                        };
                        let mut reasons = vec![SpeechReasonCode::RestatementDuplicate];
                        if leading_emphasis {
                            reasons.push(SpeechReasonCode::AmbiguousContext);
                        }
                        (score, reasons)
                    }
                };
                let score = self.effective_word_score(base_score, old_start, old_end);
                let safe = word_range_safe_window(
                    old_start,
                    old_end,
                    &self.validated.clips,
                    &self.validated.words,
                );
                let mut candidate = self.word_event_candidate(
                    SpeechCandidateKind::Restatement,
                    old_start,
                    old_end,
                    reasons,
                    score,
                    safe,
                    "检测到重录/重复开头：优先保留最终完整版本",
                    "不完整或旧的重录片段可删除（已校验安全窗口）",
                );
                let protected_old = self.range_has_protection(old_start, old_end);
                if protected_old && candidate.decision != SpeechCandidateDecision::Keep {
                    candidate = self.forced_keep_word_candidate(
                        SpeechCandidateKind::Restatement,
                        old_start,
                        old_end,
                        vec![
                            SpeechReasonCode::RestatementIncomplete,
                            SpeechReasonCode::RestatementProtected,
                        ],
                        score,
                        "重录候选命中保护区，保留旧片段，不自动删除",
                    );
                }
                // Final complete version low confidence/Uncertain: never delete old take.
                if final_low && !candidate.protected {
                    if candidate.decision == SpeechCandidateDecision::Delete {
                        candidate.decision = SpeechCandidateDecision::Review;
                        candidate.action = SpeechCandidateAction::Review;
                        candidate.safe_window = None;
                        candidate.explanation = "最终完整版本存在低置信词，旧重录片段不自动删除，转人工复核"
                            .to_string();
                    }
                    if candidate.decision == SpeechCandidateDecision::Review {
                        candidate.confidence.score =
                            candidate.confidence.score.min(final_score);
                        candidate.confidence.level =
                            confidence_level(candidate.confidence.score);
                        if !candidate
                            .reason_codes
                            .contains(&SpeechReasonCode::LowConfidence)
                        {
                            candidate.reason_codes.push(SpeechReasonCode::LowConfidence);
                            candidate.reason_codes = sorted_reasons(candidate.reason_codes);
                        }
                    }
                }
                self.mark_assigned(old_start, old_end);
                self.drafts.push(candidate);
            }

            let unassigned_final: Vec<usize> = (final_start..=final_end)
                .filter(|&idx| !self.assigned[idx])
                .collect();
            if let (Some(&first), Some(&last)) =
                (unassigned_final.first(), unassigned_final.last())
            {
                let mut final_reasons = vec![SpeechReasonCode::FinalCompleteRestatement];
                if final_low {
                    final_reasons.push(SpeechReasonCode::LowConfidence);
                }
                let final_explanation = if final_low {
                    "保留最终完整重录版本（低置信，需人工确认）"
                } else {
                    "保留最终完整重录版本及其词句 ID"
                };
                let candidate = self.forced_keep_word_candidate(
                    SpeechCandidateKind::Restatement,
                    first,
                    last,
                    final_reasons,
                    final_score,
                    final_explanation,
                );
                for &idx in &unassigned_final {
                    self.assigned[idx] = true;
                }
                self.drafts.push(candidate);
            }
        }
    }

    fn process_tone_and_fillers(&mut self) {
        // Response/tone particles first: they are protected and produce Keep candidates.
        for word_idx in 0..self.validated.words.len() {
            if self.assigned[word_idx] {
                continue;
            }
            let word = &self.validated.words[word_idx];
            if let Some(tone_reason) = word.tone_reason {
                let reason = match tone_reason {
                    SpeechProtectionReason::ToneParticle => {
                        SpeechReasonCode::ToneParticleProtected
                    }
                    _ => SpeechReasonCode::ToneResponseProtected,
                };
                let candidate = self.forced_keep_word_candidate(
                    SpeechCandidateKind::Tone,
                    word_idx,
                    word_idx,
                    vec![reason],
                    1.0,
                    "句首/句尾或显式标记的语气承担回应与情绪，默认保留",
                );
                self.assigned[word_idx] = true;
                self.drafts.push(candidate);
            }
        }

        // High-confidence fillers can become delete candidates; low confidence stays.
        for word_idx in 0..self.validated.words.len() {
            if self.assigned[word_idx] {
                continue;
            }
            let word = &self.validated.words[word_idx];
            let Some(strength) = filler_strength(word) else {
                continue;
            };
            let has_role = word.roles.contains(&SpeechWordRole::Filler)
                || word.roles.contains(&SpeechWordRole::Disfluency);
            if strength == FillerStrength::Weak && !has_role && word.delete_hint != Some(true) {
                continue;
            }
            let mut score = if let Some(confidence) = word.confidence {
                confidence
            } else if has_role {
                0.92
            } else if word.delete_hint == Some(true) {
                0.80
            } else if strength == FillerStrength::Strong {
                0.75
            } else {
                0.70
            };
            if word.roles.contains(&SpeechWordRole::Uncertain) {
                score = score.min(0.50);
            }
            let safe = word_range_safe_window(
                word_idx,
                word_idx,
                &self.validated.clips,
                &self.validated.words,
            );
            let reasons = match strength {
                FillerStrength::Strong if is_hesitation_token(&word.norm) => {
                    vec![
                        SpeechReasonCode::FillerCandidate,
                        SpeechReasonCode::FillerHesitation,
                    ]
                }
                _ => vec![SpeechReasonCode::FillerCandidate],
            };
            let candidate = self.word_event_candidate(
                SpeechCandidateKind::Filler,
                word_idx,
                word_idx,
                reasons,
                score,
                safe,
                "语气词/口头禅证据不足或低置信，保留或转人工复核",
                "高置信填充词/口头禅，已校验安全窗口后生成删除候选",
            );
            self.assigned[word_idx] = true;
            self.drafts.push(candidate);
        }
    }

    fn process_remaining_protected(&mut self) {
        for word_idx in 0..self.validated.words.len() {
            if self.assigned[word_idx] {
                continue;
            }
            let word = &self.validated.words[word_idx];
            if word.protections.is_empty() {
                continue;
            }
            let kind = protected_kind(word);
            let mut reasons = Vec::new();
            if let Some(primary) = primary_protection(&word.protections) {
                reasons.push(protection_reason_code(primary.reason));
            }
            let candidate = self.forced_keep_word_candidate(
                kind,
                word_idx,
                word_idx,
                reasons,
                1.0,
                "命中锁定/保护区或语义保护词（否定、数字、修正、录屏上下文等），必须保留",
            );
            self.assigned[word_idx] = true;
            self.drafts.push(candidate);
        }
    }

    fn process_pauses(&mut self, validated: &ValidatedInput) {
        for pause in &validated.pauses {
            let clip = validated.clip(pause.clip_idx);
            let mut marks: Vec<ProtectionMark> = Vec::new();
            let mut reason_codes: Vec<SpeechReasonCode> = Vec::new();
            let mut evidence_suffix = String::new();

            // 1. Snapshot clip-level locks/protection cover every pause in the clip.
            if clip.locked {
                push_protection(
                    &mut marks,
                    ProtectionMark {
                        reason: SpeechProtectionReason::Locked,
                        source_id: Some(clip.id.clone()),
                        locked: true,
                        detail: Some("clip_locked".to_string()),
                    },
                );
            } else if clip.protected {
                push_protection(
                    &mut marks,
                    ProtectionMark {
                        reason: SpeechProtectionReason::Protected,
                        source_id: Some(clip.id.clone()),
                        locked: false,
                        detail: Some("clip_protected".to_string()),
                    },
                );
            }

            // 2. Related sentences: explicit sentence_id plus any sentence whose
            //    word span contains the pause (even when pause.sentence_id is absent).
            let mut related_sentences: Vec<usize> = Vec::new();
            if let Some(sentence_id) = pause.sentence_id.as_deref()
                && let Some(&sentence_idx) = validated.sentence_by_id.get(sentence_id)
            {
                related_sentences.push(sentence_idx);
            }
            for (sentence_idx, sentence) in validated.sentences.iter().enumerate() {
                if related_sentences.contains(&sentence_idx) {
                    continue;
                }
                if sentence
                    .word_indices
                    .iter()
                    .any(|&word_idx| validated.words[word_idx].clip_idx == pause.clip_idx)
                    && sentence_timeline_span(sentence, &validated.words)
                        .is_some_and(|span| ranges_overlap(span, pause.timeline_range))
                {
                    related_sentences.push(sentence_idx);
                }
            }
            for &sentence_idx in &related_sentences {
                let sentence = &validated.sentences[sentence_idx];
                if sentence.locked {
                    push_protection(
                        &mut marks,
                        ProtectionMark {
                            reason: SpeechProtectionReason::Locked,
                            source_id: Some(sentence.sentence_id.clone()),
                            locked: true,
                            detail: Some("sentence_locked".to_string()),
                        },
                    );
                } else if sentence.protected {
                    push_protection(
                        &mut marks,
                        ProtectionMark {
                            reason: SpeechProtectionReason::Protected,
                            source_id: Some(sentence.sentence_id.clone()),
                            locked: false,
                            detail: Some("sentence_protected".to_string()),
                        },
                    );
                }
            }

            // 3. Explicit pause protection flag.
            if pause.protected {
                push_protection(
                    &mut marks,
                    ProtectionMark {
                        reason: SpeechProtectionReason::Protected,
                        source_id: Some(pause.id.clone()),
                        locked: false,
                        detail: Some("pause_protected".to_string()),
                    },
                );
            }

            // 4. Explicit protected ranges: timeline overlap, direct sentence_id,
            //    or a sentence span selected by protected_ranges.sentence_ids.
            for range in &validated.protected_ranges {
                let mut covered = range
                    .timeline_range
                    .is_some_and(|timeline| ranges_overlap(pause.timeline_range, timeline));
                if !covered
                    && let Some(sentence_id) = pause.sentence_id.as_deref()
                {
                    covered = range.sentence_ids.iter().any(|id| id == sentence_id);
                }
                if !covered {
                    for sentence_id in &range.sentence_ids {
                        if let Some(&sentence_idx) = validated.sentence_by_id.get(sentence_id) {
                            if sentence_timeline_span(
                                &validated.sentences[sentence_idx],
                                &validated.words,
                            )
                            .is_some_and(|span| ranges_overlap(span, pause.timeline_range))
                            {
                                covered = true;
                                break;
                            }
                        }
                    }
                }
                if covered {
                    push_protection(
                        &mut marks,
                        ProtectionMark {
                            reason: if range.locked {
                                SpeechProtectionReason::Locked
                            } else {
                                SpeechProtectionReason::ExplicitRange
                            },
                            source_id: Some(range.id.clone()),
                            locked: range.locked,
                            detail: range.reason.clone(),
                        },
                    );
                }
            }

            // 5. Recording demo context: explicit flag, demo range overlap, or
            //    demo-context sentence (direct sentence_id or span containment).
            let demo_hit = pause.demo
                || validated.demo_ranges.iter().any(|demo| {
                    ranges_overlap(pause.timeline_range, demo.range)
                })
                || validated.sentences.iter().enumerate().any(|(sentence_idx, sentence)| {
                    sentence.demo_context
                        && (pause.sentence_id.as_deref()
                            == Some(sentence.sentence_id.as_str())
                            || related_sentences.contains(&sentence_idx))
                });
            if demo_hit {
                let demo_label = validated
                    .demo_ranges
                    .iter()
                    .find(|demo| ranges_overlap(pause.timeline_range, demo.range))
                    .map(|demo| demo.id.clone())
                    .or_else(|| {
                        pause
                            .sentence_id
                            .clone()
                            .filter(|id| {
                                validated.sentence_by_id.get(id).is_some_and(|&idx| {
                                    validated.sentences[idx].demo_context
                                })
                            })
                    })
                    .or_else(|| {
                        related_sentences
                            .iter()
                            .find(|&&idx| validated.sentences[idx].demo_context)
                            .map(|&idx| validated.sentences[idx].sentence_id.clone())
                    });
                push_protection(
                    &mut marks,
                    ProtectionMark {
                        reason: SpeechProtectionReason::DemoPause,
                        source_id: demo_label.clone(),
                        locked: false,
                        detail: Some("recording_demo_context".to_string()),
                    },
                );
                reason_codes.push(SpeechReasonCode::RecordingOperationProtected);
                if let Some(id) = demo_label {
                    evidence_suffix = format!(" demo:{id}");
                }
            }

            let protected = !marks.is_empty();
            let protection = primary_protection(&marks).map(|mark| SpeechProtection {
                reason: mark.reason,
                source_id: mark.source_id.clone(),
                locked: mark.locked,
                detail: mark.detail.clone(),
            });
            for mark in &marks {
                reason_codes.push(protection_reason_code(mark.reason));
            }

            let explanation;
            let safe = if !protected {
                pause_safe_window(pause, clip)
            } else {
                Err(SafeWindowBlock {
                    reason: SpeechReasonCode::ProtectedContext,
                    detail: "pause_protected",
                })
            };
            let input_score = pause.confidence.unwrap_or(0.60);
            let (score, decision, action, safe_window, level) = if protected {
                let score = pause.confidence.unwrap_or(1.0).clamp(0.0, 1.0);
                if demo_hit {
                    explanation = "录屏/演示操作期间或演示上下文句内的停顿，保留操作可见时间，不输出 pause_trim"
                        .to_string();
                } else {
                    let label = protection
                        .as_ref()
                        .map(|p| protection_reason_label(p.reason))
                        .unwrap_or("保护区");
                    explanation = format!(
                        "停顿位于锁定/受保护 clip/sentence 或显式保护区（{label}），保留，不输出 pause_trim"
                    );
                }
                (
                    score,
                    SpeechCandidateDecision::Keep,
                    SpeechCandidateAction::KeepPause,
                    None,
                    confidence_level(score),
                )
            } else if input_score < KEEP_CONFIDENCE_THRESHOLD {
                reason_codes.push(SpeechReasonCode::LowConfidence);
                reason_codes.push(SpeechReasonCode::RedundantPause);
                explanation = "普通停顿置信不足，自然模式默认保留".to_string();
                (
                    input_score,
                    SpeechCandidateDecision::Keep,
                    SpeechCandidateAction::KeepPause,
                    None,
                    confidence_level(input_score),
                )
            } else if input_score < DELETE_CONFIDENCE_THRESHOLD {
                reason_codes.push(SpeechReasonCode::AmbiguousContext);
                reason_codes.push(SpeechReasonCode::RedundantPause);
                explanation = "普通停顿证据中等，保留为人工复核候选".to_string();
                (
                    input_score,
                    SpeechCandidateDecision::Review,
                    SpeechCandidateAction::Review,
                    None,
                    confidence_level(input_score),
                )
            } else if let Err(block) = &safe {
                reason_codes.push(SpeechReasonCode::RedundantPause);
                reason_codes.push(block.reason);
                reason_codes.push(SpeechReasonCode::SafeWindowUnavailable);
                explanation = format!(
                    "冗余停顿缺少安全窗口（{}），不自动删除，转人工复核",
                    block.detail
                );
                (
                    input_score,
                    SpeechCandidateDecision::Review,
                    SpeechCandidateAction::Review,
                    None,
                    confidence_level(input_score),
                )
            } else {
                reason_codes.push(SpeechReasonCode::RedundantPause);
                explanation = "高置信非演示冗余停顿，已校验安全窗口后生成裁剪候选"
                    .to_string();
                (
                    input_score,
                    SpeechCandidateDecision::Delete,
                    SpeechCandidateAction::PauseTrim,
                    safe.ok(),
                    confidence_level(input_score),
                )
            };
            let kind = if demo_hit {
                SpeechCandidateKind::DemoPause
            } else {
                SpeechCandidateKind::Pause
            };
            let (snippet, truncated) = sanitize_snippet_with_flag(&format!(
                "pause {} {}..{}@tl{}..{}{}",
                pause.id,
                pause.source_range.start_frame,
                pause.source_range.end_frame,
                pause.timeline_range.start_frame,
                pause.timeline_range.end_frame,
                evidence_suffix
            ));
            let candidate = WordActionCandidate {
                candidate_id: String::new(),
                kind,
                decision,
                action,
                clip_id: Some(clip.id.clone()),
                sentence_id: pause.sentence_id.clone(),
                word_ids: Vec::new(),
                first_word_id: None,
                last_word_id: None,
                pause_id: Some(pause.id.clone()),
                source_range: Some(pause.source_range),
                timeline_range: Some(pause.timeline_range),
                reason_codes: sorted_reasons(reason_codes),
                explanation,
                confidence: SpeechConfidence { score, level },
                protected,
                protection,
                safe_window,
                evidence: SpeechEvidence { snippet, truncated },
            };
            self.drafts.push(candidate);
        }
    }

    fn any_assigned(&self, first: usize, last: usize) -> bool {
        (first..=last).any(|idx| self.assigned[idx])
    }

    fn mark_assigned(&mut self, first: usize, last: usize) {
        for idx in first..=last {
            self.assigned[idx] = true;
        }
    }

    fn range_has_protection(&self, first: usize, last: usize) -> bool {
        (first..=last).any(|idx| !self.validated.words[idx].protections.is_empty())
    }

    fn effective_word_score(&self, base: f32, first: usize, last: usize) -> f32 {
        let mut score = base;
        for idx in first..=last {
            let word = &self.validated.words[idx];
            if let Some(confidence) = word.confidence {
                score = score.min(confidence);
            }
            if word.roles.contains(&SpeechWordRole::Uncertain) {
                score = score.min(0.50);
            }
        }
        score.clamp(0.0, 1.0)
    }

    fn word_event_candidate(
        &self,
        kind: SpeechCandidateKind,
        first_flat: usize,
        last_flat: usize,
        base_reasons: Vec<SpeechReasonCode>,
        score: f32,
        safe: Result<SpeechSafeWindow, SafeWindowBlock>,
        fallback_explanation: &str,
        delete_explanation: &str,
    ) -> WordActionCandidate {
        let score = score.clamp(0.0, 1.0);
        let protected = self.range_has_protection(first_flat, last_flat);
        if protected {
            return self.forced_keep_word_candidate(
                kind,
                first_flat,
                last_flat,
                {
                    let mut reasons = base_reasons;
                    reasons.push(SpeechReasonCode::ProtectedContext);
                    reasons
                },
                score,
                fallback_explanation,
            );
        }
        let mut reasons = base_reasons;
        let (decision, action, safe_window, explanation, level) =
            if score < KEEP_CONFIDENCE_THRESHOLD {
                reasons.push(SpeechReasonCode::LowConfidence);
                (
                    SpeechCandidateDecision::Keep,
                    SpeechCandidateAction::KeepWord,
                    None,
                    format!("低置信（{score:.2}）：{fallback_explanation}"),
                    confidence_level(score),
                )
            } else if score < DELETE_CONFIDENCE_THRESHOLD {
                reasons.push(SpeechReasonCode::AmbiguousContext);
                (
                    SpeechCandidateDecision::Review,
                    SpeechCandidateAction::Review,
                    None,
                    format!("证据中等或存在歧义（{score:.2}）：{fallback_explanation}"),
                    confidence_level(score),
                )
            } else {
                match safe {
                    Ok(window) => (
                        SpeechCandidateDecision::Delete,
                        SpeechCandidateAction::RemoveWords,
                        Some(window),
                        delete_explanation.to_string(),
                        confidence_level(score),
                    ),
                    Err(block) => {
                        reasons.push(block.reason);
                        reasons.push(SpeechReasonCode::SafeWindowUnavailable);
                        (
                            SpeechCandidateDecision::Review,
                            SpeechCandidateAction::Review,
                            None,
                            format!(
                                "缺少可执行安全窗口（{}），不自动删除，转人工复核",
                                block.detail
                            ),
                            confidence_level(score),
                        )
                    }
                }
            };
        let (clip_id, sentence_id, word_ids, first_word_id, last_word_id, source_range, timeline_range, evidence) =
            self.word_range_meta(first_flat, last_flat);
        WordActionCandidate {
            candidate_id: String::new(),
            kind,
            decision,
            action,
            clip_id,
            sentence_id,
            word_ids,
            first_word_id,
            last_word_id,
            pause_id: None,
            source_range,
            timeline_range,
            reason_codes: sorted_reasons(reasons),
            explanation,
            confidence: SpeechConfidence { score, level },
            protected: false,
            protection: None,
            safe_window,
            evidence,
        }
    }

    fn forced_keep_word_candidate(
        &self,
        kind: SpeechCandidateKind,
        first_flat: usize,
        last_flat: usize,
        base_reasons: Vec<SpeechReasonCode>,
        score: f32,
        explanation: &str,
    ) -> WordActionCandidate {
        let score = score.clamp(0.0, 1.0);
        let marks = self.range_protection_marks(first_flat, last_flat);
        let protected = !marks.is_empty();
        let protection = primary_protection(&marks).map(|mark| SpeechProtection {
            reason: mark.reason,
            source_id: mark.source_id.clone(),
            locked: mark.locked,
            detail: mark.detail.clone(),
        });
        let mut reasons = base_reasons;
        for mark in &marks {
            reasons.push(protection_reason_code(mark.reason));
        }
        if protected {
            reasons.push(SpeechReasonCode::ProtectedContext);
        }
        let (clip_id, sentence_id, word_ids, first_word_id, last_word_id, source_range, timeline_range, evidence) =
            self.word_range_meta(first_flat, last_flat);
        let final_explanation = if protected {
            let reason = protection
                .as_ref()
                .map(|p| format!("{}（{:?}）", protection_reason_label(p.reason), p))
                .unwrap_or_else(|| "保护词".to_string());
            format!("{explanation}；命中保护：{reason}")
        } else {
            explanation.to_string()
        };
        WordActionCandidate {
            candidate_id: String::new(),
            kind,
            decision: SpeechCandidateDecision::Keep,
            action: SpeechCandidateAction::KeepWord,
            clip_id,
            sentence_id,
            word_ids,
            first_word_id,
            last_word_id,
            pause_id: None,
            source_range,
            timeline_range,
            reason_codes: sorted_reasons(reasons),
            explanation: final_explanation,
            confidence: SpeechConfidence {
                score,
                level: confidence_level(score),
            },
            protected,
            protection,
            safe_window: None,
            evidence,
        }
    }

    fn range_protection_marks(&self, first_flat: usize, last_flat: usize) -> Vec<ProtectionMark> {
        let mut marks = Vec::new();
        for idx in first_flat..=last_flat {
            for mark in &self.validated.words[idx].protections {
                if !marks.iter().any(|existing: &ProtectionMark| {
                    existing.reason == mark.reason
                        && existing.source_id == mark.source_id
                        && existing.locked == mark.locked
                }) {
                    marks.push(mark.clone());
                }
            }
        }
        marks
    }

    #[allow(clippy::type_complexity)]
    fn word_range_meta(
        &self,
        first_flat: usize,
        last_flat: usize,
    ) -> (
        Option<String>,
        Option<String>,
        Vec<String>,
        Option<String>,
        Option<String>,
        Option<SpeechFrameRange>,
        Option<SpeechFrameRange>,
        SpeechEvidence,
    ) {
        let first = &self.validated.words[first_flat];
        let last = &self.validated.words[last_flat];
        let word_ids: Vec<String> = (first_flat..=last_flat)
            .map(|idx| self.validated.words[idx].word_id.clone())
            .collect();
        let source_range = SpeechFrameRange::new(
            first.source_range.start_frame,
            last.source_range.end_frame,
        );
        let timeline_range = SpeechFrameRange::new(
            first.timeline_range.start_frame,
            last.timeline_range.end_frame,
        );
        let texts: Vec<&str> = (first_flat..=last_flat)
            .map(|idx| self.validated.words[idx].text.as_str())
            .collect();
        let evidence_raw = texts.join(" ");
        let (snippet, truncated) = sanitize_snippet_with_flag(&evidence_raw);
        (
            Some(first.clip_id.clone()),
            Some(first.sentence_id.clone()),
            word_ids,
            Some(first.word_id.clone()),
            Some(last.word_id.clone()),
            Some(source_range),
            Some(timeline_range),
            SpeechEvidence { snippet, truncated },
        )
    }
}

fn sentence_timeline_span(
    sentence: &SentenceInfo,
    words: &[FlatWord],
) -> Option<SpeechFrameRange> {
    let mut iter = sentence.word_indices.iter().map(|&idx| words[idx].timeline_range);
    let first = iter.next()?;
    let mut start = first.start_frame;
    let mut end = first.end_frame;
    for range in iter {
        start = start.min(range.start_frame);
        end = end.max(range.end_frame);
    }
    Some(SpeechFrameRange::new(start, end))
}

// ---------------------------------------------------------------------------
// Safe windows
// ---------------------------------------------------------------------------

fn related_sentence_indices(validated: &ValidatedInput, pause: &PauseInfo) -> Vec<usize> {
    let mut related: Vec<usize> = Vec::new();
    if let Some(sentence_id) = pause.sentence_id.as_deref()
        && let Some(&sentence_idx) = validated.sentence_by_id.get(sentence_id)
    {
        related.push(sentence_idx);
    }
    for (sentence_idx, sentence) in validated.sentences.iter().enumerate() {
        if related.contains(&sentence_idx) {
            continue;
        }
        if sentence
            .word_indices
            .iter()
            .any(|&word_idx| validated.words[word_idx].clip_idx == pause.clip_idx)
            && sentence_timeline_span(sentence, &validated.words)
                .is_some_and(|span| ranges_overlap(span, pause.timeline_range))
        {
            related.push(sentence_idx);
        }
    }
    related
}

fn pause_is_in_protected_set(validated: &ValidatedInput, pause: &PauseInfo) -> bool {
    let clip = validated.clip(pause.clip_idx);
    if clip.locked || clip.protected || pause.protected {
        return true;
    }
    let related = related_sentence_indices(validated, pause);
    if related
        .iter()
        .any(|&idx| validated.sentences[idx].locked || validated.sentences[idx].protected)
    {
        return true;
    }
    for range in &validated.protected_ranges {
        if range
            .timeline_range
            .is_some_and(|timeline| ranges_overlap(pause.timeline_range, timeline))
        {
            return true;
        }
        if pause
            .sentence_id
            .as_deref()
            .is_some_and(|sentence_id| range.sentence_ids.iter().any(|id| id == sentence_id))
        {
            return true;
        }
        for sentence_id in &range.sentence_ids {
            if let Some(&sentence_idx) = validated.sentence_by_id.get(sentence_id)
                && sentence_timeline_span(&validated.sentences[sentence_idx], &validated.words)
                    .is_some_and(|span| ranges_overlap(span, pause.timeline_range))
            {
                return true;
            }
        }
    }
    if pause.demo
        || validated.demo_ranges.iter().any(|demo| {
            ranges_overlap(pause.timeline_range, demo.range)
        })
    {
        return true;
    }
    validated.sentences.iter().enumerate().any(|(sentence_idx, sentence)| {
        sentence.demo_context
            && (pause.sentence_id.as_deref() == Some(sentence.sentence_id.as_str())
                || related.contains(&sentence_idx))
    })
}

fn word_range_safe_window(
    first_flat: usize,
    last_flat: usize,
    clips: &[ValidatedClip],
    words: &[FlatWord],
) -> Result<SpeechSafeWindow, SafeWindowBlock> {
    let first = &words[first_flat];
    let last = &words[last_flat];
    if first.clip_idx != last.clip_idx {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::SafeWindowUnavailable,
            detail: "cross_clip_word_range",
        });
    }
    let clip = &clips[first.clip_idx];
    let source_range = SpeechFrameRange::new(
        first.source_range.start_frame,
        last.source_range.end_frame,
    );
    let timeline_range = SpeechFrameRange::new(
        first.timeline_range.start_frame,
        last.timeline_range.end_frame,
    );
    build_safe_window(
        clip,
        source_range,
        timeline_range,
        true,
    )
}

fn pause_safe_window(
    pause: &PauseInfo,
    clip: &ValidatedClip,
) -> Result<SpeechSafeWindow, SafeWindowBlock> {
    build_safe_window(
        clip,
        pause.source_range,
        pause.timeline_range,
        true,
    )
}

fn build_safe_window(
    clip: &ValidatedClip,
    source_range: SpeechFrameRange,
    timeline_range: SpeechFrameRange,
    require_roundtrip: bool,
) -> Result<SpeechSafeWindow, SafeWindowBlock> {
    if source_range.is_empty() || timeline_range.is_empty() {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::SpeedBoundary,
            detail: "empty_window_range",
        });
    }
    if !clip.source_range.contains_range(source_range)
        || !clip.timeline_range.contains_range(timeline_range)
    {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::SafeWindowUnavailable,
            detail: "window_out_of_clip",
        });
    }
    let Some(clip_source_len) = clip.source_range.checked_len().filter(|&len| len > 0) else {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::SafeWindowUnavailable,
            detail: "invalid_clip_source_range",
        });
    };
    let Some(removed_source_len) = source_range.checked_len().filter(|&len| len > 0) else {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::SafeWindowUnavailable,
            detail: "invalid_removed_source_range",
        });
    };
    let Some(removed_timeline_len) = timeline_range.checked_len().filter(|&len| len > 0) else {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::SafeWindowUnavailable,
            detail: "invalid_removed_timeline_range",
        });
    };
    let _ = removed_timeline_len;
    let Some(remaining_source) = clip_source_len.checked_sub(removed_source_len) else {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::SafeWindowUnavailable,
            detail: "remaining_source_overflow",
        });
    };
    if remaining_source <= 0 {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::NoSourceMargin,
            detail: "no_source_margin",
        });
    }
    let speed = clip.speed;
    let source_start_offset = source_range
        .start_frame
        .checked_sub(clip.source_range.start_frame)
        .ok_or(SafeWindowBlock {
            reason: SpeechReasonCode::SpeedBoundary,
            detail: "source_start_offset_overflow",
        })?;
    let source_end_offset = source_range
        .end_frame
        .checked_sub(clip.source_range.start_frame)
        .ok_or(SafeWindowBlock {
            reason: SpeechReasonCode::SpeedBoundary,
            detail: "source_end_offset_overflow",
        })?;
    let expected_timeline_start = checked_timeline_offset_for_source(source_start_offset, speed)
        .and_then(|offset| clip.timeline_range.start_frame.checked_add(offset))
        .ok_or(SafeWindowBlock {
            reason: SpeechReasonCode::SpeedBoundary,
            detail: "timeline_start_mapping_overflow",
        })?;
    let expected_timeline_end = checked_timeline_offset_for_source(source_end_offset, speed)
        .and_then(|offset| clip.timeline_range.start_frame.checked_add(offset))
        .ok_or(SafeWindowBlock {
            reason: SpeechReasonCode::SpeedBoundary,
            detail: "timeline_end_mapping_overflow",
        })?;
    if expected_timeline_start != timeline_range.start_frame
        || expected_timeline_end != timeline_range.end_frame
    {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::SpeedBoundary,
            detail: "timeline_mapping_mismatch",
        });
    }
    let timeline_start_offset = timeline_range
        .start_frame
        .checked_sub(clip.timeline_range.start_frame)
        .ok_or(SafeWindowBlock {
            reason: SpeechReasonCode::SpeedBoundary,
            detail: "timeline_start_offset_overflow",
        })?;
    let timeline_end_offset = timeline_range
        .end_frame
        .checked_sub(clip.timeline_range.start_frame)
        .ok_or(SafeWindowBlock {
            reason: SpeechReasonCode::SpeedBoundary,
            detail: "timeline_end_offset_overflow",
        })?;
    let roundtrip_start = checked_source_offset_for_timeline(timeline_start_offset, speed)
        .and_then(|offset| clip.source_range.start_frame.checked_add(offset))
        .ok_or(SafeWindowBlock {
            reason: SpeechReasonCode::SpeedBoundary,
            detail: "roundtrip_start_overflow",
        })?;
    let roundtrip_end = checked_source_offset_for_timeline(timeline_end_offset, speed)
        .and_then(|offset| clip.source_range.start_frame.checked_add(offset))
        .ok_or(SafeWindowBlock {
            reason: SpeechReasonCode::SpeedBoundary,
            detail: "roundtrip_end_overflow",
        })?;
    let roundtrip_exact =
        roundtrip_start == source_range.start_frame && roundtrip_end == source_range.end_frame;
    if require_roundtrip && !roundtrip_exact {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::SpeedBoundary,
            detail: "non_integral_speed_roundtrip",
        });
    }
    let Some(source_margin_before) = source_range
        .start_frame
        .checked_sub(clip.source_range.start_frame)
    else {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::SafeWindowUnavailable,
            detail: "source_margin_before_overflow",
        });
    };
    let Some(source_margin_after) = clip
        .source_range
        .end_frame
        .checked_sub(source_range.end_frame)
    else {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::SafeWindowUnavailable,
            detail: "source_margin_after_overflow",
        });
    };
    let Some(timeline_margin_before) = timeline_range
        .start_frame
        .checked_sub(clip.timeline_range.start_frame)
    else {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::SafeWindowUnavailable,
            detail: "timeline_margin_before_overflow",
        });
    };
    let Some(timeline_margin_after) = clip
        .timeline_range
        .end_frame
        .checked_sub(timeline_range.end_frame)
    else {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::SafeWindowUnavailable,
            detail: "timeline_margin_after_overflow",
        });
    };
    let touches_clip_start = source_margin_before == 0;
    let touches_clip_end = source_margin_after == 0;
    let touches_timeline_start = timeline_margin_before == 0;
    let touches_timeline_end = timeline_margin_after == 0;
    let zero_margin = touches_clip_start
        || touches_clip_end
        || touches_timeline_start
        || touches_timeline_end;
    if zero_margin {
        return Err(SafeWindowBlock {
            reason: SpeechReasonCode::EdgeZeroMargin,
            detail: "edge_zero_margin",
        });
    }
    Ok(SpeechSafeWindow {
        clip_id: clip.id.clone(),
        source_id: Some(clip.source_id.clone()),
        source_range,
        timeline_range,
        speed,
        roundtrip_exact,
        source_margin_before_frames: source_margin_before,
        source_margin_after_frames: source_margin_after,
        timeline_margin_before_frames: timeline_margin_before,
        timeline_margin_after_frames: timeline_margin_after,
        touches_clip_start,
        touches_clip_end,
        touches_timeline_start,
        touches_timeline_end,
        zero_margin,
        executable: true,
    })
}

// ---------------------------------------------------------------------------
// Summary
// ---------------------------------------------------------------------------

fn summarize_report(
    validated: &ValidatedInput,
    candidates: &[WordActionCandidate],
) -> SpeechCandidateSummary {
    let mut summary = SpeechCandidateSummary {
        total_words: validated.words.len(),
        total_candidates: candidates.len(),
        protected_word_count: validated
            .words
            .iter()
            .filter(|word| !word.protections.is_empty())
            .count(),
        source_clip_count: validated.clips.len(),
        execution_performed: false,
        ..SpeechCandidateSummary::default()
    };
    for candidate in candidates {
        match candidate.decision {
            SpeechCandidateDecision::Keep => summary.keep_candidates += 1,
            SpeechCandidateDecision::Delete => summary.delete_candidates += 1,
            SpeechCandidateDecision::Review => summary.review_candidates += 1,
        }
        if candidate.protected {
            summary.protected_candidates += 1;
            if candidate.pause_id.is_some() {
                summary.protected_pause_candidates += 1;
            }
        }
        *summary
            .candidates_by_kind
            .entry(candidate.kind)
            .or_insert(0) += 1;
        for reason in &candidate.reason_codes {
            *summary.candidates_by_reason.entry(*reason).or_insert(0) += 1;
        }
        if candidate.kind == SpeechCandidateKind::DemoPause {
            summary.demo_pause_candidates += 1;
            if candidate.decision == SpeechCandidateDecision::Delete {
                summary.demo_pause_deletes += 1;
            }
        }
        if candidate.decision == SpeechCandidateDecision::Delete {
            if candidate.confidence.score < DELETE_CONFIDENCE_THRESHOLD {
                summary.low_confidence_deletes += 1;
            }
            if candidate.action == SpeechCandidateAction::PauseTrim {
                summary.pause_trim_candidates += 1;
            }
            if candidate.action == SpeechCandidateAction::RemoveWords {
                summary.delete_word_count += candidate.word_ids.len();
                for word_id in &candidate.word_ids {
                    if let Some(&idx) = validated.word_by_id.get(word_id)
                        && !validated.words[idx].protections.is_empty()
                    {
                        summary.protected_set_false_deletes += 1;
                    }
                }
            }
            // Protected pauses (demo/locked/sentence/range) must never be delete
            // candidates; check both candidate flag and input protection set.
            if let Some(pause_id) = candidate.pause_id.as_deref() {
                let input_protected = validated
                    .pauses
                    .iter()
                    .find(|pause| pause.id == pause_id)
                    .is_some_and(|pause| pause_is_in_protected_set(validated, pause));
                if candidate.protected || input_protected {
                    summary.protected_set_false_deletes += 1;
                }
            }
        }
    }
    // Candidate-only layer: no project edits or audio are executed.
    // These zero placeholders are invariants, not measured audio results.
    summary.swallowed_words = 0;
    summary.restored_pauses = 0;
    summary.candidate_to_execution_deviation = 0;
    summary.executed_edits = 0;
    summary.execution_performed = false;
    summary
}

// ---------------------------------------------------------------------------
// Conversion to T29 remove_words request (pure; never submits)
// ---------------------------------------------------------------------------

impl WordActionCandidate {
    /// Convert one executable word deletion candidate to a T29 `remove_words`
    /// edit. Keep/Review/remove-less candidates return `candidate_not_executable`.
    pub fn to_remove_words_edit(&self) -> Result<SpeechEdit, SpeechCandidateError> {
        if self.decision != SpeechCandidateDecision::Delete
            || self.action != SpeechCandidateAction::RemoveWords
        {
            return Err(candidate_error(
                SpeechCandidateErrorCode::CandidateNotExecutable,
                format!("$.candidates[{}]", self.candidate_id),
                "候选不是可执行的 remove_words 删除（需 decision=delete, action=remove_words）",
            )
            .with_context(json!({
                "candidate_id": self.candidate_id,
                "decision": self.decision,
                "action": self.action,
                "reason": "not_a_delete_remove_words_candidate",
            })));
        }
        let window = self.safe_window.as_ref().ok_or_else(|| {
            candidate_error(
                SpeechCandidateErrorCode::CandidateNotExecutable,
                format!("$.candidates[{}].safe_window", self.candidate_id),
                "删除候选缺少安全窗口，不转换为请求",
            )
            .with_context(json!({
                "candidate_id": self.candidate_id,
                "reason": "missing_safe_window",
            }))
        })?;
        if !window.executable || !window.roundtrip_exact {
            return Err(candidate_error(
                SpeechCandidateErrorCode::CandidateNotExecutable,
                format!("$.candidates[{}].safe_window", self.candidate_id),
                "安全窗口不可执行或无法按倍速精确往返",
            )
            .with_context(json!({
                "candidate_id": self.candidate_id,
                "executable": window.executable,
                "roundtrip_exact": window.roundtrip_exact,
                "reason": "safe_window_not_executable",
            })));
        }
        let clip = self.clip_id.clone().ok_or_else(|| {
            candidate_error(
                SpeechCandidateErrorCode::CandidateNotExecutable,
                format!("$.candidates[{}].clip_id", self.candidate_id),
                "删除候选缺少 clip_id",
            )
            .with_context(json!({"candidate_id": self.candidate_id}))
        })?;
        let first = self.first_word_id.clone().ok_or_else(|| {
            candidate_error(
                SpeechCandidateErrorCode::CandidateNotExecutable,
                format!("$.candidates[{}].first_word_id", self.candidate_id),
                "删除候选缺少 first_word_id",
            )
            .with_context(json!({"candidate_id": self.candidate_id}))
        })?;
        let last = self.last_word_id.clone().ok_or_else(|| {
            candidate_error(
                SpeechCandidateErrorCode::CandidateNotExecutable,
                format!("$.candidates[{}].last_word_id", self.candidate_id),
                "删除候选缺少 last_word_id",
            )
            .with_context(json!({"candidate_id": self.candidate_id}))
        })?;
        Ok(SpeechEdit::RemoveWords {
            clip,
            first,
            last_inclusive: last,
        })
    }
}

impl SpeechCandidateReport {
    /// Build an unsubmitted T29 `cutline.speech.v1` request containing only
    /// executable word deletion candidates (`delete` + `remove_words` + safe
    /// window). Pause trim candidates have no T29 equivalent and are excluded.
    /// Returns `Ok(None)` when there is no executable word deletion candidate.
    ///
    /// `project_id` must match the report's snapshot project (when present; old
    /// reports without `project_id` remain accepted for compatibility). The
    /// conversion also prechecks the T29 projected-segment upper bound
    /// (`source_clip_count + merged removal groups <= 256`) and returns
    /// `projection_limit_exceeded` instead of handing a request to T29 compile
    /// that would fail with `too_many_projected_segments` (e.g. 129 clips with
    /// one interior deletion each, or 128 clips with two deletions each). Other
    /// timing/project resource limits remain the T29 compiler's responsibility.
    /// Legacy report JSON without `summary.source_clip_count`/`project_id`
    /// remains treated as compatible input: the missing project_id check and
    /// missing projection precheck are skipped (source_clip_count defaults to
    /// 0), so callers of legacy reports must rely on T29 compile for the
    /// projected-segment limit. This function never submits or applies the
    /// request.
    pub fn to_remove_words_request(
        &self,
        project_id: &str,
        request_id: &str,
    ) -> Result<Option<SpeechEditRequest>, SpeechCandidateError> {
        for (field, value) in [
            ("project_id", project_id),
            ("request_id", request_id),
        ] {
            if value.trim().is_empty() || value != value.trim() {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::RequestEnvelopeInvalid,
                    format!("$.{field}"),
                    format!("{field} 不能为空或包含首尾空白"),
                )
                .with_context(json!({
                    "field": field,
                    "reason": "invalid_request_envelope",
                })));
            }
        }
        if !self.project_id.is_empty() && self.project_id != project_id {
            return Err(candidate_error(
                SpeechCandidateErrorCode::RequestEnvelopeInvalid,
                "$.project_id",
                format!(
                    "报告 project_id {} 与请求 project_id {project_id} 不一致",
                    self.project_id
                ),
            )
            .with_context(json!({
                "report_project_id": self.project_id,
                "provided_project_id": project_id,
                "reason": "project_id_mismatch",
            })));
        }
        let mut edits = Vec::new();
        let mut ranges_by_clip: BTreeMap<String, Vec<SpeechFrameRange>> = BTreeMap::new();
        for candidate in &self.candidates {
            if candidate.decision == SpeechCandidateDecision::Delete
                && candidate.action == SpeechCandidateAction::RemoveWords
                && candidate
                    .safe_window
                    .as_ref()
                    .is_some_and(|window| window.executable && window.roundtrip_exact)
            {
                if let (Some(clip_id), Some(range)) =
                    (candidate.clip_id.as_ref(), candidate.timeline_range)
                {
                    ranges_by_clip
                        .entry(clip_id.clone())
                        .or_default()
                        .push(range);
                }
                edits.push(candidate.to_remove_words_edit()?);
            }
        }
        if edits.is_empty() {
            return Ok(None);
        }
        let mut removal_groups = 0usize;
        for ranges in ranges_by_clip.values_mut() {
            ranges.sort_by_key(|range| (range.start_frame, range.end_frame));
            let mut merged: Vec<SpeechFrameRange> = Vec::new();
            for range in ranges.iter().copied() {
                if let Some(last) = merged.last_mut()
                    && range.start_frame <= last.end_frame
                {
                    last.end_frame = last.end_frame.max(range.end_frame);
                } else {
                    merged.push(range);
                }
            }
            removal_groups = removal_groups.saturating_add(merged.len());
        }
        if self.summary.source_clip_count > 0 {
            let projected_upper =
                self.summary.source_clip_count.saturating_add(removal_groups);
            if projected_upper > MAX_CLIPS {
                return Err(candidate_error(
                    SpeechCandidateErrorCode::ProjectionLimitExceeded,
                    "$.edits",
                    format!(
                        "转换后预计产生 {projected_upper} 个片段，超过单版上限 {MAX_CLIPS}；T29 编译会拒绝 too_many_projected_segments"
                    ),
                )
                .with_context(json!({
                    "reason": "too_many_projected_segments_precheck",
                    "max_clips": MAX_CLIPS,
                    "source_clip_count": self.summary.source_clip_count,
                    "removal_group_count": removal_groups,
                    "projected_segment_upper_bound": projected_upper,
                })));
            }
        }
        Ok(Some(SpeechEditRequest {
            schema: SPEECH_EDIT_SCHEMA_V1.to_string(),
            project_id: project_id.to_string(),
            expected_revision: self.revision_id.clone(),
            index_snapshot: self.snapshot_id.clone(),
            request_id: request_id.to_string(),
            edits,
        }))
    }
}

// ---------------------------------------------------------------------------
// Text/evidence helpers (pure, no external models)
// ---------------------------------------------------------------------------

fn push_protection(protections: &mut Vec<ProtectionMark>, mark: ProtectionMark) {
    if !protections.iter().any(|existing| {
        existing.reason == mark.reason
            && existing.source_id == mark.source_id
            && existing.locked == mark.locked
    }) {
        protections.push(mark);
    }
}

fn primary_protection(marks: &[ProtectionMark]) -> Option<&ProtectionMark> {
    fn priority(reason: SpeechProtectionReason) -> u8 {
        match reason {
            SpeechProtectionReason::Locked => 0,
            SpeechProtectionReason::Protected => 1,
            SpeechProtectionReason::ExplicitRange => 2,
            SpeechProtectionReason::DemoPause => 3,
            SpeechProtectionReason::Negation => 4,
            SpeechProtectionReason::CorrectedAmount => 5,
            SpeechProtectionReason::CorrectionMarker => 6,
            SpeechProtectionReason::CorrectionRelation => 7,
            SpeechProtectionReason::Number => 8,
            SpeechProtectionReason::SupersededAmount => 9,
            SpeechProtectionReason::DemoContext => 10,
            SpeechProtectionReason::Emphasis => 11,
            SpeechProtectionReason::ToneResponse => 12,
            SpeechProtectionReason::ToneParticle => 13,
        }
    }
    marks.iter().min_by_key(|mark| priority(mark.reason))
}

fn protection_reason_code(reason: SpeechProtectionReason) -> SpeechReasonCode {
    match reason {
        SpeechProtectionReason::Locked => SpeechReasonCode::LockedProtected,
        SpeechProtectionReason::Protected => SpeechReasonCode::ProtectedContext,
        SpeechProtectionReason::ExplicitRange => SpeechReasonCode::ExplicitRangeProtected,
        SpeechProtectionReason::Negation => SpeechReasonCode::NegationProtected,
        SpeechProtectionReason::Number => SpeechReasonCode::NumberProtected,
        SpeechProtectionReason::SupersededAmount => SpeechReasonCode::SupersededAmountProtected,
        SpeechProtectionReason::CorrectedAmount => SpeechReasonCode::CorrectedAmountProtected,
        SpeechProtectionReason::CorrectionMarker => SpeechReasonCode::CorrectionMarkerProtected,
        SpeechProtectionReason::CorrectionRelation => SpeechReasonCode::CorrectionRelationProtected,
        SpeechProtectionReason::Emphasis => SpeechReasonCode::EmphasisMarked,
        SpeechProtectionReason::DemoContext => SpeechReasonCode::DemoContextProtected,
        SpeechProtectionReason::DemoPause => SpeechReasonCode::DemoPauseProtected,
        SpeechProtectionReason::ToneResponse => SpeechReasonCode::ToneResponseProtected,
        SpeechProtectionReason::ToneParticle => SpeechReasonCode::ToneParticleProtected,
    }
}

fn protection_reason_label(reason: SpeechProtectionReason) -> &'static str {
    match reason {
        SpeechProtectionReason::Locked => "锁定",
        SpeechProtectionReason::Protected => "受保护",
        SpeechProtectionReason::ExplicitRange => "显式保护区",
        SpeechProtectionReason::Negation => "否定",
        SpeechProtectionReason::Number => "数字/单位",
        SpeechProtectionReason::SupersededAmount => "被修正旧金额",
        SpeechProtectionReason::CorrectedAmount => "修正后金额",
        SpeechProtectionReason::CorrectionMarker => "修正标记",
        SpeechProtectionReason::CorrectionRelation => "纠错关系",
        SpeechProtectionReason::Emphasis => "强调重复",
        SpeechProtectionReason::DemoContext => "录屏演示上下文",
        SpeechProtectionReason::DemoPause => "录屏演示停顿",
        SpeechProtectionReason::ToneResponse => "语气回应",
        SpeechProtectionReason::ToneParticle => "句末语气",
    }
}

fn protected_kind(word: &FlatWord) -> SpeechCandidateKind {
    let marks = &word.protections;
    if marks
        .iter()
        .any(|m| m.reason == SpeechProtectionReason::Negation)
    {
        return SpeechCandidateKind::Negation;
    }
    if marks.iter().any(|m| {
        matches!(
            m.reason,
            SpeechProtectionReason::CorrectionMarker
                | SpeechProtectionReason::CorrectionRelation
                | SpeechProtectionReason::CorrectedAmount
                | SpeechProtectionReason::SupersededAmount
        )
    }) {
        return SpeechCandidateKind::NumberCorrection;
    }
    if marks
        .iter()
        .any(|m| m.reason == SpeechProtectionReason::Number)
    {
        return SpeechCandidateKind::Number;
    }
    if marks
        .iter()
        .any(|m| m.reason == SpeechProtectionReason::DemoContext)
    {
        return SpeechCandidateKind::DemoContext;
    }
    if marks
        .iter()
        .any(|m| m.reason == SpeechProtectionReason::Emphasis)
    {
        return SpeechCandidateKind::Emphasis;
    }
    if marks.iter().any(|m| {
        matches!(
            m.reason,
            SpeechProtectionReason::ToneResponse | SpeechProtectionReason::ToneParticle
        )
    }) {
        return SpeechCandidateKind::Tone;
    }
    SpeechCandidateKind::Protection
}

fn sorted_reasons(mut reasons: Vec<SpeechReasonCode>) -> Vec<SpeechReasonCode> {
    reasons.sort();
    reasons.dedup();
    reasons
}

fn confidence_level(score: f32) -> SpeechConfidenceLevel {
    if score >= DELETE_CONFIDENCE_THRESHOLD {
        SpeechConfidenceLevel::High
    } else if score >= KEEP_CONFIDENCE_THRESHOLD {
        SpeechConfidenceLevel::Medium
    } else {
        SpeechConfidenceLevel::Low
    }
}

fn normalize_token(text: &str) -> String {
    let mut normalized = String::new();
    for ch in text.chars() {
        if ch.is_control() || ch.is_whitespace() {
            continue;
        }
        if is_stripped_punctuation(ch) {
            continue;
        }
        for lower in ch.to_lowercase() {
            normalized.push(lower);
        }
    }
    normalized
}

fn is_stripped_punctuation(ch: char) -> bool {
    if matches!(
        ch,
        '，' | '。'
            | '！'
            | '？'
            | '、'
            | '；'
            | '：'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '（'
            | '）'
            | '《'
            | '》'
            | '【'
            | '】'
            | '「'
            | '」'
            | '『'
            | '』'
            | '〈'
            | '〉'
            | '…'
            | '—'
            | '～'
            | '·'
    ) {
        return true;
    }
    if ch.is_ascii_punctuation() {
        // Keep characters meaningful for numbers/currency; strip sentence punctuation.
        return !matches!(ch, '.' | ',' | '%' | '$' | '-' | '+');
    }
    false
}

fn sanitize_snippet_with_flag(text: &str) -> (String, bool) {
    let sanitized: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed_source = sanitized.trim();
    let total_chars = trimmed_source.chars().count();
    let truncated = total_chars > EVIDENCE_MAX_CHARS;
    let snippet: String = trimmed_source.chars().take(EVIDENCE_MAX_CHARS).collect();
    let snippet = snippet.trim().to_string();
    if truncated {
        (format!("{snippet}…"), true)
    } else {
        (snippet, false)
    }
}

fn is_demo_keyword(norm: &str) -> bool {
    !norm.is_empty() && DEMO_KEYWORDS.iter().any(|keyword| norm.contains(keyword))
}

fn has_known_number_unit_marker(norm: &str) -> bool {
    NUMBER_UNIT_MARKERS
        .iter()
        .any(|marker| norm.contains(marker))
}

fn is_number_token(norm: &str) -> bool {
    if norm.is_empty() {
        return false;
    }
    let has_core = norm.chars().any(|ch| {
        ch.is_ascii_digit()
            || matches!(
                ch,
                '零' | '〇'
                    | '一'
                    | '二'
                    | '三'
                    | '四'
                    | '五'
                    | '六'
                    | '七'
                    | '八'
                    | '九'
                    | '十'
                    | '百'
                    | '千'
                    | '万'
                    | '亿'
                    | '两'
                    | '半'
                    | '%'
                    | '％'
                    | '¥'
                    | '$'
                    | '￥'
            )
    });
    if !has_core {
        return false;
    }
    // ASCII digits/percent/currency are unambiguous number/amount markers even
    // when followed by Latin units such as 5kg / 3.5kg / 30fps.
    if norm.chars().any(|ch| {
        ch.is_ascii_digit() || matches!(ch, '%' | '％' | '¥' | '$' | '￥')
    }) {
        return true;
    }
    // Chinese numeric phrase: allow common units/currency/measure words and
    // Latin unit letters, but reject ordinary words like 一样/一下/未来/非常.
    if norm
        .chars()
        .all(|ch| NUMBER_CHARS.contains(&ch) || ch.is_ascii_alphabetic())
    {
        return true;
    }
    // Conservative compound rule: number core + common unit/currency/measure
    // marker suffix (e.g. 三平方米/三百欧元/三十摄氏度/三十英寸/三磅/三千瓦/
    // 三百港币) is protected even when the unit spelling is not in the
    // character whitelist above. Ordinary non-numeric words have no number core
    // and stay unprotected.
    has_known_number_unit_marker(norm)
}

fn is_number_unit_token(norm: &str) -> bool {
    !norm.is_empty() && NUMBER_UNIT_TOKENS.contains(&norm)
}

fn is_negation_token(norm: &str) -> bool {
    if norm.is_empty() {
        return false;
    }
    if NEGATION_SINGLE_TOKENS.contains(&norm) || NEGATION_PHRASES.contains(&norm) {
        return true;
    }
    if NON_NEGATION_WORDS.contains(&norm) {
        return false;
    }
    if NEGATION_PREFIXES
        .iter()
        .any(|prefix| norm.starts_with(prefix))
    {
        return true;
    }
    if norm.starts_with('不')
        || norm.starts_with('没')
        || norm.starts_with('别')
        || norm.starts_with('未')
    {
        return true;
    }
    false
}

fn is_correction_marker(norm: &str) -> bool {
    !norm.is_empty() && CORRECTION_MARKERS.contains(&norm)
}

fn is_corrective_marker_token(norm: &str) -> bool {
    !norm.is_empty() && CORRECTIVE_MARKERS.contains(&norm)
}

fn is_emphasis_word(norm: &str) -> bool {
    !norm.is_empty() && EMPHASIS_WORDS.contains(&norm)
}

fn is_tone_token(norm: &str) -> bool {
    RESPONSE_TONE_TOKENS.contains(&norm) || PARTICLE_TONE_TOKENS.contains(&norm)
}

fn is_tone_particle(norm: &str) -> bool {
    PARTICLE_TONE_TOKENS.contains(&norm)
}

fn is_hesitation_token(norm: &str) -> bool {
    HESITATION_FILLERS.contains(&norm)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FillerStrength {
    Strong,
    Weak,
}

fn filler_strength(word: &FlatWord) -> Option<FillerStrength> {
    let norm = word.norm.as_str();
    if norm.is_empty() {
        return None;
    }
    if HESITATION_FILLERS.contains(&norm) || STRONG_FILLER_PHRASES.contains(&norm) {
        return Some(FillerStrength::Strong);
    }
    if AMBIGUOUS_FILLERS.contains(&norm) {
        return Some(FillerStrength::Weak);
    }
    None
}

// ---------------------------------------------------------------------------
// Frame/rate math mirrored from T29-B compile.rs
// ---------------------------------------------------------------------------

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

fn checked_project_duration_frames(source_frames: i64, speed: f32) -> Option<i64> {
    if !speed.is_finite() || speed <= 0.0 {
        return None;
    }
    if (speed - 1.0).abs() < 1e-4 {
        return Some(source_frames);
    }
    let duration = checked_round_f64_to_i64(source_frames as f64 / f64::from(speed))?;
    Some(duration.max(1))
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

fn ranges_overlap(a: SpeechFrameRange, b: SpeechFrameRange) -> bool {
    a.start_frame < b.end_frame && b.start_frame < a.end_frame
}
