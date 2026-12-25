//! T13-B：中文口播三种节奏策略纯规划层集成测试。
//!
//! 全部使用离线固定 fixture；不读取真实转写/音频模型/工程存储，不执行编辑、
//! 不提交请求。覆盖三策略差异、说话人局部停顿分布、安全窗口/余量/变速边界
//! 校准、复用片段与变速实例、锁定/保护区/演示/保护词、跨剪点字幕/叠画/音频
//! 锚点投影、缺失分布回退、稳定 JSON/文本与结构化错误。

use std::collections::HashMap;

use cutline::speech::{
    SPEECH_RHYTHM_SCHEMA_V1, SpeechAnchorKind, SpeechCandidateDecision, SpeechCandidateErrorCode,
    SpeechCandidateInput, SpeechCandidateKind, SpeechFrameRange, SpeechRhythmDecision,
    SpeechRhythmDecisionKind, SpeechRhythmError, SpeechRhythmErrorCode, SpeechRhythmInput,
    SpeechRhythmMode, SpeechRhythmPlan, SpeechRhythmPolicy, SpeechRhythmReasonCode,
    SpeechRhythmSummary, SpeechTimelineAnchor, SpeechTimingSnapshot, generate_speech_candidates,
    generate_speech_rhythm_plan,
};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// Offline fixture builders
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct WordSpec {
    id: &'static str,
    text: &'static str,
    start: i64,
    end: i64,
    conf: Option<f32>,
    roles: Vec<&'static str>,
    locked: bool,
    protected: bool,
    delete_hint: Option<bool>,
    keep_hint: Option<bool>,
}

impl WordSpec {
    fn new(id: &'static str, text: &'static str, start: i64, end: i64) -> Self {
        Self {
            id,
            text,
            start,
            end,
            conf: None,
            roles: Vec::new(),
            locked: false,
            protected: false,
            delete_hint: None,
            keep_hint: None,
        }
    }
    fn conf(mut self, value: f32) -> Self {
        self.conf = Some(value);
        self
    }
}

#[derive(Clone)]
struct SentenceSpec {
    id: &'static str,
    words: Vec<WordSpec>,
    locked: bool,
    protected: bool,
}

impl SentenceSpec {
    fn new(id: &'static str, words: Vec<WordSpec>) -> Self {
        Self {
            id,
            words,
            locked: false,
            protected: false,
        }
    }
    fn locked(mut self) -> Self {
        self.locked = true;
        self
    }
}

#[derive(Clone)]
struct ClipSpec {
    id: &'static str,
    source_id: &'static str,
    source_in: i64,
    source_out: i64,
    speed: f32,
    sentences: Vec<SentenceSpec>,
    locked: bool,
    protected: bool,
}

impl ClipSpec {
    fn new(
        id: &'static str,
        source_id: &'static str,
        source_in: i64,
        source_out: i64,
        speed: f32,
        sentences: Vec<SentenceSpec>,
    ) -> Self {
        Self {
            id,
            source_id,
            source_in,
            source_out,
            speed,
            sentences,
            locked: false,
            protected: false,
        }
    }
    fn locked(mut self) -> Self {
        self.locked = true;
        self
    }
}

#[derive(Clone)]
struct PauseSpec {
    id: &'static str,
    clip_id: &'static str,
    source_start: i64,
    source_end: i64,
    conf: f32,
    protected: bool,
    demo: bool,
    sentence_id: Option<&'static str>,
}

impl PauseSpec {
    fn new(
        id: &'static str,
        clip_id: &'static str,
        source_start: i64,
        source_end: i64,
        sentence_id: &'static str,
    ) -> Self {
        Self {
            id,
            clip_id,
            source_start,
            source_end,
            conf: 0.95,
            protected: false,
            demo: false,
            sentence_id: Some(sentence_id),
        }
    }
}

#[derive(Clone)]
struct JoinSpec {
    id: &'static str,
    left_source: &'static str,
    right_source: &'static str,
    timeline_frame: i64,
    left_source_frame: i64,
    right_source_frame: i64,
    recoverable_start: i64,
    recoverable_end: i64,
    locked: bool,
    protected: bool,
}

impl JoinSpec {
    fn new(
        id: &'static str,
        source: &'static str,
        timeline_frame: i64,
        left_source_frame: i64,
        right_source_frame: i64,
        recoverable_start: i64,
        recoverable_end: i64,
    ) -> Self {
        Self {
            id,
            left_source: source,
            right_source: source,
            timeline_frame,
            left_source_frame,
            right_source_frame,
            recoverable_start,
            recoverable_end,
            locked: false,
            protected: false,
        }
    }
    fn locked(mut self) -> Self {
        self.locked = true;
        self
    }
}

struct Fixture {
    clips: Vec<ClipSpec>,
    pauses: Vec<PauseSpec>,
    joins: Vec<JoinSpec>,
    demo_ranges: Vec<(&'static str, i64, i64)>,
    protected_ranges: Vec<Value>,
    rate: (u32, u32),
}

impl Fixture {
    fn new(clips: Vec<ClipSpec>, pauses: Vec<PauseSpec>) -> Self {
        Self {
            clips,
            pauses,
            joins: Vec::new(),
            demo_ranges: Vec::new(),
            protected_ranges: Vec::new(),
            rate: (25, 1),
        }
    }
    fn rate(mut self, num: u32, den: u32) -> Self {
        self.rate = (num, den);
        self
    }
    fn join(mut self, join: JoinSpec) -> Self {
        self.joins.push(join);
        self
    }
    fn demo_range(mut self, id: &'static str, start: i64, end: i64) -> Self {
        self.demo_ranges.push((id, start, end));
        self
    }
    fn protected_range(mut self, value: Value) -> Self {
        self.protected_ranges.push(value);
        self
    }
}

fn round_ratio_source_to_timeline(offset: i64, speed: f32) -> i64 {
    if (speed - 1.0).abs() < 1e-4 {
        offset
    } else {
        (offset as f64 / f64::from(speed)).round() as i64
    }
}

fn clip_timeline_len(source_len: i64, speed: f32) -> i64 {
    if (speed - 1.0).abs() < 1e-4 {
        source_len
    } else {
        ((source_len as f64 / f64::from(speed)).round() as i64).max(1)
    }
}

fn word_json(word: &WordSpec) -> Value {
    let mut object = json!({"id": word.id, "text": word.text});
    if let Some(conf) = word.conf {
        object["confidence"] = json!(conf);
    }
    if !word.roles.is_empty() {
        object["roles"] = json!(word.roles);
    }
    if let Some(delete_hint) = word.delete_hint {
        object["delete_hint"] = json!(delete_hint);
    }
    if let Some(keep_hint) = word.keep_hint {
        object["keep_hint"] = json!(keep_hint);
    }
    object
}

fn candidate_json(fixture: &Fixture) -> Value {
    let mut clip_meta: HashMap<&'static str, (i64, i64)> = HashMap::new();
    let mut cursor = 0i64;
    for clip in &fixture.clips {
        let len = clip_timeline_len(clip.source_out - clip.source_in, clip.speed);
        clip_meta.insert(clip.id, (cursor, cursor + len));
        cursor += len;
    }

    let mut snapshot_clips = Vec::new();
    let mut timing_clips = Vec::new();
    let mut text_entries = Vec::new();
    for clip in &fixture.clips {
        let (timeline_start, timeline_end) = clip_meta[clip.id];
        let mut snapshot_sentences = Vec::new();
        let mut timing_sentences = Vec::new();
        for sentence in &clip.sentences {
            let mut snapshot_words = Vec::new();
            let mut timing_words = Vec::new();
            for word in &sentence.words {
                let mut snapshot_word = json!({"id": word.id});
                if word.locked {
                    snapshot_word["locked"] = json!(true);
                }
                if word.protected {
                    snapshot_word["protected"] = json!(true);
                }
                snapshot_words.push(snapshot_word);
                let start_offset =
                    round_ratio_source_to_timeline(word.start - clip.source_in, clip.speed);
                let end_offset =
                    round_ratio_source_to_timeline(word.end - clip.source_in, clip.speed);
                timing_words.push(json!({
                    "id": word.id,
                    "source_start_frame": word.start,
                    "source_end_frame": word.end,
                    "timeline_start_frame": timeline_start + start_offset,
                    "timeline_end_frame": timeline_start + end_offset,
                }));
                text_entries.push(word_json(word));
            }
            let mut snapshot_sentence = json!({"id": sentence.id, "words": snapshot_words});
            if sentence.locked {
                snapshot_sentence["locked"] = json!(true);
            }
            if sentence.protected {
                snapshot_sentence["protected"] = json!(true);
            }
            snapshot_sentences.push(snapshot_sentence);
            timing_sentences.push(json!({"id": sentence.id, "words": timing_words}));
        }
        let mut snapshot_clip = json!({"id": clip.id, "sentences": snapshot_sentences});
        if clip.locked {
            snapshot_clip["locked"] = json!(true);
        }
        if clip.protected {
            snapshot_clip["protected"] = json!(true);
        }
        snapshot_clips.push(snapshot_clip);
        timing_clips.push(json!({
            "id": clip.id,
            "source_id": clip.source_id,
            "source_in_frame": clip.source_in,
            "source_out_frame": clip.source_out,
            "speed": clip.speed,
            "timeline_start_frame": timeline_start,
            "timeline_end_frame": timeline_end,
            "sentences": timing_sentences,
        }));
    }

    let mut pauses = Vec::new();
    for pause in &fixture.pauses {
        let clip = fixture
            .clips
            .iter()
            .find(|clip| clip.id == pause.clip_id)
            .expect("pause clip exists in fixture");
        let (timeline_start, _) = clip_meta[clip.id];
        let timeline_pause_start = timeline_start
            + round_ratio_source_to_timeline(pause.source_start - clip.source_in, clip.speed);
        let timeline_pause_end = timeline_start
            + round_ratio_source_to_timeline(pause.source_end - clip.source_in, clip.speed);
        let mut object = json!({
            "id": pause.id,
            "timeline_start_frame": timeline_pause_start,
            "timeline_end_frame": timeline_pause_end,
            "source_start_frame": pause.source_start,
            "source_end_frame": pause.source_end,
            "confidence": pause.conf,
        });
        if pause.protected {
            object["protected"] = json!(true);
        }
        if pause.demo {
            object["demo"] = json!(true);
        }
        if let Some(sentence_id) = pause.sentence_id {
            object["sentence_id"] = json!(sentence_id);
        }
        pauses.push(object);
    }

    let mut snapshot_joins = Vec::new();
    let mut timing_joins = Vec::new();
    for join in &fixture.joins {
        let mut snapshot_join = json!({
            "id": join.id,
            "left_source": join.left_source,
            "right_source": join.right_source,
            "breath_available": true,
            "state": "available",
        });
        if join.locked {
            snapshot_join["locked"] = json!(true);
        }
        if join.protected {
            snapshot_join["protected"] = json!(true);
        }
        snapshot_joins.push(snapshot_join);
        timing_joins.push(json!({
            "id": join.id,
            "timeline_frame": join.timeline_frame,
            "left_source_frame": join.left_source_frame,
            "right_source_frame": join.right_source_frame,
            "recoverable_source_start_frame": join.recoverable_start,
            "recoverable_source_end_frame": join.recoverable_end,
            "restore_speed": 1.0,
        }));
    }

    let demo_ranges: Vec<Value> = fixture
        .demo_ranges
        .iter()
        .map(|(id, start, end)| {
            json!({
                "id": id,
                "timeline_start_frame": start,
                "timeline_end_frame": end,
            })
        })
        .collect();

    json!({
        "snapshot": {
            "snapshot_id": "idx1",
            "project_id": "p1",
            "revision_id": "v1",
            "clips": snapshot_clips,
            "joins": snapshot_joins,
            "shots": [],
        },
        "timing": {
            "snapshot_id": "idx1",
            "project_id": "p1",
            "revision_id": "v1",
            "current_revision_id": "v1",
            "rate": {"num": fixture.rate.0, "den": fixture.rate.1},
            "clips": timing_clips,
            "joins": timing_joins,
            "shots": [],
        },
        "words": text_entries,
        "pauses": pauses,
        "recording_demo_ranges": demo_ranges,
        "protected_ranges": fixture.protected_ranges,
    })
}

fn speaker_json(
    id: &str,
    sentences: &[&str],
    median: i64,
    p90: i64,
    min_breath: i64,
) -> Value {
    json!({
        "speaker_id": id,
        "sentence_ids": sentences,
        "median_pause_frames": median,
        "p90_pause_frames": p90,
        "min_breath_frames": min_breath,
    })
}

fn fast_speaker(sentences: &[&str]) -> Value {
    speaker_json("fast", sentences, 4, 8, 2)
}

fn slow_speaker(sentences: &[&str]) -> Value {
    speaker_json("slow", sentences, 12, 20, 6)
}

fn rhythm_input_value(
    fixture: &Fixture,
    mode: &str,
    speakers: Value,
    contexts: Value,
    policy: Option<Value>,
    anchors: Value,
) -> Value {
    let mut candidate = candidate_json(fixture);
    candidate["mode"] = json!(mode);
    json!({
        "candidate_input": candidate,
        "speakers": speakers,
        "pause_contexts": contexts,
        "policy": policy.unwrap_or_else(|| json!({})),
        "anchors": anchors,
    })
}

fn try_plan(value: &Value) -> Result<SpeechRhythmPlan, SpeechRhythmError> {
    let input: SpeechRhythmInput = serde_json::from_value(value.clone())
        .expect("rhythm input fixture must deserialize");
    generate_speech_rhythm_plan(&input)
}

fn plan(
    fixture: &Fixture,
    mode: &str,
    speakers: Value,
    contexts: Value,
) -> SpeechRhythmPlan {
    let value = rhythm_input_value(fixture, mode, speakers, contexts, None, json!([]));
    try_plan(&value).expect("rhythm plan must succeed")
}

fn decision<'a>(plan: &'a SpeechRhythmPlan, pause_id: &str) -> &'a SpeechRhythmDecision {
    plan.decisions
        .iter()
        .find(|decision| decision.pause_id == pause_id)
        .unwrap_or_else(|| panic!("missing decision for {pause_id}; all={:#?}", plan.decisions))
}

fn assert_preserved(decision: &SpeechRhythmDecision) {
    assert!(
        !decision.executable,
        "preserved decision must not be executable"
    );
    assert!(decision.safe_window.is_none());
    assert_eq!(decision.removed_frames, 0);
    assert_eq!(decision.removed_timeline_range, None);
    assert_eq!(decision.removed_source_range, None);
    assert_eq!(decision.target_keep_frames, decision.original_keep_frames);
    assert_eq!(
        decision.remaining_timeline_ranges,
        vec![decision.timeline_range]
    );
    assert_eq!(decision.kept_head_frames, 0);
    assert_eq!(decision.kept_tail_frames, 0);
    assert!(!decision.calibrated);
    assert_eq!(decision.target_keep_ratio, Some(1.0));
}

fn assert_trim_bounds(decision: &SpeechRhythmDecision) {
    assert_eq!(decision.decision, SpeechRhythmDecisionKind::Trim);
    assert!(decision.executable && !decision.review_required);
    let window = decision
        .safe_window
        .as_ref()
        .expect("trim decision must carry safe window");
    assert!(window.executable && window.roundtrip_exact && !window.zero_margin);
    assert_eq!(window.clip_id, decision.clip_id);
    assert_eq!(window.source_id, decision.source_id);
    assert_eq!(decision.removed_timeline_range, Some(window.timeline_range));
    assert_eq!(decision.removed_source_range, Some(window.source_range));
    assert_eq!(decision.removed_frames, window.timeline_range.len());
    assert_eq!(
        decision.removed_frames,
        decision.timeline_range.len() - decision.target_keep_frames
    );
    assert!(
        window.timeline_range.start_frame
            >= decision.timeline_range.start_frame + decision.head_margin_frames
    );
    assert!(
        window.timeline_range.end_frame
            <= decision.timeline_range.end_frame - decision.tail_margin_frames
    );
    assert!(window.source_range.start_frame >= decision.source_range.start_frame);
    assert!(window.source_range.end_frame <= decision.source_range.end_frame);
    assert_eq!(
        decision.kept_head_frames,
        window.timeline_range.start_frame - decision.timeline_range.start_frame
    );
    assert_eq!(
        decision.kept_tail_frames,
        decision.timeline_range.end_frame - window.timeline_range.end_frame
    );
    assert_eq!(
        decision
            .remaining_timeline_ranges
            .iter()
            .map(|range| range.len())
            .sum::<i64>(),
        decision.target_keep_frames
    );
    assert!(decision.reason_codes.iter().any(|reason| matches!(
        reason,
        SpeechRhythmReasonCode::NaturalRedundantPauseTrim
            | SpeechRhythmReasonCode::TightPauseTrim
            | SpeechRhythmReasonCode::PreserveExtremeTrim
    )));
}

fn assert_execution_placeholders(summary: &SpeechRhythmSummary) {
    assert!(!summary.execution_performed);
    assert_eq!(summary.executed_edits, 0);
    assert_eq!(summary.swallowed_words, 0);
    assert_eq!(summary.restored_pauses, 0);
    assert_eq!(summary.candidate_to_execution_deviation, 0);
    assert_eq!(summary.protected_set_false_deletes, 0);
    assert_eq!(summary.protected_pause_false_trims, 0);
    assert_eq!(summary.cross_clip_trims, 0);
    assert_eq!(summary.cross_seam_trims, 0);
}

// ---------------------------------------------------------------------------
// 1. Three strategies differ under speaker-local pause distributions
// ---------------------------------------------------------------------------

#[test]
fn three_strategies_differ_with_speaker_local_pause_distributions() {
    let clip = ClipSpec::new(
        "c1",
        "assetA",
        0,
        240,
        1.0,
        vec![
            SentenceSpec::new(
                "s1",
                vec![
                    WordSpec::new("w1", "先", 0, 5),
                    WordSpec::new("w2", "说", 200, 205),
                ],
            ),
            SentenceSpec::new(
                "s2",
                vec![
                    WordSpec::new("w3", "慢", 5, 10),
                    WordSpec::new("w4", "讲", 210, 215),
                ],
            ),
        ],
    );
    let fixture = Fixture::new(
        vec![clip],
        vec![
            PauseSpec::new("p_fast_mid", "c1", 20, 30, "s1"),
            PauseSpec::new("p_slow_mid", "c1", 50, 60, "s2"),
            PauseSpec::new("p_fast_long", "c1", 80, 112, "s1"),
            PauseSpec::new("p_slow_long", "c1", 130, 160, "s2"),
        ],
    );
    let speakers = json!([fast_speaker(&["s1"]), slow_speaker(&["s2"])]);

    // Natural: only pauses above local P90 are compressed toward the median band.
    let natural = plan(&fixture, "natural", speakers.clone(), json!([]));
    assert_eq!(natural.strategy, SpeechRhythmMode::Natural);
    assert_eq!(natural.schema_version, SPEECH_RHYTHM_SCHEMA_V1);
    let fast_mid = decision(&natural, "p_fast_mid");
    assert_trim_bounds(fast_mid);
    assert_eq!(fast_mid.clip_id, "c1");
    assert_eq!(fast_mid.speaker_id.as_deref(), Some("fast"));
    assert_eq!(fast_mid.speaker_median_pause_frames, Some(4));
    assert_eq!(fast_mid.speaker_p90_pause_frames, Some(8));
    assert_eq!(fast_mid.speaker_min_breath_frames, Some(2));
    assert_eq!(fast_mid.target_keep_frames, 5);
    assert_eq!(fast_mid.removed_frames, 5);
    assert_eq!(
        fast_mid.removed_timeline_range,
        Some(SpeechFrameRange::new(22, 27))
    );
    assert!(
        fast_mid
            .reason_codes
            .contains(&SpeechRhythmReasonCode::NaturalRedundantPauseTrim)
    );
    assert!(!fast_mid.calibrated);

    let slow_mid = decision(&natural, "p_slow_mid");
    assert_eq!(slow_mid.decision, SpeechRhythmDecisionKind::Keep);
    assert_eq!(slow_mid.speaker_id.as_deref(), Some("slow"));
    assert!(
        slow_mid
            .reason_codes
            .contains(&SpeechRhythmReasonCode::WithinRhythmBand)
    );
    assert_preserved(slow_mid);

    let fast_long = decision(&natural, "p_fast_long");
    assert_trim_bounds(fast_long);
    assert_eq!(fast_long.target_keep_frames, 5);
    assert_eq!(fast_long.removed_frames, 27);
    assert_eq!(
        fast_long.removed_timeline_range,
        Some(SpeechFrameRange::new(82, 109))
    );

    let slow_long = decision(&natural, "p_slow_long");
    assert_trim_bounds(slow_long);
    assert_eq!(slow_long.target_keep_frames, 15);
    assert_eq!(slow_long.removed_frames, 15);
    assert_eq!(
        slow_long.removed_timeline_range,
        Some(SpeechFrameRange::new(137, 152))
    );
    assert_eq!(natural.summary.trim_decisions, 3);
    assert_eq!(natural.summary.keep_decisions, 1);
    assert_eq!(natural.summary.review_decisions, 0);
    assert_eq!(natural.summary.removed_timeline_frames, 5 + 27 + 15);
    assert_eq!(natural.summary.removed_source_frames, 5 + 27 + 15);
    assert_eq!(natural.summary.calibrated_trims, 0);
    assert_execution_placeholders(&natural.summary);

    // Tight (compact): compresses down toward min_breath/median-half, keeps min breath.
    let tight = plan(&fixture, "tight", speakers.clone(), json!([]));
    assert_eq!(tight.strategy, SpeechRhythmMode::Tight);
    let fast_mid_t = decision(&tight, "p_fast_mid");
    assert_trim_bounds(fast_mid_t);
    assert_eq!(fast_mid_t.target_keep_frames, 2);
    assert_eq!(fast_mid_t.removed_frames, 8);
    assert_eq!(
        fast_mid_t.removed_timeline_range,
        Some(SpeechFrameRange::new(21, 29))
    );
    assert!(
        fast_mid_t
            .reason_codes
            .contains(&SpeechRhythmReasonCode::TightPauseTrim)
    );

    let slow_mid_t = decision(&tight, "p_slow_mid");
    assert_trim_bounds(slow_mid_t);
    assert_eq!(slow_mid_t.target_keep_frames, 6);
    assert_eq!(slow_mid_t.removed_frames, 4);
    assert_eq!(
        slow_mid_t.removed_timeline_range,
        Some(SpeechFrameRange::new(53, 57))
    );

    let fast_long_t = decision(&tight, "p_fast_long");
    assert_trim_bounds(fast_long_t);
    assert_eq!(fast_long_t.target_keep_frames, 2);
    assert_eq!(fast_long_t.removed_frames, 30);
    assert_eq!(
        fast_long_t.removed_timeline_range,
        Some(SpeechFrameRange::new(81, 111))
    );

    let slow_long_t = decision(&tight, "p_slow_long");
    assert_trim_bounds(slow_long_t);
    assert_eq!(slow_long_t.target_keep_frames, 6);
    assert_eq!(slow_long_t.removed_frames, 24);
    assert_eq!(tight.summary.trim_decisions, 4);
    assert_eq!(tight.summary.keep_decisions, 0);
    assert_eq!(tight.summary.removed_timeline_frames, 8 + 4 + 30 + 24);
    assert_execution_placeholders(&tight.summary);

    // PreserveOriginal: keeps everything except clearly extreme pauses (> max(P90, 2*median)).
    let preserve = plan(&fixture, "preserve_original", speakers.clone(), json!([]));
    assert_eq!(preserve.strategy, SpeechRhythmMode::PreserveOriginal);
    let fast_mid_p = decision(&preserve, "p_fast_mid");
    assert_trim_bounds(fast_mid_p);
    assert_eq!(fast_mid_p.target_keep_frames, 9);
    assert_eq!(fast_mid_p.removed_frames, 1);
    assert_eq!(
        fast_mid_p.removed_timeline_range,
        Some(SpeechFrameRange::new(24, 25))
    );
    assert!(
        fast_mid_p
            .reason_codes
            .contains(&SpeechRhythmReasonCode::PreserveExtremeTrim)
    );

    let slow_mid_p = decision(&preserve, "p_slow_mid");
    assert_eq!(slow_mid_p.decision, SpeechRhythmDecisionKind::Keep);
    assert!(
        slow_mid_p
            .reason_codes
            .contains(&SpeechRhythmReasonCode::PreserveOriginalKept)
    );
    assert_preserved(slow_mid_p);

    let fast_long_p = decision(&preserve, "p_fast_long");
    assert_trim_bounds(fast_long_p);
    assert_eq!(fast_long_p.target_keep_frames, 29);
    assert_eq!(fast_long_p.removed_frames, 3);
    let slow_long_p = decision(&preserve, "p_slow_long");
    assert_trim_bounds(slow_long_p);
    assert_eq!(slow_long_p.target_keep_frames, 27);
    assert_eq!(slow_long_p.removed_frames, 3);
    assert_eq!(preserve.summary.trim_decisions, 3);
    assert_eq!(preserve.summary.keep_decisions, 1);
    assert_eq!(preserve.summary.removed_timeline_frames, 1 + 3 + 3);
    assert_execution_placeholders(&preserve.summary);

    // Strategy ordering on the same speaker: Tight removes >= Natural >= Preserve.
    for pause_id in ["p_fast_mid", "p_fast_long"] {
        let n = decision(&natural, pause_id).removed_frames;
        let t = decision(&tight, pause_id).removed_frames;
        let p = decision(&preserve, pause_id).removed_frames;
        assert!(
            t >= n && n >= p,
            "{pause_id}: tight={t} natural={n} preserve={p}"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Protection, locks, demo ranges and word candidates survive all strategies
// ---------------------------------------------------------------------------

fn protected_fixture() -> Fixture {
    let clip = ClipSpec::new(
        "c1",
        "assetA",
        0,
        280,
        1.0,
        vec![
            SentenceSpec::new(
                "s_lock",
                vec![
                    WordSpec::new("l1", "这", 30, 34),
                    WordSpec::new("l2", "样", 56, 60),
                ],
            )
            .locked(),
            SentenceSpec::new(
                "s_main",
                vec![
                    WordSpec::new("w1", "不", 0, 5).conf(0.99),
                    WordSpec::new("w2", "三百", 10, 15).conf(0.99),
                    WordSpec::new("w3", "呃", 20, 25).conf(0.95),
                    WordSpec::new("w4", "真的", 62, 66).conf(0.99),
                    WordSpec::new("w5", "真的", 67, 71).conf(0.99),
                    WordSpec::new("w6", "重要", 240, 245).conf(0.99),
                ],
            ),
        ],
    );
    Fixture::new(
        vec![clip],
        vec![
            PauseSpec::new("p_locked", "c1", 40, 50, "s_lock"),
            PauseSpec::new("p_context_demo", "c1", 75, 85, "s_main"),
            PauseSpec::new("p_context_emphasis", "c1", 95, 105, "s_main"),
            PauseSpec::new("p_context_retake", "c1", 115, 125, "s_main"),
            PauseSpec::new("p_breath", "c1", 135, 145, "s_main"),
            PauseSpec::new("p_demo_range", "c1", 155, 165, "s_main"),
            PauseSpec::new("p_explicit_range", "c1", 180, 190, "s_main"),
            PauseSpec::new("p_adjacent", "c1", 200, 230, "s_main"),
        ],
    )
    .demo_range("demo1", 150, 170)
    .protected_range(json!({
        "id": "pr1",
        "locked": true,
        "reason": "manual_lock",
        "timeline_start_frame": 175,
        "timeline_end_frame": 195,
    }))
}

#[test]
fn protected_locked_demo_context_and_adjacent_pause_rules_hold_for_all_strategies() {
    let fixture = protected_fixture();
    let speakers = json!([fast_speaker(&["s_main", "s_lock"])]);
    let contexts = json!([
        {"pause_id": "p_context_demo", "kind": "demo"},
        {"pause_id": "p_context_emphasis", "kind": "emphasis"},
        {"pause_id": "p_context_retake", "kind": "retake"},
        {"pause_id": "p_breath", "kind": "breath"},
    ]);
    let base_input: SpeechCandidateInput =
        serde_json::from_value(candidate_json(&fixture)).expect("candidate input");
    let base_report = generate_speech_candidates(&base_input).expect("T13-A base report");
    let base_word_candidates: Vec<_> = base_report
        .candidates
        .iter()
        .filter(|candidate| candidate.pause_id.is_none())
        .cloned()
        .collect();
    assert!(base_word_candidates.iter().any(|candidate| {
        candidate
            .word_ids
            .iter()
            .any(|id| id == "w3")
            && candidate.decision == SpeechCandidateDecision::Delete
    }));

    for mode in ["natural", "tight", "preserve_original"] {
        let plan = plan(&fixture, mode, speakers.clone(), contexts.clone());
        assert_execution_placeholders(&plan.summary);
        assert_eq!(
            plan.word_candidates, base_word_candidates,
            "{mode}: word candidates must pass through"
        );

        // Locked sentence / demo range / locked explicit range -> Keep, never trim.
        let locked = decision(&plan, "p_locked");
        assert_eq!(locked.decision, SpeechRhythmDecisionKind::Keep);
        assert!(locked.protected && locked.locked);
        assert!(
            locked
                .reason_codes
                .contains(&SpeechRhythmReasonCode::CandidateProtected)
        );
        assert_preserved(locked);

        let demo_range = decision(&plan, "p_demo_range");
        assert_eq!(demo_range.decision, SpeechRhythmDecisionKind::Keep);
        assert!(demo_range.protected && !demo_range.locked);
        assert_eq!(demo_range.kind, SpeechCandidateKind::DemoPause);
        assert!(
            demo_range
                .reason_codes
                .contains(&SpeechRhythmReasonCode::CandidateProtected)
        );
        assert_preserved(demo_range);

        let explicit = decision(&plan, "p_explicit_range");
        assert_eq!(explicit.decision, SpeechRhythmDecisionKind::Keep);
        assert!(explicit.protected && explicit.locked);
        assert!(
            explicit
                .reason_codes
                .contains(&SpeechRhythmReasonCode::CandidateProtected)
        );
        assert_preserved(explicit);

        // Context-level demo/emphasis/retake pause -> Keep in every strategy.
        for (pause_id, reason) in [
            ("p_context_demo", SpeechRhythmReasonCode::ContextDemo),
            (
                "p_context_emphasis",
                SpeechRhythmReasonCode::ContextEmphasis,
            ),
            ("p_context_retake", SpeechRhythmReasonCode::ContextRetake),
        ] {
            let decision = decision(&plan, pause_id);
            assert_eq!(decision.decision, SpeechRhythmDecisionKind::Keep);
            assert!(decision.reason_codes.contains(&reason));
            assert_preserved(decision);
        }

        for protected_id in ["w1", "w2", "w4", "w5"] {
            assert!(
                plan.word_candidates.iter().any(|candidate| {
                    candidate.word_ids.iter().any(|id| id == protected_id)
                        && candidate.decision == SpeechCandidateDecision::Keep
                        && candidate.protected
                }),
                "{mode}: protected word {protected_id} must keep its protection"
            );
            assert!(
                !plan.word_candidates.iter().any(|candidate| {
                    candidate.decision == SpeechCandidateDecision::Delete
                        && candidate.word_ids.iter().any(|id| id == protected_id)
                }),
                "{mode}: protected word {protected_id} must never be deleted"
            );
        }
        assert!(
            plan.word_candidates.iter().any(|candidate| {
                candidate.word_ids.iter().any(|id| id == "w3")
                    && candidate.decision == SpeechCandidateDecision::Delete
            }),
            "{mode}: high-confidence filler should remain a delete candidate"
        );
        assert_eq!(plan.summary.protected_pause_count, 3);
        assert_eq!(plan.summary.locked_pause_count, 2);
        assert_eq!(plan.summary.demo_pause_count, 2);
        assert!(plan.summary.protected_set_false_deletes == 0);
        assert!(plan.summary.protected_pause_false_trims == 0);

        // Adjacent pause outside the locked range is still adjustable.
        let breath = decision(&plan, "p_breath");
        let adjacent = decision(&plan, "p_adjacent");
        if mode == "preserve_original" {
            assert_eq!(breath.decision, SpeechRhythmDecisionKind::Keep);
            assert!(
                breath
                    .reason_codes
                    .contains(&SpeechRhythmReasonCode::BreathPreserved)
            );
            assert_preserved(breath);
            assert_trim_bounds(adjacent);
            assert_eq!(adjacent.removed_frames, 3);
            assert_eq!(plan.summary.trim_decisions, 1);
        } else if mode == "natural" {
            assert_trim_bounds(breath);
            assert_eq!(breath.removed_frames, 5);
            assert_trim_bounds(adjacent);
            assert_eq!(adjacent.removed_frames, 25);
            assert_eq!(plan.summary.trim_decisions, 2);
        } else {
            assert_trim_bounds(breath);
            assert_eq!(breath.removed_frames, 8);
            assert_trim_bounds(adjacent);
            assert_eq!(adjacent.removed_frames, 28);
            assert_eq!(plan.summary.trim_decisions, 2);
        }
        // No trim window overlaps any protected range or locked region.
        for d in &plan.decisions {
            if d.decision == SpeechRhythmDecisionKind::Trim {
                let range = d.removed_timeline_range.expect("trim range");
                for protected in [40..50, 150..170, 175..195] {
                    assert!(
                        range.end_frame <= protected.start || range.start_frame >= protected.end,
                        "{mode}: trim {}..{} overlapped protected {:?}",
                        range.start_frame,
                        range.end_frame,
                        protected
                    );
                }
            }
        }
    }
}

#[test]
fn restatement_delete_candidate_and_protected_words_pass_through_unchanged() {
    let clip = ClipSpec::new(
        "c1",
        "assetA",
        0,
        130,
        1.0,
        vec![SentenceSpec::new(
            "s1",
            vec![
                WordSpec::new("w1", "我们", 10, 15).conf(0.99),
                WordSpec::new("w2", "今天", 15, 20).conf(0.99),
                WordSpec::new("w3", "我们", 24, 29).conf(0.99),
                WordSpec::new("w4", "今天", 29, 34).conf(0.99),
                WordSpec::new("w5", "讲", 34, 37).conf(0.99),
                WordSpec::new("w6", "三个", 37, 41).conf(0.99),
                WordSpec::new("w7", "问题", 41, 45).conf(0.99),
            ],
        )],
    );
    let fixture = Fixture::new(
        vec![clip],
        vec![PauseSpec::new("p1", "c1", 70, 100, "s1")],
    );
    let speakers = json!([fast_speaker(&["s1"])]);
    let base_input: SpeechCandidateInput =
        serde_json::from_value(candidate_json(&fixture)).expect("candidate input");
    let base_report = generate_speech_candidates(&base_input).expect("base candidates");
    let base_words: Vec<_> = base_report
        .candidates
        .iter()
        .filter(|candidate| candidate.pause_id.is_none())
        .cloned()
        .collect();

    for mode in ["natural", "tight", "preserve_original"] {
        let plan = plan(&fixture, mode, speakers.clone(), json!([]));
        assert_eq!(plan.word_candidates, base_words, "{mode}");
        assert!(plan.word_candidates.iter().any(|candidate| {
            candidate.kind == SpeechCandidateKind::Restatement
                && candidate.decision == SpeechCandidateDecision::Delete
                && candidate.word_ids == vec!["w1", "w2"]
        }));
        for candidate in &plan.word_candidates {
            if candidate.decision == SpeechCandidateDecision::Delete {
                assert!(!candidate.protected);
                for protected_id in ["w3", "w4", "w5", "w6", "w7"] {
                    assert!(!candidate.word_ids.iter().any(|id| id == protected_id));
                }
            }
        }
        let trimmed = decision(&plan, "p1");
        assert_trim_bounds(trimmed);
        let expected_removed = match mode {
            "natural" => 25,
            "tight" => 28,
            _ => 3,
        };
        assert_eq!(trimmed.removed_frames, expected_removed, "{mode}");
        assert_execution_placeholders(&plan.summary);
        assert!(plan.summary.word_delete_candidates >= 1);
        assert_eq!(plan.summary.word_candidates, base_words.len());
    }
}

// ---------------------------------------------------------------------------
// 3. Margins, zero/edge windows and insufficient margin downgrade
// ---------------------------------------------------------------------------

#[test]
fn margins_zero_edges_and_insufficient_margins_never_exceed_bounds() {
    // Edge pauses have no safe window in T13-A -> Review for every strategy.
    let edge_clip = ClipSpec::new(
        "c1",
        "assetA",
        0,
        100,
        1.0,
        vec![SentenceSpec::new(
            "s1",
            vec![
                WordSpec::new("w1", "中", 20, 25),
                WordSpec::new("w2", "间", 70, 75),
            ],
        )],
    );
    let edge_fixture = Fixture::new(
        vec![edge_clip],
        vec![
            PauseSpec::new("p_start", "c1", 0, 10, "s1"),
            PauseSpec::new("p_end", "c1", 90, 100, "s1"),
        ],
    );
    let speakers = json!([fast_speaker(&["s1"])]);
    for mode in ["natural", "tight", "preserve_original"] {
        let plan = plan(&edge_fixture, mode, speakers.clone(), json!([]));
        for pause_id in ["p_start", "p_end"] {
            let d = decision(&plan, pause_id);
            assert_eq!(
                d.decision,
                SpeechRhythmDecisionKind::Review,
                "{mode}/{pause_id}"
            );
            assert!(!d.executable && d.review_required);
            assert!(
                d.reason_codes
                    .contains(&SpeechRhythmReasonCode::CandidateReview)
            );
            assert_preserved(d);
        }
        assert_eq!(plan.summary.trim_decisions, 0);
        assert_eq!(plan.summary.review_decisions, 2);
        assert_execution_placeholders(&plan.summary);
    }

    // Interior 8-frame pause with custom margins exercising tight feasibility.
    let clip = ClipSpec::new(
        "c1",
        "assetA",
        0,
        120,
        1.0,
        vec![SentenceSpec::new(
            "s1",
            vec![
                WordSpec::new("w1", "开", 0, 5),
                WordSpec::new("w2", "完", 60, 65),
            ],
        )],
    );
    let fixture = Fixture::new(
        vec![clip],
        vec![PauseSpec::new("p1", "c1", 20, 28, "s1")],
    );
    let speakers = json!([fast_speaker(&["s1"])]);
    let default_tight = plan(&fixture, "tight", speakers.clone(), json!([]));
    let base_trim = decision(&default_tight, "p1");
    assert_trim_bounds(base_trim);
    assert_eq!(base_trim.timeline_range, SpeechFrameRange::new(20, 28));
    assert_eq!(base_trim.target_keep_frames, 2);
    assert_eq!(base_trim.removed_frames, 6);
    assert_eq!(base_trim.head_margin_frames, 1);
    assert_eq!(base_trim.tail_margin_frames, 1);
    assert_eq!(base_trim.kept_head_frames, 1);
    assert_eq!(base_trim.kept_tail_frames, 1);

    // Margins 4+4 >= pause length 8 -> Review/InsufficientMargin, original boundary kept.
    let value = rhythm_input_value(
        &fixture,
        "tight",
        speakers.clone(),
        json!([]),
        Some(json!({
            "tight_head_margin_frames": 4,
            "tight_tail_margin_frames": 4,
        })),
        json!([]),
    );
    let blocked = try_plan(&value).expect("plan");
    let d = decision(&blocked, "p1");
    assert_eq!(d.decision, SpeechRhythmDecisionKind::Review);
    assert!(!d.executable && d.review_required);
    assert!(
        d.reason_codes
            .contains(&SpeechRhythmReasonCode::InsufficientMargin)
    );
    assert_preserved(d);
    assert_eq!(blocked.summary.removed_timeline_frames, 0);
    assert_execution_placeholders(&blocked.summary);

    // Margins 3+2 < 8: keep_target becomes 5, trims only 3 frames, keeps 3/2 margins.
    let value = rhythm_input_value(
        &fixture,
        "tight",
        speakers.clone(),
        json!([]),
        Some(json!({
            "tight_head_margin_frames": 3,
            "tight_tail_margin_frames": 2,
        })),
        json!([]),
    );
    let trimmed = try_plan(&value).expect("plan");
    let d = decision(&trimmed, "p1");
    assert_trim_bounds(d);
    assert_eq!(d.removed_frames, 3);
    assert_eq!(d.target_keep_frames, 5);
    assert_eq!(d.kept_head_frames, 3);
    assert_eq!(d.kept_tail_frames, 2);
    assert_eq!(d.removed_timeline_range, Some(SpeechFrameRange::new(23, 26)));

    // Zero margins are configurable and still constrained to the pause interior.
    let value = rhythm_input_value(
        &fixture,
        "tight",
        speakers.clone(),
        json!([]),
        Some(json!({
            "tight_head_margin_frames": 0,
            "tight_tail_margin_frames": 0,
        })),
        json!([]),
    );
    let zero = try_plan(&value).expect("plan");
    let d = decision(&zero, "p1");
    assert_trim_bounds(d);
    assert_eq!(d.head_margin_frames, 0);
    assert_eq!(d.tail_margin_frames, 0);
    assert_eq!(d.removed_frames, 6);
    assert_eq!(d.removed_timeline_range, Some(SpeechFrameRange::new(21, 27)));

    // min_trim_frames larger than the desired trim with no margin inflation -> Keep.
    let value = rhythm_input_value(
        &fixture,
        "tight",
        speakers.clone(),
        json!([]),
        Some(json!({"min_trim_frames": 7})),
        json!([]),
    );
    let kept = try_plan(&value).expect("plan");
    let d = decision(&kept, "p1");
    assert_eq!(d.decision, SpeechRhythmDecisionKind::Keep);
    assert!(
        d.reason_codes
            .contains(&SpeechRhythmReasonCode::WithinRhythmThreshold)
    );
    assert_preserved(d);

    // Margin inflation reduces desired trim below min_trim -> Review/InsufficientMargin.
    let value = rhythm_input_value(
        &fixture,
        "tight",
        speakers.clone(),
        json!([]),
        Some(json!({
            "tight_head_margin_frames": 3,
            "tight_tail_margin_frames": 2,
            "min_trim_frames": 4,
        })),
        json!([]),
    );
    let blocked = try_plan(&value).expect("plan");
    let d = decision(&blocked, "p1");
    assert_eq!(d.decision, SpeechRhythmDecisionKind::Review);
    assert!(
        d.reason_codes
            .contains(&SpeechRhythmReasonCode::InsufficientMargin)
    );
    assert_preserved(d);
}

// ---------------------------------------------------------------------------
// 4. Speed roundtrip calibration and refusal when no exact boundary exists
// ---------------------------------------------------------------------------

fn one_pause_fixture(source_out: i64, speed: f32, source_pause: (i64, i64)) -> Fixture {
    let clip = ClipSpec::new(
        "c1",
        "assetA",
        0,
        source_out,
        speed,
        vec![SentenceSpec::new(
            "s1",
            vec![
                WordSpec::new("w1", "前", 0, 10),
                WordSpec::new("w2", "后", source_out - 20, source_out - 10),
            ],
        )],
    );
    Fixture::new(
        vec![clip],
        vec![PauseSpec::new(
            "p1",
            "c1",
            source_pause.0,
            source_pause.1,
            "s1",
        )],
    )
}

#[test]
fn speed_roundtrip_calibration_shifts_within_slack_or_downgrades_review() {
    let speakers = json!([fast_speaker(&["s1"])]);

    // 0.5x: timeline 80..122; tight ideal trim [81,121) hits odd timeline offsets
    // which do not roundtrip at half speed. Slack 2 calibrates to [82,120).
    let half = one_pause_fixture(200, 0.5, (40, 61));
    let plan_half = plan(&half, "tight", speakers.clone(), json!([]));
    let d = decision(&plan_half, "p1");
    assert_eq!(d.timeline_range, SpeechFrameRange::new(80, 122));
    assert_eq!(d.source_range, SpeechFrameRange::new(40, 61));
    assert_trim_bounds(d);
    assert!(d.calibrated);
    assert!(
        d.reason_codes
            .contains(&SpeechRhythmReasonCode::BoundaryCalibrated)
    );
    assert_eq!(d.calibration_start_shift_frames, 1);
    assert_eq!(d.calibration_end_shift_frames, -1);
    assert_eq!(
        d.removed_timeline_range,
        Some(SpeechFrameRange::new(82, 120))
    );
    assert_eq!(
        d.removed_source_range,
        Some(SpeechFrameRange::new(41, 60))
    );
    assert_eq!(d.removed_frames, 38);
    assert_eq!(d.removed_source_range.unwrap().len(), 19);
    assert_eq!(d.target_keep_frames, 4);
    assert_eq!(d.kept_head_frames, 2);
    assert_eq!(d.kept_tail_frames, 2);
    assert_eq!(plan_half.summary.calibrated_trims, 1);
    assert_eq!(plan_half.summary.removed_timeline_frames, 38);
    assert_eq!(plan_half.summary.removed_source_frames, 19);

    // Slack 0 refuses the non-integral ideal boundaries -> Review, original boundary kept.
    let value = rhythm_input_value(
        &half,
        "tight",
        speakers.clone(),
        json!([]),
        Some(json!({"calibration_slack_frames": 0})),
        json!([]),
    );
    let zero_slack = try_plan(&value).expect("plan");
    let d = decision(&zero_slack, "p1");
    assert_eq!(d.decision, SpeechRhythmDecisionKind::Review);
    assert!(!d.executable && d.review_required);
    assert!(
        d.reason_codes
            .contains(&SpeechRhythmReasonCode::NonIntegralRoundtrip)
    );
    assert!(!d.calibrated);
    assert_preserved(d);
    assert_eq!(zero_slack.summary.trim_decisions, 0);

    // 0.25x: exact timeline boundaries are multiples of 4. With slack 2 no pair
    // fits inside margins; with slack 4 calibration finds [44,116).
    let quarter = one_pause_fixture(100, 0.25, (10, 30));
    let fail_plan = plan(&quarter, "tight", speakers.clone(), json!([]));
    let d = decision(&fail_plan, "p1");
    assert_eq!(d.timeline_range, SpeechFrameRange::new(40, 120));
    assert_eq!(d.decision, SpeechRhythmDecisionKind::Review);
    assert!(
        d.reason_codes
            .contains(&SpeechRhythmReasonCode::NonIntegralRoundtrip)
    );
    assert_preserved(d);
    assert_eq!(fail_plan.summary.trim_decisions, 0);
    assert_eq!(fail_plan.timeline_projection.result_total_frames, 400);

    let value = rhythm_input_value(
        &quarter,
        "tight",
        speakers.clone(),
        json!([]),
        Some(json!({"calibration_slack_frames": 4})),
        json!([]),
    );
    let ok_plan = try_plan(&value).expect("plan");
    let d = decision(&ok_plan, "p1");
    assert_trim_bounds(d);
    assert!(d.calibrated);
    assert_eq!(
        d.removed_timeline_range,
        Some(SpeechFrameRange::new(44, 116))
    );
    assert_eq!(
        d.removed_source_range,
        Some(SpeechFrameRange::new(11, 29))
    );
    assert_eq!(d.removed_frames, 72);
    assert_eq!(d.kept_head_frames, 4);
    assert_eq!(d.kept_tail_frames, 4);
    assert_eq!(d.calibration_start_shift_frames, 3);
    assert_eq!(d.calibration_end_shift_frames, -3);
    assert_eq!(ok_plan.summary.calibrated_trims, 1);
    assert_eq!(ok_plan.timeline_projection.result_total_frames, 328);

    // 4x speed: all integer timeline boundaries roundtrip; 5-frame pause tight-trims 3.
    let fast = one_pause_fixture(60, 4.0, (20, 40));
    let fast_plan = plan(&fast, "tight", speakers.clone(), json!([]));
    let d = decision(&fast_plan, "p1");
    assert_eq!(d.timeline_range, SpeechFrameRange::new(5, 10));
    assert_eq!(d.source_range, SpeechFrameRange::new(20, 40));
    assert_trim_bounds(d);
    assert_eq!(d.removed_timeline_range, Some(SpeechFrameRange::new(6, 9)));
    assert_eq!(
        d.removed_source_range,
        Some(SpeechFrameRange::new(24, 36))
    );
    assert_eq!(d.removed_frames, 3);
    assert_eq!(d.target_keep_frames, 2);
    assert!(!d.calibrated);

    // 1.5x speed: source 30..60 -> timeline 20..40; natural trims to 5 frames
    // and maps back to exact source frames [33,56).
    let one_half = one_pause_fixture(300, 1.5, (30, 60));
    let plan_15 = plan(&one_half, "natural", speakers.clone(), json!([]));
    let d = decision(&plan_15, "p1");
    assert_eq!(d.timeline_range, SpeechFrameRange::new(20, 40));
    assert_eq!(d.source_range, SpeechFrameRange::new(30, 60));
    assert_trim_bounds(d);
    assert_eq!(d.safe_window.as_ref().unwrap().speed, 1.5);
    assert_eq!(
        d.removed_timeline_range,
        Some(SpeechFrameRange::new(22, 37))
    );
    assert_eq!(
        d.removed_source_range,
        Some(SpeechFrameRange::new(33, 56))
    );
    assert_eq!(d.target_keep_frames, 5);

    // Verify speed 2.0 mapping: one_pause source 40..80 at 2x -> timeline 20..40.
    let double = one_pause_fixture(200, 2.0, (40, 80));
    let plan_2 = plan(&double, "natural", speakers, json!([]));
    let d = decision(&plan_2, "p1");
    assert_eq!(d.timeline_range, SpeechFrameRange::new(20, 40));
    assert_trim_bounds(d);
    assert_eq!(
        d.removed_timeline_range,
        Some(SpeechFrameRange::new(22, 37))
    );
    assert_eq!(
        d.removed_source_range,
        Some(SpeechFrameRange::new(44, 74))
    );
}

// ---------------------------------------------------------------------------
// 5. Reused source asset, different clip speeds/locks, captions/overlays/audio
// ---------------------------------------------------------------------------

#[test]
fn reused_source_clips_map_independently_and_project_cross_cut_anchors() {
    let make_clip = |id: &'static str, source_id: &'static str, speed: f32, locked: bool| {
        let sentence = SentenceSpec::new(
            match id {
                "c1" => "s1",
                "c2" => "s2",
                _ => "s3",
            },
            vec![
                WordSpec::new(
                    match id {
                        "c1" => "w1",
                        "c2" => "w2",
                        _ => "w3",
                    },
                    "同",
                    0,
                    10,
                ),
                WordSpec::new(
                    match id {
                        "c1" => "w4",
                        "c2" => "w5",
                        _ => "w6",
                    },
                    "句",
                    250,
                    260,
                ),
            ],
        );
        let clip = ClipSpec::new(id, source_id, 0, 300, speed, vec![sentence]);
        if locked { clip.locked() } else { clip }
    };
    let fixture = Fixture::new(
        vec![
            make_clip("c1", "assetA", 1.0, false),
            make_clip("c2", "assetA", 2.0, false),
            make_clip("c3", "assetA", 1.0, true),
        ],
        vec![
            PauseSpec::new("p_c1", "c1", 40, 80, "s1"),
            PauseSpec::new("p_c2", "c2", 40, 80, "s2"),
            PauseSpec::new("p_c3", "c3", 40, 80, "s3"),
        ],
    )
    .join(JoinSpec::new("j1", "assetA", 300, 260, 280, 250, 290).locked())
    .join(JoinSpec::new("j2", "assetA", 450, 250, 270, 240, 280));
    let speakers = json!([fast_speaker(&["s1", "s2", "s3"])]);
    let anchors = json!([
        {"id": "cap_cross", "kind": "caption", "timeline_range": {"start_frame": 30, "end_frame": 360}},
        {"id": "ov_inside", "kind": "overlay", "timeline_range": {"start_frame": 320, "end_frame": 345}},
        {"id": "audio_before", "kind": "audio", "at_ms": 1000},
        {"id": "audio_after", "kind": "audio", "at_ms": 14000},
        {"id": "audio_dropped", "kind": "audio", "at_ms": 2000},
        {"id": "audio_c2_dropped", "kind": "audio", "at_ms": 13000},
    ]);
    let value = rhythm_input_value(&fixture, "natural", speakers, json!([]), None, anchors);
    let plan = try_plan(&value).expect("rhythm plan");
    assert_execution_placeholders(&plan.summary);

    // Same source asset, separate clip instances: decisions/mappings are per clip.
    let c1 = decision(&plan, "p_c1");
    assert_eq!(c1.clip_id, "c1");
    assert_eq!(c1.source_id.as_deref(), Some("assetA"));
    assert_trim_bounds(c1);
    assert_eq!(c1.removed_timeline_range, Some(SpeechFrameRange::new(42, 77)));
    assert_eq!(c1.removed_source_range, Some(SpeechFrameRange::new(42, 77)));
    assert_eq!(c1.removed_frames, 35);
    assert_eq!(c1.target_keep_frames, 5);

    let c2 = decision(&plan, "p_c2");
    assert_eq!(c2.clip_id, "c2");
    assert_eq!(c2.source_id.as_deref(), Some("assetA"));
    assert_eq!(c2.timeline_range, SpeechFrameRange::new(320, 340));
    assert_eq!(c2.source_range, SpeechFrameRange::new(40, 80));
    assert_trim_bounds(c2);
    assert_eq!(c2.safe_window.as_ref().unwrap().speed, 2.0);
    assert_eq!(
        c2.removed_timeline_range,
        Some(SpeechFrameRange::new(322, 337))
    );
    assert_eq!(c2.removed_source_range, Some(SpeechFrameRange::new(44, 74)));
    assert_eq!(c2.removed_frames, 15);
    assert_eq!(c2.target_keep_frames, 5);

    let c3 = decision(&plan, "p_c3");
    assert_eq!(c3.clip_id, "c3");
    assert_eq!(c3.decision, SpeechRhythmDecisionKind::Keep);
    assert!(c3.protected && c3.locked);
    assert!(
        c3.reason_codes
            .contains(&SpeechRhythmReasonCode::CandidateProtected)
    );
    assert_preserved(c3);

    assert_eq!(plan.summary.total_pauses, 3);
    assert_eq!(plan.summary.trim_decisions, 2);
    assert_eq!(plan.summary.keep_decisions, 1);
    assert_eq!(plan.summary.removed_timeline_frames, 50);
    assert_eq!(plan.summary.removed_source_frames, 65);
    assert_eq!(plan.summary.protected_pause_count, 1);
    assert_eq!(plan.summary.locked_pause_count, 1);

    // Projection: 750 - 35 - 15 = 700 frames total.
    assert_eq!(plan.timeline_projection.parent_total_frames, 750);
    assert_eq!(plan.timeline_projection.result_total_frames, 700);
    assert_eq!(
        plan.timeline_projection.parent_removed_ranges,
        vec![
            SpeechFrameRange::new(42, 77),
            SpeechFrameRange::new(322, 337)
        ]
    );
    assert_eq!(
        plan.clip_summaries
            .iter()
            .map(|summary| (
                summary.clip_id.as_str(),
                summary.trim_count,
                summary.removed_timeline_frames,
                summary.result_timeline_range,
                summary.result_segment_count
            ))
            .collect::<Vec<_>>(),
        vec![
            ("c1", 1, 35, Some(SpeechFrameRange::new(0, 265)), 2),
            ("c2", 1, 15, Some(SpeechFrameRange::new(265, 400)), 2),
            ("c3", 0, 0, Some(SpeechFrameRange::new(400, 700)), 1),
        ]
    );

    // Cross-cut caption spanning both trimmed clips remains one contiguous range.
    let cap = plan.anchor_projection("cap_cross").expect("cap anchor");
    assert_eq!(cap.kind, SpeechAnchorKind::Caption);
    assert_eq!(cap.parent_range, Some(SpeechFrameRange::new(30, 360)));
    assert_eq!(
        cap.result_ranges,
        vec![SpeechFrameRange::new(30, 310)]
    );
    assert_eq!(cap.removed_overlap_frames, 50);
    assert_eq!(cap.duration_shift_frames, 50);
    assert!(!cap.dropped);
    assert_eq!(
        plan.project_ranges(SpeechFrameRange::new(30, 360)),
        vec![SpeechFrameRange::new(30, 310)]
    );

    let ov = plan.anchor_projection("ov_inside").expect("overlay anchor");
    assert_eq!(ov.kind, SpeechAnchorKind::Overlay);
    assert_eq!(
        ov.result_ranges,
        vec![SpeechFrameRange::new(285, 295)]
    );
    assert_eq!(ov.removed_overlap_frames, 15);
    assert!(!ov.dropped);

    // Audio ms anchors at 25fps: frame = ms / 40.
    let before = plan
        .anchor_projection("audio_before")
        .expect("audio before");
    assert_eq!(before.parent_ms, Some(1000));
    assert_eq!(before.result_point_frame, Some(25));
    assert_eq!(before.result_ms, Some(1000));
    assert!(!before.dropped);

    let after = plan
        .anchor_projection("audio_after")
        .expect("audio after");
    assert_eq!(after.parent_ms, Some(14000));
    assert_eq!(after.result_point_frame, Some(300));
    assert_eq!(after.result_ms, Some(12000));
    assert!(!after.dropped);

    let dropped = plan
        .anchor_projection("audio_dropped")
        .expect("audio dropped");
    assert!(dropped.dropped);
    assert_eq!(dropped.result_ms, None);
    assert_eq!(dropped.result_point_frame, None);

    let dropped_c2 = plan
        .anchor_projection("audio_c2_dropped")
        .expect("audio dropped c2");
    assert!(dropped_c2.dropped);
    assert_eq!(plan.project_ms(2000), None);
    assert_eq!(plan.project_ms(14000), Some(12000));

    // Seam points stay mapped and are not crossed by any trim.
    assert_eq!(plan.seam_projections.len(), 2);
    let j1 = &plan.seam_projections[0];
    assert_eq!(j1.join_id, "j1");
    assert_eq!(j1.parent_timeline_frame, 300);
    assert_eq!(j1.result_timeline_frame, Some(265));
    assert!(!j1.crosses_adjustment && !j1.dropped);
    assert!(j1.locked && !j1.protected);
    let j2 = &plan.seam_projections[1];
    assert_eq!(j2.join_id, "j2");
    assert_eq!(j2.parent_timeline_frame, 450);
    assert_eq!(j2.result_timeline_frame, Some(400));
    assert!(!j2.crosses_adjustment && !j2.dropped);
    assert_eq!(plan.summary.cross_seam_trims, 0);
}

// ---------------------------------------------------------------------------
// 6. NTSC 30000/1001 ms audio anchors
// ---------------------------------------------------------------------------

fn local_rate_is_project_representable(rate: (u32, u32)) -> bool {
    let (mut a, mut b) = rate;
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    let (num, den) = (rate.0 / a, rate.1 / a);
    matches!(
        (num, den),
        (1..=120, 1) | (24000 | 30000 | 60000 | 120000, 1001)
    )
}

fn local_cue_frame(rate: (u32, u32), time: u32) -> i64 {
    assert!(local_rate_is_project_representable(rate));
    let numerator = (2i128 * i128::from(time) + 1) * i128::from(rate.0) - 1;
    let denominator = 2000i128 * i128::from(rate.1);
    i64::try_from(numerator / denominator).expect("frame")
}

fn local_frame_to_ms(rate: (u32, u32), frame: i64) -> u32 {
    assert!(local_rate_is_project_representable(rate));
    let n = i128::from(rate.0);
    let value = (i128::from(frame) * 1000 * i128::from(rate.1) + n / 2) / n;
    u32::try_from(value).expect("ms")
}

fn local_project_ms(rate: (u32, u32), parent_frame: i64, result_frame: i64, at_ms: u32) -> u32 {
    let parent_ms = local_frame_to_ms(rate, parent_frame);
    let remainder = at_ms.checked_sub(parent_ms).expect("remainder");
    let base = local_frame_to_ms(rate, result_frame);
    let next = local_frame_to_ms(rate, result_frame + 1);
    let upper = next.checked_sub(1).expect("upper");
    (base + remainder).min(upper)
}

#[test]
fn ntsc_audio_anchors_preserve_intra_frame_ms_and_drop_removed_points() {
    let fixture = one_pause_fixture(300, 1.0, (40, 80)).rate(30000, 1001);
    let speakers = json!([fast_speaker(&["s1"])]);
    let anchors = json!([
        {"id": "a_before", "kind": "audio", "at_ms": 1000},
        {"id": "a_after", "kind": "audio", "at_ms": 3000},
        {"id": "a_drop", "kind": "audio", "at_ms": 2000},
        {"id": "cap", "kind": "caption", "timeline_range": {"start_frame": 20, "end_frame": 100}},
    ]);
    let value = rhythm_input_value(&fixture, "natural", speakers, json!([]), None, anchors);
    let plan = try_plan(&value).expect("rhythm plan");
    let removed = decision(&plan, "p1");
    assert_trim_bounds(removed);
    assert_eq!(
        removed.removed_timeline_range,
        Some(SpeechFrameRange::new(42, 77))
    );

    // 30000/1001: 35 frames is 35 * 1001 / 30 = 1167.83ms; check via exact frame ms.
    let rate = (30000u32, 1001u32);
    let expected_removed_ms =
        local_frame_to_ms(rate, 77) - local_frame_to_ms(rate, 42);
    assert_eq!(removed.removed_ms, Some(expected_removed_ms));

    let parent1 = local_cue_frame(rate, 1000);
    let parent2 = local_cue_frame(rate, 3000);
    let parent_drop = local_cue_frame(rate, 2000);
    assert_eq!(parent1, 29);
    assert_eq!(parent2, 89);
    assert_eq!(parent_drop, 59);
    assert!(parent_drop >= 42 && parent_drop < 77);

    let a1 = plan.anchor_projection("a_before").unwrap();
    assert_eq!(a1.result_point_frame, Some(parent1));
    assert_eq!(
        a1.result_ms,
        Some(local_project_ms(rate, parent1, parent1, 1000))
    );
    assert!(!a1.dropped);

    let a2 = plan.anchor_projection("a_after").unwrap();
    let result2 = parent2 - 35;
    assert_eq!(a2.result_point_frame, Some(result2));
    assert_eq!(
        a2.result_ms,
        Some(local_project_ms(rate, parent2, result2, 3000))
    );
    assert_eq!(plan.project_ms(3000), a2.result_ms);
    assert!(!a2.dropped);

    let a_drop = plan.anchor_projection("a_drop").unwrap();
    assert!(a_drop.dropped);
    assert_eq!(a_drop.result_ms, None);
    assert_eq!(a_drop.result_point_frame, None);

    let cap = plan.anchor_projection("cap").unwrap();
    assert_eq!(cap.result_ranges, vec![SpeechFrameRange::new(20, 65)]);
    assert_eq!(cap.removed_overlap_frames, 35);
    assert!(!cap.dropped);
}

#[test]
fn join_point_inside_pause_blocks_trim_for_all_strategies() {
    let clip = ClipSpec::new(
        "c1",
        "assetA",
        0,
        120,
        1.0,
        vec![SentenceSpec::new(
            "s1",
            vec![
                WordSpec::new("w1", "前", 0, 5),
                WordSpec::new("w2", "后", 100, 105),
            ],
        )],
    );
    let fixture = Fixture::new(
        vec![clip],
        vec![PauseSpec::new("p1", "c1", 30, 80, "s1")],
    )
    .join(JoinSpec::new("j_in", "assetA", 55, 40, 60, 35, 65).locked());
    let speakers = json!([fast_speaker(&["s1"])]);
    for mode in ["natural", "tight", "preserve_original"] {
        let plan = plan(&fixture, mode, speakers.clone(), json!([]));
        let d = decision(&plan, "p1");
        if mode == "preserve_original" {
            // Preserve's narrower trim can calibrate its end back off the join
            // point instead of keeping the whole pause.
            assert_eq!(d.decision, SpeechRhythmDecisionKind::Trim, "{mode}");
            assert_trim_bounds(d);
            assert!(d.calibrated);
            assert_eq!(
                d.removed_timeline_range,
                Some(SpeechFrameRange::new(52, 55))
            );
            let removed = d.removed_timeline_range.expect("removed range");
            assert!(removed.end_frame <= 55 || removed.start_frame > 55);
            let seam = &plan.seam_projections[0];
            assert_eq!(seam.parent_timeline_frame, 55);
            assert_eq!(seam.result_timeline_frame, Some(52));
            assert!(!seam.crosses_adjustment && !seam.dropped);
            assert!(seam.locked);
            assert_eq!(plan.summary.protected_set_false_deletes, 0);
        } else {
            // Natural/Tight deletion windows cannot avoid the join even with
            // boundary calibration, so the pause is kept and marked protected.
            assert_eq!(d.decision, SpeechRhythmDecisionKind::Keep, "{mode}");
            assert!(d.protected, "{mode}: protected-overlap keep must be marked protected");
            assert!(
                d.reason_codes
                    .contains(&SpeechRhythmReasonCode::ProtectedOverlap),
                "{mode}: {:?}",
                d.reason_codes
            );
            assert_preserved(d);
            assert_eq!(plan.summary.trim_decisions, 0, "{mode}");
            assert_eq!(plan.summary.protected_set_false_deletes, 0);
            assert_execution_placeholders(&plan.summary);
            let seam = &plan.seam_projections[0];
            assert_eq!(seam.join_id, "j_in");
            assert_eq!(seam.parent_timeline_frame, 55);
            assert_eq!(seam.result_timeline_frame, Some(55));
            assert!(!seam.crosses_adjustment && !seam.dropped);
            assert!(seam.locked);
        }
    }
}

// ---------------------------------------------------------------------------
// 7. Empty input, missing speaker fallback, stability, JSON/text, T13-A compat
// ---------------------------------------------------------------------------

#[test]
fn empty_missing_profile_fallback_stability_and_t13a_compatibility() {
    // Empty fixture succeeds with zero decisions and zero execution placeholders.
    let empty = Fixture::new(Vec::new(), Vec::new());
    let value = rhythm_input_value(&empty, "tight", json!([]), json!([]), None, json!([]));
    let input: SpeechRhythmInput = serde_json::from_value(value.clone()).expect("input");
    let before = input.clone();
    let empty_plan = generate_speech_rhythm_plan(&input).expect("empty plan");
    assert_eq!(input, before, "input must not be mutated");
    assert_eq!(empty_plan.strategy, SpeechRhythmMode::Tight);
    assert_eq!(empty_plan.schema_version, SPEECH_RHYTHM_SCHEMA_V1);
    assert!(empty_plan.decisions.is_empty());
    assert!(empty_plan.word_candidates.is_empty());
    assert!(empty_plan.anchor_projections.is_empty());
    assert_eq!(empty_plan.timeline_projection.parent_total_frames, 0);
    assert_eq!(empty_plan.timeline_projection.result_total_frames, 0);
    assert_eq!(empty_plan.summary, SpeechRhythmSummary::default());
    assert_execution_placeholders(&empty_plan.summary);
    let json_value = empty_plan.to_json_value().expect("json value");
    let roundtrip: SpeechRhythmPlan =
        serde_json::from_value(json_value.clone()).expect("plan roundtrip");
    assert_eq!(roundtrip, empty_plan);
    assert_eq!(
        empty_plan.to_json_string().unwrap(),
        serde_json::to_string(&empty_plan).unwrap()
    );
    assert!(empty_plan.to_text().contains("strategy=tight"));
    assert!(empty_plan.to_text().contains("executed=false"));
    assert!(empty_plan.to_text().contains("pauses=0"));

    // Missing speaker profile: conservative Keep for all modes, no trim.
    let clip = ClipSpec::new(
        "c1",
        "assetA",
        0,
        120,
        1.0,
        vec![SentenceSpec::new(
            "s1",
            vec![
                WordSpec::new("w1", "先", 0, 5),
                WordSpec::new("w2", "后", 100, 105),
            ],
        )],
    );
    let fixture = Fixture::new(
        vec![clip],
        vec![PauseSpec::new("p1", "c1", 30, 50, "s1")],
    );
    for mode in ["natural", "tight", "preserve_original"] {
        let plan = plan(&fixture, mode, json!([]), json!([]));
        let d = decision(&plan, "p1");
        assert_eq!(d.decision, SpeechRhythmDecisionKind::Keep, "{mode}");
        assert!(
            d.reason_codes
                .contains(&SpeechRhythmReasonCode::MissingSpeakerProfile)
        );
        assert_preserved(d);
        assert_eq!(plan.summary.missing_speaker_profiles, 1);
        assert_eq!(plan.summary.missing_speaker_pause_ids, vec!["p1"]);
        assert_eq!(plan.summary.trim_decisions, 0);
        assert_execution_placeholders(&plan.summary);
    }

    // Per-pause speaker override resolves missing sentence mapping and trims.
    let speakers = json!([speaker_json("solo", &[], 4, 8, 2)]);
    let contexts = json!([{"pause_id": "p1", "speaker_id": "solo"}]);
    let plan_tight = plan(&fixture, "tight", speakers.clone(), contexts.clone());
    let d = decision(&plan_tight, "p1");
    assert_trim_bounds(d);
    assert_eq!(d.speaker_id.as_deref(), Some("solo"));
    assert_eq!(d.removed_timeline_range, Some(SpeechFrameRange::new(31, 49)));
    assert_eq!(plan_tight.summary.missing_speaker_profiles, 0);

    // Stability: same input twice yields identical plan/json/text; plan JSON roundtrips.
    let value = rhythm_input_value(
        &fixture,
        "tight",
        speakers.clone(),
        contexts.clone(),
        None,
        json!([{"id": "cap", "kind": "caption", "timeline_range": {"start_frame": 25, "end_frame": 60}}]),
    );
    let input: SpeechRhythmInput = serde_json::from_value(value).expect("input");
    let before = input.clone();
    let plan1 = generate_speech_rhythm_plan(&input).expect("plan1");
    let plan2 = generate_speech_rhythm_plan(&input).expect("plan2");
    assert_eq!(input, before);
    assert_eq!(plan1, plan2);
    assert_eq!(plan1.to_text(), plan2.to_text());
    let serialized = plan1.to_json_string().expect("json");
    let decoded: SpeechRhythmPlan = serde_json::from_str(&serialized).expect("decode");
    assert_eq!(decoded, plan1);
    assert_eq!(decoded.to_text(), plan1.to_text());
    assert!(plan1.to_text().contains("decision=Trim"));
    assert_eq!(plan1.decisions[0].decision_id, "rhythm-0001");
    assert_eq!(
        plan1.decisions[0].base_decision,
        SpeechCandidateDecision::Delete
    );
    assert_eq!(
        plan1.anchor_projection("cap").unwrap().result_ranges,
        vec![SpeechFrameRange::new(25, 42)]
    );

    // T13-A contract stays intact: non-natural modes still unsupported there.
    for mode in ["tight", "preserve_original"] {
        let mut candidate = candidate_json(&fixture);
        candidate["mode"] = json!(mode);
        let candidate_input: SpeechCandidateInput =
            serde_json::from_value(candidate).expect("candidate input");
        let error = generate_speech_candidates(&candidate_input)
            .expect_err("T13-A non-natural remains unsupported");
        assert_eq!(error.code, SpeechCandidateErrorCode::UnsupportedMode);
        assert_eq!(error.context["actual"], mode);
    }
    let candidate_input: SpeechCandidateInput =
        serde_json::from_value(candidate_json(&fixture)).expect("natural candidate input");
    let report = generate_speech_candidates(&candidate_input).expect("natural works");
    assert_eq!(report.mode, SpeechRhythmMode::Natural);
}

// ---------------------------------------------------------------------------
// 8. Structured errors, extremes, policy/profile/anchor validation
// ---------------------------------------------------------------------------

fn base_valid_fixture() -> Fixture {
    let clip = ClipSpec::new(
        "c1",
        "assetA",
        0,
        100,
        1.0,
        vec![SentenceSpec::new(
            "s1",
            vec![
                WordSpec::new("w1", "开", 0, 5),
                WordSpec::new("w2", "完", 80, 85),
            ],
        )],
    );
    Fixture::new(
        vec![clip],
        vec![PauseSpec::new("p1", "c1", 20, 30, "s1")],
    )
}

#[test]
fn invalid_inputs_errors_and_extremes_are_structured_and_never_panic() {
    let fixture = base_valid_fixture();
    let speakers = json!([fast_speaker(&["s1"])]);
    let valid = rhythm_input_value(&fixture, "natural", speakers.clone(), json!([]), None, json!([]));
    assert!(try_plan(&valid).is_ok());

    // Policy validation.
    for (policy, expected_path) in [
        (
            json!({"natural_head_margin_frames": -1}),
            "$.policy.natural_head_margin_frames",
        ),
        (
            json!({"calibration_slack_frames": 65}),
            "$.policy.calibration_slack_frames",
        ),
        (json!({"min_trim_frames": 0}), "$.policy.min_trim_frames"),
        (
            json!({"confidence_floor": 0.9, "adjust_confidence": 0.5}),
            "$.policy.confidence_floor",
        ),
    ] {
        let value = rhythm_input_value(
            &fixture,
            "natural",
            speakers.clone(),
            json!([]),
            Some(policy),
            json!([]),
        );
        let error = try_plan(&value).expect_err("invalid policy");
        assert_eq!(error.code, SpeechRhythmErrorCode::InvalidPolicy);
        assert_eq!(error.path, expected_path);
        assert!(error.context["reason"].is_string());
    }

    // Profile validation.
    let invalid_profiles = [
        (
            json!([speaker_json("x", &["s1"], 0, 8, 2)]),
            SpeechRhythmErrorCode::InvalidProfile,
            "$.speakers[0].median_pause_frames",
        ),
        (
            json!([speaker_json("x", &["s1"], 8, 4, 2)]),
            SpeechRhythmErrorCode::InvalidProfile,
            "$.speakers[0].p90_pause_frames",
        ),
        (
            json!([speaker_json("x", &["s1"], 4, 8, 9)]),
            SpeechRhythmErrorCode::InvalidProfile,
            "$.speakers[0].min_breath_frames",
        ),
        (
            json!([
                {"speaker_id": "x", "sentence_ids": ["s1"], "median_pause_frames": 4, "p90_pause_frames": 8, "natural_keep_ratio": 0.0}
            ]),
            SpeechRhythmErrorCode::InvalidProfile,
            "$.speakers[0].natural_keep_ratio",
        ),
        (
            json!([
                {"speaker_id": "x", "sentence_ids": ["s1"], "median_pause_frames": 4, "p90_pause_frames": 8, "tight_keep_ratio": 1.5}
            ]),
            SpeechRhythmErrorCode::InvalidProfile,
            "$.speakers[0].tight_keep_ratio",
        ),
        (
            json!([speaker_json("x", &["missing_sentence"], 4, 8, 2)]),
            SpeechRhythmErrorCode::UnknownSentence,
            "$.speakers[0].sentence_ids[0]",
        ),
        (
            json!([
                speaker_json("x", &["s1"], 4, 8, 2),
                speaker_json("x", &[], 4, 8, 2)
            ]),
            SpeechRhythmErrorCode::DuplicateId,
            "$.speakers[1].speaker_id",
        ),
        (
            json!([
                speaker_json("x", &["s1"], 4, 8, 2),
                speaker_json("y", &["s1"], 4, 8, 2)
            ]),
            SpeechRhythmErrorCode::DuplicateId,
            "$.speakers[1].sentence_ids[0]",
        ),
    ];
    for (profile, code, path) in invalid_profiles {
        let value = rhythm_input_value(&fixture, "natural", profile, json!([]), None, json!([]));
        let error = try_plan(&value).expect_err("invalid profile");
        assert_eq!(error.code, code);
        assert_eq!(error.path, path);
    }

    // Context validation.
    for (contexts, code, expected_path) in [
        (
            json!([{"pause_id": "nope"}]),
            SpeechRhythmErrorCode::UnknownPause,
            "$.pause_contexts[0].pause_id",
        ),
        (
            json!([{"pause_id": "p1", "speaker_id": "ghost"}]),
            SpeechRhythmErrorCode::UnknownSpeaker,
            "$.pause_contexts[0].speaker_id",
        ),
        (
            json!([{"pause_id": "p1"}, {"pause_id": "p1"}]),
            SpeechRhythmErrorCode::DuplicateId,
            "$.pause_contexts[1].pause_id",
        ),
        (
            json!([{"pause_id": "p1", "confidence": 1.2}]),
            SpeechRhythmErrorCode::InvalidInput,
            "$.pause_contexts[0].confidence",
        ),
    ] {
        let value = rhythm_input_value(
            &fixture,
            "natural",
            speakers.clone(),
            contexts,
            None,
            json!([]),
        );
        let error = try_plan(&value).expect_err("invalid context");
        assert_eq!(error.code, code);
        assert_eq!(error.path, expected_path);
    }

    // Anchor validation.
    for (anchors, code, expected_path) in [
        (
            json!([
                {"id": "a", "kind": "caption", "timeline_range": {"start_frame": 0, "end_frame": 10}},
                {"id": "a", "kind": "caption", "timeline_range": {"start_frame": 10, "end_frame": 20}}
            ]),
            SpeechRhythmErrorCode::DuplicateId,
            "$.anchors[1].id",
        ),
        (
            json!([{"id": "a", "kind": "caption", "timeline_range": {"start_frame": 0, "end_frame": 10}, "at_ms": 100}]),
            SpeechRhythmErrorCode::InvalidAnchor,
            "$.anchors[0]",
        ),
        (
            json!([{"id": "a", "kind": "caption"}]),
            SpeechRhythmErrorCode::InvalidAnchor,
            "$.anchors[0]",
        ),
        (
            json!([{"id": "a", "kind": "caption", "timeline_range": {"start_frame": 90, "end_frame": 101}}]),
            SpeechRhythmErrorCode::InvalidAnchor,
            "$.anchors[0].timeline_range",
        ),
        (
            json!([{"id": "a", "kind": "caption", "timeline_range": {"start_frame": 20, "end_frame": 20}}]),
            SpeechRhythmErrorCode::InvalidAnchor,
            "$.anchors[0].timeline_range",
        ),
        (
            json!([{"id": "a", "kind": "audio", "at_ms": 4294967295u32}]),
            SpeechRhythmErrorCode::InvalidAnchor,
            "$.anchors[0].at_ms",
        ),
    ] {
        let value = rhythm_input_value(
            &fixture,
            "natural",
            speakers.clone(),
            json!([]),
            None,
            anchors,
        );
        let error = try_plan(&value).expect_err("invalid anchor");
        assert_eq!(error.code, code);
        assert_eq!(error.path, expected_path);
    }

    // at_ms anchor without timing.rate -> MissingRate.
    let mut no_rate = rhythm_input_value(
        &fixture,
        "natural",
        speakers.clone(),
        json!([]),
        None,
        json!([{"id": "a", "kind": "audio", "at_ms": 1000}]),
    );
    no_rate["candidate_input"]["timing"]
        .as_object_mut()
        .unwrap()
        .remove("rate");
    let error = try_plan(&no_rate).expect_err("missing rate");
    assert_eq!(error.code, SpeechRhythmErrorCode::MissingRate);
    assert_eq!(error.path, "$.anchors[0].at_ms");

    // Candidate input errors are wrapped with candidate_code, never panic.
    let mut reversed = valid.clone();
    reversed["candidate_input"]["pauses"][0]["timeline_end_frame"] = json!(19);
    let error = try_plan(&reversed).expect_err("reversed pause");
    assert_eq!(error.code, SpeechRhythmErrorCode::CandidateInputInvalid);
    assert!(error.context["candidate_code"].is_string());

    let mut zero_speed = valid.clone();
    zero_speed["candidate_input"]["timing"]["clips"][0]["speed"] = json!(0.0);
    let error = try_plan(&zero_speed).expect_err("zero speed");
    assert_eq!(error.code, SpeechRhythmErrorCode::CandidateInputInvalid);

    let mut outside = valid.clone();
    outside["candidate_input"]["pauses"][0]["source_end_frame"] = json!(150);
    let error = try_plan(&outside).expect_err("pause outside clip");
    assert_eq!(error.code, SpeechRhythmErrorCode::CandidateInputInvalid);

    let mut overlapping = valid.clone();
    overlapping["candidate_input"]["pauses"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "id": "p2",
            "timeline_start_frame": 25,
            "timeline_end_frame": 35,
            "source_start_frame": 25,
            "source_end_frame": 35,
            "confidence": 0.95,
            "sentence_id": "s1",
        }));
    let error = try_plan(&overlapping).expect_err("overlapping pauses");
    assert_eq!(error.code, SpeechRhythmErrorCode::CandidateInputInvalid);

    // JSON unknown fields/enum values are rejected at deserialization.
    let mut unknown_field = valid.clone();
    unknown_field["extra"] = json!(true);
    assert!(serde_json::from_value::<SpeechRhythmInput>(unknown_field).is_err());
    let mut bad_kind = valid.clone();
    bad_kind["pause_contexts"] = json!([{"pause_id": "p1", "kind": "shouting"}]);
    assert!(serde_json::from_value::<SpeechRhythmInput>(bad_kind).is_err());
    let mut bad_mode = valid.clone();
    bad_mode["candidate_input"]["mode"] = json!("fastest");
    assert!(serde_json::from_value::<SpeechRhythmInput>(bad_mode).is_err());

    // Direct struct extremes / NaN never panic and return structured errors.
    let base: SpeechRhythmInput = serde_json::from_value(valid.clone()).expect("input");
    let mut nan_ratio = base.clone();
    nan_ratio.speakers[0].natural_keep_ratio = Some(f32::NAN);
    assert_eq!(
        generate_speech_rhythm_plan(&nan_ratio).unwrap_err().code,
        SpeechRhythmErrorCode::InvalidProfile
    );
    let mut nan_policy = base.clone();
    nan_policy.policy.confidence_floor = f32::NAN;
    assert_eq!(
        generate_speech_rhythm_plan(&nan_policy).unwrap_err().code,
        SpeechRhythmErrorCode::InvalidPolicy
    );
    let mut extreme_profile = base.clone();
    extreme_profile.speakers[0].median_pause_frames = i64::MAX;
    assert_eq!(
        generate_speech_rhythm_plan(&extreme_profile).unwrap_err().code,
        SpeechRhythmErrorCode::InvalidProfile
    );
    let mut extreme_margin = base.clone();
    extreme_margin.policy.preserve_tail_margin_frames = i64::MAX;
    assert_eq!(
        generate_speech_rhythm_plan(&extreme_margin).unwrap_err().code,
        SpeechRhythmErrorCode::InvalidPolicy
    );
    let mut extreme_anchor = base.clone();
    extreme_anchor.anchors.push(SpeechTimelineAnchor {
        id: "extreme".to_string(),
        kind: SpeechAnchorKind::Audio,
        timeline_range: None,
        at_ms: Some(u32::MAX),
    });
    assert_eq!(
        generate_speech_rhythm_plan(&extreme_anchor).unwrap_err().code,
        SpeechRhythmErrorCode::InvalidAnchor
    );
    let mut adjusted_policy = base.clone();
    adjusted_policy.policy = SpeechRhythmPolicy {
        calibration_slack_frames: 1,
        ..SpeechRhythmPolicy::default()
    };
    assert!(generate_speech_rhythm_plan(&adjusted_policy).is_ok());

    // Explicit direct types construct cleanly (serde shape sanity).
    let input: SpeechRhythmInput = serde_json::from_value(valid).expect("input");
    let timing_clone: &SpeechTimingSnapshot = &input.candidate_input.timing;
    assert_eq!(timing_clone.clips.len(), 1);
}

// ---------------------------------------------------------------------------
// 9. ID control-character rejection + to_text escaping fallback
// ---------------------------------------------------------------------------

#[test]
fn control_characters_in_ids_are_rejected_and_text_output_is_escaped() {
    let fixture = base_valid_fixture();
    let valid = rhythm_input_value(
        &fixture,
        "natural",
        json!([fast_speaker(&["s1"])]),
        json!([]),
        None,
        json!([]),
    );
    assert!(try_plan(&valid).is_ok(), "normal IDs must still be accepted");

    let expect_control_error = |mutate: &dyn Fn(&mut Value),
                                expected_code: SpeechRhythmErrorCode,
                                expected_path: &str,
                                expected_kind: &str| {
        let mut value = valid.clone();
        mutate(&mut value);
        let error = try_plan(&value).expect_err("control character ID must be rejected");
        assert_eq!(error.code, expected_code, "path={}", error.path);
        assert_eq!(error.path, expected_path);
        assert_eq!(error.context["reason"], "control_character");
        assert_eq!(error.context["kind"], expected_kind);
        assert!(error.context["codepoint"].is_u64());
        assert!(
            !error.message.chars().any(char::is_control),
            "error message must not contain raw control chars: {:?}",
            error.message
        );
        let encoded = serde_json::to_string(&error).expect("error serializes");
        assert!(!encoded.contains('\n'));
        assert!(!encoded.contains('\u{1b}'));
        assert!(!encoded.contains("INJECTED\n"));
    };

    // Speaker / sentence IDs.
    expect_control_error(
        &|v| v["speakers"][0]["speaker_id"] = json!("fast\nINJECTED SPEAKER"),
        SpeechRhythmErrorCode::InvalidProfile,
        "$.speakers[0].speaker_id",
        "speaker",
    );
    expect_control_error(
        &|v| v["speakers"][0]["sentence_ids"][0] = json!("s1\tINJECTED SENTENCE"),
        SpeechRhythmErrorCode::InvalidProfile,
        "$.speakers[0].sentence_ids[0]",
        "sentence",
    );
    expect_control_error(
        &|v| {
            v["candidate_input"]["snapshot"]["clips"][0]["sentences"][0]["id"] =
                json!("s1\u{001b}INJECTED SENTENCE")
        },
        SpeechRhythmErrorCode::InvalidInput,
        "$.candidate_input.snapshot.clips[0].sentences[0].id",
        "sentence",
    );

    // Pause IDs (candidate input and per-pause context).
    expect_control_error(
        &|v| v["candidate_input"]["pauses"][0]["id"] = json!("p1\rINJECTED PAUSE"),
        SpeechRhythmErrorCode::InvalidInput,
        "$.candidate_input.pauses[0].id",
        "pause",
    );
    expect_control_error(
        &|v| v["candidate_input"]["pauses"][0]["id"] = json!("p1\u{0085}INJECTED C1"),
        SpeechRhythmErrorCode::InvalidInput,
        "$.candidate_input.pauses[0].id",
        "pause",
    );
    expect_control_error(
        &|v| v["pause_contexts"] = json!([{"pause_id": "p1\nINJECTED CONTEXT"}]),
        SpeechRhythmErrorCode::InvalidInput,
        "$.pause_contexts[0].pause_id",
        "pause",
    );

    // Clip IDs (snapshot + timing instance) and source ID.
    expect_control_error(
        &|v| v["candidate_input"]["snapshot"]["clips"][0]["id"] = json!("c1\nINJECTED CLIP"),
        SpeechRhythmErrorCode::InvalidInput,
        "$.candidate_input.snapshot.clips[0].id",
        "clip",
    );
    expect_control_error(
        &|v| v["candidate_input"]["timing"]["clips"][0]["id"] = json!("c1\tINJECTED CLIP"),
        SpeechRhythmErrorCode::InvalidInput,
        "$.candidate_input.timing.clips[0].id",
        "clip",
    );
    expect_control_error(
        &|v| v["candidate_input"]["timing"]["clips"][0]["source_id"] = json!("assetA\u{001b}"),
        SpeechRhythmErrorCode::InvalidInput,
        "$.candidate_input.timing.clips[0].source_id",
        "source",
    );

    // Anchor IDs.
    expect_control_error(
        &|v| {
            v["anchors"] = json!([
                {"id": "a\nINJECTED ANCHOR", "kind": "caption", "timeline_range": {"start_frame": 0, "end_frame": 10}}
            ])
        },
        SpeechRhythmErrorCode::InvalidAnchor,
        "$.anchors[0].id",
        "anchor",
    );

    // Identity IDs: project / snapshot / revision (snapshot and timing envelopes).
    expect_control_error(
        &|v| v["candidate_input"]["snapshot"]["project_id"] = json!("p1\nINJECTED PROJECT"),
        SpeechRhythmErrorCode::InvalidInput,
        "$.candidate_input.snapshot.project_id",
        "project",
    );
    expect_control_error(
        &|v| v["candidate_input"]["timing"]["project_id"] = json!("p1\tINJECTED PROJECT"),
        SpeechRhythmErrorCode::InvalidInput,
        "$.candidate_input.timing.project_id",
        "project",
    );
    expect_control_error(
        &|v| v["candidate_input"]["snapshot"]["snapshot_id"] = json!("idx1\nINJECTED SNAPSHOT"),
        SpeechRhythmErrorCode::InvalidInput,
        "$.candidate_input.snapshot.snapshot_id",
        "snapshot",
    );
    expect_control_error(
        &|v| v["candidate_input"]["snapshot"]["revision_id"] = json!("v1\u{001b}INJECTED REVISION"),
        SpeechRhythmErrorCode::InvalidInput,
        "$.candidate_input.snapshot.revision_id",
        "revision",
    );
    expect_control_error(
        &|v| v["candidate_input"]["timing"]["current_revision_id"] = json!("v1\nINJECTED CURRENT"),
        SpeechRhythmErrorCode::InvalidInput,
        "$.candidate_input.timing.current_revision_id",
        "revision",
    );

    // to_text() fallback: even a manually constructed hostile plan cannot inject lines.
    let value = rhythm_input_value(
        &fixture,
        "natural",
        json!([fast_speaker(&["s1"])]),
        json!([]),
        None,
        json!([{"id": "cap", "kind": "caption", "timeline_range": {"start_frame": 0, "end_frame": 10}}]),
    );
    let plan = try_plan(&value).expect("plan with anchor");
    let safe_text = plan.to_text();
    let mut hostile = plan.clone();
    hostile.project_id = "p1\nINJECTED PROJECT".to_string();
    hostile.snapshot_id = "idx1\rINJECTED SNAPSHOT".to_string();
    hostile.revision_id = "v1\tINJECTED REVISION".to_string();
    if let Some(decision) = hostile.decisions.first_mut() {
        decision.decision_id = "rhythm-0001\nINJECTED DECISION".to_string();
        decision.pause_id = "p1\u{001b}[31mINJECTED PAUSE".to_string();
        decision.clip_id = "c1\nINJECTED CLIP".to_string();
        decision.speaker_id = Some("fast\nINJECTED SPEAKER".to_string());
    }
    if let Some(anchor) = hostile.anchor_projections.first_mut() {
        anchor.anchor_id = "cap\nINJECTED ANCHOR".to_string();
    }
    let hostile_text = hostile.to_text();
    assert_eq!(
        hostile_text.lines().count(),
        safe_text.lines().count(),
        "escaped fields must not create extra lines"
    );
    assert!(
        !hostile_text
            .lines()
            .any(|line| line.trim_start().starts_with("INJECTED")),
        "raw newline injection must not create a forged line"
    );
    assert!(
        hostile_text
            .chars()
            .all(|ch| ch == '\n' || !ch.is_control()),
        "to_text must not emit raw control characters"
    );
    for expected in [
        "\\nINJECTED PROJECT",
        "\\rINJECTED SNAPSHOT",
        "\\tINJECTED REVISION",
        "\\nINJECTED DECISION",
        "\\u{1b}[31mINJECTED PAUSE",
        "\\nINJECTED CLIP",
        "\\nINJECTED SPEAKER",
        "\\nINJECTED ANCHOR",
    ] {
        assert!(
            hostile_text.contains(expected),
            "missing escaped field {expected:?} in:\n{hostile_text}"
        );
    }
    let hostile_json = serde_json::to_string(&hostile).expect("hostile plan json is valid");
    assert!(hostile_json.contains("\\nINJECTED"));
    assert!(!hostile_json.contains('\u{001b}'));
}

// ---------------------------------------------------------------------------
// 10. Tight keep reason: min-breath vs no-trim target
// ---------------------------------------------------------------------------

#[test]
fn tight_keep_reason_distinguishes_min_breath_from_no_trim_target() {
    let make_fixture = |start: i64, end: i64| {
        let clip = ClipSpec::new(
            "c1",
            "assetA",
            0,
            100,
            1.0,
            vec![SentenceSpec::new(
                "s1",
                vec![
                    WordSpec::new("w1", "开", 0, 5),
                    WordSpec::new("w2", "完", 80, 85),
                ],
            )],
        );
        Fixture::new(vec![clip], vec![PauseSpec::new("p1", "c1", start, end, "s1")])
    };

    // Large local median -> cap >= d; with tight_keep_ratio=1.0 target == d > min_breath.
    let large_profile = |ratio: Option<f32>| {
        let mut profile = speaker_json("large", &["s1"], 20, 40, 2);
        if let Some(ratio) = ratio {
            profile["tight_keep_ratio"] = json!(ratio);
        }
        json!([profile])
    };
    let fixture8 = make_fixture(20, 28); // d = 8 > min_breath = 2

    let ratio_one = plan(&fixture8, "tight", large_profile(Some(1.0)), json!([]));
    let d = decision(&ratio_one, "p1");
    assert_eq!(d.decision, SpeechRhythmDecisionKind::Keep);
    assert!(
        d.reason_codes
            .contains(&SpeechRhythmReasonCode::WithinRhythmThreshold),
        "{:?}",
        d.reason_codes
    );
    assert!(!d.reason_codes.contains(&SpeechRhythmReasonCode::WithinMinBreath));
    assert!(d.explanation.contains("无需裁剪"));
    assert_preserved(d);
    assert_eq!(ratio_one.summary.trim_decisions, 0);
    assert_execution_placeholders(&ratio_one.summary);

    // Ratio < 1 whose rounded target still equals d (8 * 0.95 = 7.6 -> 8).
    let ratio_rounds_to_same = plan(&fixture8, "tight", large_profile(Some(0.95)), json!([]));
    let d = decision(&ratio_rounds_to_same, "p1");
    assert_eq!(d.decision, SpeechRhythmDecisionKind::Keep);
    assert!(d.reason_codes.contains(&SpeechRhythmReasonCode::WithinRhythmThreshold));
    assert!(!d.reason_codes.contains(&SpeechRhythmReasonCode::WithinMinBreath));
    assert_preserved(d);

    // Same ratio=1.0 but small cap (< d) still trims: fast median 4 -> cap 2.
    let mut fast_ratio_one = fast_speaker(&["s1"]);
    fast_ratio_one["tight_keep_ratio"] = json!(1.0);
    let capped = plan(&fixture8, "tight", json!([fast_ratio_one]), json!([]));
    let d = decision(&capped, "p1");
    assert_trim_bounds(d);
    assert_eq!(d.target_keep_frames, 2);
    assert_eq!(d.removed_frames, 6);
    assert!(d.reason_codes.contains(&SpeechRhythmReasonCode::TightPauseTrim));

    // d == min_breath boundary stays WithinMinBreath (not WithinRhythmThreshold).
    let fixture2 = make_fixture(20, 22); // d = 2 == min_breath = 2
    let at_floor = plan(&fixture2, "tight", large_profile(None), json!([]));
    let d = decision(&at_floor, "p1");
    assert_eq!(d.decision, SpeechRhythmDecisionKind::Keep);
    assert!(d.reason_codes.contains(&SpeechRhythmReasonCode::WithinMinBreath));
    assert!(!d.reason_codes.contains(&SpeechRhythmReasonCode::WithinRhythmThreshold));
    assert!(d.explanation.contains("最小换气阈值"));
    assert_preserved(d);
    assert_eq!(at_floor.summary.trim_decisions, 0);
}

// ---------------------------------------------------------------------------
// 11. calibration_slack_frames=0 safety tradeoff (not a hard monotonic rule)
// ---------------------------------------------------------------------------

#[test]
fn slack_zero_can_leave_tight_below_natural_without_hard_monotonicity() {
    // 0.5x: pause source 40..55 -> timeline 80..110 (30 frames). Natural's ideal
    // boundaries [84,106) are even and roundtrip; Tight's ideal [81,108) has an
    // odd start that cannot roundtrip at half speed. With slack 0 Tight downgrades
    // to Review (0 removed) even though Natural trims 22 frames.
    let clip = ClipSpec::new(
        "c1",
        "assetA",
        0,
        200,
        0.5,
        vec![SentenceSpec::new(
            "s1",
            vec![
                WordSpec::new("w1", "前", 0, 10),
                WordSpec::new("w2", "后", 80, 90),
            ],
        )],
    );
    let fixture = Fixture::new(
        vec![clip],
        vec![PauseSpec::new("p1", "c1", 40, 55, "s1")],
    );
    let speakers = json!([speaker_json("mid", &["s1"], 6, 12, 3)]);

    let natural = plan(&fixture, "natural", speakers.clone(), json!([]));
    let natural_decision = decision(&natural, "p1");
    assert_trim_bounds(natural_decision);
    assert_eq!(natural_decision.timeline_range, SpeechFrameRange::new(80, 110));
    assert_eq!(
        natural_decision.removed_timeline_range,
        Some(SpeechFrameRange::new(84, 106))
    );
    assert_eq!(natural_decision.removed_frames, 22);
    assert_eq!(natural_decision.target_keep_frames, 8);
    assert!(!natural_decision.calibrated);

    let value = rhythm_input_value(
        &fixture,
        "tight",
        speakers.clone(),
        json!([]),
        Some(json!({"calibration_slack_frames": 0})),
        json!([]),
    );
    let tight_zero = try_plan(&value).expect("tight slack 0 plan");
    let tight_zero_decision = decision(&tight_zero, "p1");
    assert_eq!(tight_zero_decision.decision, SpeechRhythmDecisionKind::Review);
    assert!(!tight_zero_decision.executable && tight_zero_decision.review_required);
    assert!(
        tight_zero_decision
            .reason_codes
            .contains(&SpeechRhythmReasonCode::NonIntegralRoundtrip)
    );
    assert_preserved(tight_zero_decision);
    assert_eq!(tight_zero.summary.removed_timeline_frames, 0);
    assert!(
        tight_zero.summary.removed_timeline_frames
            < natural.summary.removed_timeline_frames,
        "known safety tradeoff: strict slack 0 may remove less than natural"
    );

    // With the default slack 2, Tight calibrates [81,108) -> [82,108) and removes 26.
    let tight_default = plan(&fixture, "tight", speakers, json!([]));
    let tight_decision = decision(&tight_default, "p1");
    assert_trim_bounds(tight_decision);
    assert!(tight_decision.calibrated);
    assert_eq!(
        tight_decision.removed_timeline_range,
        Some(SpeechFrameRange::new(82, 108))
    );
    assert_eq!(tight_decision.removed_frames, 26);
    assert_eq!(tight_decision.calibration_start_shift_frames, 1);
    assert_eq!(tight_decision.calibration_end_shift_frames, 0);
    assert!(tight_decision.removed_frames > natural_decision.removed_frames);
    assert!(natural_decision.removed_frames > tight_zero_decision.removed_frames);
}
