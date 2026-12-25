//! T29-B：把已通过 T29-A 校验的口播语义请求编译为现有区间操作与接缝记录。
//!
//! 本模块是**跨模块接入前的编译/记录层**：
//! - 不读取当前 [`crate::project::Project`]，不修改 `Store`/T07 或旧的手动编辑接口；
//! - 调用者必须显式传入只读 [`SpeechSnapshot`]（ID、词句归属、锁定/保护区、接缝来源）
//!   和 [`SpeechTimingSnapshot`]（被测得的帧/时间线几何、镜头来源与接缝可恢复范围）；
//! - 内核只计算源↔时间线映射、取整安全检查、批量投影、幂等记录与恢复记录。
//!   请求本身仍禁止携带任何手算帧、毫秒、偏移或底层操作字段（保持 T29-A 契约）。
//! - `remove_words` 编译为单个 `project::Operation::RemoveRanges`（父时间线绝对坐标），
//!   `cover_speech` 编译为 `project::OverlayOp::Add` 的等价数据；
//!   `restore_pause` 保留 [`SpeechJoinRecord`] 与纯投影数据，并可通过
//!   [`CompiledSpeechPlan::to_project_edit_with_assets`] 在显式 `source_id → asset UUID`
//!   映射下转为 `project::Operation::InsertSource`（按结果时间线坐标、在删除之后按
//!   父接缝顺序插入）。无映射的 [`CompiledSpeechPlan::to_project_edit`] 仍对含恢复记录
//!   的批次明确返回 `unsupported_compile`，不会静默丢弃。
//! - 接缝记录持久化、API/Pi 接入与幂等账本落盘仍未在本层实现；见各公开类型的文档。
//!
//! 取整策略（与 `src/project.rs` 的 `Clip::duration` / `Overlay::required_source_frames` /
//! `build_projection` / `cut_working_ranges` 保持一致）：
//! - 源→时间线偏移：`round(source_offset / speed)`；
//! - 时间线→源偏移：`round(timeline_offset * speed)`；
//! - 片段时长：`max(round(source_len / speed), 1)`；
//! - 恢复段时长：`round(source_len / speed)`，且反向
//!   `round(duration * speed) == source_len` 必须成立（与 project::Overlay 的 f32→f64
//!   取整一致；1.1 倍速 11 帧 → 10 帧时间线 → 反算 11 帧）。
//!
//! 安全边界与模型缺口（编译层不假装拥有的信息）：
//! - 删除词的源区间首尾必须能在该取整策略下**精确往返**到同一源帧
//!   （例如 1.5 倍速下源偏移 4 帧映射到时间线 3 帧，反算得到 5 帧），否则整批返回
//!   `non_integral_frame`，不静默挪动剪点或删错源帧；恢复段不满足反向取整也返回
//!   `non_integral_frame`，速度 0.2499/4.0001/NaN/inf 返回 `invalid_speed`。
//! - 合并后的删除区间不得删空任意 clip 或整条时间线；相邻 `remove_words` 各自有余量
//!   但合并后删空时以 `no_source_margin` 拒绝，路径指向覆盖最后余量的 edit。
//! - `restore_pause` 的 join timing 必须落在主轨两个相邻 clip 的边界，左右 clip 的
//!   `source_id` 分别匹配 join 两侧来源，且左 clip `source_out_frame` / 右 clip
//!   `source_in_frame` 分别等于 join 左右源边界；位于 clip 中部、时间线 0/末尾或
//!   来源/边界不符都返回结构化 `invalid_timing`/`join_source_mismatch`。同一父时间线
//!   锚点上不同 join ID 重复/重叠恢复同一源区间返回 `overlapping_intent`（后一条
//!   `$.edits[i]`），不同锚点/源区间的合法多接缝保留。
//! - 编译层预检 project 的已知资源上限：`timing.clips` 1..=MAX_CLIPS（256）、
//!   投影后片段/工作片段数不超过 MAX_CLIPS、cover/overlay 数不超过 MAX_OVERLAYS（128）、
//!   `shot.track` 在 1..=MAX_TRACKS（32）、存在 `rate` 时父/结果总时长不超过
//!   `rate.max_frames(MAX_SECONDS)`（1800 秒）且 >0、`rate` 约分后属于 project
//!   `Rate` 合法域（`1..=120 / 1` 或 `24000|30000|60000|120000 / 1001`，含等价
//!   未约分如 `50/2`、`60000/2002`）。无法从 timing 得知的模型缺口保留：真实资产存在性、
//!   素材真实总帧数、现有 revision 的既有 overlay/caption 占用、project 当前帧率与
//!   timing 的独立性等不在本层验证，仍由后续接入层负责。
//! - 全链路时间线/源帧算术使用 checked/i128 中间值与 `try_into`；极端坐标（如
//!   `i64::MAX` 恢复缺口、极大 timeline/source/word/clip/join）返回结构化错误，不 panic、
//!   不 wrap、不产生负值或溢出映射。
//! - `project_ms` 按 `audio/mix.rs::follow_cut_multi` 保留父锚点在其所在帧内的毫秒
//!   余数，溢出/超出 u32/无效 rate 返回 `None`。
//! - [`SpeechCompileLedger`] 请求指纹基于规范化后的请求内容，因此对 `edits` 数组顺序
//!   敏感（同内容同序才重放；同号异序返回 `request_id_conflict`）；账本只在本进程内存中，
//!   无持久化、无容量上限，失败批次零写入。
//! - `Rate` 结构体来自 `src/time.rs`，当前未声明 `deny_unknown_fields`，所以 timing 内嵌
//!   `rate` 的未知 JSON 字段会被 serde 忽略；这是保留的契约限制（请求顶层/编辑对象未知
//!   字段仍由 T29-A 严格拒绝）。

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    audio,
    project::{self, FrameSpan, OverlayMode, OverlayOp, OverlaySourceInput},
    time::Rate,
};

use super::edit_ir::{
    RestorePauseAmount, SpeechClip, SpeechEdit, SpeechEditError, SpeechEditErrorCode,
    SpeechEditRequest, SpeechJoin, SpeechSentence, SpeechSnapshot, parse_speech_request_value,
    validate_speech_request,
};

/// Compiled plan schema identifier.
pub const SPEECH_COMPILE_SCHEMA_V1: &str = "cutline.speech.compile.v1";

const MIN_SPEED: f32 = 0.25;
const MAX_SPEED: f32 = 4.0;
const OVERLAY_DEFAULT_X: u8 = 72;
const OVERLAY_DEFAULT_Y: u8 = 8;
const OVERLAY_DEFAULT_WIDTH_PCT: u8 = 24;
const OVERLAY_DEFAULT_OPACITY: u8 = 100;
const OVERLAY_DEFAULT_FOCUS: u8 = 50;
const OVERLAY_MUTED_GAIN_DB: f32 = -96.0;

/// Rate in the legal project frame-rate domain, matching `Rate::parse`:
/// after gcd reduction, `1..=120 / 1` or `24000|30000|60000|120000 / 1001`.
/// Unreduced equivalents (e.g. `50/2`, `60000/2002`) are accepted because the
/// project comparison uses the reduced ratio; ticks(1) is not required because
/// project frame conversion is checked i128 arithmetic and does not need it.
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

/// Round an f64 to i64 only when the rounded value is finite and in range.
/// Rust's `as i64` saturates out-of-range floats; we reject those explicitly so
/// extreme timing/source ranges surface as structured errors instead of bogus
/// clamped frame numbers.
fn checked_round_f64_to_i64(value: f64) -> Option<i64> {
    const I64_MIN_AS_F64: f64 = -9_223_372_036_854_775_808.0;
    // 2^63 is exactly representable as f64 and is one past i64::MAX.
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

/// Left-closed, right-open integer frame range `[start_frame, end_frame)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechFrameRange {
    pub start_frame: i64,
    pub end_frame: i64,
}

impl SpeechFrameRange {
    pub const fn new(start_frame: i64, end_frame: i64) -> Self {
        Self {
            start_frame,
            end_frame,
        }
    }

    /// Checked length (`end - start`); `None` when the difference overflows i64.
    pub const fn checked_len(self) -> Option<i64> {
        self.end_frame.checked_sub(self.start_frame)
    }

    /// Saturating length for public callers; valid internal ranges are checked
    /// separately and rejected when `checked_len()` is `None`. This never panics
    /// or wraps for extreme constructed ranges such as `[i64::MIN, i64::MAX]`.
    pub const fn len(self) -> i64 {
        self.end_frame.saturating_sub(self.start_frame)
    }

    pub const fn is_empty(self) -> bool {
        self.end_frame <= self.start_frame
    }

    pub const fn contains(self, frame: i64) -> bool {
        self.start_frame <= frame && frame < self.end_frame
    }

    pub const fn contains_range(self, other: Self) -> bool {
        self.start_frame <= other.start_frame && other.end_frame <= self.end_frame
    }
}

/// Explicit caller-supplied timing/geometry snapshot measured from one project
/// revision. It never reads the current project implicitly.
///
/// Which data is provided vs computed:
/// - Snapshot provides: identity (`snapshot_id`, `project_id`, `revision_id`,
///   optional `current_revision_id` observed by caller), measured geometry of
///   main-track clip instances, words, joins and shots.
/// - `SpeechSnapshot` (T29-A) provides: IDs, sentence/word membership, lock and
///   protected flags, join left/right sources and breath availability, shots.
/// - Kernel computes: clip/word/sentence source↔timeline consistency, deletion
///   ranges, speed rounding/inverse checks, timeline projection, restored
///   source→timeline mappings, new seam records, and idempotency.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechTimingSnapshot {
    pub snapshot_id: String,
    pub project_id: String,
    pub revision_id: String,
    /// Optional project head observed by the caller. When present and different
    /// from `revision_id`, the timing snapshot is stale and compilation rejects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_revision_id: Option<String>,
    /// Optional explicit frame rate used only by pure ms-anchor projection helpers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<Rate>,
    pub clips: Vec<SpeechClipTiming>,
    #[serde(default)]
    pub joins: Vec<SpeechJoinTiming>,
    #[serde(default)]
    pub shots: Vec<SpeechShotTiming>,
}

/// Measured geometry of one main-track clip instance. Clip order is main-track
/// order and must match the T29-A snapshot clip order exactly (case-sensitive).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechClipTiming {
    pub id: String,
    /// Source identity used to record seam sides (`left_source`/`right_source`).
    pub source_id: String,
    pub source_in_frame: i64,
    pub source_out_frame: i64,
    pub speed: f32,
    pub timeline_start_frame: i64,
    pub timeline_end_frame: i64,
    #[serde(default)]
    pub sentences: Vec<SpeechSentenceTiming>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechSentenceTiming {
    pub id: String,
    #[serde(default)]
    pub words: Vec<SpeechWordTiming>,
}

/// Measured source and timeline interval of one word. Both intervals are
/// explicit; the kernel validates that they agree with the clip's source span,
/// timeline span and speed (using project rounding rules).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechWordTiming {
    pub id: String,
    pub source_start_frame: i64,
    pub source_end_frame: i64,
    pub timeline_start_frame: i64,
    pub timeline_end_frame: i64,
}

/// Recovery geometry for an existing join/seam.
///
/// `left_source_frame` is the exclusive source end of the left side and
/// `right_source_frame` the inclusive source start of the right side. The gap
/// `[left_source_frame, right_source_frame)` is restored for `one_breath`.
/// `recoverable_source_start_frame..recoverable_source_end_frame` is the
/// original available source range recorded by analysis and must cover the gap;
/// an empty or non-covering range is rejected as `no_recoverable_range`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechJoinTiming {
    pub id: String,
    /// Seam position in the parent (pre-batch) timeline.
    pub timeline_frame: i64,
    pub left_source_frame: i64,
    pub right_source_frame: i64,
    pub recoverable_source_start_frame: i64,
    pub recoverable_source_end_frame: i64,
    pub restore_speed: f32,
}

/// Explicit shot/asset information for `cover_speech`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechShotTiming {
    pub id: String,
    pub asset_id: String,
    pub source_in_frame: i64,
    pub source_out_frame: i64,
    pub speed: f32,
    #[serde(default = "default_overlay_track")]
    pub track: usize,
}

fn default_overlay_track() -> usize {
    1
}

/// Explicit compile input pair supplied by the caller (never fetched from a project).
#[derive(Clone, Copy, Debug)]
pub struct SpeechCompileInput<'a> {
    pub snapshot: &'a SpeechSnapshot,
    pub timing: &'a SpeechTimingSnapshot,
}

impl<'a> SpeechCompileInput<'a> {
    pub const fn new(snapshot: &'a SpeechSnapshot, timing: &'a SpeechTimingSnapshot) -> Self {
        Self { snapshot, timing }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeechSeamReason {
    RemoveWords,
    RestorePause,
}

/// Source→timeline mapping of a restored segment.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechSourceTimelineMap {
    pub source_range: SpeechFrameRange,
    pub timeline_range: SpeechFrameRange,
    pub speed: f32,
}

/// Surviving part of one original clip instance after batch projection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechClipSegment {
    pub source_range: SpeechFrameRange,
    pub parent_timeline_range: SpeechFrameRange,
    pub result_timeline_range: SpeechFrameRange,
    pub speed: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechClipProjection {
    pub clip_id: String,
    pub source_id: String,
    pub speed: f32,
    pub parent_timeline_range: SpeechFrameRange,
    pub parent_source_range: SpeechFrameRange,
    pub segments: Vec<SpeechClipSegment>,
    pub result_timeline_range: Option<SpeechFrameRange>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechInsertedSegment {
    pub edit_index: usize,
    pub join_id: String,
    pub source_id: String,
    pub source_range: SpeechFrameRange,
    pub speed: f32,
    pub parent_anchor_frame: i64,
    pub result_timeline_range: SpeechFrameRange,
}

/// Parent→result time span. Compiled spans normally have equal parent/result
/// lengths; public projection helpers proportionally map frames if lengths
/// differ (matching Project's respeed/trim span projection). Insertions split
/// parent spans at the seam and appear as gaps in `result_range` ordering;
/// deletions omit parent intervals.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechSpanMap {
    pub parent_range: SpeechFrameRange,
    pub result_range: SpeechFrameRange,
}

/// Pure timeline projection result for the whole batch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechTimelineProjection {
    pub parent_total_frames: i64,
    pub result_total_frames: i64,
    pub parent_removed_ranges: Vec<SpeechFrameRange>,
    pub span_maps: Vec<SpeechSpanMap>,
    pub inserted_segments: Vec<SpeechInsertedSegment>,
    pub clips: Vec<SpeechClipProjection>,
}

/// Deterministic half-away-from-zero rounding of `offset * target_len / source_len`
/// for non-negative offsets/lengths, used by both pure T29 projection and the
/// Project span projection so mixed-speed/trimmed spans agree on frame mapping.
fn map_span_offset_checked(offset: i64, source_len: i64, target_len: i64) -> Option<i64> {
    if offset < 0 || source_len <= 0 || target_len <= 0 {
        return None;
    }
    let numerator = i128::from(offset).checked_mul(i128::from(target_len))?;
    let denominator = i128::from(source_len);
    let mut quotient = numerator / denominator;
    let remainder = numerator % denominator;
    if remainder * 2 >= denominator {
        quotient += 1;
    }
    i64::try_from(quotient).ok()
}

fn project_span_frame_checked(
    parent_frame: i64,
    parent_range: SpeechFrameRange,
    result_range: SpeechFrameRange,
) -> Option<i64> {
    let parent_len = parent_range.checked_len().filter(|&len| len > 0)?;
    let result_len = result_range.checked_len().filter(|&len| len > 0)?;
    if parent_frame < parent_range.start_frame || parent_frame >= parent_range.end_frame {
        return None;
    }
    let offset = parent_frame.checked_sub(parent_range.start_frame)?;
    let mapped_offset = map_span_offset_checked(offset, parent_len, result_len)?;
    let clamped_offset = mapped_offset.min(result_len - 1).max(0);
    let mapped = result_range.start_frame.checked_add(clamped_offset)?;
    (mapped >= 0).then_some(mapped)
}

impl SpeechTimelineProjection {
    /// Project a parent-timeline interval into surviving/expanded result
    /// pieces. Pieces that touch/overlap in the result timeline (for example
    /// both sides of a collapsed deletion) merge into one interval, matching
    /// `project::plan` caption/overlay projection; an insertion inside a
    /// parent-contiguous interval keeps it contiguous and extends it by the
    /// restored duration. A deletion gap combined with a later insertion keeps
    /// the insertion gap and therefore produces separate pieces.
    pub fn project_ranges(&self, parent_range: SpeechFrameRange) -> Vec<SpeechFrameRange> {
        if parent_range.is_empty() {
            return Vec::new();
        }
        let mut pieces: Vec<(usize, i64, SpeechFrameRange)> = Vec::new();
        for (span_index, span) in self.span_maps.iter().enumerate() {
            let start = parent_range.start_frame.max(span.parent_range.start_frame);
            let end = parent_range.end_frame.min(span.parent_range.end_frame);
            if start >= end {
                continue;
            }
            let Some(parent_len) = span.parent_range.checked_len().filter(|&len| len > 0) else {
                continue;
            };
            let Some(result_len) = span.result_range.checked_len().filter(|&len| len > 0) else {
                continue;
            };
            let Some(parent_offset_start) = start.checked_sub(span.parent_range.start_frame) else {
                continue;
            };
            let Some(parent_offset_end) = end.checked_sub(span.parent_range.start_frame) else {
                continue;
            };
            let Some(mapped_start) = map_span_offset_checked(parent_offset_start, parent_len, result_len)
            else {
                continue;
            };
            let Some(mapped_end) = map_span_offset_checked(parent_offset_end, parent_len, result_len)
            else {
                continue;
            };
            let start_offset = mapped_start.min(result_len - 1).max(0);
            let Some(min_end_offset) = start_offset.checked_add(1) else {
                continue;
            };
            let end_offset = mapped_end.min(result_len).max(min_end_offset);
            let Some(result_start) = span.result_range.start_frame.checked_add(start_offset) else {
                continue;
            };
            let Some(result_end) = span.result_range.start_frame.checked_add(end_offset) else {
                continue;
            };
            if result_start < 0 || result_end <= result_start {
                continue;
            }
            if let Some((last_span_index, last_parent_end, last_result)) = pieces.last_mut() {
                let parent_contiguous = *last_span_index + 1 == span_index && start <= *last_parent_end;
                let result_adjacent = result_start <= last_result.end_frame.saturating_add(1);
                if parent_contiguous || result_adjacent {
                    last_result.end_frame = last_result.end_frame.max(result_end);
                    *last_parent_end = end;
                    *last_span_index = span_index;
                } else {
                    pieces.push((span_index, end, SpeechFrameRange::new(result_start, result_end)));
                }
            } else {
                pieces.push((span_index, end, SpeechFrameRange::new(result_start, result_end)));
            }
        }
        pieces.into_iter().map(|(_, _, range)| range).collect()
    }

    /// Largest contiguous projected piece (matches `project::plan`'s interval
    /// selection when separated pieces remain, e.g. deletion plus insertion).
    pub fn project_range(&self, parent_range: SpeechFrameRange) -> Option<SpeechFrameRange> {
        self.project_ranges(parent_range)
            .into_iter()
            .max_by_key(|range| range.len().max(0))
    }

    /// Project a parent timeline frame with the same proportional span mapping
    /// as `project_ranges` (clamped into the result span). Frames inside a
    /// removed gap return `None`; a frame at an insertion seam maps after the
    /// inserted segment.
    pub fn project_point(&self, parent_frame: i64) -> Option<i64> {
        for span in &self.span_maps {
            if span.parent_range.contains(parent_frame) {
                return project_span_frame_checked(parent_frame, span.parent_range, span.result_range);
            }
        }
        None
    }

    /// Project a millisecond audio anchor using explicit `rate` (same ms/frame
    /// rounding and intra-frame millisecond remainder preservation as
    /// `src/audio/mix.rs::follow_cut_multi`). Removed anchors or invalid/overflowing
    /// values return `None`.
    pub fn project_ms(&self, rate: Rate, at_ms: u32) -> Option<u32> {
        if !rate_is_project_representable(rate) {
            return None;
        }
        let parent_frame = cue_frame_at(rate, at_ms)?;
        let parent_ms = frame_to_ms(rate, parent_frame)?;
        let remainder = at_ms.checked_sub(parent_ms)?;
        let result_frame = self.project_point(parent_frame)?;
        let base = frame_to_ms(rate, result_frame)?;
        let next_frame = result_frame.checked_add(1)?;
        let next = frame_to_ms(rate, next_frame)?;
        let upper = next.checked_sub(1)?;
        let candidate = base.checked_add(remainder)?;
        Some(candidate.min(upper))
    }
}

/// New seam created by `restore_pause`: source sides and timeline position.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechNewSeam {
    pub left_source: String,
    pub right_source: String,
    pub left_source_frame: i64,
    pub right_source_frame: i64,
    pub timeline_frame: i64,
}

/// Seam record produced by deleting words. Saves both sides' source, removed
/// (recoverable) original source range, parent timeline range and parent version.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechSeamRecord {
    pub parent_revision: String,
    pub edit_index: usize,
    pub reason: SpeechSeamReason,
    pub clip_id: String,
    pub left_clip_id: String,
    pub right_clip_id: String,
    pub left_source: String,
    pub right_source: String,
    pub removed_source_range: SpeechFrameRange,
    /// Source range available for future recovery (here the removed source span).
    pub recoverable_source_range: SpeechFrameRange,
    /// Removed range in parent timeline coordinates.
    pub removed_timeline_range: SpeechFrameRange,
    /// Where the left and right sides meet in the result timeline.
    pub resulting_seam_timeline_frame: i64,
}

/// Complete record for one `restore_pause` edit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechJoinRecord {
    pub parent_revision: String,
    pub edit_index: usize,
    pub join_id: String,
    pub amount: RestorePauseAmount,
    pub reason: SpeechSeamReason,
    pub left_source: String,
    pub right_source: String,
    /// Join position in parent timeline coordinates.
    pub parent_timeline_frame: i64,
    /// Insertion position in the result timeline.
    pub timeline_insert_frame: i64,
    /// Original recoverable range supplied by explicit timing.
    pub recoverable_source_range: SpeechFrameRange,
    /// Source range actually restored for `one_breath`.
    pub restored_source_range: SpeechFrameRange,
    /// Restored interval in the result timeline.
    pub restored_timeline_range: SpeechFrameRange,
    pub restore_speed: f32,
    pub restored_mapping: SpeechSourceTimelineMap,
    /// The two seams around the restored segment.
    pub new_seams: Vec<SpeechNewSeam>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompiledRemoveWords {
    pub edit_index: usize,
    pub clip_id: String,
    pub sentence_id: String,
    pub first_word_id: String,
    pub last_word_id: String,
    pub source_id: String,
    pub speed: f32,
    pub source_range: SpeechFrameRange,
    pub parent_timeline_range: SpeechFrameRange,
    pub removed_timeline_frames: i64,
    pub remaining_source_frames: i64,
}

/// Compiled `cover_speech`, directly convertible to existing `OverlayOp::Add`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompiledCoverSpeech {
    pub edit_index: usize,
    pub clip_id: String,
    pub sentence_id: String,
    pub shot_id: String,
    pub parent_timeline_range: SpeechFrameRange,
    pub result_timeline_range: SpeechFrameRange,
    pub track: usize,
    pub asset_id: String,
    pub in_frame: i64,
    pub speed: f32,
    pub gain_db: f32,
}

impl CompiledCoverSpeech {
    /// Existing project overlay op covering the projected sentence interval.
    pub fn to_overlay_op(&self) -> OverlayOp {
        OverlayOp::Add {
            track: self.track.max(1),
            source: OverlaySourceInput::Asset {
                id: self.asset_id.clone(),
                in_frame: self.in_frame,
            },
            start_frame: self.result_timeline_range.start_frame,
            end_frame: self.result_timeline_range.end_frame,
            mode: OverlayMode::default(),
            x: OVERLAY_DEFAULT_X,
            y: OVERLAY_DEFAULT_Y,
            width_pct: OVERLAY_DEFAULT_WIDTH_PCT,
            opacity: OVERLAY_DEFAULT_OPACITY,
            fade_frames: 0,
            scale: 1.0,
            focus_x: OVERLAY_DEFAULT_FOCUS,
            focus_y: OVERLAY_DEFAULT_FOCUS,
            speed: self.speed,
            gain_db: self.gain_db,
        }
    }
}

/// Compiled batch: existing `RemoveRanges` + overlay `Add`s + join records +
/// source/timeline projection. Pure and deterministic for a given request/input.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompiledSpeechPlan {
    pub schema: String,
    pub project_id: String,
    pub request_id: String,
    pub parent_revision: String,
    pub index_snapshot: String,
    pub timing_revision: String,
    pub parent_total_frames: i64,
    pub result_total_frames: i64,
    pub remove_words: Vec<CompiledRemoveWords>,
    /// Sorted, merged removal ranges in parent timeline coordinates.
    pub removed_timeline_ranges: Vec<SpeechFrameRange>,
    pub timeline_projection: SpeechTimelineProjection,
    pub seam_records: Vec<SpeechSeamRecord>,
    pub join_records: Vec<SpeechJoinRecord>,
    pub covers: Vec<CompiledCoverSpeech>,
}

impl CompiledSpeechPlan {
    /// Existing `project::Operation`s for `remove_words`: batches compile to one
    /// parent-coordinate `RemoveRanges`. Restore insertions are emitted separately
    /// by [`Self::project_restore_operations_with_assets`] / [`Self::to_project_edit_with_assets`].
    pub fn project_range_operations(&self) -> Vec<project::Operation> {
        if self.removed_timeline_ranges.is_empty() {
            return Vec::new();
        }
        vec![project::Operation::RemoveRanges {
            ranges: self
                .removed_timeline_ranges
                .iter()
                .map(|range| FrameSpan {
                    start_frame: range.start_frame,
                    end_frame: range.end_frame,
                })
                .collect(),
        }]
    }

    pub fn project_overlay_ops(&self) -> Vec<OverlayOp> {
        self.covers
            .iter()
            .map(CompiledCoverSpeech::to_overlay_op)
            .collect()
    }

    pub fn project_caption_ops(&self) -> Vec<project::CaptionOp> {
        Vec::new()
    }

    pub fn project_cue_ops(&self) -> Vec<audio::CueOp> {
        Vec::new()
    }

    /// Convert to existing `project::Edit` when the batch contains no
    /// `restore_pause` join records. With restore records this keeps returning
    /// `unsupported_compile` (explicitly refusing to drop them); use
    /// [`Self::to_project_edit_with_assets`] to supply the required explicit
    /// `source_id → project asset UUID` mapping.
    pub fn to_project_edit(&self) -> Result<project::Edit, SpeechEditError> {
        if !self.join_records.is_empty() {
            return Err(compile_error(
                SpeechEditErrorCode::UnsupportedCompile,
                "join_records",
                "现有 project::Operation 无法表达接缝恢复插入；需要接入新的恢复操作与 SpanMap 投影",
                json!({
                    "reason": "restore_pause_requires_project_restore_operation",
                    "join_records": self.join_records.len(),
                    "model_gap": "project::Operation has no source-insert/restore variant",
                }),
            ));
        }
        Ok(project::Edit {
            expected_revision: Some(self.parent_revision.clone()),
            operations: self.project_range_operations(),
            mix: None,
            cue_ops: self.project_cue_ops(),
            source_gain_db: None,
            duck_music: None,
            canvas: None,
            overlays: None,
            overlay_ops: self.project_overlay_ops(),
            captions: None,
            caption_ops: self.project_caption_ops(),
        })
    }

    /// Convert restore join records to `project::Operation::InsertSource` using
    /// an explicit `source_id → asset UUID` mapping (an unresolved ID that is
    /// itself a UUID string is accepted directly). Records are emitted in
    /// compile insertion order `(parent_timeline_frame, edit_index)` and use
    /// `timeline_insert_frame` (result-timeline coordinates after removals and
    /// earlier insertions), so a `RemoveRanges` operation must precede them.
    /// Missing mappings return structured `unsupported_compile`, never a
    /// guessed asset or a silently dropped restore.
    pub fn project_restore_operations_with_assets(
        &self,
        assets: &HashMap<String, Uuid>,
    ) -> Result<Vec<project::Operation>, SpeechEditError> {
        let mut ordered: Vec<(usize, &SpeechJoinRecord)> = self.join_records.iter().enumerate().collect();
        ordered.sort_by_key(|(_, record)| (record.parent_timeline_frame, record.edit_index));
        let mut operations = Vec::with_capacity(ordered.len());
        for (index, record) in ordered {
            if record.left_source != record.right_source {
                return Err(compile_error(
                    SpeechEditErrorCode::JoinSourceMismatch,
                    format!("join_records[{index}].right_source"),
                    format!(
                        "接缝 {} 两侧来源不一致：{} / {}",
                        record.join_id, record.left_source, record.right_source
                    ),
                    json!({
                        "kind": "join",
                        "join": record.join_id,
                        "left_source": record.left_source,
                        "right_source": record.right_source,
                        "reason": "join_source_mismatch",
                    }),
                ));
            }
            let Some(asset_id) = resolve_asset_mapping(assets, &record.left_source) else {
                return Err(compile_error(
                    SpeechEditErrorCode::UnsupportedCompile,
                    format!("join_records[{index}].left_source"),
                    format!(
                        "无法把来源 {} 解析为项目素材 UUID；请提供显式 source_id → asset UUID 映射",
                        record.left_source
                    ),
                    json!({
                        "reason": "unresolved_source_asset",
                        "join": record.join_id,
                        "source_id": record.left_source,
                        "join_records": self.join_records.len(),
                    }),
                ));
            };
            let source_range = record.restored_source_range;
            if source_range.is_empty() || record.restore_speed <= 0.0 || !record.restore_speed.is_finite() {
                return Err(compile_error(
                    SpeechEditErrorCode::InvalidTiming,
                    format!("join_records[{index}]"),
                    format!("接缝 {} 的恢复源区间或速度无效", record.join_id),
                    json!({
                        "kind": "join",
                        "join": record.join_id,
                        "source_range": [source_range.start_frame, source_range.end_frame],
                        "speed": record.restore_speed,
                        "reason": "invalid_restore_geometry",
                    }),
                ));
            }
            operations.push(project::Operation::InsertSource {
                asset_id: asset_id.to_string(),
                in_frame: source_range.start_frame,
                out_frame: source_range.end_frame,
                timeline_frame: record.timeline_insert_frame,
                scale: 1.0,
                focus_x: 50,
                focus_y: 50,
                speed: record.restore_speed,
                gain_db: 0.0,
                transition_in: None,
            });
        }
        Ok(operations)
    }

    /// Convert the full compiled batch to `project::Edit` with explicit
    /// `source_id → asset UUID` mapping for restore records and cover asset IDs.
    /// Operation order is `RemoveRanges` first, then `InsertSource` records in
    /// insertion order so every `timeline_frame` is exact in the resulting
    /// sequential `Project::plan` execution.
    ///
    /// Every cover `asset_id` must resolve through the explicit map or be a
    /// valid UUID string itself (explicit map entries take precedence, same
    /// rule as restore sources); an unmapped logical ID such as `"a1"` returns
    /// structured `unsupported_compile` instead of falling back to a Project
    /// short alias. The legacy [`Self::to_project_edit`] path keeps its old
    /// raw-alias behavior for batches without join records.
    ///
    /// The asset mapping is supplied per conversion and is not stored inside
    /// [`CompiledSpeechPlan`] or bound to the in-memory replay ledger: replaying
    /// the same plan with a different map binds to the newly supplied assets
    /// (callers/persistence layers must keep the chosen mapping explicit).
    pub fn to_project_edit_with_assets(
        &self,
        assets: &HashMap<String, Uuid>,
    ) -> Result<project::Edit, SpeechEditError> {
        let mut operations = self.project_range_operations();
        operations.extend(self.project_restore_operations_with_assets(assets)?);
        let mut overlay_ops = Vec::with_capacity(self.covers.len());
        for (index, cover) in self.covers.iter().enumerate() {
            let Some(asset_id) = resolve_asset_mapping(assets, &cover.asset_id) else {
                return Err(compile_error(
                    SpeechEditErrorCode::UnsupportedCompile,
                    format!("covers[{index}].asset_id"),
                    format!(
                        "无法把覆盖镜头来源 {} 解析为项目素材 UUID；请提供显式 source_id → asset UUID 映射",
                        cover.asset_id
                    ),
                    json!({
                        "reason": "unresolved_source_asset",
                        "cover": index,
                        "clip": cover.clip_id,
                        "sentence": cover.sentence_id,
                        "shot": cover.shot_id,
                        "source_id": cover.asset_id,
                        "covers": self.covers.len(),
                    }),
                ));
            };
            let mut op = cover.to_overlay_op();
            if let OverlayOp::Add {
                source: OverlaySourceInput::Asset { id, .. },
                ..
            } = &mut op
            {
                *id = asset_id.to_string();
            }
            overlay_ops.push(op);
        }
        Ok(project::Edit {
            expected_revision: Some(self.parent_revision.clone()),
            operations,
            mix: None,
            cue_ops: self.project_cue_ops(),
            source_gain_db: None,
            duck_music: None,
            canvas: None,
            overlays: None,
            overlay_ops,
            captions: None,
            caption_ops: self.project_caption_ops(),
        })
    }
}

/// Explicit map entries win; otherwise only a syntactically valid UUID string
/// is accepted directly (never a Project short alias like `a1`).
fn resolve_asset_mapping(assets: &HashMap<String, Uuid>, source_id: &str) -> Option<Uuid> {
    if let Some(id) = assets.get(source_id) {
        return Some(*id);
    }
    source_id.trim().parse::<Uuid>().ok()
}

#[derive(Clone, Debug)]
struct LedgerEntry {
    fingerprint: String,
    plan: CompiledSpeechPlan,
}

/// Explicit in-memory idempotency ledger for request_id replay. Not persisted,
/// has no capacity bound, and does not touch Store/T07. The recorded plan does
/// not embed asset UUIDs: callers converting a replayed plan through
/// [`CompiledSpeechPlan::to_project_edit_with_assets`] supply the mapping each
/// time, and the ledger does not bind or reject a changed mapping.
///
/// The request fingerprint is derived from the canonicalized request struct,
/// so it is sensitive to `edits` array order: identical content in identical
/// order replays, while reordering `edits` under the same `request_id` returns
/// `request_id_conflict`. Object key order/JSON whitespace do not matter.
#[derive(Clone, Debug, Default)]
pub struct SpeechCompileLedger {
    entries: HashMap<String, LedgerEntry>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpeechCompileOutcome {
    pub plan: CompiledSpeechPlan,
    pub replayed: bool,
}

impl SpeechCompileLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of uniquely recorded request IDs (successful compilations).
    pub fn submission_count(&self) -> usize {
        self.entries.len()
    }

    pub fn plan_for(&self, request_id: &str) -> Option<&CompiledSpeechPlan> {
        self.entries.get(request_id).map(|entry| &entry.plan)
    }

    /// Compile and record a parsed request. Same `request_id` + same canonical
    /// request content (same `edits` order; JSON object key order/whitespace are
    /// normalized away) returns the previously recorded plan (`replayed: true`);
    /// same ID with different content or reordered `edits` returns
    /// `request_id_conflict`. Any error leaves the ledger untouched, and inputs
    /// are immutable references.
    pub fn compile_and_record(
        &mut self,
        request: &SpeechEditRequest,
        input: &SpeechCompileInput<'_>,
    ) -> Result<SpeechCompileOutcome, SpeechEditError> {
        let fingerprint = request_fingerprint(request)?;
        if let Some(existing) = self.entries.get(&request.request_id) {
            if existing.fingerprint == fingerprint {
                return Ok(SpeechCompileOutcome {
                    plan: existing.plan.clone(),
                    replayed: true,
                });
            }
            return Err(compile_error(
                SpeechEditErrorCode::RequestIdConflict,
                "$.request_id",
                format!(
                    "request_id {} 已有不同内容的已编译请求，拒绝同号异内容",
                    request.request_id
                ),
                json!({
                    "request_id": request.request_id,
                    "existing_project_id": existing.plan.project_id,
                    "existing_revision": existing.plan.parent_revision,
                    "existing_snapshot": existing.plan.index_snapshot,
                    "reason": "request_id_reused_with_different_content",
                }),
            ));
        }
        let plan = compile_speech_request(request, input)?;
        self.entries.insert(
            request.request_id.clone(),
            LedgerEntry {
                fingerprint,
                plan: plan.clone(),
            },
        );
        Ok(SpeechCompileOutcome {
            plan,
            replayed: false,
        })
    }
}

/// Parse a `cutline.speech.v1` JSON value structurally, then compile idempotently
/// against explicit snapshot/timing inputs. Already-recorded identical request
/// IDs replay even if the timing snapshot is now stale; new requests validate fully.
pub fn compile_speech_request_value(
    value: &Value,
    input: &SpeechCompileInput<'_>,
    ledger: &mut SpeechCompileLedger,
) -> Result<SpeechCompileOutcome, SpeechEditError> {
    let request = parse_speech_request_value(value)?;
    ledger.compile_and_record(&request, input)
}

/// Additive helper for application-layer index registration: validate the
/// explicit snapshot/timing geometry and identity pair without requiring a
/// [`SpeechEditRequest`].
///
/// This reuses the same envelope and timing-index checks as
/// [`compile_speech_request`] (identity fields, rate domain, clip/sentence/word
/// geometry, joins, shots), but deliberately does **not** reject a stale
/// `timing.current_revision_id != timing.revision_id` relationship: callers may
/// persist a historical/stale snapshot and let submission report
/// `StaleSnapshot`/`StaleRevision`. Structural validity of `current_revision_id`
/// (non-empty, trimmed) is still checked here.
pub fn validate_speech_timing_snapshot(
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
) -> Result<(), SpeechEditError> {
    let synthetic_request = SpeechEditRequest {
        schema: super::edit_ir::SPEECH_EDIT_SCHEMA_V1.to_owned(),
        project_id: snapshot.project_id.clone(),
        expected_revision: snapshot.revision_id.clone(),
        index_snapshot: snapshot.snapshot_id.clone(),
        request_id: "speech-application-validation".to_owned(),
        edits: Vec::new(),
    };
    let mut relaxed_timing = timing.clone();
    relaxed_timing.current_revision_id = None;
    validate_timing_envelope(&synthetic_request, snapshot, &relaxed_timing)?;
    if let Some(current) = timing.current_revision_id.as_deref() {
        if current.trim().is_empty() {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                "timing.current_revision_id",
                "timing.current_revision_id 不能为空",
                json!({"field": "current_revision_id", "reason": "must_be_non_empty"}),
            ));
        }
        if current != current.trim() {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                "timing.current_revision_id",
                "timing.current_revision_id 不能包含首尾空白",
                json!({"field": "current_revision_id", "reason": "must_not_have_surrounding_whitespace"}),
            ));
        }
    }
    build_timing_index(snapshot, timing)?;
    Ok(())
}

fn request_fingerprint(request: &SpeechEditRequest) -> Result<String, SpeechEditError> {
    serde_json::to_string(request).map_err(|error| {
        compile_error(
            SpeechEditErrorCode::InvalidValue,
            "$",
            format!("请求无法规范化用于幂等记录：{error}"),
            json!({"reason": "serialize_failed"}),
        )
    })
}

/// Pure compile function. Validates with T29-A first, then validates the
/// explicit timing snapshot and compiles atomically. Does not mutate inputs.
pub fn compile_speech_request(
    request: &SpeechEditRequest,
    input: &SpeechCompileInput<'_>,
) -> Result<CompiledSpeechPlan, SpeechEditError> {
    // 1. T29-A semantic validation (schema, references, locks, join availability, overlap).
    validate_speech_request(request, input.snapshot)?;
    // 2. Explicit timing envelope + identity/freshness.
    validate_timing_envelope(request, input.snapshot, input.timing)?;
    let timing_index = build_timing_index(input.snapshot, input.timing)?;
    let snapshot_index = SnapshotLookup::build(input.snapshot);

    // 3. Resolve every edit against explicit timing; collect drafts before any output.
    let mut remove_drafts: Vec<RemoveDraft> = Vec::new();
    let mut restore_drafts: Vec<RestoreDraft> = Vec::new();
    let mut cover_drafts: Vec<CoverDraft> = Vec::new();

    for (edit_index, edit) in request.edits.iter().enumerate() {
        let edit_path = format!("$.edits[{edit_index}]");
        match edit {
            SpeechEdit::RemoveWords {
                clip,
                first,
                last_inclusive,
            } => {
                let draft = resolve_remove_words(
                    edit_index,
                    &edit_path,
                    clip,
                    first,
                    last_inclusive,
                    &timing_index,
                )?;
                remove_drafts.push(draft);
            }
            SpeechEdit::RestorePause { join, amount } => {
                let draft = resolve_restore_pause(
                    edit_index,
                    &edit_path,
                    join,
                    *amount,
                    &snapshot_index,
                    &timing_index,
                )?;
                restore_drafts.push(draft);
            }
            SpeechEdit::CoverSpeech {
                clip,
                sentence,
                shot,
            } => {
                if cover_drafts.len() >= project::MAX_OVERLAYS {
                    return Err(compile_error(
                        SpeechEditErrorCode::InvalidTiming,
                        format!("{edit_path}.shot"),
                        format!(
                            "cover_speech 数量超过单版叠画上限 {}（第 {} 条）",
                            project::MAX_OVERLAYS,
                            cover_drafts.len() + 1
                        ),
                        json!({
                            "reason": "too_many_overlays",
                            "max_overlays": project::MAX_OVERLAYS,
                            "attempted": cover_drafts.len() + 1,
                            "clip": clip,
                            "sentence": sentence,
                            "shot": shot,
                            "edit_index": edit_index,
                        }),
                    ));
                }
                let draft = resolve_cover_speech(
                    edit_index,
                    &edit_path,
                    clip,
                    sentence,
                    shot,
                    &snapshot_index,
                    &timing_index,
                )?;
                cover_drafts.push(draft);
            }
        }
    }

    // 3b. Restore-restore intents must not insert the same/overlapping source
    // range twice at the same parent seam (all geometry was validated above).
    validate_restore_overlaps(&restore_drafts)?;

    // 4. Validate removal ranges are disjoint and normalize/merge for projection.
    remove_drafts.sort_by_key(|draft| (draft.parent_timeline_range.start_frame, draft.edit_index));
    for window in remove_drafts.windows(2) {
        let previous = &window[0];
        let current = &window[1];
        if current.parent_timeline_range.start_frame < previous.parent_timeline_range.end_frame {
            return Err(compile_error(
                SpeechEditErrorCode::OverlappingIntent,
                format!("$.edits[{}]", current.edit_index),
                format!(
                    "第 {} 条删除与第 {} 条删除在时间线重叠",
                    current.edit_index, previous.edit_index
                ),
                json!({
                    "intent": "remove_words",
                    "clip": current.clip_id,
                    "range": [current.parent_timeline_range.start_frame, current.parent_timeline_range.end_frame],
                    "previous_index": previous.edit_index,
                    "previous_operation": "remove_words",
                    "previous_range": [previous.parent_timeline_range.start_frame, previous.parent_timeline_range.end_frame],
                }),
            ));
        }
    }
    let mut effective_removals: Vec<SpeechFrameRange> = Vec::new();
    for draft in &remove_drafts {
        if let Some(last) = effective_removals.last_mut()
            && draft.parent_timeline_range.start_frame <= last.end_frame
        {
            last.end_frame = last.end_frame.max(draft.parent_timeline_range.end_frame);
        } else {
            effective_removals.push(draft.parent_timeline_range);
        }
    }

    // 5. Restore insertions must not target a strictly removed range interior.
    for restore in &restore_drafts {
        for removal in &remove_drafts {
            let range = removal.parent_timeline_range;
            if range.start_frame < restore.parent_timeline_frame
                && restore.parent_timeline_frame < range.end_frame
            {
                return Err(compile_error(
                    SpeechEditErrorCode::OverlappingIntent,
                    format!("$.edits[{}]", restore.edit_index),
                    format!(
                        "恢复接缝 {} 落在第 {} 条删除区间内部",
                        restore.join_id, removal.edit_index
                    ),
                    json!({
                        "intent": "restore_pause",
                        "join": restore.join_id,
                        "conflicts_with": "remove_words",
                        "previous_index": removal.edit_index,
                        "previous_operation": "remove_words",
                        "timeline_frame": restore.parent_timeline_frame,
                        "removed_range": [range.start_frame, range.end_frame],
                    }),
                ));
            }
        }
    }

    // 6. Build pure timeline projection with removals and insertions.
    let mut insertion_events: Vec<InsertionEvent> = restore_drafts
        .iter()
        .map(|restore| InsertionEvent {
            edit_index: restore.edit_index,
            join_id: restore.join_id.clone(),
            source_id: restore.left_source.clone(),
            source_range: restore.restored_source_range,
            speed: restore.restore_speed,
            parent_anchor_frame: restore.parent_timeline_frame,
            duration_frames: restore.restored_duration_frames,
        })
        .collect();
    insertion_events.sort_by_key(|event| (event.parent_anchor_frame, event.edit_index));

    let sweep = build_projection(&timing_index, &effective_removals, &insertion_events)?;
    let projection = sweep.projection;

    // 6b. Reject batches that remove the last source margin of any clip or the
    // whole timeline, or that exceed predictable project resource/rate limits.
    validate_projection_limits(
        &projection,
        &remove_drafts,
        &timing_index,
        input.timing.rate,
    )?;

    // 7. Finalize remove seam records.
    let mut seam_records = Vec::with_capacity(remove_drafts.len());
    let mut remove_words = Vec::with_capacity(remove_drafts.len());
    for draft in &remove_drafts {
        let merged = effective_removals
            .iter()
            .copied()
            .find(|range| range.start_frame <= draft.parent_timeline_range.start_frame && draft.parent_timeline_range.start_frame < range.end_frame)
            .unwrap_or(draft.parent_timeline_range);
        let resulting_seam_timeline_frame = sweep
            .removal_boundaries
            .get(&merged.start_frame)
            .copied()
            .unwrap_or(0);
        remove_words.push(draft.compiled.clone());
        seam_records.push(SpeechSeamRecord {
            parent_revision: request.expected_revision.clone(),
            edit_index: draft.edit_index,
            reason: SpeechSeamReason::RemoveWords,
            clip_id: draft.clip_id.clone(),
            left_clip_id: draft.clip_id.clone(),
            right_clip_id: draft.clip_id.clone(),
            left_source: draft.source_id.clone(),
            right_source: draft.source_id.clone(),
            removed_source_range: draft.source_range,
            recoverable_source_range: draft.source_range,
            removed_timeline_range: draft.parent_timeline_range,
            resulting_seam_timeline_frame,
        });
    }
    remove_words.sort_by_key(|entry| entry.edit_index);
    seam_records.sort_by_key(|record| record.edit_index);

    // 8. Finalize restore join records from sweep insertion results.
    let mut join_records = Vec::with_capacity(restore_drafts.len());
    for restore in &restore_drafts {
        let result_range = sweep.insertion_results.get(&restore.edit_index).copied().ok_or_else(|| {
            compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("$.edits[{}]", restore.edit_index),
                "内部投影缺少恢复插入结果",
                json!({"join": restore.join_id}),
            )
        })?;
        join_records.push(SpeechJoinRecord {
            parent_revision: request.expected_revision.clone(),
            edit_index: restore.edit_index,
            join_id: restore.join_id.clone(),
            amount: restore.amount,
            reason: SpeechSeamReason::RestorePause,
            left_source: restore.left_source.clone(),
            right_source: restore.right_source.clone(),
            parent_timeline_frame: restore.parent_timeline_frame,
            timeline_insert_frame: result_range.start_frame,
            recoverable_source_range: restore.recoverable_source_range,
            restored_source_range: restore.restored_source_range,
            restored_timeline_range: result_range,
            restore_speed: restore.restore_speed,
            restored_mapping: SpeechSourceTimelineMap {
                source_range: restore.restored_source_range,
                timeline_range: result_range,
                speed: restore.restore_speed,
            },
            new_seams: vec![
                SpeechNewSeam {
                    left_source: restore.left_source.clone(),
                    right_source: restore.left_source.clone(),
                    left_source_frame: restore.left_source_frame,
                    right_source_frame: restore.left_source_frame,
                    timeline_frame: result_range.start_frame,
                },
                SpeechNewSeam {
                    left_source: restore.left_source.clone(),
                    right_source: restore.right_source.clone(),
                    left_source_frame: restore.right_source_frame,
                    right_source_frame: restore.right_source_frame,
                    timeline_frame: result_range.end_frame,
                },
            ],
        });
    }
    join_records.sort_by_key(|record| record.edit_index);

    // 9. Finalize covers against the final projected timeline.
    let mut covers = Vec::with_capacity(cover_drafts.len());
    for cover in cover_drafts {
        let pieces = projection.project_ranges(cover.parent_timeline_range);
        if pieces.is_empty() {
            return Err(compile_error(
                SpeechEditErrorCode::OverlappingIntent,
                format!("$.edits[{}].sentence", cover.edit_index),
                format!("覆盖目标句 {} 完全落在被删区间内", cover.sentence_id),
                json!({
                    "intent": "cover_speech",
                    "clip": cover.clip_id,
                    "sentence": cover.sentence_id,
                    "shot": cover.shot_id,
                    "reason": "cover_range_removed",
                }),
            ));
        }
        if pieces.len() > 1 {
            return Err(compile_error(
                SpeechEditErrorCode::TimingMismatch,
                format!("$.edits[{}].sentence", cover.edit_index),
                format!("覆盖目标句 {} 被删除区间分割，无法生成单一叠画区间", cover.sentence_id),
                json!({
                    "intent": "cover_speech",
                    "clip": cover.clip_id,
                    "sentence": cover.sentence_id,
                    "pieces": pieces.iter().map(|r| [r.start_frame, r.end_frame]).collect::<Vec<_>>(),
                    "reason": "cover_range_split",
                }),
            ));
        }
        let result_range = pieces[0];
        let Some(duration) = result_range.checked_len().filter(|&len| len > 0) else {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("$.edits[{}].sentence", cover.edit_index),
                format!("覆盖目标句 {} 的投影区间长度无效或溢出", cover.sentence_id),
                json!({
                    "kind": "sentence",
                    "id": cover.sentence_id,
                    "clip": cover.clip_id,
                    "result_timeline_range": [result_range.start_frame, result_range.end_frame],
                    "reason": "invalid_cover_result_range",
                }),
            ));
        };
        let Some(required) = checked_required_source_frames(duration, cover.speed) else {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("$.edits[{}].shot", cover.edit_index),
                format!("镜头 {} 的所需源帧计算溢出", cover.shot_id),
                json!({
                    "kind": "shot",
                    "shot": cover.shot_id,
                    "clip": cover.clip_id,
                    "sentence": cover.sentence_id,
                    "duration_frames": duration,
                    "speed": cover.speed,
                    "reason": "cover_required_source_overflow",
                }),
            ));
        };
        let Some(available) = cover.shot_source_range.checked_len().filter(|&len| len > 0) else {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("$.edits[{}].shot", cover.edit_index),
                format!("镜头 {} 的源区间长度无效或溢出", cover.shot_id),
                json!({
                    "kind": "shot",
                    "shot": cover.shot_id,
                    "clip": cover.clip_id,
                    "sentence": cover.sentence_id,
                    "reason": "invalid_shot_source_range",
                }),
            ));
        };
        if required > available {
            return Err(compile_error(
                SpeechEditErrorCode::NoSourceMargin,
                format!("$.edits[{}].shot", cover.edit_index),
                format!("镜头 {} 的源余量不足：需要 {required} 帧，仅有 {available} 帧", cover.shot_id),
                json!({
                    "kind": "shot",
                    "shot": cover.shot_id,
                    "clip": cover.clip_id,
                    "sentence": cover.sentence_id,
                    "required_source_frames": required,
                    "available_source_frames": available,
                    "source_range": [cover.shot_source_range.start_frame, cover.shot_source_range.end_frame],
                    "speed": cover.speed,
                    "reason": "insufficient_shot_source",
                }),
            ));
        }
        covers.push(CompiledCoverSpeech {
            edit_index: cover.edit_index,
            clip_id: cover.clip_id,
            sentence_id: cover.sentence_id,
            shot_id: cover.shot_id,
            parent_timeline_range: cover.parent_timeline_range,
            result_timeline_range: result_range,
            track: cover.track.max(1),
            asset_id: cover.asset_id,
            in_frame: cover.shot_source_range.start_frame,
            speed: cover.speed,
            gain_db: OVERLAY_MUTED_GAIN_DB,
        });
    }
    covers.sort_by_key(|cover| cover.edit_index);

    Ok(CompiledSpeechPlan {
        schema: SPEECH_COMPILE_SCHEMA_V1.to_owned(),
        project_id: request.project_id.clone(),
        request_id: request.request_id.clone(),
        parent_revision: request.expected_revision.clone(),
        index_snapshot: request.index_snapshot.clone(),
        timing_revision: input.timing.revision_id.clone(),
        parent_total_frames: projection.parent_total_frames,
        result_total_frames: projection.result_total_frames,
        remove_words,
        removed_timeline_ranges: effective_removals,
        timeline_projection: projection,
        seam_records,
        join_records,
        covers,
    })
}

fn validate_restore_overlaps(restores: &[RestoreDraft]) -> Result<(), SpeechEditError> {
    for (index, current) in restores.iter().enumerate() {
        for previous in &restores[..index] {
            let same_anchor = current.parent_timeline_frame == previous.parent_timeline_frame;
            let ranges_overlap = previous.restored_source_range.start_frame
                < current.restored_source_range.end_frame
                && current.restored_source_range.start_frame
                    < previous.restored_source_range.end_frame;
            if same_anchor && ranges_overlap {
                return Err(compile_error(
                    SpeechEditErrorCode::OverlappingIntent,
                    format!("$.edits[{}]", current.edit_index),
                    format!(
                        "第 {} 条恢复接缝 {} 与第 {} 条接缝 {} 在时间线帧 {} 重复/重叠恢复同一源区间",
                        current.edit_index,
                        current.join_id,
                        previous.edit_index,
                        previous.join_id,
                        current.parent_timeline_frame
                    ),
                    json!({
                        "intent": "restore_pause",
                        "join": current.join_id,
                        "previous_join": previous.join_id,
                        "previous_index": previous.edit_index,
                        "previous_edit_index": previous.edit_index,
                        "previous_operation": "restore_pause",
                        "timeline_frame": current.parent_timeline_frame,
                        "restored_source_range": [
                            current.restored_source_range.start_frame,
                            current.restored_source_range.end_frame
                        ],
                        "previous_restored_source_range": [
                            previous.restored_source_range.start_frame,
                            previous.restored_source_range.end_frame
                        ],
                        "reason": "overlapping_restore_insertion",
                    }),
                ));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Timing validation / lookup
// ---------------------------------------------------------------------------

struct SnapshotLookup<'a> {
    join_by_id: HashMap<&'a str, &'a SpeechJoin>,
    sentence_by_clip: HashMap<(&'a str, &'a str), &'a SpeechSentence>,
}

impl<'a> SnapshotLookup<'a> {
    fn build(snapshot: &'a SpeechSnapshot) -> Self {
        let mut lookup = Self {
            join_by_id: HashMap::new(),
            sentence_by_clip: HashMap::new(),
        };
        for clip in &snapshot.clips {
            for sentence in &clip.sentences {
                lookup
                    .sentence_by_clip
                    .insert((clip.id.as_str(), sentence.id.as_str()), sentence);
            }
        }
        for join in &snapshot.joins {
            lookup.join_by_id.insert(join.id.as_str(), join);
        }
        lookup
    }
}

struct ValidatedClip<'a> {
    timing: &'a SpeechClipTiming,
    snapshot_clip: &'a SpeechClip,
    source_range: SpeechFrameRange,
    timeline_range: SpeechFrameRange,
    words: HashMap<&'a str, &'a SpeechWordTiming>,
    sentences: HashMap<&'a str, &'a SpeechSentenceTiming>,
}

struct ValidatedTiming<'a> {
    parent_total_frames: i64,
    clips: Vec<ValidatedClip<'a>>,
    clip_by_id: HashMap<&'a str, usize>,
    joins: HashMap<&'a str, &'a SpeechJoinTiming>,
    shots: HashMap<&'a str, &'a SpeechShotTiming>,
}

fn validate_timing_envelope(
    request: &SpeechEditRequest,
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
) -> Result<(), SpeechEditError> {
    for (field, value, path) in [
        ("snapshot_id", timing.snapshot_id.as_str(), "timing.snapshot_id"),
        ("project_id", timing.project_id.as_str(), "timing.project_id"),
        ("revision_id", timing.revision_id.as_str(), "timing.revision_id"),
    ] {
        if value.trim().is_empty() {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                path,
                format!("timing.{field} 不能为空"),
                json!({"field": field, "reason": "must_be_non_empty"}),
            ));
        }
        if value != value.trim() {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                path,
                format!("timing.{field} 不能包含首尾空白"),
                json!({"field": field, "reason": "must_not_have_surrounding_whitespace"}),
            ));
        }
    }
    if timing.project_id != snapshot.project_id || timing.project_id != request.project_id {
        return Err(compile_error(
            SpeechEditErrorCode::ProjectMismatch,
            "timing.project_id",
            format!(
                "时序快照 project_id 不匹配：{} != {}",
                timing.project_id, request.project_id
            ),
            json!({
                "timing_project_id": timing.project_id,
                "request_project_id": request.project_id,
                "snapshot_project_id": snapshot.project_id,
            }),
        ));
    }
    if timing.snapshot_id != snapshot.snapshot_id || timing.snapshot_id != request.index_snapshot {
        return Err(compile_error(
            SpeechEditErrorCode::StaleSnapshot,
            "timing.snapshot_id",
            format!(
                "时序快照编号已过期/不一致：{}（请求 {}，索引快照 {}）",
                timing.snapshot_id, request.index_snapshot, snapshot.snapshot_id
            ),
            json!({
                "timing_snapshot_id": timing.snapshot_id,
                "request_snapshot_id": request.index_snapshot,
                "snapshot_id": snapshot.snapshot_id,
                "reason": "snapshot_id_mismatch",
            }),
        ));
    }
    if timing.revision_id != snapshot.revision_id || timing.revision_id != request.expected_revision {
        return Err(compile_error(
            SpeechEditErrorCode::StaleSnapshot,
            "timing.revision_id",
            format!(
                "时序快照版本已过期/不一致：{}（请求 {}，索引版本 {}）",
                timing.revision_id, request.expected_revision, snapshot.revision_id
            ),
            json!({
                "timing_revision": timing.revision_id,
                "expected_revision": request.expected_revision,
                "snapshot_revision": snapshot.revision_id,
                "reason": "revision_mismatch",
            }),
        ));
    }
    if let Some(current) = timing.current_revision_id.as_deref() {
        if current.trim().is_empty() {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                "timing.current_revision_id",
                "timing.current_revision_id 不能为空",
                json!({"field": "current_revision_id", "reason": "must_be_non_empty"}),
            ));
        }
        if current != current.trim() {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                "timing.current_revision_id",
                "timing.current_revision_id 不能包含首尾空白",
                json!({"field": "current_revision_id", "reason": "must_not_have_surrounding_whitespace"}),
            ));
        }
        if current != timing.revision_id {
            return Err(compile_error(
                SpeechEditErrorCode::StaleSnapshot,
                "timing.current_revision_id",
                format!(
                    "索引快照已过期：当前版本 {current} 已不是快照版本 {}",
                    timing.revision_id
                ),
                json!({
                    "snapshot_revision": timing.revision_id,
                    "current_revision": current,
                    "reason": "snapshot_expired",
                }),
            ));
        }
    }
    if let Some(rate) = timing.rate
        && !rate_is_project_representable(rate)
    {
        let detail = if rate.num == 0 || rate.den == 0 {
            "zero_component"
        } else {
            "not_in_project_rate_domain"
        };
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            "timing.rate",
            "timing.rate 无效：约分后须为 1–120/1 或 24000|30000|60000|120000/1001（允许等价未约分）",
            json!({
                "num": rate.num,
                "den": rate.den,
                "reason": "invalid_rate",
                "detail": detail,
            }),
        ));
    }
    Ok(())
}

fn build_timing_index<'a>(
    snapshot: &'a SpeechSnapshot,
    timing: &'a SpeechTimingSnapshot,
) -> Result<ValidatedTiming<'a>, SpeechEditError> {
    if timing.clips.is_empty() {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            "timing.clips",
            format!("缺少主轨片段时序快照（需要 1–{} 个片段）", project::MAX_CLIPS),
            json!({
                "reason": "no_main_track_clips",
                "min_clips": 1,
                "max_clips": project::MAX_CLIPS,
            }),
        ));
    }
    if timing.clips.len() > project::MAX_CLIPS {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            "timing.clips",
            format!(
                "时序快照主轨片段数 {} 超过单版上限 {}",
                timing.clips.len(),
                project::MAX_CLIPS
            ),
            json!({
                "reason": "too_many_clips",
                "clip_count": timing.clips.len(),
                "min_clips": 1,
                "max_clips": project::MAX_CLIPS,
            }),
        ));
    }
    if timing.clips.len() != snapshot.clips.len() {
        return Err(compile_error(
            SpeechEditErrorCode::TimingMismatch,
            "timing.clips",
            format!(
                "时序快照主轨片段数量与索引快照不一致：{} != {}",
                timing.clips.len(),
                snapshot.clips.len()
            ),
            json!({
                "timing_clip_count": timing.clips.len(),
                "snapshot_clip_count": snapshot.clips.len(),
                "reason": "clip_count_mismatch",
            }),
        ));
    }

    let mut clips = Vec::with_capacity(timing.clips.len());
    let mut clip_by_id: HashMap<&'a str, usize> = HashMap::new();
    let mut seen_sentences: HashSet<&'a str> = HashSet::new();
    let mut seen_words: HashSet<&'a str> = HashSet::new();
    let mut previous_timeline_end = 0i64;

    for (index, (snapshot_clip, clip_timing)) in
        snapshot.clips.iter().zip(timing.clips.iter()).enumerate()
    {
        let clip_path = format!("timing.clips[{index}]");
        validate_timing_identifier(&clip_timing.id, &format!("{clip_path}.id"), "clip")?;
        validate_timing_identifier(
            &clip_timing.source_id,
            &format!("{clip_path}.source_id"),
            "source",
        )?;
        if clip_timing.id != snapshot_clip.id {
            return Err(compile_error(
                SpeechEditErrorCode::TimingMismatch,
                format!("{clip_path}.id"),
                format!(
                    "时序快照片段 ID 与索引快照顺序/ID 不一致：{} != {}",
                    clip_timing.id, snapshot_clip.id
                ),
                json!({
                    "timing_clip_id": clip_timing.id,
                    "snapshot_clip_id": snapshot_clip.id,
                    "index": index,
                    "reason": "clip_id_mismatch",
                }),
            ));
        }
        if clip_by_id.insert(clip_timing.id.as_str(), index).is_some() {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{clip_path}.id"),
                format!("时序快照片段 ID 重复：{}", clip_timing.id),
                json!({"kind": "clip", "id": clip_timing.id, "reason": "duplicate_id"}),
            ));
        }
        if !clip_timing.speed.is_finite()
            || !(MIN_SPEED..=MAX_SPEED).contains(&clip_timing.speed)
        {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidSpeed,
                format!("{clip_path}.speed"),
                format!(
                    "片段 {} 的倍速无效：{}（允许 {}–{}）",
                    clip_timing.id, clip_timing.speed, MIN_SPEED, MAX_SPEED
                ),
                json!({
                    "clip": clip_timing.id,
                    "speed": clip_timing.speed,
                    "min": MIN_SPEED,
                    "max": MAX_SPEED,
                    "reason": "invalid_speed",
                }),
            ));
        }
        if clip_timing.source_in_frame < 0
            || clip_timing.source_in_frame >= clip_timing.source_out_frame
        {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{clip_path}.source_in_frame"),
                format!("片段 {} 的源区间无效", clip_timing.id),
                json!({
                    "clip": clip_timing.id,
                    "source_in_frame": clip_timing.source_in_frame,
                    "source_out_frame": clip_timing.source_out_frame,
                    "reason": "invalid_source_range",
                }),
            ));
        }
        if clip_timing.timeline_start_frame < 0
            || clip_timing.timeline_end_frame <= clip_timing.timeline_start_frame
        {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{clip_path}.timeline_start_frame"),
                format!("片段 {} 的时间线区间无效", clip_timing.id),
                json!({
                    "clip": clip_timing.id,
                    "timeline_start_frame": clip_timing.timeline_start_frame,
                    "timeline_end_frame": clip_timing.timeline_end_frame,
                    "reason": "invalid_timeline_range",
                }),
            ));
        }
        if clip_timing.timeline_start_frame != previous_timeline_end {
            return Err(compile_error(
                SpeechEditErrorCode::TimingMismatch,
                format!("{clip_path}.timeline_start_frame"),
                format!(
                    "片段 {} 的时间线起点 {} 与上一片段终点 {} 不连续",
                    clip_timing.id, clip_timing.timeline_start_frame, previous_timeline_end
                ),
                json!({
                    "clip": clip_timing.id,
                    "expected_start_frame": previous_timeline_end,
                    "actual_start_frame": clip_timing.timeline_start_frame,
                    "reason": "non_contiguous_timeline",
                }),
            ));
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
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{clip_path}.source_in_frame"),
                format!("片段 {} 的源区间长度溢出或无效", clip_timing.id),
                json!({
                    "clip": clip_timing.id,
                    "source_in_frame": clip_timing.source_in_frame,
                    "source_out_frame": clip_timing.source_out_frame,
                    "reason": "invalid_source_range",
                }),
            ));
        };
        let Some(timeline_len) = timeline_range.checked_len().filter(|&len| len > 0) else {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{clip_path}.timeline_start_frame"),
                format!("片段 {} 的时间线区间长度溢出或无效", clip_timing.id),
                json!({
                    "clip": clip_timing.id,
                    "timeline_start_frame": clip_timing.timeline_start_frame,
                    "timeline_end_frame": clip_timing.timeline_end_frame,
                    "reason": "invalid_timeline_range",
                }),
            ));
        };
        let Some(computed_duration) = checked_project_duration_frames(source_len, clip_timing.speed)
        else {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{clip_path}.timeline_end_frame"),
                format!(
                    "片段 {} 的源长度 {} 在 {} 倍速下计算时间线时长溢出",
                    clip_timing.id, source_len, clip_timing.speed
                ),
                json!({
                    "clip": clip_timing.id,
                    "source_frames": source_len,
                    "speed": clip_timing.speed,
                    "reason": "clip_duration_overflow",
                }),
            ));
        };
        if timeline_len != computed_duration {
            return Err(compile_error(
                SpeechEditErrorCode::TimingMismatch,
                format!("{clip_path}.timeline_end_frame"),
                format!(
                    "片段 {} 时间线长度 {} 与源长度/倍速计算值 {} 不一致",
                    clip_timing.id,
                    timeline_len,
                    computed_duration
                ),
                json!({
                    "clip": clip_timing.id,
                    "provided_duration_frames": timeline_len,
                    "computed_duration_frames": computed_duration,
                    "source_frames": source_len,
                    "speed": clip_timing.speed,
                    "reason": "timeline_duration_mismatch",
                }),
            ));
        }

        let mut sentences: HashMap<&'a str, &'a SpeechSentenceTiming> = HashMap::new();
        let mut words: HashMap<&'a str, &'a SpeechWordTiming> = HashMap::new();
        for (sentence_index, sentence_timing) in clip_timing.sentences.iter().enumerate() {
            let sentence_path = format!("{clip_path}.sentences[{sentence_index}]");
            validate_timing_identifier(
                &sentence_timing.id,
                &format!("{sentence_path}.id"),
                "sentence",
            )?;
            let Some(snapshot_sentence) = snapshot_clip
                .sentences
                .iter()
                .find(|sentence| sentence.id == sentence_timing.id)
            else {
                return Err(compile_error(
                    SpeechEditErrorCode::TimingMismatch,
                    format!("{sentence_path}.id"),
                    format!(
                        "时序快照句 {} 不属于索引快照片段 {}",
                        sentence_timing.id, snapshot_clip.id
                    ),
                    json!({
                        "clip": snapshot_clip.id,
                        "sentence": sentence_timing.id,
                        "reason": "sentence_not_in_snapshot_clip",
                    }),
                ));
            };
            if !seen_sentences.insert(sentence_timing.id.as_str()) {
                return Err(compile_error(
                    SpeechEditErrorCode::InvalidTiming,
                    format!("{sentence_path}.id"),
                    format!("时序快照句 ID 重复：{}", sentence_timing.id),
                    json!({"kind": "sentence", "id": sentence_timing.id, "reason": "duplicate_id"}),
                ));
            }
            let mut previous_snapshot_word_index: Option<usize> = None;
            let mut previous_source_end: Option<i64> = None;
            let mut previous_timeline_end: Option<i64> = None;
            for (word_index, word_timing) in sentence_timing.words.iter().enumerate() {
                let word_path = format!("{sentence_path}.words[{word_index}]");
                validate_timing_identifier(
                    &word_timing.id,
                    &format!("{word_path}.id"),
                    "word",
                )?;
                let Some(snapshot_word_index) = snapshot_sentence
                    .words
                    .iter()
                    .position(|word| word.id == word_timing.id)
                else {
                    return Err(compile_error(
                        SpeechEditErrorCode::TimingMismatch,
                        format!("{word_path}.id"),
                        format!(
                            "时序快照词 {} 不属于索引快照句 {}",
                            word_timing.id, snapshot_sentence.id
                        ),
                        json!({
                            "clip": snapshot_clip.id,
                            "sentence": snapshot_sentence.id,
                            "word": word_timing.id,
                            "reason": "word_not_in_snapshot_sentence",
                        }),
                    ));
                };
                if let Some(previous) = previous_snapshot_word_index
                    && snapshot_word_index <= previous
                {
                    return Err(compile_error(
                        SpeechEditErrorCode::InvalidTiming,
                        format!("{word_path}.id"),
                        format!("时序快照词序与索引快照不一致：{}", word_timing.id),
                        json!({
                            "clip": snapshot_clip.id,
                            "sentence": snapshot_sentence.id,
                            "word": word_timing.id,
                            "reason": "word_order_mismatch",
                        }),
                    ));
                }
                previous_snapshot_word_index = Some(snapshot_word_index);
                if !seen_words.insert(word_timing.id.as_str()) {
                    return Err(compile_error(
                        SpeechEditErrorCode::InvalidTiming,
                        format!("{word_path}.id"),
                        format!("时序快照词 ID 重复：{}", word_timing.id),
                        json!({"kind": "word", "id": word_timing.id, "reason": "duplicate_id"}),
                    ));
                }
                let source = SpeechFrameRange::new(
                    word_timing.source_start_frame,
                    word_timing.source_end_frame,
                );
                let timeline = SpeechFrameRange::new(
                    word_timing.timeline_start_frame,
                    word_timing.timeline_end_frame,
                );
                if source.is_empty() || !source_range.contains_range(source) {
                    return Err(compile_error(
                        SpeechEditErrorCode::InvalidTiming,
                        format!("{word_path}.source_start_frame"),
                        format!("词 {} 的源区间无效或超出片段源区间", word_timing.id),
                        json!({
                            "clip": snapshot_clip.id,
                            "sentence": snapshot_sentence.id,
                            "word": word_timing.id,
                            "source_range": [source.start_frame, source.end_frame],
                            "clip_source_range": [source_range.start_frame, source_range.end_frame],
                            "reason": "word_source_out_of_clip",
                        }),
                    ));
                }
                if timeline.is_empty() || !timeline_range.contains_range(timeline) {
                    return Err(compile_error(
                        SpeechEditErrorCode::InvalidTiming,
                        format!("{word_path}.timeline_start_frame"),
                        format!("词 {} 的时间线区间无效或超出片段区间", word_timing.id),
                        json!({
                            "clip": snapshot_clip.id,
                            "sentence": snapshot_sentence.id,
                            "word": word_timing.id,
                            "timeline_range": [timeline.start_frame, timeline.end_frame],
                            "clip_timeline_range": [timeline_range.start_frame, timeline_range.end_frame],
                            "reason": "word_timeline_out_of_clip",
                        }),
                    ));
                }
                let expected_start = source
                    .start_frame
                    .checked_sub(source_range.start_frame)
                    .and_then(|offset| {
                        checked_timeline_offset_for_source(offset, clip_timing.speed)
                    })
                    .and_then(|offset| timeline_range.start_frame.checked_add(offset))
                    .ok_or_else(|| {
                        compile_error(
                            SpeechEditErrorCode::InvalidTiming,
                            format!("{word_path}.timeline_start_frame"),
                            format!("词 {} 的时间线起点计算溢出", word_timing.id),
                            json!({
                                "clip": snapshot_clip.id,
                                "sentence": snapshot_sentence.id,
                                "word": word_timing.id,
                                "source_start_frame": source.start_frame,
                                "speed": clip_timing.speed,
                                "reason": "word_timeline_overflow",
                            }),
                        )
                    })?;
                let expected_end = source
                    .end_frame
                    .checked_sub(source_range.start_frame)
                    .and_then(|offset| {
                        checked_timeline_offset_for_source(offset, clip_timing.speed)
                    })
                    .and_then(|offset| timeline_range.start_frame.checked_add(offset))
                    .ok_or_else(|| {
                        compile_error(
                            SpeechEditErrorCode::InvalidTiming,
                            format!("{word_path}.timeline_end_frame"),
                            format!("词 {} 的时间线终点计算溢出", word_timing.id),
                            json!({
                                "clip": snapshot_clip.id,
                                "sentence": snapshot_sentence.id,
                                "word": word_timing.id,
                                "source_end_frame": source.end_frame,
                                "speed": clip_timing.speed,
                                "reason": "word_timeline_overflow",
                            }),
                        )
                    })?;
                if timeline.start_frame != expected_start {
                    return Err(compile_error(
                        SpeechEditErrorCode::TimingMismatch,
                        format!("{word_path}.timeline_start_frame"),
                        format!(
                            "词 {} 的时间线起点 {} 与源区间/倍速计算值 {} 不一致",
                            word_timing.id, timeline.start_frame, expected_start
                        ),
                        json!({
                            "clip": snapshot_clip.id,
                            "sentence": snapshot_sentence.id,
                            "word": word_timing.id,
                            "provided_timeline_start": timeline.start_frame,
                            "computed_timeline_start": expected_start,
                            "source_start_frame": source.start_frame,
                            "speed": clip_timing.speed,
                            "reason": "word_timeline_start_mismatch",
                        }),
                    ));
                }
                if timeline.end_frame != expected_end {
                    return Err(compile_error(
                        SpeechEditErrorCode::TimingMismatch,
                        format!("{word_path}.timeline_end_frame"),
                        format!(
                            "词 {} 的时间线终点 {} 与源区间/倍速计算值 {} 不一致",
                            word_timing.id, timeline.end_frame, expected_end
                        ),
                        json!({
                            "clip": snapshot_clip.id,
                            "sentence": snapshot_sentence.id,
                            "word": word_timing.id,
                            "provided_timeline_end": timeline.end_frame,
                            "computed_timeline_end": expected_end,
                            "source_end_frame": source.end_frame,
                            "speed": clip_timing.speed,
                            "reason": "word_timeline_end_mismatch",
                        }),
                    ));
                }
                if let Some(previous_end) = previous_source_end
                    && source.start_frame < previous_end
                {
                    return Err(compile_error(
                        SpeechEditErrorCode::InvalidTiming,
                        format!("{word_path}.source_start_frame"),
                        format!("词 {} 的源区间与前一词重叠或乱序", word_timing.id),
                        json!({
                            "clip": snapshot_clip.id,
                            "sentence": snapshot_sentence.id,
                            "word": word_timing.id,
                            "previous_source_end": previous_end,
                            "source_start": source.start_frame,
                            "reason": "word_source_overlap",
                        }),
                    ));
                }
                if let Some(previous_end) = previous_timeline_end
                    && timeline.start_frame < previous_end
                {
                    return Err(compile_error(
                        SpeechEditErrorCode::InvalidTiming,
                        format!("{word_path}.timeline_start_frame"),
                        format!("词 {} 的时间线区间与前一词重叠或乱序", word_timing.id),
                        json!({
                            "clip": snapshot_clip.id,
                            "sentence": snapshot_sentence.id,
                            "word": word_timing.id,
                            "previous_timeline_end": previous_end,
                            "timeline_start": timeline.start_frame,
                            "reason": "word_timeline_overlap",
                        }),
                    ));
                }
                previous_source_end = Some(source.end_frame);
                previous_timeline_end = Some(timeline.end_frame);
                words.insert(word_timing.id.as_str(), word_timing);
            }
            sentences.insert(sentence_timing.id.as_str(), sentence_timing);
        }

        previous_timeline_end = timeline_range.end_frame;
        clips.push(ValidatedClip {
            timing: clip_timing,
            snapshot_clip,
            source_range,
            timeline_range,
            words,
            sentences,
        });
    }

    let parent_total_frames = previous_timeline_end;
    if parent_total_frames <= 0 {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            "timing.clips",
            "主轨时间线总时长为空或无效",
            json!({
                "reason": "empty_parent_timeline",
                "parent_total_frames": parent_total_frames,
            }),
        ));
    }
    if let Some(rate) = timing.rate {
        let max_frames = rate.max_frames(project::MAX_SECONDS);
        if parent_total_frames > max_frames {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                "timing.clips",
                format!(
                    "主轨时间线 {} 帧超过 {} 秒上限（{} 帧）",
                    parent_total_frames,
                    project::MAX_SECONDS,
                    max_frames
                ),
                json!({
                    "reason": "timeline_too_long",
                    "parent_total_frames": parent_total_frames,
                    "max_frames": max_frames,
                    "max_seconds": project::MAX_SECONDS,
                    "rate": {"num": rate.num, "den": rate.den},
                }),
            ));
        }
    }

    let mut joins: HashMap<&'a str, &'a SpeechJoinTiming> = HashMap::new();
    for (index, join_timing) in timing.joins.iter().enumerate() {
        let path = format!("timing.joins[{index}]");
        validate_timing_identifier(&join_timing.id, &format!("{path}.id"), "join")?;
        if !snapshot.joins.iter().any(|join| join.id == join_timing.id) {
            return Err(compile_error(
                SpeechEditErrorCode::TimingMismatch,
                format!("{path}.id"),
                format!("时序快照接缝 {} 不在索引快照中", join_timing.id),
                json!({"join": join_timing.id, "reason": "unknown_join_timing"}),
            ));
        }
        if joins.insert(join_timing.id.as_str(), join_timing).is_some() {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{path}.id"),
                format!("时序快照接缝 ID 重复：{}", join_timing.id),
                json!({"kind": "join", "id": join_timing.id, "reason": "duplicate_id"}),
            ));
        }
    }

    let mut shots: HashMap<&'a str, &'a SpeechShotTiming> = HashMap::new();
    for (index, shot_timing) in timing.shots.iter().enumerate() {
        let path = format!("timing.shots[{index}]");
        validate_timing_identifier(&shot_timing.id, &format!("{path}.id"), "shot")?;
        validate_timing_identifier(
            &shot_timing.asset_id,
            &format!("{path}.asset_id"),
            "shot_asset",
        )?;
        if !snapshot.shots.iter().any(|shot| shot.id == shot_timing.id) {
            return Err(compile_error(
                SpeechEditErrorCode::TimingMismatch,
                format!("{path}.id"),
                format!("时序快照镜头 {} 不在索引快照中", shot_timing.id),
                json!({"shot": shot_timing.id, "reason": "unknown_shot_timing"}),
            ));
        }
        if shots.insert(shot_timing.id.as_str(), shot_timing).is_some() {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{path}.id"),
                format!("时序快照镜头 ID 重复：{}", shot_timing.id),
                json!({"kind": "shot", "id": shot_timing.id, "reason": "duplicate_id"}),
            ));
        }
        if !shot_timing.speed.is_finite()
            || !(MIN_SPEED..=MAX_SPEED).contains(&shot_timing.speed)
        {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidSpeed,
                format!("{path}.speed"),
                format!("镜头 {} 的倍速无效：{}", shot_timing.id, shot_timing.speed),
                json!({
                    "shot": shot_timing.id,
                    "speed": shot_timing.speed,
                    "min": MIN_SPEED,
                    "max": MAX_SPEED,
                    "reason": "invalid_speed",
                }),
            ));
        }
        if shot_timing.source_in_frame < 0
            || shot_timing.source_in_frame >= shot_timing.source_out_frame
        {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{path}.source_in_frame"),
                format!("镜头 {} 的源区间无效", shot_timing.id),
                json!({
                    "shot": shot_timing.id,
                    "source_in_frame": shot_timing.source_in_frame,
                    "source_out_frame": shot_timing.source_out_frame,
                    "reason": "invalid_source_range",
                }),
            ));
        }
        if shot_timing.track == 0 || shot_timing.track > project::MAX_TRACKS {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{path}.track"),
                format!(
                    "镜头 {} 的轨道号 {} 无效（允许 1–{}）",
                    shot_timing.id,
                    shot_timing.track,
                    project::MAX_TRACKS
                ),
                json!({
                    "shot": shot_timing.id,
                    "track": shot_timing.track,
                    "min_track": 1,
                    "max_track": project::MAX_TRACKS,
                    "reason": "invalid_track",
                }),
            ));
        }
    }

    Ok(ValidatedTiming {
        parent_total_frames,
        clips,
        clip_by_id,
        joins,
        shots,
    })
}

fn validate_timing_identifier(
    value: &str,
    path: &str,
    kind: &str,
) -> Result<(), SpeechEditError> {
    if value.trim().is_empty() {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            path,
            format!("时序快照 {kind} ID 不能为空"),
            json!({"kind": kind, "id": value, "reason": "empty_id"}),
        ));
    }
    if value != value.trim() {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            path,
            format!("时序快照 {kind} ID 不能包含首尾空白：{value:?}"),
            json!({"kind": kind, "id": value, "reason": "padded_id"}),
        ));
    }
    Ok(())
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

fn checked_required_source_frames(duration: i64, speed: f32) -> Option<i64> {
    if !speed.is_finite() || speed <= 0.0 {
        return None;
    }
    if (speed - 1.0).abs() < 1e-4 {
        return Some(duration);
    }
    let frames = checked_round_f64_to_i64(duration as f64 * f64::from(speed))?;
    Some(frames.max(1))
}

// ---------------------------------------------------------------------------
// Resolution of edits
// ---------------------------------------------------------------------------

struct RemoveDraft {
    edit_index: usize,
    clip_id: String,
    source_id: String,
    source_range: SpeechFrameRange,
    parent_timeline_range: SpeechFrameRange,
    compiled: CompiledRemoveWords,
}

struct RestoreDraft {
    edit_index: usize,
    join_id: String,
    amount: RestorePauseAmount,
    left_source: String,
    right_source: String,
    parent_timeline_frame: i64,
    left_source_frame: i64,
    right_source_frame: i64,
    recoverable_source_range: SpeechFrameRange,
    restored_source_range: SpeechFrameRange,
    restore_speed: f32,
    restored_duration_frames: i64,
}

struct CoverDraft {
    edit_index: usize,
    clip_id: String,
    sentence_id: String,
    shot_id: String,
    parent_timeline_range: SpeechFrameRange,
    shot_source_range: SpeechFrameRange,
    asset_id: String,
    speed: f32,
    track: usize,
}

#[allow(clippy::too_many_arguments)]
fn resolve_remove_words(
    edit_index: usize,
    edit_path: &str,
    clip_id: &str,
    first_id: &str,
    last_id: &str,
    timing_index: &ValidatedTiming<'_>,
) -> Result<RemoveDraft, SpeechEditError> {
    let clip_pos = *timing_index.clip_by_id.get(clip_id).ok_or_else(|| {
        compile_error(
            SpeechEditErrorCode::MissingTiming,
            format!("{edit_path}.clip"),
            format!("时序快照缺少片段实例 {clip_id}"),
            json!({"kind": "clip", "id": clip_id, "reason": "missing_clip_timing"}),
        )
    })?;
    let clip = &timing_index.clips[clip_pos];

    let first_timing = *clip.words.get(first_id).ok_or_else(|| {
        compile_error(
            SpeechEditErrorCode::MissingTiming,
            format!("{edit_path}.first"),
            format!("时序快照缺少词 {first_id} 的源/时间线区间"),
            json!({
                "kind": "word",
                "id": first_id,
                "clip": clip_id,
                "reason": "missing_word_timing",
            }),
        )
    })?;
    let last_timing = *clip.words.get(last_id).ok_or_else(|| {
        compile_error(
            SpeechEditErrorCode::MissingTiming,
            format!("{edit_path}.last_inclusive"),
            format!("时序快照缺少词 {last_id} 的源/时间线区间"),
            json!({
                "kind": "word",
                "id": last_id,
                "clip": clip_id,
                "reason": "missing_word_timing",
            }),
        )
    })?;

    let snapshot_clip = clip.snapshot_clip;
    let first_sentence_id = snapshot_clip
        .sentences
        .iter()
        .find(|sentence| sentence.words.iter().any(|word| word.id == first_id))
        .map(|sentence| sentence.id.clone())
        .ok_or_else(|| {
            compile_error(
                SpeechEditErrorCode::MissingTiming,
                format!("{edit_path}.first"),
                format!("找不到词 {first_id} 所属句"),
                json!({"clip": clip_id, "word": first_id, "reason": "missing_sentence"}),
            )
        })?;

    let source_range = SpeechFrameRange::new(
        first_timing.source_start_frame,
        last_timing.source_end_frame,
    );
    let parent_timeline_range = SpeechFrameRange::new(
        first_timing.timeline_start_frame,
        last_timing.timeline_end_frame,
    );
    if source_range.is_empty()
        || parent_timeline_range.is_empty()
        || !clip.source_range.contains_range(source_range)
        || !clip.timeline_range.contains_range(parent_timeline_range)
    {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            format!("{edit_path}.last_inclusive"),
            format!("词区间 {first_id}..={last_id} 不在片段 {clip_id} 的源/时间线范围内"),
            json!({
                "clip": clip_id,
                "first": first_id,
                "last_inclusive": last_id,
                "source_range": [source_range.start_frame, source_range.end_frame],
                "timeline_range": [parent_timeline_range.start_frame, parent_timeline_range.end_frame],
                "reason": "removal_out_of_clip",
            }),
        ));
    }

    let speed = clip.timing.speed;
    let expected_timeline_start = source_range
        .start_frame
        .checked_sub(clip.source_range.start_frame)
        .and_then(|offset| checked_timeline_offset_for_source(offset, speed))
        .and_then(|offset| clip.timeline_range.start_frame.checked_add(offset))
        .ok_or_else(|| {
            compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{edit_path}.last_inclusive"),
                format!("词区间 {first_id}..={last_id} 的时间线起点计算溢出"),
                json!({
                    "clip": clip_id,
                    "first": first_id,
                    "last_inclusive": last_id,
                    "speed": speed,
                    "source_range": [source_range.start_frame, source_range.end_frame],
                    "reason": "remove_timeline_overflow",
                }),
            )
        })?;
    let expected_timeline_end = source_range
        .end_frame
        .checked_sub(clip.source_range.start_frame)
        .and_then(|offset| checked_timeline_offset_for_source(offset, speed))
        .and_then(|offset| clip.timeline_range.start_frame.checked_add(offset))
        .ok_or_else(|| {
            compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{edit_path}.last_inclusive"),
                format!("词区间 {first_id}..={last_id} 的时间线终点计算溢出"),
                json!({
                    "clip": clip_id,
                    "first": first_id,
                    "last_inclusive": last_id,
                    "speed": speed,
                    "source_range": [source_range.start_frame, source_range.end_frame],
                    "reason": "remove_timeline_overflow",
                }),
            )
        })?;
    if parent_timeline_range.start_frame != expected_timeline_start
        || parent_timeline_range.end_frame != expected_timeline_end
    {
        return Err(compile_error(
            SpeechEditErrorCode::TimingMismatch,
            format!("{edit_path}.last_inclusive"),
            format!("词区间 {first_id}..={last_id} 的时间线边界与源区间/倍速不一致"),
            json!({
                "clip": clip_id,
                "speed": speed,
                "source_range": [source_range.start_frame, source_range.end_frame],
                "provided_timeline_range": [parent_timeline_range.start_frame, parent_timeline_range.end_frame],
                "computed_timeline_range": [expected_timeline_start, expected_timeline_end],
                "reason": "remove_timeline_mismatch",
            }),
        ));
    }

    // Exact round-trip check mirrors project's cut_working_ranges mapping.
    let roundtrip_start = parent_timeline_range
        .start_frame
        .checked_sub(clip.timeline_range.start_frame)
        .and_then(|offset| checked_source_offset_for_timeline(offset, speed))
        .and_then(|offset| clip.source_range.start_frame.checked_add(offset))
        .ok_or_else(|| {
            compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{edit_path}.first"),
                format!("词 {first_id} 的源边界反算溢出"),
                json!({
                    "clip": clip_id,
                    "speed": speed,
                    "boundary": "start",
                    "word": first_id,
                    "source_frame": source_range.start_frame,
                    "timeline_frame": parent_timeline_range.start_frame,
                    "reason": "roundtrip_overflow",
                }),
            )
        })?;
    if roundtrip_start != source_range.start_frame {
        return Err(compile_error(
            SpeechEditErrorCode::NonIntegralFrame,
            format!("{edit_path}.first"),
            format!(
                "词 {first_id} 的源边界在 {speed} 倍速下无法精确映射回时间线（反算源帧 {roundtrip_start} != {}）",
                source_range.start_frame
            ),
            json!({
                "clip": clip_id,
                "speed": speed,
                "boundary": "start",
                "word": first_id,
                "source_frame": source_range.start_frame,
                "timeline_frame": parent_timeline_range.start_frame,
                "roundtrip_source_frame": roundtrip_start,
                "reason": "non_integral_source_to_timeline_mapping",
            }),
        ));
    }
    let roundtrip_end = parent_timeline_range
        .end_frame
        .checked_sub(clip.timeline_range.start_frame)
        .and_then(|offset| checked_source_offset_for_timeline(offset, speed))
        .and_then(|offset| clip.source_range.start_frame.checked_add(offset))
        .ok_or_else(|| {
            compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{edit_path}.last_inclusive"),
                format!("词 {last_id} 的源边界反算溢出"),
                json!({
                    "clip": clip_id,
                    "speed": speed,
                    "boundary": "end",
                    "word": last_id,
                    "source_frame": source_range.end_frame,
                    "timeline_frame": parent_timeline_range.end_frame,
                    "reason": "roundtrip_overflow",
                }),
            )
        })?;
    if roundtrip_end != source_range.end_frame {
        return Err(compile_error(
            SpeechEditErrorCode::NonIntegralFrame,
            format!("{edit_path}.last_inclusive"),
            format!(
                "词 {last_id} 的源边界在 {speed} 倍速下无法精确映射回时间线（反算源帧 {roundtrip_end} != {}）",
                source_range.end_frame
            ),
            json!({
                "clip": clip_id,
                "speed": speed,
                "boundary": "end",
                "word": last_id,
                "source_frame": source_range.end_frame,
                "timeline_frame": parent_timeline_range.end_frame,
                "roundtrip_source_frame": roundtrip_end,
                "reason": "non_integral_source_to_timeline_mapping",
            }),
        ));
    }

    let Some(clip_source_len) = clip.source_range.checked_len().filter(|&len| len > 0) else {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            format!("{edit_path}.clip"),
            format!("片段 {clip_id} 的源区间长度无效"),
            json!({"clip": clip_id, "reason": "invalid_clip_source_range"}),
        ));
    };
    let Some(removed_source_len) = source_range.checked_len().filter(|&len| len > 0) else {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            format!("{edit_path}.last_inclusive"),
            format!("删除词区间 {first_id}..={last_id} 的源长度无效"),
            json!({"clip": clip_id, "reason": "invalid_removal_source_range"}),
        ));
    };
    let Some(parent_timeline_len) = parent_timeline_range.checked_len().filter(|&len| len > 0)
    else {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            format!("{edit_path}.last_inclusive"),
            format!("删除词区间 {first_id}..={last_id} 的时间线长度无效"),
            json!({"clip": clip_id, "reason": "invalid_removal_timeline_range"}),
        ));
    };
    let remaining_source_frames = clip_source_len.saturating_sub(removed_source_len);
    if remaining_source_frames <= 0 {
        return Err(compile_error(
            SpeechEditErrorCode::NoSourceMargin,
            format!("{edit_path}.clip"),
            format!("删除词区间会移除片段 {clip_id} 的全部源帧，缺少可保留余量"),
            json!({
                "kind": "clip",
                "clip": clip_id,
                "source_range": [clip.source_range.start_frame, clip.source_range.end_frame],
                "removed_source_range": [source_range.start_frame, source_range.end_frame],
                "remaining_source_frames": remaining_source_frames,
                "reason": "no_source_frames_remaining",
            }),
        ));
    }

    let compiled = CompiledRemoveWords {
        edit_index,
        clip_id: clip_id.to_owned(),
        sentence_id: first_sentence_id,
        first_word_id: first_id.to_owned(),
        last_word_id: last_id.to_owned(),
        source_id: clip.timing.source_id.clone(),
        speed,
        source_range,
        parent_timeline_range,
        removed_timeline_frames: parent_timeline_len,
        remaining_source_frames,
    };

    Ok(RemoveDraft {
        edit_index,
        clip_id: clip_id.to_owned(),
        source_id: clip.timing.source_id.clone(),
        source_range,
        parent_timeline_range,
        compiled,
    })
}

fn resolve_restore_pause(
    edit_index: usize,
    edit_path: &str,
    join_id: &str,
    amount: RestorePauseAmount,
    lookup: &SnapshotLookup<'_>,
    timing_index: &ValidatedTiming<'_>,
) -> Result<RestoreDraft, SpeechEditError> {
    let join_timing = *timing_index.joins.get(join_id).ok_or_else(|| {
        compile_error(
            SpeechEditErrorCode::MissingTiming,
            format!("{edit_path}.join"),
            format!("时序快照缺少接缝 {join_id} 的恢复几何"),
            json!({
                "kind": "join",
                "id": join_id,
                "reason": "missing_join_timing",
            }),
        )
    })?;
    let snapshot_join = lookup.join_by_id.get(join_id).ok_or_else(|| {
        compile_error(
            SpeechEditErrorCode::UnknownJoin,
            format!("{edit_path}.join"),
            format!("找不到接缝：{join_id}"),
            json!({"kind": "join", "id": join_id}),
        )
    })?;

    let speed = join_timing.restore_speed;
    if !speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&speed) {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidSpeed,
            format!("{edit_path}.join"),
            format!("接缝 {join_id} 的恢复倍速无效：{speed}"),
            json!({
                "kind": "join",
                "id": join_id,
                "speed": speed,
                "min": MIN_SPEED,
                "max": MAX_SPEED,
                "reason": "invalid_restore_speed",
            }),
        ));
    }
    if join_timing.timeline_frame < 0
        || join_timing.timeline_frame > timing_index.parent_total_frames
    {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            format!("{edit_path}.join"),
            format!(
                "接缝 {join_id} 的时间线位置 {} 超出父时间线 0..{}",
                join_timing.timeline_frame, timing_index.parent_total_frames
            ),
            json!({
                "kind": "join",
                "id": join_id,
                "timeline_frame": join_timing.timeline_frame,
                "parent_total_frames": timing_index.parent_total_frames,
                "reason": "join_timeline_out_of_range",
            }),
        ));
    }
    if join_timing.left_source_frame < 0
        || join_timing.right_source_frame <= join_timing.left_source_frame
    {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            format!("{edit_path}.join"),
            format!("接缝 {join_id} 的左右源边界无效"),
            json!({
                "kind": "join",
                "id": join_id,
                "left_source_frame": join_timing.left_source_frame,
                "right_source_frame": join_timing.right_source_frame,
                "reason": "invalid_join_source_gap",
            }),
        ));
    }
    if join_timing.recoverable_source_start_frame < 0
        || join_timing.recoverable_source_end_frame < 0
    {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            format!("{edit_path}.join"),
            format!("接缝 {join_id} 的可恢复源区间为负"),
            json!({
                "kind": "join",
                "id": join_id,
                "recoverable_source_start_frame": join_timing.recoverable_source_start_frame,
                "recoverable_source_end_frame": join_timing.recoverable_source_end_frame,
                "reason": "negative_recoverable_range",
            }),
        ));
    }
    let recoverable_source_range = SpeechFrameRange::new(
        join_timing.recoverable_source_start_frame,
        join_timing.recoverable_source_end_frame,
    );
    let restored_source_range = SpeechFrameRange::new(
        join_timing.left_source_frame,
        join_timing.right_source_frame,
    );
    if recoverable_source_range.is_empty() {
        return Err(compile_error(
            SpeechEditErrorCode::NoRecoverableRange,
            format!("{edit_path}.join"),
            format!("接缝 {join_id} 没有可用的原始恢复范围"),
            json!({
                "kind": "join",
                "id": join_id,
                "recoverable_source_range": [recoverable_source_range.start_frame, recoverable_source_range.end_frame],
                "reason": "empty_recoverable_range",
            }),
        ));
    }
    if !recoverable_source_range.contains_range(restored_source_range) {
        return Err(compile_error(
            SpeechEditErrorCode::NoRecoverableRange,
            format!("{edit_path}.join"),
            format!(
                "接缝 {join_id} 的可恢复源区间 {}..{} 未覆盖缺口 {}..{}",
                recoverable_source_range.start_frame,
                recoverable_source_range.end_frame,
                restored_source_range.start_frame,
                restored_source_range.end_frame
            ),
            json!({
                "kind": "join",
                "id": join_id,
                "recoverable_source_range": [recoverable_source_range.start_frame, recoverable_source_range.end_frame],
                "required_gap": [restored_source_range.start_frame, restored_source_range.end_frame],
                "reason": "recoverable_range_does_not_cover_gap",
            }),
        ));
    }
    // Validate the join position against the parent (pre-batch) main-track clip
    // geometry before computing any insertion duration/projection.
    validate_join_geometry(edit_path, join_id, join_timing, snapshot_join, timing_index)?;

    let Some(source_frames) = restored_source_range.checked_len() else {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            format!("{edit_path}.join"),
            format!("接缝 {join_id} 的恢复源长度溢出"),
            json!({
                "kind": "join",
                "id": join_id,
                "left_source_frame": join_timing.left_source_frame,
                "right_source_frame": join_timing.right_source_frame,
                "boundary": "restore_duration",
                "reason": "restore_duration_overflow",
            }),
        ));
    };
    let exact_duration = source_frames as f64 / f64::from(speed);
    let Some(rounded_duration) = checked_round_f64_to_i64(exact_duration) else {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            format!("{edit_path}.join"),
            format!(
                "接缝 {join_id} 的恢复源长度 {source_frames} 在 {speed} 倍速下时长溢出"
            ),
            json!({
                "kind": "join",
                "id": join_id,
                "source_frames": source_frames,
                "speed": speed,
                "boundary": "restore_duration",
                "reason": "restore_duration_overflow",
            }),
        ));
    };
    let Some(roundtrip_source_frames) =
        checked_round_f64_to_i64(rounded_duration as f64 * f64::from(speed))
    else {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            format!("{edit_path}.join"),
            format!(
                "接缝 {join_id} 的恢复时长 {rounded_duration} 帧在 {speed} 倍速下反算溢出"
            ),
            json!({
                "kind": "join",
                "id": join_id,
                "source_frames": source_frames,
                "speed": speed,
                "rounded_frames": rounded_duration,
                "boundary": "restore_duration",
                "reason": "restore_reverse_overflow",
            }),
        ));
    };
    if rounded_duration < 1 || roundtrip_source_frames != source_frames {
        return Err(compile_error(
            SpeechEditErrorCode::NonIntegralFrame,
            format!("{edit_path}.join"),
            format!(
                "接缝 {join_id} 的恢复源长度 {source_frames} 在 {speed} 倍速下无法按 project 取整规则往返为整数时间线帧"
            ),
            json!({
                "kind": "join",
                "id": join_id,
                "source_frames": source_frames,
                "speed": speed,
                "exact_frames": exact_duration,
                "rounded_frames": rounded_duration,
                "roundtrip_source_frames": roundtrip_source_frames,
                "boundary": "restore_duration",
                "reason": "non_integral_restore_duration",
            }),
        ));
    }

    Ok(RestoreDraft {
        edit_index,
        join_id: join_id.to_owned(),
        amount,
        left_source: snapshot_join.left_source.clone(),
        right_source: snapshot_join.right_source.clone(),
        parent_timeline_frame: join_timing.timeline_frame,
        left_source_frame: join_timing.left_source_frame,
        right_source_frame: join_timing.right_source_frame,
        recoverable_source_range,
        restored_source_range,
        restore_speed: speed,
        restored_duration_frames: rounded_duration,
    })
}

fn validate_join_geometry(
    edit_path: &str,
    join_id: &str,
    join_timing: &SpeechJoinTiming,
    snapshot_join: &SpeechJoin,
    timing_index: &ValidatedTiming<'_>,
) -> Result<(), SpeechEditError> {
    let path = format!("{edit_path}.join");
    let left_clip = timing_index
        .clips
        .iter()
        .find(|clip| clip.timing.timeline_end_frame == join_timing.timeline_frame);
    let right_clip = timing_index
        .clips
        .iter()
        .find(|clip| clip.timing.timeline_start_frame == join_timing.timeline_frame);
    if left_clip.is_none() || right_clip.is_none() {
        let inside_clip = timing_index.clips.iter().any(|clip| {
            clip.timeline_range.start_frame < join_timing.timeline_frame
                && join_timing.timeline_frame < clip.timeline_range.end_frame
        });
        let reason = if inside_clip {
            "join_not_at_clip_boundary"
        } else if left_clip.is_none() {
            "join_missing_left_clip"
        } else {
            "join_missing_right_clip"
        };
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            path,
            format!(
                "接缝 {join_id} 必须位于主轨两个相邻片段的边界（时间线帧 {}）",
                join_timing.timeline_frame
            ),
            json!({
                "kind": "join",
                "id": join_id,
                "timeline_frame": join_timing.timeline_frame,
                "parent_total_frames": timing_index.parent_total_frames,
                "has_left_clip": left_clip.is_some(),
                "has_right_clip": right_clip.is_some(),
                "left_clip": left_clip.map(|clip| clip.timing.id.as_str()),
                "right_clip": right_clip.map(|clip| clip.timing.id.as_str()),
                "reason": reason,
            }),
        ));
    }
    let left_clip = left_clip.expect("checked is_some above");
    let right_clip = right_clip.expect("checked is_some above");

    if left_clip.timing.source_id != snapshot_join.left_source {
        return Err(compile_error(
            SpeechEditErrorCode::JoinSourceMismatch,
            path,
            format!(
                "接缝 {join_id} 左侧来源 {} 与左邻片段 {} 的来源 {} 不一致",
                snapshot_join.left_source, left_clip.timing.id, left_clip.timing.source_id
            ),
            json!({
                "kind": "join",
                "id": join_id,
                "side": "left",
                "clip": left_clip.timing.id,
                "timeline_frame": join_timing.timeline_frame,
                "expected_source": snapshot_join.left_source,
                "actual_source": left_clip.timing.source_id,
                "reason": "join_left_source_id_mismatch",
            }),
        ));
    }
    if right_clip.timing.source_id != snapshot_join.right_source {
        return Err(compile_error(
            SpeechEditErrorCode::JoinSourceMismatch,
            path,
            format!(
                "接缝 {join_id} 右侧来源 {} 与右邻片段 {} 的来源 {} 不一致",
                snapshot_join.right_source, right_clip.timing.id, right_clip.timing.source_id
            ),
            json!({
                "kind": "join",
                "id": join_id,
                "side": "right",
                "clip": right_clip.timing.id,
                "timeline_frame": join_timing.timeline_frame,
                "expected_source": snapshot_join.right_source,
                "actual_source": right_clip.timing.source_id,
                "reason": "join_right_source_id_mismatch",
            }),
        ));
    }
    if left_clip.timing.source_out_frame != join_timing.left_source_frame {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            path,
            format!(
                "接缝 {join_id} 的左侧源边界 {} 与左邻片段 {} 的 source_out_frame {} 不一致",
                join_timing.left_source_frame,
                left_clip.timing.id,
                left_clip.timing.source_out_frame
            ),
            json!({
                "kind": "join",
                "id": join_id,
                "side": "left",
                "clip": left_clip.timing.id,
                "timeline_frame": join_timing.timeline_frame,
                "join_left_source_frame": join_timing.left_source_frame,
                "clip_source_out_frame": left_clip.timing.source_out_frame,
                "reason": "join_left_source_boundary_mismatch",
            }),
        ));
    }
    if right_clip.timing.source_in_frame != join_timing.right_source_frame {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            path,
            format!(
                "接缝 {join_id} 的右侧源边界 {} 与右邻片段 {} 的 source_in_frame {} 不一致",
                join_timing.right_source_frame,
                right_clip.timing.id,
                right_clip.timing.source_in_frame
            ),
            json!({
                "kind": "join",
                "id": join_id,
                "side": "right",
                "clip": right_clip.timing.id,
                "timeline_frame": join_timing.timeline_frame,
                "join_right_source_frame": join_timing.right_source_frame,
                "clip_source_in_frame": right_clip.timing.source_in_frame,
                "reason": "join_right_source_boundary_mismatch",
            }),
        ));
    }
    Ok(())
}

fn resolve_cover_speech(
    edit_index: usize,
    edit_path: &str,
    clip_id: &str,
    sentence_id: &str,
    shot_id: &str,
    lookup: &SnapshotLookup<'_>,
    timing_index: &ValidatedTiming<'_>,
) -> Result<CoverDraft, SpeechEditError> {
    let clip_pos = *timing_index.clip_by_id.get(clip_id).ok_or_else(|| {
        compile_error(
            SpeechEditErrorCode::MissingTiming,
            format!("{edit_path}.clip"),
            format!("时序快照缺少片段实例 {clip_id}"),
            json!({"kind": "clip", "id": clip_id, "reason": "missing_clip_timing"}),
        )
    })?;
    let clip = &timing_index.clips[clip_pos];
    let snapshot_clip = clip.snapshot_clip;
    let snapshot_sentence = lookup
        .sentence_by_clip
        .get(&(snapshot_clip.id.as_str(), sentence_id))
        .copied()
        .ok_or_else(|| {
            compile_error(
                SpeechEditErrorCode::UnknownSentence,
                format!("{edit_path}.sentence"),
                format!("找不到句：{sentence_id}"),
                json!({"kind": "sentence", "id": sentence_id}),
            )
        })?;
    let sentence_timing = clip.sentences.get(sentence_id).copied().ok_or_else(|| {
        compile_error(
            SpeechEditErrorCode::MissingTiming,
            format!("{edit_path}.sentence"),
            format!("时序快照缺少句 {sentence_id} 的词时序"),
            json!({
                "kind": "sentence",
                "id": sentence_id,
                "clip": clip_id,
                "reason": "missing_sentence_timing",
            }),
        )
    })?;
    let _ = sentence_timing;
    if snapshot_sentence.words.is_empty() {
        return Err(compile_error(
            SpeechEditErrorCode::MissingTiming,
            format!("{edit_path}.sentence"),
            format!("句 {sentence_id} 没有可用的词级时序"),
            json!({
                "kind": "sentence",
                "id": sentence_id,
                "clip": clip_id,
                "reason": "empty_sentence_word_timing",
            }),
        ));
    }
    let mut first_timing: Option<&SpeechWordTiming> = None;
    let mut last_timing: Option<&SpeechWordTiming> = None;
    for word in &snapshot_sentence.words {
        let timing = clip.words.get(word.id.as_str()).copied().ok_or_else(|| {
            compile_error(
                SpeechEditErrorCode::MissingTiming,
                format!("{edit_path}.sentence"),
                format!("时序快照缺少句 {sentence_id} 中词 {} 的时间区间", word.id),
                json!({
                    "kind": "word",
                    "id": word.id,
                    "clip": clip_id,
                    "sentence": sentence_id,
                    "reason": "missing_word_timing",
                }),
            )
        })?;
        if first_timing.is_none() {
            first_timing = Some(timing);
        }
        last_timing = Some(timing);
    }
    let first_timing = first_timing.ok_or_else(|| {
        compile_error(
            SpeechEditErrorCode::MissingTiming,
            format!("{edit_path}.sentence"),
            format!("句 {sentence_id} 没有词时序"),
            json!({"kind": "sentence", "id": sentence_id, "reason": "empty_sentence_timing"}),
        )
    })?;
    let last_timing = last_timing.unwrap_or(first_timing);
    let source_range = SpeechFrameRange::new(
        first_timing.source_start_frame,
        last_timing.source_end_frame,
    );
    let parent_timeline_range = SpeechFrameRange::new(
        first_timing.timeline_start_frame,
        last_timing.timeline_end_frame,
    );
    if source_range.is_empty()
        || parent_timeline_range.is_empty()
        || !clip.source_range.contains_range(source_range)
        || !clip.timeline_range.contains_range(parent_timeline_range)
    {
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            format!("{edit_path}.sentence"),
            format!("句 {sentence_id} 的源/时间线区间无效"),
            json!({
                "kind": "sentence",
                "id": sentence_id,
                "clip": clip_id,
                "source_range": [source_range.start_frame, source_range.end_frame],
                "timeline_range": [parent_timeline_range.start_frame, parent_timeline_range.end_frame],
                "reason": "invalid_sentence_range",
            }),
        ));
    }
    let expected_start = source_range
        .start_frame
        .checked_sub(clip.source_range.start_frame)
        .and_then(|offset| checked_timeline_offset_for_source(offset, clip.timing.speed))
        .and_then(|offset| clip.timeline_range.start_frame.checked_add(offset))
        .ok_or_else(|| {
            compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{edit_path}.sentence"),
                format!("句 {sentence_id} 的时间线起点计算溢出"),
                json!({
                    "kind": "sentence",
                    "id": sentence_id,
                    "clip": clip_id,
                    "speed": clip.timing.speed,
                    "source_range": [source_range.start_frame, source_range.end_frame],
                    "reason": "cover_timeline_overflow",
                }),
            )
        })?;
    let expected_end = source_range
        .end_frame
        .checked_sub(clip.source_range.start_frame)
        .and_then(|offset| checked_timeline_offset_for_source(offset, clip.timing.speed))
        .and_then(|offset| clip.timeline_range.start_frame.checked_add(offset))
        .ok_or_else(|| {
            compile_error(
                SpeechEditErrorCode::InvalidTiming,
                format!("{edit_path}.sentence"),
                format!("句 {sentence_id} 的时间线终点计算溢出"),
                json!({
                    "kind": "sentence",
                    "id": sentence_id,
                    "clip": clip_id,
                    "speed": clip.timing.speed,
                    "source_range": [source_range.start_frame, source_range.end_frame],
                    "reason": "cover_timeline_overflow",
                }),
            )
        })?;
    if parent_timeline_range.start_frame != expected_start
        || parent_timeline_range.end_frame != expected_end
    {
        return Err(compile_error(
            SpeechEditErrorCode::TimingMismatch,
            format!("{edit_path}.sentence"),
            format!("句 {sentence_id} 的时间线边界与源区间/倍速不一致"),
            json!({
                "clip": clip_id,
                "sentence": sentence_id,
                "speed": clip.timing.speed,
                "source_range": [source_range.start_frame, source_range.end_frame],
                "provided_timeline_range": [parent_timeline_range.start_frame, parent_timeline_range.end_frame],
                "computed_timeline_range": [expected_start, expected_end],
                "reason": "cover_timeline_mismatch",
            }),
        ));
    }

    let shot_timing = *timing_index.shots.get(shot_id).ok_or_else(|| {
        compile_error(
            SpeechEditErrorCode::MissingTiming,
            format!("{edit_path}.shot"),
            format!("时序快照缺少镜头 {shot_id} 的资产/源区间"),
            json!({
                "kind": "shot",
                "id": shot_id,
                "clip": clip_id,
                "sentence": sentence_id,
                "reason": "missing_shot_timing",
            }),
        )
    })?;
    let shot_source_range = SpeechFrameRange::new(
        shot_timing.source_in_frame,
        shot_timing.source_out_frame,
    );

    Ok(CoverDraft {
        edit_index,
        clip_id: clip_id.to_owned(),
        sentence_id: sentence_id.to_owned(),
        shot_id: shot_id.to_owned(),
        parent_timeline_range,
        shot_source_range,
        asset_id: shot_timing.asset_id.clone(),
        speed: shot_timing.speed,
        track: shot_timing.track.max(1),
    })
}

// ---------------------------------------------------------------------------
// Timeline projection sweep
// ---------------------------------------------------------------------------

struct InsertionEvent {
    edit_index: usize,
    join_id: String,
    source_id: String,
    source_range: SpeechFrameRange,
    speed: f32,
    parent_anchor_frame: i64,
    duration_frames: i64,
}

struct SweepResult {
    projection: SpeechTimelineProjection,
    insertion_results: HashMap<usize, SpeechFrameRange>,
    removal_boundaries: HashMap<i64, i64>,
}

fn build_projection(
    timing_index: &ValidatedTiming<'_>,
    removals: &[SpeechFrameRange],
    insertions: &[InsertionEvent],
) -> Result<SweepResult, SpeechEditError> {
    let parent_total = timing_index.parent_total_frames;
    for removal in removals {
        if removal.start_frame < 0
            || removal.end_frame <= removal.start_frame
            || removal.end_frame > parent_total
        {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                "timing.clips",
                format!(
                    "删除区间 [{} , {}) 超出父时间线 0..{parent_total}",
                    removal.start_frame, removal.end_frame
                ),
                json!({
                    "removed_range": [removal.start_frame, removal.end_frame],
                    "parent_total_frames": parent_total,
                    "reason": "invalid_removal_range",
                }),
            ));
        }
    }
    let mut insertions_at_point: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
    for (index, event) in insertions.iter().enumerate() {
        if event.parent_anchor_frame < 0 || event.parent_anchor_frame > parent_total {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                "timing.joins",
                format!(
                    "接缝 {} 的时间线位置 {} 超出父时间线 0..{}",
                    event.join_id, event.parent_anchor_frame, parent_total
                ),
                json!({
                    "join": event.join_id,
                    "timeline_frame": event.parent_anchor_frame,
                    "parent_total_frames": parent_total,
                    "reason": "insertion_out_of_range",
                }),
            ));
        }
        insertions_at_point
            .entry(event.parent_anchor_frame)
            .or_default()
            .push(index);
    }
    for group in insertions_at_point.values_mut() {
        group.sort_by_key(|&index| insertions[index].edit_index);
    }

    let mut span_maps: Vec<SpeechSpanMap> = Vec::new();
    let mut inserted_segments: Vec<SpeechInsertedSegment> = Vec::new();
    let mut insertion_results: HashMap<usize, SpeechFrameRange> = HashMap::new();
    let mut removal_boundaries: HashMap<i64, i64> = HashMap::new();
    let mut removal_index = 0usize;
    let mut processed_insertions: HashSet<usize> = HashSet::new();
    let mut parent_cursor = 0i64;
    let mut result_cursor = 0i64;

    let process_insertions = |point: i64,
                              result_cursor: &mut i64,
                              inserted_segments: &mut Vec<SpeechInsertedSegment>,
                              insertion_results: &mut HashMap<usize, SpeechFrameRange>,
                              processed_insertions: &mut HashSet<usize>|
     -> Result<(), SpeechEditError> {
        if let Some(group) = insertions_at_point.get(&point).cloned() {
            for insertion_index in group {
                if !processed_insertions.insert(insertion_index) {
                    continue;
                }
                let event = &insertions[insertion_index];
                if event.duration_frames <= 0 {
                    return Err(compile_error(
                        SpeechEditErrorCode::InvalidTiming,
                        format!("$.edits[{}].join", event.edit_index),
                        format!("接缝 {} 的恢复插入时长为非正数", event.join_id),
                        json!({
                            "join": event.join_id,
                            "edit_index": event.edit_index,
                            "duration_frames": event.duration_frames,
                            "reason": "non_positive_insertion_duration",
                        }),
                    ));
                }
                let Some(result_end) = result_cursor.checked_add(event.duration_frames) else {
                    return Err(compile_error(
                        SpeechEditErrorCode::InvalidTiming,
                        format!("$.edits[{}].join", event.edit_index),
                        format!("接缝 {} 的恢复插入导致结果时间线溢出", event.join_id),
                        json!({
                            "join": event.join_id,
                            "edit_index": event.edit_index,
                            "result_cursor": *result_cursor,
                            "duration_frames": event.duration_frames,
                            "reason": "result_timeline_overflow",
                        }),
                    ));
                };
                let range = SpeechFrameRange::new(*result_cursor, result_end);
                insertion_results.insert(event.edit_index, range);
                inserted_segments.push(SpeechInsertedSegment {
                    edit_index: event.edit_index,
                    join_id: event.join_id.clone(),
                    source_id: event.source_id.clone(),
                    source_range: event.source_range,
                    speed: event.speed,
                    parent_anchor_frame: event.parent_anchor_frame,
                    result_timeline_range: range,
                });
                *result_cursor = result_end;
            }
        }
        Ok(())
    };

    while parent_cursor < parent_total {
        if let Some(removal) = removals.get(removal_index)
            && removal.start_frame == parent_cursor
        {
            removal_boundaries.insert(parent_cursor, result_cursor);
        }
        process_insertions(
            parent_cursor,
            &mut result_cursor,
            &mut inserted_segments,
            &mut insertion_results,
            &mut processed_insertions,
        )?;
        if let Some(removal) = removals.get(removal_index)
            && removal.start_frame == parent_cursor
        {
            parent_cursor = removal.end_frame;
            removal_index += 1;
            continue;
        }
        let next_cursor = parent_cursor.checked_add(1).ok_or_else(|| {
            compile_error(
                SpeechEditErrorCode::InvalidTiming,
                "timing.joins",
                "父时间线游标推进溢出",
                json!({
                    "parent_cursor": parent_cursor,
                    "parent_total_frames": parent_total,
                    "reason": "timeline_cursor_overflow",
                }),
            )
        })?;
        let next_insertion = insertions_at_point
            .range(next_cursor..)
            .next()
            .map(|(point, _)| *point);
        let next_removal = removals.get(removal_index).map(|range| range.start_frame);
        let next_event = match (next_insertion, next_removal) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => parent_total,
        }
        .min(parent_total);
        if next_event > parent_cursor {
            let Some(len) = next_event.checked_sub(parent_cursor) else {
                return Err(compile_error(
                    SpeechEditErrorCode::InvalidTiming,
                    "timing.joins",
                    "父时间线跨度计算溢出",
                    json!({
                        "parent_cursor": parent_cursor,
                        "next_event": next_event,
                        "reason": "timeline_span_overflow",
                    }),
                ));
            };
            let Some(result_end) = result_cursor.checked_add(len) else {
                return Err(compile_error(
                    SpeechEditErrorCode::InvalidTiming,
                    "timing.joins",
                    "结果时间线跨度计算溢出",
                    json!({
                        "parent_cursor": parent_cursor,
                        "next_event": next_event,
                        "result_cursor": result_cursor,
                        "span_frames": len,
                        "reason": "result_timeline_overflow",
                    }),
                ));
            };
            span_maps.push(SpeechSpanMap {
                parent_range: SpeechFrameRange::new(parent_cursor, next_event),
                result_range: SpeechFrameRange::new(result_cursor, result_end),
            });
            parent_cursor = next_event;
            result_cursor = result_end;
        } else {
            parent_cursor = parent_total;
        }
    }
    process_insertions(
        parent_total,
        &mut result_cursor,
        &mut inserted_segments,
        &mut insertion_results,
        &mut processed_insertions,
    )?;

    let clips = build_clip_projections(timing_index, &span_maps)?;
    let projection = SpeechTimelineProjection {
        parent_total_frames: parent_total,
        result_total_frames: result_cursor,
        parent_removed_ranges: removals.to_vec(),
        span_maps,
        inserted_segments,
        clips,
    };
    Ok(SweepResult {
        projection,
        insertion_results,
        removal_boundaries,
    })
}

fn no_source_margin_after_merge(
    culprit: &RemoveDraft,
    clip: Option<&ValidatedClip<'_>>,
    projection: &SpeechTimelineProjection,
    whole_timeline_removed: bool,
) -> SpeechEditError {
    let clip_source_range = clip
        .map(|clip| [clip.source_range.start_frame, clip.source_range.end_frame])
        .unwrap_or([culprit.source_range.start_frame, culprit.source_range.end_frame]);
    compile_error(
        SpeechEditErrorCode::NoSourceMargin,
        format!("$.edits[{}].clip", culprit.edit_index),
        format!(
            "合并后的删除区间会移除片段 {} 的全部源帧/时间线余量，缺少可保留内容",
            culprit.clip_id
        ),
        json!({
            "kind": "clip",
            "clip": culprit.clip_id,
            "source_range": clip_source_range,
            "removed_source_range": [culprit.source_range.start_frame, culprit.source_range.end_frame],
            "merged_removed_timeline_ranges": projection.parent_removed_ranges.iter().map(|range| [range.start_frame, range.end_frame]).collect::<Vec<_>>(),
            "remaining_source_frames": 0,
            "remaining_total_frames": projection.result_total_frames,
            "triggering_edit": culprit.edit_index,
            "whole_timeline_removed": whole_timeline_removed,
            "reason": "no_source_frames_remaining",
        }),
    )
}

fn validate_projection_limits(
    projection: &SpeechTimelineProjection,
    remove_drafts: &[RemoveDraft],
    timing_index: &ValidatedTiming<'_>,
    rate: Option<Rate>,
) -> Result<(), SpeechEditError> {
    let total_segments: usize = projection
        .clips
        .iter()
        .map(|clip| clip.segments.len())
        .sum();

    let global_culprit = remove_drafts.iter().max_by_key(|draft| {
        (
            draft.parent_timeline_range.end_frame,
            draft.parent_timeline_range.start_frame,
            draft.edit_index,
        )
    });
    if projection.result_total_frames <= 0 || total_segments == 0 {
        if let Some(culprit) = global_culprit {
            let clip = timing_index
                .clips
                .iter()
                .find(|clip| clip.snapshot_clip.id == culprit.clip_id);
            return Err(no_source_margin_after_merge(
                culprit,
                clip,
                projection,
                true,
            ));
        }
        return Err(compile_error(
            SpeechEditErrorCode::NoSourceMargin,
            "$.edits",
            "批量操作后时间线没有剩余片段或剩余时长为 0",
            json!({
                "reason": "no_source_frames_remaining",
                "remaining_source_frames": 0,
                "remaining_total_frames": projection.result_total_frames,
                "segment_count": total_segments,
                "whole_timeline_removed": true,
            }),
        ));
    }

    for (index, clip_projection) in projection.clips.iter().enumerate() {
        if !clip_projection.segments.is_empty() {
            continue;
        }
        let timing_clip = &timing_index.clips[index];
        let culprit = remove_drafts
            .iter()
            .filter(|draft| draft.clip_id == timing_clip.snapshot_clip.id)
            .max_by_key(|draft| {
                (
                    draft.parent_timeline_range.end_frame,
                    draft.parent_timeline_range.start_frame,
                    draft.edit_index,
                )
            });
        if let Some(culprit) = culprit {
            return Err(no_source_margin_after_merge(
                culprit,
                Some(timing_clip),
                projection,
                false,
            ));
        }
    }

    let inserted_segment_count = projection.inserted_segments.len();
    let working_clip_count = total_segments.saturating_add(inserted_segment_count);
    if total_segments > project::MAX_CLIPS || working_clip_count > project::MAX_CLIPS {
        let (reason, actual_count) = if total_segments > project::MAX_CLIPS {
            ("too_many_projected_segments", total_segments)
        } else {
            ("too_many_projected_clips", working_clip_count)
        };
        return Err(compile_error(
            SpeechEditErrorCode::InvalidTiming,
            "$.edits",
            format!(
                "批量操作产生 {} 个片段，超过单版上限 {}",
                actual_count,
                project::MAX_CLIPS
            ),
            json!({
                "reason": reason,
                "segment_count": total_segments,
                "inserted_segment_count": inserted_segment_count,
                "working_clip_count": working_clip_count,
                "max_clips": project::MAX_CLIPS,
            }),
        ));
    }

    if let Some(rate) = rate {
        let max_frames = rate.max_frames(project::MAX_SECONDS);
        if projection.result_total_frames > max_frames {
            return Err(compile_error(
                SpeechEditErrorCode::InvalidTiming,
                "$.edits",
                format!(
                    "编辑后时间线 {} 帧超过 {} 秒上限（{} 帧）",
                    projection.result_total_frames,
                    project::MAX_SECONDS,
                    max_frames
                ),
                json!({
                    "reason": "result_timeline_too_long",
                    "result_total_frames": projection.result_total_frames,
                    "max_frames": max_frames,
                    "max_seconds": project::MAX_SECONDS,
                    "rate": {"num": rate.num, "den": rate.den},
                }),
            ));
        }
    }
    Ok(())
}

fn build_clip_projections(
    timing_index: &ValidatedTiming<'_>,
    span_maps: &[SpeechSpanMap],
) -> Result<Vec<SpeechClipProjection>, SpeechEditError> {
    let mut result = Vec::with_capacity(timing_index.clips.len());
    for clip in &timing_index.clips {
        let mut segments = Vec::new();
        for span in span_maps {
            let start = clip
                .timeline_range
                .start_frame
                .max(span.parent_range.start_frame);
            let end = clip
                .timeline_range
                .end_frame
                .min(span.parent_range.end_frame);
            if start >= end {
                continue;
            }
            let Some(parent_offset_start) = start.checked_sub(span.parent_range.start_frame)
            else {
                return Err(compile_error(
                    SpeechEditErrorCode::InvalidTiming,
                    "timing.clips",
                    "投影结果起点计算溢出",
                    json!({
                        "clip": clip.timing.id,
                        "span_parent_start": span.parent_range.start_frame,
                        "segment_parent_start": start,
                        "reason": "projection_overflow",
                    }),
                ));
            };
            let Some(parent_offset_end) = end.checked_sub(span.parent_range.start_frame) else {
                return Err(compile_error(
                    SpeechEditErrorCode::InvalidTiming,
                    "timing.clips",
                    "投影结果终点计算溢出",
                    json!({
                        "clip": clip.timing.id,
                        "span_parent_start": span.parent_range.start_frame,
                        "segment_parent_end": end,
                        "reason": "projection_overflow",
                    }),
                ));
            };
            let Some(result_start) = span
                .result_range
                .start_frame
                .checked_add(parent_offset_start)
            else {
                return Err(compile_error(
                    SpeechEditErrorCode::InvalidTiming,
                    "timing.clips",
                    "投影结果起点相加溢出",
                    json!({
                        "clip": clip.timing.id,
                        "result_span_start": span.result_range.start_frame,
                        "offset": parent_offset_start,
                        "reason": "projection_overflow",
                    }),
                ));
            };
            let Some(result_end) = span
                .result_range
                .start_frame
                .checked_add(parent_offset_end)
            else {
                return Err(compile_error(
                    SpeechEditErrorCode::InvalidTiming,
                    "timing.clips",
                    "投影结果终点相加溢出",
                    json!({
                        "clip": clip.timing.id,
                        "result_span_start": span.result_range.start_frame,
                        "offset": parent_offset_end,
                        "reason": "projection_overflow",
                    }),
                ));
            };
            let source_range = if start == clip.timeline_range.start_frame
                && end == clip.timeline_range.end_frame
            {
                clip.source_range
            } else {
                let start_offset = start
                    .checked_sub(clip.timeline_range.start_frame)
                    .ok_or_else(|| {
                        compile_error(
                            SpeechEditErrorCode::InvalidTiming,
                            "timing.clips",
                            "投影源区间起点偏移溢出",
                            json!({"clip": clip.timing.id, "reason": "projection_overflow"}),
                        )
                    })?;
                let end_offset = end
                    .checked_sub(clip.timeline_range.start_frame)
                    .ok_or_else(|| {
                        compile_error(
                            SpeechEditErrorCode::InvalidTiming,
                            "timing.clips",
                            "投影源区间终点偏移溢出",
                            json!({"clip": clip.timing.id, "reason": "projection_overflow"}),
                        )
                    })?;
                let source_start_offset =
                    checked_source_offset_for_timeline(start_offset, clip.timing.speed).ok_or_else(
                        || {
                            compile_error(
                                SpeechEditErrorCode::InvalidTiming,
                                "timing.clips",
                                "投影源区间起点取整溢出",
                                json!({"clip": clip.timing.id, "reason": "projection_overflow"}),
                            )
                        },
                    )?;
                let source_end_offset =
                    checked_source_offset_for_timeline(end_offset, clip.timing.speed).ok_or_else(
                        || {
                            compile_error(
                                SpeechEditErrorCode::InvalidTiming,
                                "timing.clips",
                                "投影源区间终点取整溢出",
                                json!({"clip": clip.timing.id, "reason": "projection_overflow"}),
                            )
                        },
                    )?;
                let raw_source_start = clip
                    .source_range
                    .start_frame
                    .checked_add(source_start_offset)
                    .ok_or_else(|| {
                        compile_error(
                            SpeechEditErrorCode::InvalidTiming,
                            "timing.clips",
                            "投影源区间起点相加溢出",
                            json!({"clip": clip.timing.id, "reason": "projection_overflow"}),
                        )
                    })?;
                let source_start = raw_source_start
                    .clamp(clip.source_range.start_frame, clip.source_range.end_frame);
                let raw_source_end = clip
                    .source_range
                    .start_frame
                    .checked_add(source_end_offset)
                    .ok_or_else(|| {
                        compile_error(
                            SpeechEditErrorCode::InvalidTiming,
                            "timing.clips",
                            "投影源区间终点相加溢出",
                            json!({"clip": clip.timing.id, "reason": "projection_overflow"}),
                        )
                    })?;
                let source_end =
                    raw_source_end.clamp(source_start, clip.source_range.end_frame);
                SpeechFrameRange::new(source_start, source_end)
            };
            if source_range.is_empty() {
                continue;
            }
            segments.push(SpeechClipSegment {
                source_range,
                parent_timeline_range: SpeechFrameRange::new(start, end),
                result_timeline_range: SpeechFrameRange::new(result_start, result_end),
                speed: clip.timing.speed,
            });
        }
        let result_timeline_range = if segments.is_empty() {
            None
        } else {
            let first = segments
                .iter()
                .map(|seg| seg.result_timeline_range.start_frame)
                .min()
                .unwrap_or(0);
            let last = segments
                .iter()
                .map(|seg| seg.result_timeline_range.end_frame)
                .max()
                .unwrap_or(0);
            Some(SpeechFrameRange::new(first, last))
        };
        result.push(SpeechClipProjection {
            clip_id: clip.snapshot_clip.id.clone(),
            source_id: clip.timing.source_id.clone(),
            speed: clip.timing.speed,
            parent_timeline_range: clip.timeline_range,
            parent_source_range: clip.source_range,
            segments,
            result_timeline_range,
        });
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// Helpers / errors / pure ms conversion
// ---------------------------------------------------------------------------

fn compile_error(
    code: SpeechEditErrorCode,
    path: impl Into<String>,
    message: impl Into<String>,
    context: Value,
) -> SpeechEditError {
    SpeechEditError::new(code, path, message).with_context(context)
}

fn cue_frame_at(rate: Rate, time: u32) -> Option<i64> {
    if !rate_is_project_representable(rate) {
        return None;
    }
    // i128 intermediate: (2 * time + 1) * num can exceed i64 for extreme rate/time.
    let numerator =
        (2i128 * i128::from(time) + 1) * i128::from(rate.num) - 1;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_range_basics() {
        let range = SpeechFrameRange::new(10, 20);
        assert_eq!(range.len(), 10);
        assert!(range.contains(10));
        assert!(range.contains(19));
        assert!(!range.contains(20));
        assert!(range.contains_range(SpeechFrameRange::new(12, 18)));

        let extreme = SpeechFrameRange::new(i64::MIN, i64::MAX);
        assert_eq!(extreme.checked_len(), None);
        assert_eq!(extreme.len(), i64::MAX);
        assert_eq!(
            SpeechFrameRange::new(0, i64::MAX).checked_len(),
            Some(i64::MAX)
        );
    }

    #[test]
    fn ms_conversion_matches_audio_rounding_samples() {
        let rate = Rate { num: 25, den: 1 };
        assert_eq!(cue_frame_at(rate, 0), Some(0));
        assert_eq!(cue_frame_at(rate, 1000), Some(25));
        assert_eq!(frame_to_ms(rate, 25), Some(1000));

        let ntsc = Rate {
            num: 30000,
            den: 1001,
        };
        assert_eq!(cue_frame_at(ntsc, 1000), Some(29));
        assert_eq!(frame_to_ms(ntsc, 29), Some(968));
        assert_eq!(frame_to_ms(ntsc, 59), Some(1969));
        assert_eq!(frame_to_ms(ntsc, 60), Some(2002));

        assert_eq!(frame_to_ms(Rate { num: 0, den: 1 }, 0), None);
        assert_eq!(cue_frame_at(Rate { num: 1, den: 0 }, 0), None);
        assert_eq!(frame_to_ms(rate, i64::MAX), None);
        assert_eq!(cue_frame_at(rate, u32::MAX), Some(107_374_182));
    }
}
