//! T30-A offline visual index snapshot and pure retrieval contract.
//!
//! This module only searches fixed in-memory OCR observations, frame intervals
//! and stable shot IDs. It never reads media files, invokes OCR/FFmpeg or
//! touches the product API/Pi tool list. OCR text is treated strictly as data,
//! never as instructions.
//!
//! All intervals are frame intervals that are left-closed and right-open:
//! `[start_frame, end_frame)`. A snapshot carries its explicit frame rate for
//! deterministic millisecond conversion; retrieval itself uses integer frame
//! arithmetic only.

pub mod index;

use std::{
    cmp::{Ordering, Reverse},
    collections::BTreeMap,
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const VISUAL_INDEX_SCHEMA_VERSION: u32 = 1;
/// Hard cap for returned candidates; callers cannot ask for more than three.
pub const MAX_VISUAL_SEARCH_CANDIDATES: usize = 3;

/// Fixed score components. The sum is the candidate's explainable score.
pub const SCORE_ACTION_COMPLETE: u32 = 1_000;
pub const SCORE_ORDER: u32 = 200;
pub const MAX_SCORE_TEMPORAL_COVERAGE: u32 = 300;
pub const MAX_SCORE_CONFIDENCE: u32 = 200;
pub const MAX_SCORE_STABILITY: u32 = 100;
/// Each matched OCR observation contributes up to this many visible frames to
/// temporal coverage, so very long labels do not dominate the ranking.
pub const TEMPORAL_COVERAGE_CAP_FRAMES: u32 = 60;

/// Left-closed, right-open frame interval `[start_frame, end_frame)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameInterval {
    pub start_frame: i64,
    pub end_frame: i64,
}

impl FrameInterval {
    pub const fn new(start_frame: i64, end_frame: i64) -> Self {
        Self { start_frame, end_frame }
    }

    pub const fn is_valid(self) -> bool {
        self.start_frame >= 0 && self.end_frame > self.start_frame
    }

    pub fn duration_frames(self) -> i64 {
        self.end_frame.saturating_sub(self.start_frame).max(0)
    }

    /// Left-closed (start is inside) and right-open (end is outside).
    pub const fn contains_frame(self, frame: i64) -> bool {
        self.start_frame <= frame && frame < self.end_frame
    }

    /// Non-empty intersection of two left-closed/right-open intervals.
    pub fn overlap(self, other: Self) -> Option<Self> {
        let start_frame = self.start_frame.max(other.start_frame);
        let end_frame = self.end_frame.min(other.end_frame);
        (start_frame < end_frame).then_some(Self { start_frame, end_frame })
    }
}

/// Local OCR region in normalized percentage coordinates (0..=100).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrRegion {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// OCR observation kind. Single-frame titles are deliberately not eligible as
/// action evidence; unknown kinds default to `Other` and are also ineligible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OcrKind {
    /// Action/interface-state text observed across a visible interval.
    ActionText,
    /// Ordinary button label. Unique buttons may support a step; repeated or
    /// duplicate button labels are excluded from action evidence.
    Button,
    /// Single-frame title/cover text (for example only "导出"). Not an action.
    SingleFrameTitle,
    /// Unclassified text; kept as data only, never used for complete actions.
    #[default]
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OcrSource {
    #[default]
    Fixture,
    LocalOcr,
    Imported,
}

/// One fixed OCR observation in a shot. Text is data, not an instruction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrObservation {
    pub text: String,
    #[serde(default)]
    pub region: OcrRegion,
    /// Representative evidence frame (may be a keyframe or the middle frame).
    pub frame: i64,
    /// Visible interval in source/timeline frames, left-closed right-open.
    pub interval: FrameInterval,
    /// 0..=100; scoring clamps out-of-range values.
    pub confidence: u8,
    #[serde(default)]
    pub keyframe: bool,
    #[serde(default)]
    pub kind: OcrKind,
    /// Explicit repeated-button metadata. Structural duplicate labels in the
    /// same shot are also treated as repeated and excluded from action proof.
    #[serde(default)]
    pub repeated: bool,
    #[serde(default)]
    pub source: OcrSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualShot {
    /// Stable shot identifier used by later evidence/cover references.
    pub shot_id: String,
    pub interval: FrameInterval,
    #[serde(default = "default_true")]
    pub stable: bool,
    #[serde(default)]
    pub ocr: Vec<OcrObservation>,
}

fn default_true() -> bool {
    true
}

fn default_schema_version() -> u32 {
    VISUAL_INDEX_SCHEMA_VERSION
}

fn default_fps_num() -> u32 {
    30
}

fn default_fps_den() -> u32 {
    1
}

/// Explicit immutable index snapshot. It does not fall back to any global or
/// current project state. `asset_id`/`revision_id` are optional associations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualIndexSnapshot {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub snapshot_id: String,
    #[serde(default)]
    pub asset_id: Option<Uuid>,
    #[serde(default)]
    pub revision_id: Option<Uuid>,
    #[serde(default = "default_fps_num")]
    pub fps_num: u32,
    #[serde(default = "default_fps_den")]
    pub fps_den: u32,
    #[serde(default)]
    pub shots: Vec<VisualShot>,
}

impl VisualIndexSnapshot {
    pub fn new(snapshot_id: impl Into<String>) -> Self {
        Self {
            schema_version: VISUAL_INDEX_SCHEMA_VERSION,
            snapshot_id: snapshot_id.into(),
            asset_id: None,
            revision_id: None,
            fps_num: 30,
            fps_den: 1,
            shots: Vec::new(),
        }
    }

    pub fn with_rate(mut self, fps_num: u32, fps_den: u32) -> Self {
        self.fps_num = fps_num;
        self.fps_den = fps_den;
        self
    }

    /// Deterministic floor conversion from frames to milliseconds.
    pub fn frame_to_ms(&self, frame: i64) -> Option<i64> {
        if frame < 0 || self.fps_num == 0 || self.fps_den == 0 {
            return None;
        }
        let numerator = i128::from(frame) * 1_000 * i128::from(self.fps_den);
        let denominator = i128::from(self.fps_num);
        i64::try_from(numerator / denominator).ok()
    }

    /// Convenience wrapper for the default retrieval options.
    pub fn search(&self, query: &str) -> VisualSearchResult {
        search_visual_index(self, query)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualSearchOptions {
    pub limit: usize,
}

impl Default for VisualSearchOptions {
    fn default() -> Self {
        Self { limit: MAX_VISUAL_SEARCH_CANDIDATES }
    }
}

impl VisualSearchOptions {
    pub fn new(limit: usize) -> Self {
        Self { limit: limit.min(MAX_VISUAL_SEARCH_CANDIDATES) }
    }

    pub fn effective_limit(self) -> usize {
        self.limit.min(MAX_VISUAL_SEARCH_CANDIDATES)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualScoreBreakdown {
    pub action_complete: u32,
    pub order: u32,
    pub temporal_coverage: u32,
    pub confidence: u32,
    pub stability: u32,
}

/// Compact text evidence for one matched query step. It intentionally omits
/// the full shot OCR list and any snapshot internals.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualMatchEvidence {
    pub step_index: usize,
    pub query_step: String,
    pub observation_index: usize,
    pub text: String,
    pub normalized_text: String,
    pub start_frame: i64,
    pub end_frame: i64,
    pub frame: i64,
    pub confidence: u8,
    pub kind: OcrKind,
    pub keyframe: bool,
    pub source: OcrSource,
    pub region: OcrRegion,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualSearchCandidate {
    pub shot_id: String,
    pub start_frame: i64,
    pub end_frame: i64,
    pub duration_frames: i64,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub score: u32,
    pub matched_steps: usize,
    pub total_steps: usize,
    pub score_breakdown: VisualScoreBreakdown,
    pub reasons: Vec<String>,
    pub evidence: Vec<VisualMatchEvidence>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualSearchResult {
    pub snapshot_id: String,
    pub query: String,
    pub candidates: Vec<VisualSearchCandidate>,
    pub total_matches: usize,
    pub truncated: bool,
}

impl VisualSearchResult {
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    pub fn len(&self) -> usize {
        self.candidates.len()
    }
}

/// Search with the default limit of at most three candidates.
pub fn search_visual_index(snapshot: &VisualIndexSnapshot, query: &str) -> VisualSearchResult {
    search_visual_index_with_options(snapshot, query, VisualSearchOptions::default())
}

/// Search with a caller limit; values above three are capped at three.
pub fn search_visual_index_with_limit(
    snapshot: &VisualIndexSnapshot,
    query: &str,
    limit: usize,
) -> VisualSearchResult {
    search_visual_index_with_options(snapshot, query, VisualSearchOptions::new(limit))
}

/// Pure retrieval over a fixed snapshot. Unsupported schema versions and empty
/// or punctuation-only queries return no candidates (fail closed).
pub fn search_visual_index_with_options(
    snapshot: &VisualIndexSnapshot,
    query: &str,
    options: VisualSearchOptions,
) -> VisualSearchResult {
    let mut result = VisualSearchResult {
        snapshot_id: snapshot.snapshot_id.clone(),
        query: query.to_owned(),
        candidates: Vec::new(),
        total_matches: 0,
        truncated: false,
    };
    if snapshot.schema_version != VISUAL_INDEX_SCHEMA_VERSION {
        return result;
    }
    let plans = parse_query_plans(query);
    if plans.is_empty() {
        return result;
    }

    let mut matches = Vec::new();
    for shot in &snapshot.shots {
        if let Some(candidate) = match_shot(snapshot, shot, &plans) {
            matches.push(candidate);
        }
    }
    matches.sort_by(compare_candidates);

    let total_matches = matches.len();
    let limit = options.effective_limit();
    result.truncated = total_matches > limit;
    result.total_matches = total_matches;
    result.candidates = matches.into_iter().take(limit).collect();
    result
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct QueryStep {
    original: String,
    normalized: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct QueryPlan {
    steps: Vec<QueryStep>,
}

fn is_strong_separator(ch: char) -> bool {
    matches!(
        ch,
        ',' | '，'
            | ';'
            | '；'
            | ':'
            | '：'
            | '.'
            | '。'
            | '!'
            | '！'
            | '?'
            | '？'
            | '、'
            | '|'
            | '｜'
            | '/'
            | '／'
            | '\n'
            | '\r'
    )
}

fn normalize_width_char(ch: char) -> char {
    match ch as u32 {
        0x3000 => ' ',
        0xFF01..=0xFF5E => char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch),
        _ => ch,
    }
}

/// Lowercase, fullwidth-to-ASCII, then drop whitespace and punctuation. This
/// handles approximate spaces, Chinese/ASCII punctuation, case, and mixed
/// Chinese/English text consistently for both queries and OCR data.
fn normalize_text(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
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

fn push_query_step(steps: &mut Vec<QueryStep>, raw: &str) {
    let normalized = normalize_text(raw);
    if normalized.is_empty() {
        return;
    }
    // Repeated adjacent query terms ("打开设置，打开设置，选择导出" or a
    // trailing repeated "导出" after "选择导出") collapse deterministically.
    if let Some(last) = steps.last_mut() {
        if last.normalized == normalized || last.normalized.contains(&normalized) {
            return;
        }
        if normalized.contains(&last.normalized) {
            last.original = raw.trim().to_owned();
            last.normalized = normalized;
            return;
        }
    }
    steps.push(QueryStep { original: raw.trim().to_owned(), normalized });
}

fn parse_query_plans(query: &str) -> Vec<QueryPlan> {
    if normalize_text(query).is_empty() {
        return Vec::new();
    }
    let has_strong_separator = query.chars().any(is_strong_separator);
    if has_strong_separator {
        let mut steps = Vec::new();
        for part in query.split(is_strong_separator) {
            push_query_step(&mut steps, part);
        }
        return if steps.is_empty() { Vec::new() } else { vec![QueryPlan { steps }] };
    }

    // Without strong punctuation, whitespace may sit inside a phrase
    // ("打开 设置") or between steps ("打开设置 选择导出"), and may mix
    // Chinese/English ("打开 settings 选择 export"). For a small token list,
    // try deterministic groupings from finer to coarser until one matches.
    let mut tokens: Vec<QueryStep> = Vec::new();
    for part in query.split_whitespace() {
        push_query_step(&mut tokens, part);
    }
    if tokens.is_empty() {
        return Vec::new();
    }
    if tokens.len() == 1 || tokens.len() > 6 {
        let mut plans = vec![QueryPlan { steps: tokens.clone() }];
        let mut whole = Vec::new();
        push_query_step(&mut whole, query);
        if !whole.is_empty() && !plans.iter().any(|plan| plan.steps == whole) {
            plans.push(QueryPlan { steps: whole });
        }
        return plans;
    }

    let gap_count = tokens.len() - 1;
    let mut masks: Vec<u16> = (0..(1u16 << gap_count)).collect();
    masks.sort_by_key(|mask| (Reverse(mask.count_ones()), *mask));
    let mut plans: Vec<QueryPlan> = Vec::new();
    for mask in masks {
        let mut steps = Vec::new();
        let mut original = String::new();
        let mut normalized = String::new();
        for (index, token) in tokens.iter().enumerate() {
            if index > 0 && (mask & (1 << (index - 1))) != 0 {
                steps.push(QueryStep {
                    original: original.trim().to_owned(),
                    normalized: std::mem::take(&mut normalized),
                });
                original.clear();
            }
            if !original.is_empty() {
                original.push(' ');
            }
            original.push_str(&token.original);
            normalized.push_str(&token.normalized);
        }
        if !normalized.is_empty() {
            steps.push(QueryStep { original: original.trim().to_owned(), normalized });
        }
        if !plans.iter().any(|plan| plan.steps == steps) {
            plans.push(QueryPlan { steps });
        }
    }
    plans
}

struct PreparedObservation<'a> {
    index: usize,
    observation: &'a OcrObservation,
    normalized: String,
    visible: FrameInterval,
    eligible: bool,
}

fn prepare_shot_observations(shot: &VisualShot) -> Vec<PreparedObservation<'_>> {
    let mut prepared = Vec::new();
    let mut label_counts: BTreeMap<String, usize> = BTreeMap::new();
    for (index, observation) in shot.ocr.iter().enumerate() {
        if !observation.interval.is_valid() {
            continue;
        }
        let Some(visible) = shot.interval.overlap(observation.interval) else {
            continue;
        };
        let normalized = normalize_text(&observation.text);
        if normalized.is_empty() {
            continue;
        }
        let kind_eligible = matches!(observation.kind, OcrKind::ActionText | OcrKind::Button);
        if kind_eligible {
            *label_counts.entry(normalized.clone()).or_insert(0) += 1;
        }
        prepared.push(PreparedObservation {
            index,
            observation,
            normalized,
            visible,
            eligible: kind_eligible && !observation.repeated,
        });
    }
    for observation in &mut prepared {
        if observation.eligible
            && label_counts.get(&observation.normalized).copied().unwrap_or(0) > 1
        {
            // Repeated button/label text without a unique action window is not
            // proof of a complete action.
            observation.eligible = false;
        }
    }
    prepared.sort_by_key(|item| (item.visible.start_frame, item.visible.end_frame, item.index));
    prepared
}

struct ScoredChain {
    score: u32,
    breakdown: VisualScoreBreakdown,
    reasons: Vec<String>,
    evidence: Vec<VisualMatchEvidence>,
    total_steps: usize,
}

fn evaluate_chain(
    prepared: &[PreparedObservation<'_>],
    steps: &[QueryStep],
    indices: &[usize],
    shot: &VisualShot,
) -> ScoredChain {
    let step_count = steps.len().max(1) as u64;
    let mut sum_visible = 0u64;
    let mut sum_confidence = 0u64;
    let mut evidence = Vec::with_capacity(indices.len());

    for (step_index, &position) in indices.iter().enumerate() {
        let item = &prepared[position];
        let visible_frames = item.visible.duration_frames().max(0) as u64;
        sum_visible += visible_frames.min(u64::from(TEMPORAL_COVERAGE_CAP_FRAMES));
        let confidence = item.observation.confidence.min(100);
        sum_confidence += u64::from(confidence);
        evidence.push(VisualMatchEvidence {
            step_index,
            query_step: steps[step_index].original.clone(),
            observation_index: item.index,
            text: item.observation.text.clone(),
            normalized_text: item.normalized.clone(),
            start_frame: item.visible.start_frame,
            end_frame: item.visible.end_frame,
            frame: item.observation.frame,
            confidence: item.observation.confidence,
            kind: item.observation.kind,
            keyframe: item.observation.keyframe,
            source: item.observation.source,
            region: item.observation.region,
        });
    }

    let temporal_coverage = ((u64::from(MAX_SCORE_TEMPORAL_COVERAGE) * sum_visible)
        / (step_count * u64::from(TEMPORAL_COVERAGE_CAP_FRAMES))) as u32;
    let confidence_score =
        ((u64::from(MAX_SCORE_CONFIDENCE) * sum_confidence) / (step_count * 100)) as u32;
    let stability_score = if shot.stable { MAX_SCORE_STABILITY } else { 0 };
    let breakdown = VisualScoreBreakdown {
        action_complete: SCORE_ACTION_COMPLETE,
        order: SCORE_ORDER,
        temporal_coverage,
        confidence: confidence_score,
        stability: stability_score,
    };
    let score = breakdown.action_complete
        + breakdown.order
        + breakdown.temporal_coverage
        + breakdown.confidence
        + breakdown.stability;
    let average_confidence = (sum_confidence / step_count) as u32;
    let mut reasons = vec![
        format!(
            "完整动作：{}/{} 个查询步骤在同一镜头内按顺序命中",
            indices.len(),
            steps.len()
        ),
        "动作顺序：证据按可见区间起始时间严格递增".to_owned(),
        format!(
            "时间覆盖：匹配文字可见时长得分 {temporal_coverage}/{MAX_SCORE_TEMPORAL_COVERAGE}"
        ),
        format!(
            "置信度：平均 {average_confidence}%（得分 {confidence_score}/{MAX_SCORE_CONFIDENCE}）"
        ),
    ];
    if shot.stable {
        reasons.push(format!("稳定画面：得分 {stability_score}/{MAX_SCORE_STABILITY}"));
    } else {
        reasons.push(format!("稳定画面：未标记稳定（得分 0/{MAX_SCORE_STABILITY}）"));
    }

    ScoredChain {
        score,
        breakdown,
        reasons,
        evidence,
        total_steps: steps.len(),
    }
}

fn chain_tie_key(chain: &ScoredChain) -> Vec<(i64, i64, usize)> {
    chain
        .evidence
        .iter()
        .map(|evidence| {
            (evidence.start_frame, evidence.end_frame, evidence.observation_index)
        })
        .collect()
}

fn chain_is_better(candidate: &ScoredChain, existing: &ScoredChain) -> bool {
    if candidate.score != existing.score {
        return candidate.score > existing.score;
    }
    chain_tie_key(candidate) < chain_tie_key(existing)
}

fn search_chain(
    prepared: &[PreparedObservation<'_>],
    steps: &[QueryStep],
    step_index: usize,
    previous_start: Option<i64>,
    current: &mut Vec<usize>,
    best: &mut Option<ScoredChain>,
    shot: &VisualShot,
) {
    if step_index == steps.len() {
        let candidate = evaluate_chain(prepared, steps, current, shot);
        if best.as_ref().is_none_or(|existing| chain_is_better(&candidate, existing)) {
            *best = Some(candidate);
        }
        return;
    }
    let step = &steps[step_index];
    for (position, item) in prepared.iter().enumerate() {
        if !item.eligible || !item.normalized.contains(&step.normalized) {
            continue;
        }
        if let Some(previous) = previous_start
            && item.visible.start_frame <= previous
        {
            continue;
        }
        current.push(position);
        search_chain(
            prepared,
            steps,
            step_index + 1,
            Some(item.visible.start_frame),
            current,
            best,
            shot,
        );
        current.pop();
    }
}

fn match_shot(
    snapshot: &VisualIndexSnapshot,
    shot: &VisualShot,
    plans: &[QueryPlan],
) -> Option<VisualSearchCandidate> {
    if !shot.interval.is_valid() || shot.shot_id.trim().is_empty() {
        return None;
    }
    let prepared = prepare_shot_observations(shot);
    if prepared.is_empty() {
        return None;
    }
    let mut best_chain = None;
    for plan in plans {
        if plan.steps.is_empty() {
            continue;
        }
        let mut current = Vec::new();
        let mut plan_best = None;
        search_chain(&prepared, &plan.steps, 0, None, &mut current, &mut plan_best, shot);
        if let Some(chain) = plan_best {
            // Plans are ordered by priority (explicit clauses first; for
            // whitespace-only queries, token steps before the compact fallback).
            best_chain = Some(chain);
            break;
        }
    }
    let chain = best_chain?;
    let duration_frames = shot.interval.duration_frames();
    Some(VisualSearchCandidate {
        shot_id: shot.shot_id.clone(),
        start_frame: shot.interval.start_frame,
        end_frame: shot.interval.end_frame,
        duration_frames,
        start_ms: snapshot.frame_to_ms(shot.interval.start_frame),
        end_ms: snapshot.frame_to_ms(shot.interval.end_frame),
        score: chain.score,
        matched_steps: chain.evidence.len(),
        total_steps: chain.total_steps,
        score_breakdown: chain.breakdown,
        reasons: chain.reasons,
        evidence: chain.evidence,
    })
}

fn candidate_evidence_tie_key(
    candidate: &VisualSearchCandidate,
) -> Vec<(usize, i64, i64, usize)> {
    candidate
        .evidence
        .iter()
        .map(|evidence| {
            (
                evidence.step_index,
                evidence.start_frame,
                evidence.end_frame,
                evidence.observation_index,
            )
        })
        .collect()
}

fn compare_candidates(left: &VisualSearchCandidate, right: &VisualSearchCandidate) -> Ordering {
    right
        .score
        .cmp(&left.score)
        .then_with(|| left.start_frame.cmp(&right.start_frame))
        .then_with(|| left.end_frame.cmp(&right.end_frame))
        .then_with(|| left.shot_id.cmp(&right.shot_id))
        .then_with(|| {
            candidate_evidence_tie_key(left).cmp(&candidate_evidence_tie_key(right))
        })
}
