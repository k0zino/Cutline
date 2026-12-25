//! T12-A：重叠窗口转写/音频事件索引（纯结构、纯函数、显式输入）。
//!
//! 本模块只实现可离线验证的索引层：带重叠窗口的计划、显式源毫秒坐标的
//! 局部转写/静音事件校验、按源坐标合并重复事件、保留完整索引并提供固定
//! 上限的短摘要。所有区间均为源毫秒坐标下的左闭右开 `[start_ms, end_ms)`，
//! 与 `audio::Analysis`（`duration_ms`/`quiet_ms`）及 `transcribe::TranscriptWord`
//! /`TranscriptSegment`（`start_ms`/`end_ms`）的毫秒字段对齐。
//!
//! 范围边界：
//! - 不调用真实转写模型、强制对齐、FFmpeg、文件、网络或项目 API。
//! - 不修改 `src/transcribe.rs`、`src/agent.rs` 或既有摘要/缓存行为。
//! - T12-B（真实转写/强制对齐对比、模型/语言缓存失效、真实吞吐与准确性、
//!   授权评测、API/agent/摘要接入）尚未实现，本模块只为其提供纯索引契约。
//! - 现有 `Audio::analyze` 仍只保留最多 16 段 `quiet_ms`（既有集成限制），
//!   本模块的 `quiet_events_from_*` helper 不截断输入；解除 16 段限制属于
//!   T12-B 的 audio.rs/接入侧工作，本轮不修改 `audio.rs`。
//! - 文本校验拒绝 Cc 与已知 Unicode Cf/零宽/Bidi 控制符（含 U+0600..0605、
//!   06DD、070F、0890..0891、08E2 等阿拉伯格式符及 U+200D ZWJ）。因 U+200D
//!   位于被拒的 200B..200F 范围内，复合 ZWJ emoji（如家庭/职业组合）不接受；
//!   单码点 emoji、变体选择符（VS）与肤色修饰符保持接受。
//!
//! 合并/复核规则：
//! - 仅合并来自**不同窗口**的同层同键条目；同一窗口内重叠或重复条目保留
//!   双方并记录 `same_window_overlap` 冲突（`needs_review=true`），不静默合并。
//! - 跨窗口需重叠且边界差在容差内、截短片段是另一方子区间且贴自身窗口边缘、
//!   或两侧在重叠窗口的相反边界分别被截短且仍有正重叠；同文本同置信合并。
//!   单侧截短片段的非截短边要求精确对齐；若存在 100ms 抖动导致整体边界差超
//!   容差，则保守不合并并产生 `boundary_mismatch` 复核冲突，不静默丢数据。
//! - 反方向两侧截短还要求每侧确实越过对方窗口边界，避免把同窗口内部重叠的
//!   不同条目误当成同一长事件。
//! - 零重叠相邻窗口共享边界首尾相接的合并必须标记 `boundary_review` 冲突
//!   与 `needs_review=true`；窗口不重叠且无法确认时不猜测合并。
//! - 文本、事件类型、超容差边界或置信度差异均保留条目并进入复核冲突。

use std::{collections::BTreeSet, fmt};

use serde::{Deserialize, Serialize};

use crate::{
    audio::Analysis,
    transcribe::{TranscriptSegment, TranscriptWord},
};

pub const AUDIO_WINDOWS_SCHEMA_VERSION: u32 = 1;
pub const SUMMARY_SCHEMA_VERSION: u32 = 1;

/// 计划生成的窗口数上限，防止极小窗口配合极长时长造成超大分配。
pub const MAX_PLANNED_WINDOWS: usize = 4096;
/// 单次索引输入的局部词/句/事件总数上限。
pub const MAX_INPUT_ITEMS: usize = 100_000;
/// 标识（source_id/window_id/模型/语言）最大 Unicode 字符数。
pub const MAX_ID_CHARS: usize = 128;
/// 词/句文本最大 Unicode 字符数。
pub const MAX_TEXT_CHARS: usize = 256;
/// 同一事件重复上报时允许的边界差容差（毫秒）。
/// 超出容差的重叠报保留为独立条目并记录 boundary_mismatch 冲突。
pub const MERGE_BOUNDARY_TOLERANCE_MS: u32 = 160;
/// 同一合并事件来源置信度最大差异阈值；超出则标记复核冲突。
pub const CONFIDENCE_CONFLICT_DELTA: f32 = 0.25;

pub const DEFAULT_SUMMARY_LINE_LIMIT: usize = 8;
pub const MAX_SUMMARY_LINE_LIMIT: usize = 16;
pub const DEFAULT_SUMMARY_CHAR_LIMIT: usize = 240;
pub const MAX_SUMMARY_CHAR_LIMIT: usize = 512;
pub const SUMMARY_MAX_LINE_CHARS: usize = 96;
/// 摘要行里转写文本的最大摘录字符数；保持短且给默认 240 字符预算留出
/// 头部统计、末尾/首条提示、缺口与冲突提示所需空间。
const SUMMARY_TEXT_CHARS: usize = 16;
/// 摘要中 source_id 的最大展示字符数（含省略号）；统计信息放在其前面，
/// 因此 128 字符合法 source_id 也不会挤掉统计或必需提示。
const SUMMARY_SOURCE_CHARS: usize = 8;

fn default_schema_version() -> u32 {
    AUDIO_WINDOWS_SCHEMA_VERSION
}

/// 结构化错误码；所有校验失败都返回错误而不是 panic。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowIndexErrorCode {
    UnsupportedSchema,
    InvalidDuration,
    InvalidWindowLength,
    InvalidOverlap,
    TooManyWindows,
    TooManyItems,
    InvalidSourceId,
    InvalidWindowId,
    DuplicateWindowId,
    InvalidSpan,
    WindowOutOfBounds,
    EventOutOfBounds,
    EmptyText,
    ControlCharacter,
    TextTooLong,
    InvalidMetadata,
    InvalidConfidence,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowIndexError {
    pub code: WindowIndexErrorCode,
    pub path: String,
    pub message: String,
}

impl WindowIndexError {
    fn new(
        code: WindowIndexErrorCode,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            path: path.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for WindowIndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {} ({:?})", self.path, self.message, self.code)
    }
}

impl std::error::Error for WindowIndexError {}

/// 源毫秒坐标左闭右开区间 `[start_ms, end_ms)`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceSpan {
    pub start_ms: u32,
    pub end_ms: u32,
}

impl SourceSpan {
    pub const fn new(start_ms: u32, end_ms: u32) -> Self {
        Self { start_ms, end_ms }
    }

    pub const fn is_valid(self) -> bool {
        self.start_ms < self.end_ms
    }

    pub const fn duration_ms(self) -> u32 {
        self.end_ms.saturating_sub(self.start_ms)
    }

    /// 左闭右开：起点包含、终点不包含。
    pub const fn contains_ms(self, ms: u32) -> bool {
        self.start_ms <= ms && ms < self.end_ms
    }

    pub const fn overlaps(self, other: Self) -> bool {
        self.start_ms < other.end_ms && other.start_ms < self.end_ms
    }

    pub const fn contains_span(self, other: Self) -> bool {
        self.start_ms <= other.start_ms && other.end_ms <= self.end_ms
    }

    pub const fn union_bounds(self, other: Self) -> Self {
        let start_ms = if self.start_ms < other.start_ms {
            self.start_ms
        } else {
            other.start_ms
        };
        let end_ms = if self.end_ms > other.end_ms {
            self.end_ms
        } else {
            other.end_ms
        };
        Self { start_ms, end_ms }
    }
}

/// 纯窗口计划输入。`overlap_ms < window_ms`，`duration_ms > 0`，`window_ms > 0`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowPlanRequest {
    pub duration_ms: u32,
    pub window_ms: u32,
    pub overlap_ms: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlannedWindow {
    /// 稳定窗口标识，按计划顺序为 `w1`, `w2`, ...
    pub window_id: String,
    /// 0 起算计划下标。
    pub index: usize,
    pub span: SourceSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowPlan {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub duration_ms: u32,
    pub window_ms: u32,
    pub overlap_ms: u32,
    pub step_ms: u32,
    pub windows: Vec<PlannedWindow>,
}

/// 生成覆盖 `[0, duration_ms)` 的重叠窗口计划。
///
/// 规则：从 0 开始，步长 `window_ms - overlap_ms`；每个窗口长度不超过
/// `window_ms`，最后一个窗口在源时长处截断（可短于窗口长度），相邻窗口
/// 保持至少请求的重叠且不越出 `duration_ms`。若 `window_ms >= duration_ms`
/// 则只生成一个 `[0, duration_ms)` 窗口。
pub fn plan_windows(request: &WindowPlanRequest) -> Result<WindowPlan, WindowIndexError> {
    if request.duration_ms == 0 {
        return Err(WindowIndexError::new(
            WindowIndexErrorCode::InvalidDuration,
            "$.duration_ms",
            "时长必须大于 0",
        ));
    }
    if request.window_ms == 0 {
        return Err(WindowIndexError::new(
            WindowIndexErrorCode::InvalidWindowLength,
            "$.window_ms",
            "窗口长度必须大于 0",
        ));
    }
    if request.overlap_ms >= request.window_ms {
        return Err(WindowIndexError::new(
            WindowIndexErrorCode::InvalidOverlap,
            "$.overlap_ms",
            "重叠必须小于窗口长度",
        ));
    }

    let step_ms = request.window_ms - request.overlap_ms;
    let duration = u64::from(request.duration_ms);
    let window = u64::from(request.window_ms);
    let step = u64::from(step_ms);
    let estimate = if duration <= window {
        1u64
    } else {
        1 + (duration - window).div_ceil(step)
    };
    if estimate > MAX_PLANNED_WINDOWS as u64 {
        return Err(WindowIndexError::new(
            WindowIndexErrorCode::TooManyWindows,
            "$.window_ms",
            format!("计划窗口数超过上限 {MAX_PLANNED_WINDOWS}"),
        ));
    }

    let mut windows = Vec::with_capacity(estimate as usize);
    let mut start = 0u64;
    loop {
        let end = (start + window).min(duration);
        let index = windows.len();
        windows.push(PlannedWindow {
            window_id: format!("w{}", index + 1),
            index,
            span: SourceSpan::new(start as u32, end as u32),
        });
        if end >= duration {
            break;
        }
        start += step;
    }

    Ok(WindowPlan {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        duration_ms: request.duration_ms,
        window_ms: request.window_ms,
        overlap_ms: request.overlap_ms,
        step_ms,
        windows,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Quiet,
    Silence,
    Pause,
    Speech,
}

impl EventKind {
    pub const fn is_pause(self) -> bool {
        matches!(self, Self::Quiet | Self::Silence | Self::Pause)
    }

    pub const fn is_speech(self) -> bool {
        matches!(self, Self::Speech)
    }
}

/// 局部词事件；坐标为源毫秒，必须位于所属窗口 `span` 内。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowWord {
    pub text: String,
    pub span: SourceSpan,
    #[serde(default)]
    pub confidence: Option<f32>,
}

/// 局部句事件；坐标为源毫秒，必须位于所属窗口 `span` 内。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowSegment {
    pub text: String,
    pub span: SourceSpan,
    #[serde(default)]
    pub confidence: Option<f32>,
}

/// 局部静音/停顿/语音事件；坐标为源毫秒，必须位于所属窗口 `span` 内。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowEvent {
    pub kind: EventKind,
    pub span: SourceSpan,
    #[serde(default)]
    pub confidence: Option<f32>,
}

/// 单个重叠窗口的显式分析输出。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalysisWindow {
    pub window_id: String,
    pub span: SourceSpan,
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub words: Vec<WindowWord>,
    #[serde(default)]
    pub segments: Vec<WindowSegment>,
    #[serde(default)]
    pub events: Vec<WindowEvent>,
}

/// 显式窗口化输入，不读取全局状态；输入对象在构建索引时保持不变。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowedTranscriptInput {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub source_id: String,
    pub duration_ms: u32,
    #[serde(default)]
    pub windows: Vec<AnalysisWindow>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventEvidence {
    pub window_id: String,
    pub span: SourceSpan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexedWord {
    pub id: String,
    pub text: String,
    pub span: SourceSpan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    pub source_window_ids: Vec<String>,
    pub evidence: Vec<EventEvidence>,
    pub needs_review: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexedSegment {
    pub id: String,
    pub text: String,
    pub span: SourceSpan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    pub source_window_ids: Vec<String>,
    pub evidence: Vec<EventEvidence>,
    pub needs_review: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexedEvent {
    pub id: String,
    pub kind: EventKind,
    pub span: SourceSpan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    pub source_window_ids: Vec<String>,
    pub evidence: Vec<EventEvidence>,
    pub needs_review: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexedWindowMetadata {
    pub window_id: String,
    pub span: SourceSpan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DuplicateWindowSpan {
    pub span: SourceSpan,
    pub window_ids: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexLayer {
    Word,
    Segment,
    Event,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexConflictKind {
    TextMismatch,
    BoundaryMismatch,
    /// 零重叠相邻窗口在共享边界合并，必须人工/规则复核。
    BoundaryReview,
    /// 同一窗口内重叠同键或重复条目，保留双方并复核。
    SameWindowOverlap,
    KindMismatch,
    ConfidenceMismatch,
}

/// 不静默覆盖任何冲突：保留双方条目并标记 `needs_review`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexConflict {
    pub kind: IndexConflictKind,
    pub layer: IndexLayer,
    pub item_ids: Vec<String>,
    pub source_window_ids: Vec<String>,
    pub spans: Vec<SourceSpan>,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlapIndexReport {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub window_count: usize,
    pub window_ids: Vec<String>,
    /// 窗口区间的并集，已裁剪到 `[0, duration_ms)`。
    pub coverage: Vec<SourceSpan>,
    /// `[0, duration_ms)` 内未被任何窗口覆盖的缺口。
    pub gaps: Vec<SourceSpan>,
    pub coverage_complete: bool,
    pub overlapping_window_pairs: usize,
    pub duplicate_window_spans: Vec<DuplicateWindowSpan>,
    pub word_count: usize,
    pub segment_count: usize,
    pub event_count: usize,
    pub pause_count: usize,
    pub speech_count: usize,
    pub merged_duplicate_sources: usize,
    pub conflict_count: usize,
}

/// 完整源坐标索引；摘要只是它的短视图，完整事件始终可查询。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlapTranscriptIndex {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub source_id: String,
    pub duration_ms: u32,
    pub metadata: Vec<IndexedWindowMetadata>,
    pub words: Vec<IndexedWord>,
    pub segments: Vec<IndexedSegment>,
    pub events: Vec<IndexedEvent>,
    pub conflicts: Vec<IndexConflict>,
    pub report: OverlapIndexReport,
}

impl OverlapTranscriptIndex {
    pub fn pauses(&self) -> Vec<&IndexedEvent> {
        self.events
            .iter()
            .filter(|event| event.kind.is_pause())
            .collect()
    }

    pub fn speech_events(&self) -> Vec<&IndexedEvent> {
        self.events
            .iter()
            .filter(|event| event.kind.is_speech())
            .collect()
    }

    pub fn events_overlapping(&self, span: SourceSpan) -> Vec<&IndexedEvent> {
        if !span.is_valid() {
            return Vec::new();
        }
        self.events
            .iter()
            .filter(|event| event.span.overlaps(span))
            .collect()
    }

    pub fn words_overlapping(&self, span: SourceSpan) -> Vec<&IndexedWord> {
        if !span.is_valid() {
            return Vec::new();
        }
        self.words
            .iter()
            .filter(|word| word.span.overlaps(span))
            .collect()
    }

    pub fn segments_overlapping(&self, span: SourceSpan) -> Vec<&IndexedSegment> {
        if !span.is_valid() {
            return Vec::new();
        }
        self.segments
            .iter()
            .filter(|segment| segment.span.overlaps(span))
            .collect()
    }

    pub fn event_by_id(&self, id: &str) -> Option<&IndexedEvent> {
        self.events.iter().find(|event| event.id == id)
    }

    pub fn word_by_id(&self, id: &str) -> Option<&IndexedWord> {
        self.words.iter().find(|word| word.id == id)
    }

    pub fn segment_by_id(&self, id: &str) -> Option<&IndexedSegment> {
        self.segments.iter().find(|segment| segment.id == id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TranscriptSummaryLimits {
    pub max_lines: usize,
    pub max_chars: usize,
}

impl Default for TranscriptSummaryLimits {
    fn default() -> Self {
        Self {
            max_lines: DEFAULT_SUMMARY_LINE_LIMIT,
            max_chars: DEFAULT_SUMMARY_CHAR_LIMIT,
        }
    }
}

impl TranscriptSummaryLimits {
    pub const fn new(max_lines: usize, max_chars: usize) -> Self {
        Self {
            max_lines,
            max_chars,
        }
    }
}

/// 固定上限的短摘要；完整事件保留在 `OverlapTranscriptIndex` 中。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptIndexSummary {
    #[serde(default = "default_summary_schema_version")]
    pub schema_version: u32,
    pub source_id: String,
    pub duration_ms: u32,
    pub total_words: usize,
    pub total_segments: usize,
    pub total_events: usize,
    pub total_pauses: usize,
    pub total_speech_events: usize,
    pub total_conflicts: usize,
    pub coverage_complete: bool,
    pub coverage_gap_count: usize,
    pub first_ms: Option<u32>,
    pub last_ms: Option<u32>,
    pub max_lines: usize,
    pub max_chars: usize,
    pub summary_chars: usize,
    pub truncated: bool,
    pub lines: Vec<String>,
}

fn default_summary_schema_version() -> u32 {
    SUMMARY_SCHEMA_VERSION
}

/// 拒绝 Cc 以及已知 Unicode Cf / 格式 / 零宽 / Bidi 控制符。
/// 注意 U+200D ZWJ 位于 200B..200F，因此复合 ZWJ emoji 不接受；
/// 单码点 emoji、变体选择符（如 U+FE0F）与肤色修饰符不在拒绝范围。
fn is_forbidden_char(value: char) -> bool {
    value.is_control()
        || matches!(
            value,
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

fn validate_label(
    value: &str,
    path: &str,
    code: WindowIndexErrorCode,
    what: &str,
) -> Result<(), WindowIndexError> {
    if value.trim().is_empty() {
        return Err(WindowIndexError::new(code, path, format!("{what}不能为空")));
    }
    if value.trim() != value {
        return Err(WindowIndexError::new(
            code,
            path,
            format!("{what}首尾不能有空白"),
        ));
    }
    if value.chars().any(is_forbidden_char) {
        return Err(WindowIndexError::new(
            code,
            path,
            format!("{what}不能包含控制或格式字符"),
        ));
    }
    if value.chars().count() > MAX_ID_CHARS {
        return Err(WindowIndexError::new(
            code,
            path,
            format!("{what}超过 {MAX_ID_CHARS} 个字符"),
        ));
    }
    Ok(())
}

fn validate_metadata(
    value: &Option<String>,
    path: &str,
    what: &str,
) -> Result<(), WindowIndexError> {
    if let Some(value) = value {
        if value.trim().is_empty() {
            return Err(WindowIndexError::new(
                WindowIndexErrorCode::InvalidMetadata,
                path,
                format!("{what}不能为空字符串"),
            ));
        }
        if value.trim() != value {
            return Err(WindowIndexError::new(
                WindowIndexErrorCode::InvalidMetadata,
                path,
                format!("{what}首尾不能有空白"),
            ));
        }
        if value.chars().any(is_forbidden_char) {
            return Err(WindowIndexError::new(
                WindowIndexErrorCode::InvalidMetadata,
                path,
                format!("{what}不能包含控制或格式字符"),
            ));
        }
        if value.chars().count() > MAX_ID_CHARS {
            return Err(WindowIndexError::new(
                WindowIndexErrorCode::InvalidMetadata,
                path,
                format!("{what}超过 {MAX_ID_CHARS} 个字符"),
            ));
        }
    }
    Ok(())
}

fn validate_text(value: &str, path: &str) -> Result<String, WindowIndexError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(WindowIndexError::new(
            WindowIndexErrorCode::EmptyText,
            path,
            "文本不能为空",
        ));
    }
    if value.chars().any(is_forbidden_char) {
        return Err(WindowIndexError::new(
            WindowIndexErrorCode::ControlCharacter,
            path,
            "文本不能包含控制字符或 Unicode 格式/零宽/Bidi 控制符",
        ));
    }
    if value.chars().count() > MAX_TEXT_CHARS {
        return Err(WindowIndexError::new(
            WindowIndexErrorCode::TextTooLong,
            path,
            format!("文本超过 {MAX_TEXT_CHARS} 个字符"),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_confidence(confidence: Option<f32>, path: &str) -> Result<(), WindowIndexError> {
    if let Some(value) = confidence {
        if !value.is_finite() || !(0.0..=1.0).contains(&value) {
            return Err(WindowIndexError::new(
                WindowIndexErrorCode::InvalidConfidence,
                path,
                "置信度必须是 0 到 1 之间的有限数",
            ));
        }
    }
    Ok(())
}

fn validate_item_span(
    span: SourceSpan,
    window: SourceSpan,
    path: &str,
) -> Result<(), WindowIndexError> {
    if !span.is_valid() {
        return Err(WindowIndexError::new(
            WindowIndexErrorCode::InvalidSpan,
            path,
            "区间必须满足 start_ms < end_ms",
        ));
    }
    if !window.contains_span(span) {
        return Err(WindowIndexError::new(
            WindowIndexErrorCode::EventOutOfBounds,
            path,
            "局部事件超出所属窗口源区间",
        ));
    }
    Ok(())
}

fn index_layer(layer: Layer) -> IndexLayer {
    match layer {
        Layer::Word => IndexLayer::Word,
        Layer::Segment => IndexLayer::Segment,
        Layer::Event => IndexLayer::Event,
    }
}

fn confidence_key(confidence: Option<f32>) -> (bool, u32) {
    match confidence {
        Some(value) => (true, value.to_bits()),
        None => (false, 0),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Layer {
    Word,
    Segment,
    Event,
}

#[derive(Clone)]
struct Candidate {
    text: String,
    kind: Option<EventKind>,
    span: SourceSpan,
    window_id: String,
    window_span: SourceSpan,
    confidence: Option<f32>,
}

#[derive(Clone)]
struct Member {
    span: SourceSpan,
    window_id: String,
    window_span: SourceSpan,
    confidence: Option<f32>,
}

#[derive(Clone)]
struct Cluster {
    text: String,
    kind: Option<EventKind>,
    span: SourceSpan,
    members: Vec<Member>,
    needs_boundary_review: bool,
}

#[derive(Clone)]
struct FinalizedItem {
    id: String,
    text: String,
    kind: Option<EventKind>,
    span: SourceSpan,
    confidence: Option<f32>,
    source_window_ids: Vec<String>,
    evidence: Vec<EventEvidence>,
    needs_boundary_review: bool,
    needs_review: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MergeKind {
    Overlap,
    SharedBoundary,
}

fn merge_match(member: &Member, candidate: &Candidate) -> Option<MergeKind> {
    // 跨窗合并必须来自不同窗口；同窗口重叠/重复条目保留为独立冲突项。
    if member.window_id == candidate.window_id {
        return None;
    }
    if member.span.overlaps(candidate.span) {
        let start_diff = member.span.start_ms.abs_diff(candidate.span.start_ms);
        let end_diff = member.span.end_ms.abs_diff(candidate.span.end_ms);
        if start_diff <= MERGE_BOUNDARY_TOLERANCE_MS && end_diff <= MERGE_BOUNDARY_TOLERANCE_MS {
            return Some(MergeKind::Overlap);
        }
        if clipped_duplicate(member, candidate) || opposite_boundary_clipped(member, candidate) {
            return Some(MergeKind::Overlap);
        }
        None
    } else if touches_shared_window_boundary(member, candidate) {
        Some(MergeKind::SharedBoundary)
    } else {
        None
    }
}

/// 重叠窗口里位于窗口边界的事件可能被截短上报（如 `[29950,30000)`），
/// 相邻重叠窗口会给出更完整的 `[29950,30050)`；同文本/同类型且截短片段
/// 是另一方子区间，并且短片段确实贴着自己的源窗口边缘，则合并为完整区间。
///
/// 保守取舍：非截短边要求与长片段精确相等（整窗被双向截短的子区间除外）。
/// 若非截短边有 100ms 抖动且另一侧边界差已超出容差，则不合并，保留双方为
/// `boundary_mismatch` 冲突并标记复核，避免静默移动/吞并边界。
fn clipped_duplicate(member: &Member, candidate: &Candidate) -> bool {
    if member.window_id == candidate.window_id {
        return false;
    }
    let (short, long, short_window) =
        if candidate.span.contains_span(member.span) && member.span != candidate.span {
            (member.span, candidate.span, member.window_span)
        } else if member.span.contains_span(candidate.span) && member.span != candidate.span {
            (candidate.span, member.span, candidate.window_span)
        } else {
            return false;
        };
    let right_clipped = short.end_ms == short_window.end_ms && short.end_ms < long.end_ms;
    let left_clipped = short.start_ms == short_window.start_ms && short.start_ms > long.start_ms;
    let whole_window_clipped =
        short.start_ms == short_window.start_ms && short.end_ms == short_window.end_ms;
    if whole_window_clipped {
        return right_clipped || left_clipped;
    }
    (right_clipped && short.start_ms == long.start_ms)
        || (left_clipped && short.end_ms == long.end_ms)
}

/// 重叠窗口两侧分别把同一长事件截短：一方贴自己窗口右边界，另一方贴自己
/// 窗口左边界（或左右镜像），且两侧确实越过对方窗口边界、仍有正重叠时按
/// union 合并。仅当两段都落在彼此窗口内（并非同一事件被两侧截短）时保守
/// 不合并；不同文本/类型已在 `same_key` 处拦截，窗口不重叠也不合并。
fn opposite_boundary_clipped(member: &Member, candidate: &Candidate) -> bool {
    if member.window_id == candidate.window_id || !member.span.overlaps(candidate.span) {
        return false;
    }
    if !member.window_span.overlaps(candidate.window_span) {
        return false;
    }
    let member_right_candidate_left = member.span.end_ms == member.window_span.end_ms
        && candidate.span.start_ms == candidate.window_span.start_ms
        && member.span.start_ms < candidate.window_span.start_ms
        && candidate.span.end_ms > member.window_span.end_ms;
    let candidate_right_member_left = candidate.span.end_ms == candidate.window_span.end_ms
        && member.span.start_ms == member.window_span.start_ms
        && candidate.span.start_ms < member.window_span.start_ms
        && member.span.end_ms > candidate.window_span.end_ms;
    member_right_candidate_left || candidate_right_member_left
}

/// 非重叠窗口在共享边界处各自截断了同一事件时，两段恰好首尾相接。
fn touches_shared_window_boundary(member: &Member, candidate: &Candidate) -> bool {
    if member.window_id == candidate.window_id {
        return false;
    }
    if member.span.end_ms == candidate.span.start_ms {
        member.span.end_ms == member.window_span.end_ms
            && candidate.span.start_ms == candidate.window_span.start_ms
    } else if candidate.span.end_ms == member.span.start_ms {
        candidate.span.end_ms == candidate.window_span.end_ms
            && member.span.start_ms == member.window_span.start_ms
    } else {
        false
    }
}

fn same_key(cluster: &Cluster, candidate: &Candidate) -> bool {
    if cluster.kind != candidate.kind {
        return false;
    }
    cluster.text == candidate.text
}

fn merge_layer(
    layer: Layer,
    prefix: &str,
    mut candidates: Vec<Candidate>,
) -> (Vec<FinalizedItem>, Vec<IndexConflict>) {
    candidates.sort_by(|a, b| {
        a.span
            .start_ms
            .cmp(&b.span.start_ms)
            .then_with(|| a.span.end_ms.cmp(&b.span.end_ms))
            .then_with(|| a.text.cmp(&b.text))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.window_id.cmp(&b.window_id))
            .then_with(|| confidence_key(a.confidence).cmp(&confidence_key(b.confidence)))
    });

    let mut clusters: Vec<Cluster> = Vec::new();
    let mut active: Vec<usize> = Vec::new();
    for cand in candidates {
        active.retain(|&idx| clusters[idx].span.end_ms >= cand.span.start_ms);
        let mut found: Option<(usize, MergeKind)> = None;
        'clusters: for &idx in &active {
            let cluster = &clusters[idx];
            if !same_key(cluster, &cand) {
                continue;
            }
            // 每个合并项在同一来源窗口最多保留一条证据；同窗口重复/重叠
            // 条目不得被静默合并，由后续冲突检测保留双方。
            if cluster
                .members
                .iter()
                .any(|member| member.window_id == cand.window_id)
            {
                continue;
            }
            let mut matched: Option<MergeKind> = None;
            for member in &cluster.members {
                if let Some(kind) = merge_match(member, &cand) {
                    matched = Some(
                        if matched == Some(MergeKind::SharedBoundary)
                            || kind == MergeKind::SharedBoundary
                        {
                            MergeKind::SharedBoundary
                        } else {
                            kind
                        },
                    );
                }
            }
            if let Some(kind) = matched {
                found = Some((idx, kind));
                break 'clusters;
            }
        }
        if let Some((idx, kind)) = found {
            let cluster = &mut clusters[idx];
            if kind == MergeKind::SharedBoundary {
                cluster.needs_boundary_review = true;
            }
            cluster.span = cluster.span.union_bounds(cand.span);
            cluster.members.push(Member {
                span: cand.span,
                window_id: cand.window_id,
                window_span: cand.window_span,
                confidence: cand.confidence,
            });
        } else {
            let idx = clusters.len();
            clusters.push(Cluster {
                text: cand.text,
                kind: cand.kind,
                span: cand.span,
                members: vec![Member {
                    span: cand.span,
                    window_id: cand.window_id,
                    window_span: cand.window_span,
                    confidence: cand.confidence,
                }],
                needs_boundary_review: false,
            });
            active.push(idx);
        }
    }

    clusters.sort_by(|a, b| {
        a.span
            .start_ms
            .cmp(&b.span.start_ms)
            .then_with(|| a.span.end_ms.cmp(&b.span.end_ms))
            .then_with(|| a.text.cmp(&b.text))
            .then_with(|| a.kind.cmp(&b.kind))
    });

    let mut items = Vec::with_capacity(clusters.len());
    for (index, cluster) in clusters.into_iter().enumerate() {
        let mut evidence: Vec<EventEvidence> = cluster
            .members
            .iter()
            .map(|member| EventEvidence {
                window_id: member.window_id.clone(),
                span: member.span,
                confidence: member.confidence,
            })
            .collect();
        evidence.sort_by(|a, b| {
            a.window_id
                .cmp(&b.window_id)
                .then_with(|| a.span.start_ms.cmp(&b.span.start_ms))
                .then_with(|| a.span.end_ms.cmp(&b.span.end_ms))
                .then_with(|| confidence_key(a.confidence).cmp(&confidence_key(b.confidence)))
        });
        // 不静默去重证据；合并约束保证每个来源窗口最多一条，原始条目
        // 若被保留为独立冲突项也各自保留自己的证据。
        let mut source_window_ids: Vec<String> = evidence
            .iter()
            .map(|evidence| evidence.window_id.clone())
            .collect();
        source_window_ids.sort();
        source_window_ids.dedup();

        let known: Vec<f32> = evidence.iter().filter_map(|e| e.confidence).collect();
        let confidence = known.iter().copied().reduce(f32::max);
        items.push(FinalizedItem {
            id: format!("{prefix}-{}", index + 1),
            text: cluster.text,
            kind: cluster.kind,
            span: cluster.span,
            confidence,
            source_window_ids,
            evidence,
            needs_boundary_review: cluster.needs_boundary_review,
            needs_review: false,
        });
    }

    let mut conflicts = Vec::new();
    for item in &mut items {
        if item.needs_boundary_review {
            item.needs_review = true;
            conflicts.push(IndexConflict {
                kind: IndexConflictKind::BoundaryReview,
                layer: index_layer(layer),
                item_ids: vec![item.id.clone()],
                source_window_ids: item.source_window_ids.clone(),
                spans: item.evidence.iter().map(|e| e.span).collect(),
                message: "跨零重叠窗口边界合并，需人工复核".to_owned(),
            });
        }
    }
    for item in &mut items {
        let known: Vec<f32> = item.evidence.iter().filter_map(|e| e.confidence).collect();
        if let (Some(min), Some(max)) = (
            known.iter().copied().reduce(f32::min),
            known.iter().copied().reduce(f32::max),
        ) && max - min > CONFIDENCE_CONFLICT_DELTA
        {
            item.needs_review = true;
            conflicts.push(IndexConflict {
                kind: IndexConflictKind::ConfidenceMismatch,
                layer: index_layer(layer),
                item_ids: vec![item.id.clone()],
                source_window_ids: item.source_window_ids.clone(),
                spans: item.evidence.iter().map(|e| e.span).collect(),
                message: "同一合并事件的置信度差异超过阈值".to_owned(),
            });
        }
    }

    let mut active: Vec<usize> = Vec::new();
    let mut reviewed: BTreeSet<usize> = BTreeSet::new();
    for i in 0..items.len() {
        active.retain(|&j| items[j].span.end_ms > items[i].span.start_ms);
        for &j in &active {
            if !items[j].span.overlaps(items[i].span) {
                continue;
            }
            let same_window_only = items[j].source_window_ids.len() == 1
                && items[j].source_window_ids == items[i].source_window_ids;
            let (kind, message) = match layer {
                Layer::Event => {
                    if items[j].kind != items[i].kind {
                        (IndexConflictKind::KindMismatch, "重叠区间事件类型不同")
                    } else if same_window_only {
                        (
                            IndexConflictKind::SameWindowOverlap,
                            "同一窗口内重叠同键事件保留，需复核",
                        )
                    } else {
                        (
                            IndexConflictKind::BoundaryMismatch,
                            "重叠区间边界差异超过合并容差",
                        )
                    }
                }
                Layer::Word | Layer::Segment => {
                    if items[j].text != items[i].text {
                        (IndexConflictKind::TextMismatch, "重叠区间出现不同文本")
                    } else if same_window_only {
                        (
                            IndexConflictKind::SameWindowOverlap,
                            "同一窗口内重叠同键条目保留，需复核",
                        )
                    } else {
                        (
                            IndexConflictKind::BoundaryMismatch,
                            "重叠区间边界差异超过合并容差",
                        )
                    }
                }
            };
            let mut windows: Vec<String> = items[j]
                .source_window_ids
                .iter()
                .chain(items[i].source_window_ids.iter())
                .cloned()
                .collect();
            windows.sort();
            windows.dedup();
            conflicts.push(IndexConflict {
                kind,
                layer: index_layer(layer),
                item_ids: vec![items[j].id.clone(), items[i].id.clone()],
                source_window_ids: windows,
                spans: vec![items[j].span, items[i].span],
                message: message.to_owned(),
            });
            reviewed.insert(j);
            reviewed.insert(i);
        }
        active.push(i);
    }
    for index in reviewed {
        if let Some(item) = items.get_mut(index) {
            item.needs_review = true;
        }
    }

    conflicts.sort_by(|a, b| {
        a.layer
            .cmp(&b.layer)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.item_ids.cmp(&b.item_ids))
            .then_with(|| a.spans.cmp(&b.spans))
            .then_with(|| a.source_window_ids.cmp(&b.source_window_ids))
    });

    (items, conflicts)
}

fn sort_conflicts(conflicts: &mut [IndexConflict]) {
    conflicts.sort_by(|a, b| {
        a.layer
            .cmp(&b.layer)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.item_ids.cmp(&b.item_ids))
            .then_with(|| a.spans.cmp(&b.spans))
            .then_with(|| a.source_window_ids.cmp(&b.source_window_ids))
    });
}

/// 从显式窗口输入构建完整源坐标索引。输入不被修改；窗口可乱序提交，
/// 缺失窗口以 `report.gaps` 报告，重复窗口 ID 为结构化错误。
pub fn build_overlap_index(
    input: &WindowedTranscriptInput,
) -> Result<OverlapTranscriptIndex, WindowIndexError> {
    if input.schema_version != AUDIO_WINDOWS_SCHEMA_VERSION {
        return Err(WindowIndexError::new(
            WindowIndexErrorCode::UnsupportedSchema,
            "$.schema_version",
            format!(
                "仅支持 schema_version {}，收到 {}",
                AUDIO_WINDOWS_SCHEMA_VERSION, input.schema_version
            ),
        ));
    }
    validate_label(
        &input.source_id,
        "$.source_id",
        WindowIndexErrorCode::InvalidSourceId,
        "source_id",
    )?;
    if input.duration_ms == 0 {
        return Err(WindowIndexError::new(
            WindowIndexErrorCode::InvalidDuration,
            "$.duration_ms",
            "时长必须大于 0",
        ));
    }
    if input.windows.len() > MAX_PLANNED_WINDOWS {
        return Err(WindowIndexError::new(
            WindowIndexErrorCode::TooManyWindows,
            "$.windows",
            format!("窗口数超过上限 {MAX_PLANNED_WINDOWS}"),
        ));
    }

    let mut seen_window_ids: BTreeSet<String> = BTreeSet::new();
    let mut total_items = 0usize;
    for (wi, window) in input.windows.iter().enumerate() {
        let wpath = format!("$.windows[{wi}]");
        validate_label(
            &window.window_id,
            &format!("{wpath}.window_id"),
            WindowIndexErrorCode::InvalidWindowId,
            "window_id",
        )?;
        if !seen_window_ids.insert(window.window_id.clone()) {
            return Err(WindowIndexError::new(
                WindowIndexErrorCode::DuplicateWindowId,
                format!("{wpath}.window_id"),
                format!("重复的 window_id：{}", window.window_id),
            ));
        }
        if !window.span.is_valid() {
            return Err(WindowIndexError::new(
                WindowIndexErrorCode::InvalidSpan,
                format!("{wpath}.span"),
                "窗口区间必须满足 start_ms < end_ms",
            ));
        }
        if window.span.end_ms > input.duration_ms {
            return Err(WindowIndexError::new(
                WindowIndexErrorCode::WindowOutOfBounds,
                format!("{wpath}.span"),
                "窗口超出源时长",
            ));
        }
        validate_metadata(&window.engine, &format!("{wpath}.engine"), "engine")?;
        validate_metadata(&window.model, &format!("{wpath}.model"), "model")?;
        validate_metadata(&window.language, &format!("{wpath}.language"), "language")?;

        total_items = total_items
            .saturating_add(window.words.len())
            .saturating_add(window.segments.len())
            .saturating_add(window.events.len());
        if total_items > MAX_INPUT_ITEMS {
            return Err(WindowIndexError::new(
                WindowIndexErrorCode::TooManyItems,
                &wpath,
                format!("输入事件总数超过上限 {MAX_INPUT_ITEMS}"),
            ));
        }

        for (i, word) in window.words.iter().enumerate() {
            let path = format!("{wpath}.words[{i}]");
            validate_text(&word.text, &format!("{path}.text"))?;
            validate_item_span(word.span, window.span, &format!("{path}.span"))?;
            validate_confidence(word.confidence, &format!("{path}.confidence"))?;
        }
        for (i, segment) in window.segments.iter().enumerate() {
            let path = format!("{wpath}.segments[{i}]");
            validate_text(&segment.text, &format!("{path}.text"))?;
            validate_item_span(segment.span, window.span, &format!("{path}.span"))?;
            validate_confidence(segment.confidence, &format!("{path}.confidence"))?;
        }
        for (i, event) in window.events.iter().enumerate() {
            let path = format!("{wpath}.events[{i}]");
            validate_item_span(event.span, window.span, &format!("{path}.span"))?;
            validate_confidence(event.confidence, &format!("{path}.confidence"))?;
        }
    }

    let mut order: Vec<usize> = (0..input.windows.len()).collect();
    order.sort_by(|&a, &b| {
        let left = &input.windows[a];
        let right = &input.windows[b];
        left.span
            .start_ms
            .cmp(&right.span.start_ms)
            .then_with(|| left.span.end_ms.cmp(&right.span.end_ms))
            .then_with(|| left.window_id.cmp(&right.window_id))
    });

    let metadata: Vec<IndexedWindowMetadata> = order
        .iter()
        .map(|&idx| {
            let window = &input.windows[idx];
            IndexedWindowMetadata {
                window_id: window.window_id.clone(),
                span: window.span,
                engine: window.engine.clone(),
                model: window.model.clone(),
                language: window.language.clone(),
            }
        })
        .collect();

    let spans: Vec<SourceSpan> = order.iter().map(|&idx| input.windows[idx].span).collect();

    let mut duplicate_window_spans = Vec::new();
    let mut cursor = 0usize;
    while cursor < spans.len() {
        let mut end = cursor + 1;
        while end < spans.len() && spans[end] == spans[cursor] {
            end += 1;
        }
        if end - cursor > 1 {
            let mut window_ids: Vec<String> = order[cursor..end]
                .iter()
                .map(|&idx| input.windows[idx].window_id.clone())
                .collect();
            window_ids.sort();
            duplicate_window_spans.push(DuplicateWindowSpan {
                span: spans[cursor],
                window_ids,
            });
        }
        cursor = end;
    }

    let mut overlapping_window_pairs = 0usize;
    for i in 0..spans.len() {
        for j in (i + 1)..spans.len() {
            if spans[j].start_ms >= spans[i].end_ms {
                break;
            }
            if spans[i].overlaps(spans[j]) {
                overlapping_window_pairs += 1;
            }
        }
    }

    let mut coverage: Vec<SourceSpan> = Vec::new();
    for span in &spans {
        if let Some(last) = coverage.last_mut()
            && span.start_ms <= last.end_ms
        {
            last.end_ms = last.end_ms.max(span.end_ms);
            continue;
        }
        coverage.push(*span);
    }
    let mut gaps = Vec::new();
    let mut covered_until = 0u32;
    for span in &coverage {
        if covered_until < span.start_ms {
            gaps.push(SourceSpan::new(covered_until, span.start_ms));
        }
        covered_until = covered_until.max(span.end_ms);
    }
    if covered_until < input.duration_ms {
        gaps.push(SourceSpan::new(covered_until, input.duration_ms));
    }
    let coverage_complete = gaps.is_empty();

    let mut word_candidates = Vec::new();
    let mut segment_candidates = Vec::new();
    let mut event_candidates = Vec::new();
    for &idx in &order {
        let window = &input.windows[idx];
        for word in &window.words {
            word_candidates.push(Candidate {
                text: word.text.trim().to_owned(),
                kind: None,
                span: word.span,
                window_id: window.window_id.clone(),
                window_span: window.span,
                confidence: word.confidence,
            });
        }
        for segment in &window.segments {
            segment_candidates.push(Candidate {
                text: segment.text.trim().to_owned(),
                kind: None,
                span: segment.span,
                window_id: window.window_id.clone(),
                window_span: window.span,
                confidence: segment.confidence,
            });
        }
        for event in &window.events {
            event_candidates.push(Candidate {
                text: String::new(),
                kind: Some(event.kind),
                span: event.span,
                window_id: window.window_id.clone(),
                window_span: window.span,
                confidence: event.confidence,
            });
        }
    }

    let (word_items, mut conflicts) = merge_layer(Layer::Word, "word", word_candidates);
    let (segment_items, segment_conflicts) =
        merge_layer(Layer::Segment, "segment", segment_candidates);
    let (event_items, event_conflicts) = merge_layer(Layer::Event, "event", event_candidates);
    conflicts.extend(segment_conflicts);
    conflicts.extend(event_conflicts);
    sort_conflicts(&mut conflicts);

    let words: Vec<IndexedWord> = word_items
        .into_iter()
        .map(|item| IndexedWord {
            id: item.id,
            text: item.text,
            span: item.span,
            confidence: item.confidence,
            source_window_ids: item.source_window_ids,
            evidence: item.evidence,
            needs_review: item.needs_review,
        })
        .collect();
    let segments: Vec<IndexedSegment> = segment_items
        .into_iter()
        .map(|item| IndexedSegment {
            id: item.id,
            text: item.text,
            span: item.span,
            confidence: item.confidence,
            source_window_ids: item.source_window_ids,
            evidence: item.evidence,
            needs_review: item.needs_review,
        })
        .collect();
    let events: Vec<IndexedEvent> = event_items
        .into_iter()
        .map(|item| IndexedEvent {
            id: item.id,
            kind: item.kind.unwrap_or(EventKind::Quiet),
            span: item.span,
            confidence: item.confidence,
            source_window_ids: item.source_window_ids,
            evidence: item.evidence,
            needs_review: item.needs_review,
        })
        .collect();

    let pause_count = events.iter().filter(|event| event.kind.is_pause()).count();
    let speech_count = events.iter().filter(|event| event.kind.is_speech()).count();
    let total_evidence = words.iter().map(|item| item.evidence.len()).sum::<usize>()
        + segments
            .iter()
            .map(|item| item.evidence.len())
            .sum::<usize>()
        + events.iter().map(|item| item.evidence.len()).sum::<usize>();
    let total_merged_items = words.len() + segments.len() + events.len();
    let merged_duplicate_sources = total_evidence.saturating_sub(total_merged_items);
    let window_ids: Vec<String> = order
        .iter()
        .map(|&idx| input.windows[idx].window_id.clone())
        .collect();
    let report = OverlapIndexReport {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        window_count: order.len(),
        window_ids,
        coverage,
        gaps,
        coverage_complete,
        overlapping_window_pairs,
        duplicate_window_spans,
        word_count: words.len(),
        segment_count: segments.len(),
        event_count: events.len(),
        pause_count,
        speech_count,
        merged_duplicate_sources,
        conflict_count: conflicts.len(),
    };

    Ok(OverlapTranscriptIndex {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: input.source_id.clone(),
        duration_ms: input.duration_ms,
        metadata,
        words,
        segments,
        events,
        conflicts,
        report,
    })
}

/// 把 `Audio::Analysis.quiet_ms` 风格的毫秒区间转为局部静音事件。
/// 仅做显式数据转换，不调用 `analyze`/FFmpeg。
pub fn quiet_events_from_ranges(
    duration_ms: u32,
    ranges: &[(u32, u32)],
) -> Result<Vec<WindowEvent>, WindowIndexError> {
    convert_quiet_ranges(duration_ms, ranges, "$.duration_ms", "$.quiet_ms")
}

/// 从 `Analysis.quiet_ms` 转换局部静音事件；单位与 `Analysis` 一致为毫秒。
pub fn quiet_events_from_analysis(
    analysis: &Analysis,
) -> Result<Vec<WindowEvent>, WindowIndexError> {
    convert_quiet_ranges(
        analysis.duration_ms,
        &analysis.quiet_ms,
        "$.analysis.duration_ms",
        "$.analysis.quiet_ms",
    )
}

fn convert_quiet_ranges(
    duration_ms: u32,
    ranges: &[(u32, u32)],
    duration_path: &str,
    ranges_root: &str,
) -> Result<Vec<WindowEvent>, WindowIndexError> {
    if duration_ms == 0 {
        return Err(WindowIndexError::new(
            WindowIndexErrorCode::InvalidDuration,
            duration_path,
            "时长必须大于 0",
        ));
    }
    let mut events = Vec::with_capacity(ranges.len());
    for (index, &(start_ms, end_ms)) in ranges.iter().enumerate() {
        let path = format!("{ranges_root}[{index}]");
        let span = SourceSpan::new(start_ms, end_ms);
        if !span.is_valid() {
            return Err(WindowIndexError::new(
                WindowIndexErrorCode::InvalidSpan,
                path,
                "静音区间必须满足 start_ms < end_ms",
            ));
        }
        if end_ms > duration_ms {
            return Err(WindowIndexError::new(
                WindowIndexErrorCode::EventOutOfBounds,
                path,
                "静音区间超出源时长",
            ));
        }
        events.push(WindowEvent {
            kind: EventKind::Quiet,
            span,
            confidence: None,
        });
    }
    events.sort_by_key(|event| (event.span.start_ms, event.span.end_ms));
    Ok(events)
}

/// 把既有转写词（源毫秒）转换为窗口局部词；不使用帧字段推算时间。
pub fn words_from_transcript_words(
    words: &[TranscriptWord],
) -> Result<Vec<WindowWord>, WindowIndexError> {
    let mut output = Vec::with_capacity(words.len());
    for (index, word) in words.iter().enumerate() {
        let path = format!("$.transcript.words[{index}]");
        let text = validate_text(&word.word, &format!("{path}.word"))?;
        let span = SourceSpan::new(word.start_ms, word.end_ms);
        if !span.is_valid() {
            return Err(WindowIndexError::new(
                WindowIndexErrorCode::InvalidSpan,
                &path,
                "转写词区间必须满足 start_ms < end_ms",
            ));
        }
        output.push(WindowWord {
            text,
            span,
            confidence: None,
        });
    }
    Ok(output)
}

/// 把既有转写句（源毫秒）转换为窗口局部句；不使用帧字段推算时间。
pub fn segments_from_transcript_segments(
    segments: &[TranscriptSegment],
) -> Result<Vec<WindowSegment>, WindowIndexError> {
    let mut output = Vec::with_capacity(segments.len());
    for (index, segment) in segments.iter().enumerate() {
        let path = format!("$.transcript.segments[{index}]");
        let text = validate_text(&segment.text, &format!("{path}.text"))?;
        let span = SourceSpan::new(segment.start_ms, segment.end_ms);
        if !span.is_valid() {
            return Err(WindowIndexError::new(
                WindowIndexErrorCode::InvalidSpan,
                &path,
                "转写句区间必须满足 start_ms < end_ms",
            ));
        }
        output.push(WindowSegment {
            text,
            span,
            confidence: None,
        });
    }
    Ok(output)
}

fn event_kind_label(kind: EventKind) -> &'static str {
    match kind {
        EventKind::Quiet => "quiet",
        EventKind::Silence => "silence",
        EventKind::Pause => "pause",
        EventKind::Speech => "speech",
    }
}

fn conflict_kind_label(kind: IndexConflictKind) -> &'static str {
    match kind {
        IndexConflictKind::TextMismatch => "text_mismatch",
        IndexConflictKind::BoundaryMismatch => "boundary_mismatch",
        IndexConflictKind::BoundaryReview => "boundary_review",
        IndexConflictKind::SameWindowOverlap => "same_window_overlap",
        IndexConflictKind::KindMismatch => "kind_mismatch",
        IndexConflictKind::ConfidenceMismatch => "confidence_mismatch",
    }
}

fn clip_chars(value: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let mut output: String = value.chars().take(max_chars - 1).collect();
    output.push('…');
    output
}

/// 紧凑摘要里的 ID 缩写：`word-12`→`w12`、`segment-3`→`s3`、`event-9`→`e9`。
fn summary_id(id: &str, compact: bool) -> String {
    if !compact {
        return id.to_owned();
    }
    if let Some(rest) = id.strip_prefix("word-") {
        format!("w{rest}")
    } else if let Some(rest) = id.strip_prefix("segment-") {
        format!("s{rest}")
    } else if let Some(rest) = id.strip_prefix("event-") {
        format!("e{rest}")
    } else {
        id.to_owned()
    }
}

/// 常规摘要用 `a-b`；极值紧凑回退用 `a+b` 表示源毫秒 `[a, a+b)`。
fn summary_span(span: SourceSpan, compact: bool) -> String {
    if compact {
        format!("{}+{}", span.start_ms, span.duration_ms())
    } else {
        format!("{}-{}", span.start_ms, span.end_ms)
    }
}

/// 生成固定上限短摘要：不会随 601 秒长输入线性增长，完整事件与冲突仍在
/// `OverlapTranscriptIndex` 中查询。
///
/// 默认限制保持 8 行 / 240 字符（硬上限 16 行 / 512 字符，单行最多 96 字符）；
/// 为在默认预算内保证必需提示，source_id 展示最多 8 字符、转写文本摘录最多
/// 16 字符，摘要中的 `a-b` 表示源毫秒左闭右开区间 `[a, b)`。当默认预算紧张时
/// 自动缩短文本摘录（16→0）并只在必要时缩短 source 摘录（8→0），优先保证
/// 7 条必需行（含缺口/冲突状态行）全部保留；若最小摘录仍超预算（例如
/// `duration=u32::MAX` + 大计数），启用紧凑必需格式：省略空 `源:`、ID 缩写为
/// `w/s/e`、span 用 `a+b` 表示 `[a, a+b)`、状态行去 `·` 分隔，仍保留全部
/// 7 条必需行；更小的自定义限制不能容纳时才按行优先级截断。
///
/// 行优先级（自定义预算不足时由前到后保留）：
/// 1. 头部统计（词/句/停顿/事件/冲突/覆盖/时长在前，截断后的 source_id 在后）
/// 2. 末尾转写提示 3. 末停顿 4. 末事件 5. 首转写 6. 首停顿
/// 7. 缺口与冲突合并提示行（同时有两者时合并为一行，避免默认预算丢失）
pub fn summarize_index(
    index: &OverlapTranscriptIndex,
    limits: TranscriptSummaryLimits,
) -> TranscriptIndexSummary {
    let max_lines = limits.max_lines.min(MAX_SUMMARY_LINE_LIMIT);
    let max_chars = limits.max_chars.min(MAX_SUMMARY_CHAR_LIMIT);
    let total_words = index.words.len();
    let total_segments = index.segments.len();
    let total_events = index.events.len();
    let total_pauses = index
        .events
        .iter()
        .filter(|event| event.kind.is_pause())
        .count();
    let total_speech_events = index
        .events
        .iter()
        .filter(|event| event.kind.is_speech())
        .count();

    let mut first_ms: Option<u32> = None;
    let mut last_ms: Option<u32> = None;
    let mut observe = |span: SourceSpan| {
        first_ms = Some(first_ms.map_or(span.start_ms, |value| value.min(span.start_ms)));
        last_ms = Some(last_ms.map_or(span.end_ms, |value| value.max(span.end_ms)));
    };
    for word in &index.words {
        observe(word.span);
    }
    for segment in &index.segments {
        observe(segment.span);
    }
    for event in &index.events {
        observe(event.span);
    }

    let last_transcript = {
        let last_word = index
            .words
            .last()
            .map(|word| (word.id.clone(), word.text.clone(), word.span));
        let last_segment = index
            .segments
            .last()
            .map(|segment| (segment.id.clone(), segment.text.clone(), segment.span));
        match (last_word, last_segment) {
            (Some(word), Some(segment)) => {
                if word.2.start_ms >= segment.2.start_ms {
                    Some(word)
                } else {
                    Some(segment)
                }
            }
            (Some(word), None) => Some(word),
            (None, Some(segment)) => Some(segment),
            (None, None) => None,
        }
    };
    let first_transcript = {
        let first_word = index
            .words
            .first()
            .map(|word| (word.id.clone(), word.text.clone(), word.span));
        let first_segment = index
            .segments
            .first()
            .map(|segment| (segment.id.clone(), segment.text.clone(), segment.span));
        match (first_word, first_segment) {
            (Some(word), Some(segment)) => {
                if word.2.start_ms <= segment.2.start_ms {
                    Some(word)
                } else {
                    Some(segment)
                }
            }
            (Some(word), None) => Some(word),
            (None, Some(segment)) => Some(segment),
            (None, None) => None,
        }
    };
    let first_pause = index.events.iter().find(|event| event.kind.is_pause());
    let last_pause = index
        .events
        .iter()
        .rev()
        .find(|event| event.kind.is_pause());
    let last_event = index.events.last();

    let coverage_label = if index.report.coverage_complete {
        "覆盖完整".to_owned()
    } else {
        format!("覆盖缺{}", index.report.gaps.len())
    };
    let mut status_parts = Vec::new();
    if !index.report.gaps.is_empty() {
        status_parts.push(format!("缺口{}段", index.report.gaps.len()));
    }
    if let Some(conflict) = index.conflicts.first() {
        status_parts.push(format!(
            "冲突{} {}",
            index.conflicts.len(),
            conflict_kind_label(conflict.kind)
        ));
    }
    let status_line = status_parts.join(" · ");
    let status_line_compact = status_parts.join(" ");

    let render_candidates =
        |text_chars: usize, source_chars: usize, compact: bool| -> Vec<(String, Option<String>)> {
            // 关键统计放最前，source_id 最后且截短；即使 128 字符合法 source_id
            // 或单行 96 字符上限触发时也不会丢掉统计。
            let header = if compact && source_chars == 0 {
                format!(
                    "词{}/句{}/停顿{}/事件{} 冲突{} {} {}ms",
                    total_words,
                    total_segments,
                    total_pauses,
                    total_events,
                    index.conflicts.len(),
                    coverage_label,
                    index.duration_ms
                )
            } else {
                format!(
                    "词{}/句{}/停顿{}/事件{} 冲突{} {} {}ms 源:{}",
                    total_words,
                    total_segments,
                    total_pauses,
                    total_events,
                    index.conflicts.len(),
                    coverage_label,
                    index.duration_ms,
                    clip_chars(&index.source_id, source_chars)
                )
            };
            let mut candidates: Vec<(String, Option<String>)> = vec![(header, None)];
            if let Some((id, text, span)) = &last_transcript {
                let excerpt = clip_chars(text, text_chars);
                let detail = if excerpt.is_empty() {
                    String::new()
                } else {
                    format!(" {excerpt}")
                };
                candidates.push((
                    format!(
                        "末转写 {}{detail} {}",
                        summary_id(id, compact),
                        summary_span(*span, compact)
                    ),
                    Some(id.clone()),
                ));
            }
            if let Some(event) = last_pause {
                candidates.push((
                    format!(
                        "末停顿 {} {}",
                        summary_id(&event.id, compact),
                        summary_span(event.span, compact)
                    ),
                    Some(event.id.clone()),
                ));
            }
            if let Some(event) = last_event {
                candidates.push((
                    format!(
                        "末事件 {} {} {}",
                        summary_id(&event.id, compact),
                        event_kind_label(event.kind),
                        summary_span(event.span, compact)
                    ),
                    Some(event.id.clone()),
                ));
            }
            if let Some((id, text, span)) = &first_transcript {
                let excerpt = clip_chars(text, text_chars);
                let detail = if excerpt.is_empty() {
                    String::new()
                } else {
                    format!(" {excerpt}")
                };
                candidates.push((
                    format!(
                        "首转写 {}{detail} {}",
                        summary_id(id, compact),
                        summary_span(*span, compact)
                    ),
                    Some(id.clone()),
                ));
            }
            if let Some(event) = first_pause {
                candidates.push((
                    format!(
                        "首停顿 {} {}",
                        summary_id(&event.id, compact),
                        summary_span(event.span, compact)
                    ),
                    Some(event.id.clone()),
                ));
            }
            let status = if compact {
                &status_line_compact
            } else {
                &status_line
            };
            if !status.is_empty() {
                candidates.push((status.clone(), None));
            }
            candidates
        };
    let rendered_width = |candidates: &[(String, Option<String>)]| -> usize {
        candidates
            .iter()
            .map(|(raw, _)| clip_chars(raw, SUMMARY_MAX_LINE_CHARS).chars().count())
            .sum::<usize>()
            + candidates.len().saturating_sub(1)
    };

    let find_candidates = |compact: bool| -> Option<Vec<(String, Option<String>)>> {
        // 默认/自定义限制内寻找可容纳全部必需行的最大摘录配置；默认 8/240
        // 下即使 10000+ 项与最大合法 source_id 也保留缺口/冲突状态行。
        for source_chars in [SUMMARY_SOURCE_CHARS, 6, 4, 2, 0] {
            for text_chars in (0..=SUMMARY_TEXT_CHARS).rev() {
                let candidates = render_candidates(text_chars, source_chars, compact);
                if candidates.len() <= max_lines && rendered_width(&candidates) <= max_chars {
                    return Some(candidates);
                }
            }
        }
        None
    };
    let candidates = find_candidates(false)
        .or_else(|| find_candidates(true))
        .unwrap_or_else(|| render_candidates(SUMMARY_TEXT_CHARS, SUMMARY_SOURCE_CHARS, false));

    let mut lines = Vec::new();
    let mut used_chars = 0usize;
    let mut dropped = false;
    let mut represented: BTreeSet<String> = BTreeSet::new();
    for (raw, item_id) in candidates {
        let line = clip_chars(&raw, SUMMARY_MAX_LINE_CHARS);
        let line_chars = line.chars().count();
        if max_lines == 0 || max_chars == 0 || lines.len() >= max_lines {
            dropped = true;
            continue;
        }
        let separator = usize::from(!lines.is_empty());
        if used_chars + separator + line_chars <= max_chars {
            if separator == 1 {
                used_chars += 1;
            }
            used_chars += line_chars;
            lines.push(line);
            if let Some(id) = item_id {
                represented.insert(id);
            }
        } else if lines.is_empty() {
            let clipped: String = line.chars().take(max_chars).collect();
            used_chars = clipped.chars().count();
            lines.push(clipped);
            dropped = true;
        } else {
            dropped = true;
        }
    }

    let total_items = total_words + total_segments + total_events;
    let truncated = dropped || total_items > represented.len();

    TranscriptIndexSummary {
        schema_version: SUMMARY_SCHEMA_VERSION,
        source_id: index.source_id.clone(),
        duration_ms: index.duration_ms,
        total_words,
        total_segments,
        total_events,
        total_pauses,
        total_speech_events,
        total_conflicts: index.conflicts.len(),
        coverage_complete: index.report.coverage_complete,
        coverage_gap_count: index.report.gaps.len(),
        first_ms,
        last_ms,
        max_lines,
        max_chars,
        summary_chars: used_chars,
        truncated,
        lines,
    }
}
