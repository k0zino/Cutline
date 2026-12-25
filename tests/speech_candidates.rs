//! T13-A：中文口播取舍候选生成（纯候选/纯契约层）集成测试。
//!
//! 全部使用固定离线 fixture；不读取真实转写/音频模型/工程存储，不执行编辑、
//! 不提交请求。覆盖重录、强调、语气词/口头禅、数字纠错、否定、演示停顿、
//! 锁定/保护区、安全窗口/变速/帧率边界、错误路径与 T29 请求转换。

use cutline::speech::{
    SpeechCandidateAction, SpeechCandidateDecision, SpeechCandidateErrorCode,
    SpeechCandidateInput, SpeechCandidateKind, SpeechCandidateReport, SpeechCandidateWord,
    SpeechCompileInput, SpeechConfidenceLevel, SpeechEdit, SpeechEditErrorCode, SpeechFrameRange,
    SpeechPauseWindow, SpeechProtectedRange,
    SpeechProtectionReason, SpeechReasonCode, SpeechRecordingDemoRange, SpeechRhythmMode,
    SpeechWordRole, compile_speech_request, generate_speech_candidates, validate_speech_request,
    SPEECH_CANDIDATES_SCHEMA_V1,
};
use serde_json::{Value, json};

#[derive(Clone)]
struct TestWord {
    id: String,
    text: String,
    start: i64,
    end: i64,
    confidence: Option<f32>,
    roles: Vec<&'static str>,
    locked: bool,
    protected: bool,
    delete_hint: Option<bool>,
    keep_hint: Option<bool>,
}

impl TestWord {
    fn new(id: &str, text: &str, start: i64, end: i64) -> Self {
        Self {
            id: id.to_string(),
            text: text.to_string(),
            start,
            end,
            confidence: None,
            roles: Vec::new(),
            locked: false,
            protected: false,
            delete_hint: None,
            keep_hint: None,
        }
    }

    fn conf(mut self, value: f32) -> Self {
        self.confidence = Some(value);
        self
    }

    fn role(mut self, role: &'static str) -> Self {
        self.roles.push(role);
        self
    }

    fn locked(mut self) -> Self {
        self.locked = true;
        self
    }

    fn protected(mut self) -> Self {
        self.protected = true;
        self
    }

    fn delete_hint(mut self) -> Self {
        self.delete_hint = Some(true);
        self
    }

    fn keep_hint(mut self) -> Self {
        self.keep_hint = Some(true);
        self
    }
}

fn word_json(word: &TestWord) -> Value {
    let mut object = json!({
        "id": word.id,
        "text": word.text,
    });
    if let Some(confidence) = word.confidence {
        object["confidence"] = json!(confidence);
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

/// One clip `c1`, one sentence `s1`, source==timeline==frames at 1.0x, 25fps.
fn single_sentence_value(words: &[TestWord], clip_end: i64) -> Value {
    let snapshot_words: Vec<Value> = words
        .iter()
        .map(|word| {
            let mut value = json!({"id": word.id});
            if word.locked {
                value["locked"] = json!(true);
            }
            if word.protected {
                value["protected"] = json!(true);
            }
            value
        })
        .collect();
    let timing_words: Vec<Value> = words
        .iter()
        .map(|word| {
            json!({
                "id": word.id,
                "source_start_frame": word.start,
                "source_end_frame": word.end,
                "timeline_start_frame": word.start,
                "timeline_end_frame": word.end,
            })
        })
        .collect();
    let text_entries: Vec<Value> = words.iter().map(word_json).collect();
    json!({
        "snapshot": {
            "snapshot_id": "idx1",
            "project_id": "p1",
            "revision_id": "v1",
            "clips": [{
                "id": "c1",
                "sentences": [{
                    "id": "s1",
                    "words": snapshot_words,
                }],
            }],
            "joins": [],
            "shots": [],
        },
        "timing": {
            "snapshot_id": "idx1",
            "project_id": "p1",
            "revision_id": "v1",
            "current_revision_id": "v1",
            "rate": {"num": 25, "den": 1},
            "clips": [{
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": clip_end,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": clip_end,
                "sentences": [{
                    "id": "s1",
                    "words": timing_words,
                }],
            }],
            "joins": [],
            "shots": [],
        },
        "words": text_entries,
        "pauses": [],
        "recording_demo_ranges": [],
        "protected_ranges": [],
    })
}

fn input_from(value: &Value) -> SpeechCandidateInput {
    serde_json::from_value(value.clone()).expect("fixture must deserialize")
}

fn report_from(value: &Value) -> SpeechCandidateReport {
    let input = input_from(value);
    generate_speech_candidates(&input).expect("fixture must generate candidates")
}

fn candidate_for_word<'a>(
    report: &'a SpeechCandidateReport,
    word_id: &str,
) -> Vec<&'a cutline::speech::WordActionCandidate> {
    report
        .candidates
        .iter()
        .filter(|candidate| candidate.word_ids.iter().any(|id| id == word_id))
        .collect()
}

fn word_candidate<'a>(
    report: &'a SpeechCandidateReport,
    word_id: &str,
    decision: SpeechCandidateDecision,
) -> &'a cutline::speech::WordActionCandidate {
    candidate_for_word(report, word_id)
        .into_iter()
        .find(|candidate| candidate.decision == decision)
        .unwrap_or_else(|| {
            panic!(
                "missing {decision:?} candidate for {word_id}; all={:#?}",
                report.candidates
            )
        })
}

fn assert_no_delete_touches(report: &SpeechCandidateReport, word_ids: &[&str]) {
    for candidate in &report.candidates {
        if candidate.decision == SpeechCandidateDecision::Delete {
            for word_id in word_ids {
                assert!(
                    !candidate.word_ids.iter().any(|id| id == word_id),
                    "protected word {word_id} appeared in delete candidate: {candidate:?}"
                );
            }
        }
    }
}

fn pause_candidate<'a>(
    report: &'a SpeechCandidateReport,
    pause_id: &str,
) -> &'a cutline::speech::WordActionCandidate {
    report
        .candidates
        .iter()
        .find(|candidate| candidate.pause_id.as_deref() == Some(pause_id))
        .unwrap_or_else(|| panic!("missing pause candidate {pause_id}; all={:#?}", report.candidates))
}

fn many_clips_value(clip_count: usize, deletions_per_clip: usize) -> Value {
    assert!((1..=2).contains(&deletions_per_clip));
    let clip_len = 30i64;
    let mut snapshot_clips = Vec::with_capacity(clip_count);
    let mut timing_clips = Vec::with_capacity(clip_count);
    let mut text_entries = Vec::with_capacity(clip_count * (deletions_per_clip + 1));
    for index in 0..clip_count {
        let clip_id = format!("c{index}");
        let sentence_id = format!("s{index}");
        let content_id = format!("w{index}n");
        let base = index as i64 * clip_len;

        let mut snapshot_word_ids = Vec::new();
        let mut timing_words = Vec::new();
        for deletion_index in 0..deletions_per_clip {
            let filler_id = format!("w{index}f{deletion_index}");
            let start = 5 + deletion_index as i64 * 7;
            let end = start + 3;
            snapshot_word_ids.push(json!({"id": filler_id}));
            timing_words.push(json!({
                "id": filler_id,
                "source_start_frame": start,
                "source_end_frame": end,
                "timeline_start_frame": base + start,
                "timeline_end_frame": base + end,
            }));
            text_entries.push(json!({
                "id": filler_id,
                "text": if deletion_index == 0 { "呃" } else { "额" },
                "confidence": 0.95,
            }));
        }
        snapshot_word_ids.push(json!({"id": content_id}));
        timing_words.push(json!({
            "id": content_id,
            "source_start_frame": 20,
            "source_end_frame": 24,
            "timeline_start_frame": base + 20,
            "timeline_end_frame": base + 24,
        }));
        text_entries.push(json!({
            "id": content_id,
            "text": "结束",
        }));

        snapshot_clips.push(json!({
            "id": clip_id,
            "sentences": [{
                "id": sentence_id,
                "words": snapshot_word_ids,
            }],
        }));
        timing_clips.push(json!({
            "id": clip_id,
            "source_id": "assetA",
            "source_in_frame": 0,
            "source_out_frame": clip_len,
            "speed": 1.0,
            "timeline_start_frame": base,
            "timeline_end_frame": base + clip_len,
            "sentences": [{
                "id": sentence_id,
                "words": timing_words,
            }],
        }));
    }
    json!({
        "snapshot": {
            "snapshot_id": "idx1",
            "project_id": "p1",
            "revision_id": "v1",
            "clips": snapshot_clips,
            "joins": [],
            "shots": [],
        },
        "timing": {
            "snapshot_id": "idx1",
            "project_id": "p1",
            "revision_id": "v1",
            "current_revision_id": "v1",
            "rate": {"num": 25, "den": 1},
            "clips": timing_clips,
            "joins": [],
            "shots": [],
        },
        "words": text_entries,
        "pauses": [],
        "recording_demo_ranges": [],
        "protected_ranges": [],
    })
}

#[test]
fn incomplete_restatement_deletes_only_old_prefix_and_keeps_final() {
    let words = vec![
        TestWord::new("w1", "我们", 10, 15),
        TestWord::new("w2", "今天", 15, 20),
        TestWord::new("w3", "我们", 24, 29),
        TestWord::new("w4", "今天", 29, 34),
        TestWord::new("w5", "讲", 34, 37),
        TestWord::new("w6", "三个", 37, 41),
        TestWord::new("w7", "问题", 41, 45),
    ];
    let value = single_sentence_value(&words, 80);
    let input = input_from(&value);
    let before = input.clone();
    let report = generate_speech_candidates(&input).expect("candidates");
    assert_eq!(input, before, "input must not be mutated");

    assert_eq!(report.schema_version, SPEECH_CANDIDATES_SCHEMA_V1);
    assert_eq!(report.snapshot_id, "idx1");
    assert_eq!(report.revision_id, "v1");
    assert_eq!(report.mode, SpeechRhythmMode::Natural);

    let old = word_candidate(&report, "w1", SpeechCandidateDecision::Delete);
    assert_eq!(old.kind, SpeechCandidateKind::Restatement);
    assert_eq!(old.action, SpeechCandidateAction::RemoveWords);
    assert_eq!(old.clip_id.as_deref(), Some("c1"));
    assert_eq!(old.sentence_id.as_deref(), Some("s1"));
    assert_eq!(old.first_word_id.as_deref(), Some("w1"));
    assert_eq!(old.last_word_id.as_deref(), Some("w2"));
    assert_eq!(old.word_ids, vec!["w1", "w2"]);
    assert_eq!(old.source_range, Some(SpeechFrameRange::new(10, 20)));
    assert_eq!(old.timeline_range, Some(SpeechFrameRange::new(10, 20)));
    assert!(!old.protected);
    assert!(old.protection.is_none());
    assert!(old.confidence.score >= 0.85);
    assert!(old.reason_codes.contains(&SpeechReasonCode::RestatementIncomplete));
    assert!(old.explanation.contains("重录") || old.explanation.contains("删除"));

    let window = old.safe_window.as_ref().expect("executable safe window");
    assert!(window.executable);
    assert!(window.roundtrip_exact);
    assert_eq!(window.clip_id, "c1");
    assert_eq!(window.source_id.as_deref(), Some("assetA"));
    assert_eq!(window.source_range, SpeechFrameRange::new(10, 20));
    assert_eq!(window.timeline_range, SpeechFrameRange::new(10, 20));
    assert_eq!(window.speed, 1.0);
    assert_eq!(window.source_margin_before_frames, 10);
    assert_eq!(window.source_margin_after_frames, 60);
    assert_eq!(window.timeline_margin_before_frames, 10);
    assert_eq!(window.timeline_margin_after_frames, 60);
    assert!(!window.touches_clip_start);
    assert!(!window.touches_clip_end);
    assert!(!window.touches_timeline_start);
    assert!(!window.touches_timeline_end);
    assert!(!window.zero_margin);

    // Only the old/incomplete attempt is deleted; the final complete version is kept.
    assert_no_delete_touches(&report, &["w3", "w4", "w5", "w6", "w7"]);
    let final_candidate = word_candidate(&report, "w3", SpeechCandidateDecision::Keep);
    assert_eq!(final_candidate.kind, SpeechCandidateKind::Restatement);
    assert!(
        final_candidate
            .reason_codes
            .contains(&SpeechReasonCode::FinalCompleteRestatement)
    );
    // The final complete version contains the protected quantity "三个".
    assert!(final_candidate.protected);
    assert!(
        final_candidate
            .reason_codes
            .contains(&SpeechReasonCode::NumberProtected)
    );
    assert_eq!(
        final_candidate.word_ids,
        vec!["w3", "w4", "w5", "w6", "w7"]
    );
    assert_eq!(final_candidate.first_word_id.as_deref(), Some("w3"));
    assert_eq!(final_candidate.last_word_id.as_deref(), Some("w7"));
    assert!(final_candidate.safe_window.is_none());

    assert_eq!(report.summary.protected_set_false_deletes, 0);
    assert_eq!(report.summary.low_confidence_deletes, 0);
    assert_eq!(report.summary.swallowed_words, 0);
    assert_eq!(report.summary.restored_pauses, 0);
    assert_eq!(report.summary.candidate_to_execution_deviation, 0);
    assert_eq!(report.summary.executed_edits, 0);
    assert_eq!(report.summary.delete_candidates, 1);

    // The delete candidate converts to a valid T29 remove_words request and compiles.
    let request = report
        .to_remove_words_request("p1", "req-restatement")
        .expect("convertible")
        .expect("has delete candidate");
    assert_eq!(request.edits.len(), 1);
    assert_eq!(
        request.edits[0],
        SpeechEdit::RemoveWords {
            clip: "c1".to_string(),
            first: "w1".to_string(),
            last_inclusive: "w2".to_string(),
        }
    );
    validate_speech_request(&request, &input.snapshot).expect("valid T29 request");
    let plan = compile_speech_request(
        &request,
        &SpeechCompileInput::new(&input.snapshot, &input.timing),
    )
    .expect("compiles against explicit timing");
    assert_eq!(
        plan.removed_timeline_ranges,
        vec![SpeechFrameRange::new(10, 20)]
    );
    assert_eq!(plan.remove_words[0].edit_index, 0);
    assert_eq!(plan.remove_words[0].first_word_id, "w1");
    assert_eq!(plan.remove_words[0].last_word_id, "w2");
}

#[test]
fn repeated_emphasis_and_single_token_restart_are_not_deleted() {
    // "这个功能，真的、真的很重要" -> keep both 真的, protected.
    let words = vec![
        TestWord::new("w1", "这个", 10, 14),
        TestWord::new("w2", "功能", 14, 18),
        TestWord::new("w3", "真的", 20, 24)
            .conf(0.99)
            .role("filler")
            .delete_hint(),
        TestWord::new("w4", "真的", 25, 29)
            .conf(0.99)
            .role("filler")
            .delete_hint(),
        TestWord::new("w5", "很", 29, 32),
        TestWord::new("w6", "重要", 32, 37),
    ];
    let report = report_from(&single_sentence_value(&words, 80));
    let emphasis = report
        .candidates
        .iter()
        .find(|candidate| candidate.kind == SpeechCandidateKind::Emphasis)
        .expect("emphasis candidate");
    assert_eq!(emphasis.decision, SpeechCandidateDecision::Keep);
    assert_eq!(emphasis.action, SpeechCandidateAction::KeepWord);
    assert_eq!(emphasis.word_ids, vec!["w3", "w4"]);
    assert!(emphasis.protected);
    assert_eq!(
        emphasis.protection.as_ref().map(|p| p.reason),
        Some(SpeechProtectionReason::Emphasis)
    );
    assert!(emphasis.reason_codes.contains(&SpeechReasonCode::EmphasisRepeat));
    assert!(emphasis.safe_window.is_none());
    assert_no_delete_touches(&report, &["w3", "w4"]);
    assert_eq!(report.summary.delete_candidates, 0);
    assert_eq!(report.summary.protected_set_false_deletes, 0);
    let input = input_from(&single_sentence_value(&words, 80));
    let request = report
        .to_remove_words_request("p1", "req-emphasis")
        .expect("conversion");
    assert!(request.is_none());
    let _ = input;
    // Deleting hints/roles never override emphasis protection.
    for candidate in candidate_for_word(&report, "w3") {
        assert_eq!(candidate.decision, SpeechCandidateDecision::Keep);
    }

    // "这个，这个方法其实挺简单": ambiguous single-token restart -> Review/Keep, never Delete.
    let ambiguous = vec![
        TestWord::new("a1", "这个", 10, 14),
        TestWord::new("a2", "这个", 14, 18),
        TestWord::new("a3", "方法", 18, 22),
        TestWord::new("a4", "其实", 22, 26),
        TestWord::new("a5", "挺", 26, 29),
        TestWord::new("a6", "简单", 29, 33),
    ];
    let ambiguous_report = report_from(&single_sentence_value(&ambiguous, 70));
    let old = word_candidate(&ambiguous_report, "a1", SpeechCandidateDecision::Review);
    assert_eq!(old.kind, SpeechCandidateKind::Restatement);
    assert_eq!(old.action, SpeechCandidateAction::Review);
    assert!(old.safe_window.is_none());
    assert!(old.reason_codes.contains(&SpeechReasonCode::AmbiguousContext));
    assert_eq!(ambiguous_report.summary.delete_candidates, 0);
    assert_no_delete_touches(&ambiguous_report, &["a1"]);
    let final_keep = word_candidate(&ambiguous_report, "a2", SpeechCandidateDecision::Keep);
    assert_eq!(final_keep.kind, SpeechCandidateKind::Restatement);
    assert!(final_keep.word_ids.contains(&"a6".to_string()));
}

#[test]
fn negation_and_amount_corrections_are_protected_and_never_deleted() {
    let words = vec![
        TestWord::new("w1", "不是", 10, 14)
            .conf(0.99)
            .delete_hint(),
        TestWord::new("w2", "三百", 14, 18).conf(0.99),
        TestWord::new("w3", "而是", 19, 23),
        TestWord::new("w4", "三百五十", 23, 28)
            .conf(0.99)
            .delete_hint(),
        TestWord::new("w5", "元", 28, 30),
    ];
    let report = report_from(&single_sentence_value(&words, 80));
    let w1 = word_candidate(&report, "w1", SpeechCandidateDecision::Keep);
    assert!(w1.protected);
    assert!(w1.reason_codes.contains(&SpeechReasonCode::NegationProtected));
    assert_eq!(
        w1.protection.as_ref().map(|p| p.reason),
        Some(SpeechProtectionReason::Negation)
    );
    assert!(w1.reason_codes.contains(&SpeechReasonCode::CorrectionMarkerProtected));
    assert!(w1.reason_codes.contains(&SpeechReasonCode::CorrectionRelationProtected));

    let w2 = word_candidate(&report, "w2", SpeechCandidateDecision::Keep);
    assert!(w2.protected);
    assert!(w2.reason_codes.contains(&SpeechReasonCode::SupersededAmountProtected));
    assert!(w2.reason_codes.contains(&SpeechReasonCode::NumberProtected));

    let w3 = word_candidate(&report, "w3", SpeechCandidateDecision::Keep);
    assert!(w3.protected);
    assert!(w3.reason_codes.contains(&SpeechReasonCode::CorrectionMarkerProtected));

    let w4 = word_candidate(&report, "w4", SpeechCandidateDecision::Keep);
    assert!(w4.protected);
    assert!(w4.reason_codes.contains(&SpeechReasonCode::CorrectedAmountProtected));
    assert_eq!(
        w4.protection.as_ref().map(|p| p.reason),
        Some(SpeechProtectionReason::CorrectedAmount)
    );
    assert!(w4.reason_codes.contains(&SpeechReasonCode::NumberProtected));

    let w5 = word_candidate(&report, "w5", SpeechCandidateDecision::Keep);
    assert!(w5.protected);
    assert!(w5.reason_codes.contains(&SpeechReasonCode::NumberProtected));

    assert_no_delete_touches(&report, &["w1", "w2", "w3", "w4", "w5"]);
    assert_eq!(report.summary.delete_candidates, 0);
    assert_eq!(report.summary.protected_set_false_deletes, 0);
    let input = input_from(&single_sentence_value(&words, 80));
    assert!(
        report
            .to_remove_words_request("p1", "req-correction")
            .expect("conversion")
            .is_none()
    );
    validate_speech_request(
        &cutline::speech::SpeechEditRequest {
            schema: "cutline.speech.v1".to_string(),
            project_id: "p1".to_string(),
            expected_revision: "v1".to_string(),
            index_snapshot: "idx1".to_string(),
            request_id: "noop-check".to_string(),
            edits: vec![],
        },
        &input.snapshot,
    )
    .expect_err("empty edits must stay invalid");

    // "原价是三百……不对，是三千": final amount and correction marker protected.
    let second = vec![
        TestWord::new("b1", "原价", 10, 14),
        TestWord::new("b2", "是", 14, 16),
        TestWord::new("b3", "三百", 18, 22),
        TestWord::new("b4", "不对", 24, 28),
        TestWord::new("b5", "是", 28, 30),
        TestWord::new("b6", "三千", 30, 34),
    ];
    let second_report = report_from(&single_sentence_value(&second, 80));
    let old_amount = word_candidate(&second_report, "b3", SpeechCandidateDecision::Keep);
    assert!(old_amount.protected);
    assert!(
        old_amount
            .reason_codes
            .contains(&SpeechReasonCode::SupersededAmountProtected)
    );
    let marker = word_candidate(&second_report, "b4", SpeechCandidateDecision::Keep);
    assert!(marker.protected);
    assert!(
        marker
            .reason_codes
            .contains(&SpeechReasonCode::CorrectionMarkerProtected)
    );
    let final_amount = word_candidate(&second_report, "b6", SpeechCandidateDecision::Keep);
    assert!(final_amount.protected);
    assert!(
        final_amount
            .reason_codes
            .contains(&SpeechReasonCode::CorrectedAmountProtected)
    );
    assert_no_delete_touches(&second_report, &["b3", "b4", "b6"]);
    assert_eq!(second_report.summary.delete_candidates, 0);
    assert_eq!(second_report.summary.protected_set_false_deletes, 0);

    // Standalone negation tokens 不/没/别/未/无 all protected, hints cannot delete.
    let negations = vec![
        TestWord::new("n1", "不", 10, 12).conf(0.99).delete_hint(),
        TestWord::new("n2", "没", 13, 15).conf(0.99).delete_hint(),
        TestWord::new("n3", "别", 16, 18).conf(0.99).delete_hint(),
        TestWord::new("n4", "未", 19, 21).conf(0.99).delete_hint(),
        TestWord::new("n5", "无", 22, 24).conf(0.99).delete_hint(),
    ];
    let negation_report = report_from(&single_sentence_value(&negations, 60));
    for id in ["n1", "n2", "n3", "n4", "n5"] {
        let candidate = word_candidate(&negation_report, id, SpeechCandidateDecision::Keep);
        assert!(candidate.protected, "{id} must be protected");
        assert!(
            candidate
                .reason_codes
                .contains(&SpeechReasonCode::NegationProtected),
            "{id} missing negation reason"
        );
    }
    assert_no_delete_touches(&negation_report, &["n1", "n2", "n3", "n4", "n5"]);
    assert_eq!(negation_report.summary.delete_candidates, 0);
}

#[test]
fn demo_context_and_recording_pauses_are_protected_while_plain_pauses_are_candidates() {
    let words = vec![
        TestWord::new("w1", "关键", 10, 14),
        TestWord::new("w2", "就", 14, 16),
        TestWord::new("w3", "在于", 16, 20),
        TestWord::new("w4", "演示", 24, 28),
        TestWord::new("w5", "菜单", 30, 34),
    ];
    let mut value = single_sentence_value(&words, 120);
    value["recording_demo_ranges"] = json!([
        {"id": "demo1", "timeline_start_frame": 60, "timeline_end_frame": 110, "label": "录屏操作"}
    ]);
    value["pauses"] = json!([
        {
            "id": "p_demo_range",
            "timeline_start_frame": 70,
            "timeline_end_frame": 80,
            "confidence": 0.99
        },
        {
            "id": "p_demo_sentence",
            "timeline_start_frame": 20,
            "timeline_end_frame": 24,
            "confidence": 0.99,
            "sentence_id": "s1"
        },
        {
            "id": "p_plain",
            "timeline_start_frame": 40,
            "timeline_end_frame": 50,
            "confidence": 0.95
        },
        {
            "id": "p_low",
            "timeline_start_frame": 52,
            "timeline_end_frame": 58,
            "confidence": 0.4
        }
    ]);
    let input = input_from(&value);
    let report = generate_speech_candidates(&input).expect("candidates");

    // All words in the sentence containing the "演示" keyword are protected.
    for id in ["w1", "w2", "w3", "w4", "w5"] {
        let candidate = word_candidate(&report, id, SpeechCandidateDecision::Keep);
        assert!(candidate.protected, "{id} should be demo-context protected");
        assert!(
            candidate
                .reason_codes
                .contains(&SpeechReasonCode::DemoContextProtected)
        );
        assert_eq!(candidate.kind, SpeechCandidateKind::DemoContext);
    }
    assert_no_delete_touches(&report, &["w1", "w2", "w3", "w4", "w5"]);

    let demo_range_pause = report
        .candidates
        .iter()
        .find(|candidate| candidate.pause_id.as_deref() == Some("p_demo_range"))
        .expect("demo range pause candidate");
    assert_eq!(demo_range_pause.kind, SpeechCandidateKind::DemoPause);
    assert_eq!(demo_range_pause.decision, SpeechCandidateDecision::Keep);
    assert_eq!(demo_range_pause.action, SpeechCandidateAction::KeepPause);
    assert!(demo_range_pause.protected);
    assert_eq!(
        demo_range_pause.protection.as_ref().map(|p| p.reason),
        Some(SpeechProtectionReason::DemoPause)
    );
    assert!(
        demo_range_pause
            .reason_codes
            .contains(&SpeechReasonCode::DemoPauseProtected)
    );
    assert!(
        demo_range_pause
            .reason_codes
            .contains(&SpeechReasonCode::RecordingOperationProtected)
    );
    assert!(demo_range_pause.safe_window.is_none());

    let demo_sentence_pause = report
        .candidates
        .iter()
        .find(|candidate| candidate.pause_id.as_deref() == Some("p_demo_sentence"))
        .expect("demo sentence pause candidate");
    assert_eq!(demo_sentence_pause.kind, SpeechCandidateKind::DemoPause);
    assert_eq!(demo_sentence_pause.decision, SpeechCandidateDecision::Keep);
    assert_eq!(demo_sentence_pause.action, SpeechCandidateAction::KeepPause);
    assert!(demo_sentence_pause.protected);
    assert!(demo_sentence_pause.safe_window.is_none());

    // No demo pause can become pause_trim/delete, even with 0.99 confidence.
    for pause_id in ["p_demo_range", "p_demo_sentence"] {
        for candidate in report
            .candidates
            .iter()
            .filter(|candidate| candidate.pause_id.as_deref() == Some(pause_id))
        {
            assert_ne!(candidate.decision, SpeechCandidateDecision::Delete);
            assert_ne!(candidate.action, SpeechCandidateAction::PauseTrim);
        }
    }
    assert_eq!(report.summary.demo_pause_candidates, 2);
    assert_eq!(report.summary.demo_pause_deletes, 0);

    // Ordinary non-demo high-confidence pause -> Delete + PauseTrim + safe window.
    let plain = report
        .candidates
        .iter()
        .find(|candidate| candidate.pause_id.as_deref() == Some("p_plain"))
        .expect("plain pause candidate");
    assert_eq!(plain.kind, SpeechCandidateKind::Pause);
    assert_eq!(plain.decision, SpeechCandidateDecision::Delete);
    assert_eq!(plain.action, SpeechCandidateAction::PauseTrim);
    assert!(!plain.protected);
    assert!(
        plain
            .reason_codes
            .contains(&SpeechReasonCode::RedundantPause)
    );
    let window = plain.safe_window.as_ref().expect("pause safe window");
    assert!(window.executable && window.roundtrip_exact);
    assert_eq!(window.source_range, SpeechFrameRange::new(40, 50));
    assert_eq!(window.timeline_range, SpeechFrameRange::new(40, 50));
    assert_eq!(window.source_margin_before_frames, 40);
    assert_eq!(window.source_margin_after_frames, 70);
    assert_eq!(window.timeline_margin_before_frames, 40);
    assert_eq!(window.timeline_margin_after_frames, 70);
    assert_eq!(report.summary.pause_trim_candidates, 1);

    // Low-confidence ordinary pause stays kept, never auto-trimmed.
    let low = report
        .candidates
        .iter()
        .find(|candidate| candidate.pause_id.as_deref() == Some("p_low"))
        .expect("low pause candidate");
    assert_eq!(low.decision, SpeechCandidateDecision::Keep);
    assert_eq!(low.action, SpeechCandidateAction::KeepPause);
    assert!(low.reason_codes.contains(&SpeechReasonCode::LowConfidence));
    assert!(low.safe_window.is_none());

    // Pause trim candidates are not converted into remove_words requests.
    assert!(
        report
            .to_remove_words_request("p1", "req-pauses")
            .expect("conversion")
            .is_none()
    );
}

#[test]
fn filler_confidence_rules_and_tone_particles() {
    let words = vec![
        TestWord::new("w1", "我", 10, 13),
        TestWord::new("w2", "嗯", 15, 18).conf(0.95),
        TestWord::new("w3", "同意", 20, 25),
        TestWord::new("w4", "呃", 27, 30).conf(0.4),
        TestWord::new("w5", "方案", 32, 36),
        TestWord::new("w6", "嗯", 38, 41).conf(0.75),
        TestWord::new("w7", "完成", 44, 48),
    ];
    let report = report_from(&single_sentence_value(&words, 80));

    let high = word_candidate(&report, "w2", SpeechCandidateDecision::Delete);
    assert_eq!(high.kind, SpeechCandidateKind::Filler);
    assert_eq!(high.action, SpeechCandidateAction::RemoveWords);
    assert!(high.confidence.score >= 0.85);
    assert!(high.reason_codes.contains(&SpeechReasonCode::FillerCandidate));
    assert!(high.reason_codes.contains(&SpeechReasonCode::FillerHesitation));
    let window = high.safe_window.as_ref().expect("filler safe window");
    assert_eq!(window.source_range, SpeechFrameRange::new(15, 18));
    assert_eq!(window.timeline_range, SpeechFrameRange::new(15, 18));
    assert_eq!(window.source_margin_before_frames, 15);
    assert_eq!(window.source_margin_after_frames, 62);
    assert!(window.executable && window.roundtrip_exact && !window.zero_margin);
    assert!(high.protection.is_none());
    assert!(!high.protected);

    let low = word_candidate(&report, "w4", SpeechCandidateDecision::Keep);
    assert_eq!(low.kind, SpeechCandidateKind::Filler);
    assert_eq!(low.action, SpeechCandidateAction::KeepWord);
    assert!(low.reason_codes.contains(&SpeechReasonCode::LowConfidence));
    assert!(low.safe_window.is_none());
    assert!(!low.protected);

    let medium = word_candidate(&report, "w6", SpeechCandidateDecision::Review);
    assert_eq!(medium.kind, SpeechCandidateKind::Filler);
    assert_eq!(medium.action, SpeechCandidateAction::Review);
    assert!(medium.reason_codes.contains(&SpeechReasonCode::AmbiguousContext));
    assert!(medium.safe_window.is_none());

    assert_eq!(report.summary.delete_candidates, 1);
    assert_eq!(report.summary.low_confidence_deletes, 0);
    assert_eq!(report.summary.delete_word_count, 1);
    // No delete candidate may be low/medium confidence.
    for candidate in &report.candidates {
        if candidate.decision == SpeechCandidateDecision::Delete {
            assert!(candidate.confidence.score >= 0.85);
            assert!(candidate.safe_window.is_some());
        }
    }

    // Response-initial "嗯，我同意" and sentence-final particle "吧" are protected tone.
    let tone_words = vec![
        TestWord::new("t1", "嗯", 10, 13).conf(0.99),
        TestWord::new("t2", "我", 14, 16),
        TestWord::new("t3", "同意", 17, 21),
        TestWord::new("t4", "吧", 22, 25).conf(0.99),
    ];
    let tone_report = report_from(&single_sentence_value(&tone_words, 60));
    let initial_tone = word_candidate(&tone_report, "t1", SpeechCandidateDecision::Keep);
    assert_eq!(initial_tone.kind, SpeechCandidateKind::Tone);
    assert!(initial_tone.protected);
    assert!(
        initial_tone
            .reason_codes
            .contains(&SpeechReasonCode::ToneResponseProtected)
    );
    let final_particle = word_candidate(&tone_report, "t4", SpeechCandidateDecision::Keep);
    assert_eq!(final_particle.kind, SpeechCandidateKind::Tone);
    assert!(final_particle.protected);
    assert!(
        final_particle
            .reason_codes
            .contains(&SpeechReasonCode::ToneParticleProtected)
    );
    assert_eq!(tone_report.summary.delete_candidates, 0);
}

#[test]
fn locked_and_explicit_protected_ranges_force_keep_and_never_delete() {
    let words = vec![
        TestWord::new("w1", "嗯", 10, 13).conf(0.99).locked(),
        TestWord::new("w2", "呃", 15, 18).conf(0.99),
        TestWord::new("w3", "唔", 20, 23).conf(0.99),
        TestWord::new("w4", "额", 25, 28).conf(0.99),
    ];
    let mut value = single_sentence_value(&words, 80);
    value["protected_ranges"] = json!([
        {
            "id": "r_words",
            "word_ids": ["w2"]
        },
        {
            "id": "r_timeline",
            "locked": true,
            "reason": "人工锁定演示",
            "timeline_start_frame": 19,
            "timeline_end_frame": 24
        }
    ]);
    let report = report_from(&value);

    let locked = word_candidate(&report, "w1", SpeechCandidateDecision::Keep);
    assert!(locked.protected);
    assert!(locked.reason_codes.contains(&SpeechReasonCode::LockedProtected));
    let protection = locked.protection.as_ref().expect("protection metadata");
    assert_eq!(protection.reason, SpeechProtectionReason::Locked);
    assert!(protection.locked);
    assert_eq!(protection.source_id.as_deref(), Some("w1"));

    let explicit_word = word_candidate(&report, "w2", SpeechCandidateDecision::Keep);
    assert!(explicit_word.protected);
    assert!(
        explicit_word
            .reason_codes
            .contains(&SpeechReasonCode::ExplicitRangeProtected)
    );
    assert_eq!(
        explicit_word.protection.as_ref().and_then(|p| p.source_id.as_deref()),
        Some("r_words")
    );

    let explicit_timeline = word_candidate(&report, "w3", SpeechCandidateDecision::Keep);
    assert!(explicit_timeline.protected);
    assert!(
        explicit_timeline
            .reason_codes
            .contains(&SpeechReasonCode::LockedProtected)
    );
    assert_eq!(
        explicit_timeline
            .protection
            .as_ref()
            .and_then(|p| p.source_id.as_deref()),
        Some("r_timeline")
    );
    assert!(explicit_timeline.safe_window.is_none());
    assert_no_delete_touches(&report, &["w1", "w2", "w3"]);

    let deletable = word_candidate(&report, "w4", SpeechCandidateDecision::Delete);
    assert_eq!(deletable.kind, SpeechCandidateKind::Filler);
    assert!(deletable.safe_window.as_ref().is_some_and(|w| w.executable));
    assert_eq!(report.summary.protected_word_count, 3);
    assert_eq!(report.summary.protected_set_false_deletes, 0);
    assert_eq!(report.summary.delete_candidates, 1);
    assert!(
        report
            .to_remove_words_request("p1", "req-protected")
            .expect("conversion")
            .is_some_and(|request| request.edits.len() == 1)
    );

    // Whole clip/sentence locked: even explicit delete hints cannot produce deletes.
    let mut locked_value = single_sentence_value(
        &[
            TestWord::new("x1", "嗯", 10, 13)
                .conf(0.99)
                .delete_hint(),
            TestWord::new("x2", "呃", 15, 18)
                .conf(0.99)
                .role("filler")
                .delete_hint(),
        ],
        60,
    );
    locked_value["snapshot"]["clips"][0]["locked"] = json!(true);
    let locked_report = report_from(&locked_value);
    assert_eq!(locked_report.summary.delete_candidates, 0);
    assert_eq!(locked_report.summary.protected_set_false_deletes, 0);
    assert!(locked_report.candidates.iter().all(|candidate| {
        candidate.decision == SpeechCandidateDecision::Keep && candidate.protected
    }));
    let locked_input = input_from(&locked_value);
    assert!(
        locked_report
            .to_remove_words_request("p1", "req-locked")
            .expect("conversion")
            .is_none()
    );
    let _ = locked_input;
}

#[test]
fn safe_window_no_margin_edges_and_speed_boundaries_never_exceed_bounds() {
    // Deleting the entire clip source: no margin -> Review, no delete.
    let full_clip = single_sentence_value(&[TestWord::new("w1", "呃", 0, 20).conf(0.99)], 20);
    let full_report = report_from(&full_clip);
    let candidate = word_candidate(&full_report, "w1", SpeechCandidateDecision::Review);
    assert_eq!(candidate.action, SpeechCandidateAction::Review);
    assert!(candidate.safe_window.is_none());
    assert!(candidate.reason_codes.contains(&SpeechReasonCode::NoSourceMargin));
    assert!(
        candidate
            .reason_codes
            .contains(&SpeechReasonCode::SafeWindowUnavailable)
    );
    assert_eq!(full_report.summary.delete_candidates, 0);

    // Word touching both clip edges / one clip edge -> edge zero margin -> Review.
    let edge_words = vec![
        TestWord::new("e1", "呃", 0, 5).conf(0.99),
        TestWord::new("e2", "额", 35, 40).conf(0.99),
    ];
    let edge_report = report_from(&single_sentence_value(&edge_words, 40));
    for id in ["e1", "e2"] {
        let candidate = word_candidate(&edge_report, id, SpeechCandidateDecision::Review);
        assert_eq!(candidate.action, SpeechCandidateAction::Review);
        assert!(candidate.safe_window.is_none());
        assert!(
            candidate
                .reason_codes
                .contains(&SpeechReasonCode::EdgeZeroMargin)
        );
    }
    assert_eq!(edge_report.summary.delete_candidates, 0);

    // 1.5x speed: source boundary 4 -> timeline 3 -> back to 5 != 4 -> non-integral.
    let speed_value = {
        let mut value = single_sentence_value(
            &[TestWord::new("s1w", "呃", 4, 8).conf(0.95)],
            60,
        );
        value["timing"]["clips"][0]["speed"] = json!(1.5);
        value["timing"]["clips"][0]["timeline_end_frame"] = json!(40);
        value["timing"]["clips"][0]["sentences"][0]["words"][0]
            ["timeline_start_frame"] = json!(3);
        value["timing"]["clips"][0]["sentences"][0]["words"][0]
            ["timeline_end_frame"] = json!(5);
        value
    };
    let speed_report = report_from(&speed_value);
    let blocked = word_candidate(&speed_report, "s1w", SpeechCandidateDecision::Review);
    assert_eq!(blocked.action, SpeechCandidateAction::Review);
    assert!(blocked.safe_window.is_none());
    assert!(blocked.reason_codes.contains(&SpeechReasonCode::SpeedBoundary));
    assert_eq!(speed_report.summary.delete_candidates, 0);

    // 2.0x speed: source 10..16 -> timeline 5..8 roundtrips exactly.
    let speed2_value = {
        let mut value = single_sentence_value(
            &[TestWord::new("s2w", "呃", 10, 16).conf(0.95)],
            100,
        );
        value["timing"]["clips"][0]["speed"] = json!(2.0);
        value["timing"]["clips"][0]["timeline_end_frame"] = json!(50);
        value["timing"]["clips"][0]["sentences"][0]["words"][0]
            ["timeline_start_frame"] = json!(5);
        value["timing"]["clips"][0]["sentences"][0]["words"][0]
            ["timeline_end_frame"] = json!(8);
        value
    };
    let speed2_report = report_from(&speed2_value);
    let deletable = word_candidate(&speed2_report, "s2w", SpeechCandidateDecision::Delete);
    let window = deletable.safe_window.as_ref().expect("2x safe window");
    assert_eq!(window.source_range, SpeechFrameRange::new(10, 16));
    assert_eq!(window.timeline_range, SpeechFrameRange::new(5, 8));
    assert_eq!(window.speed, 2.0);
    assert!(window.roundtrip_exact && window.executable);
    assert_eq!(window.source_margin_before_frames, 10);
    assert_eq!(window.source_margin_after_frames, 84);
    assert_eq!(window.timeline_margin_before_frames, 5);
    assert_eq!(window.timeline_margin_after_frames, 42);
    assert!(window.source_range.end_frame <= 100);
    assert!(window.timeline_range.end_frame <= 50);
}

#[test]
fn ntsc_30000_1001_and_25fps_rate_limits_use_exact_frame_floor() {
    // 1800s @ 30000/1001 = 53,946,053.94... -> floor 53,946 frames.
    let ntsc_words = vec![TestWord::new("w1", "呃", 100, 110).conf(0.95)];
    let mut ntsc_ok = single_sentence_value(&ntsc_words, 53_946);
    ntsc_ok["timing"]["rate"] = json!({"num": 30000, "den": 1001});
    let input = input_from(&ntsc_ok);
    let report = generate_speech_candidates(&input).expect("53946 frames allowed at 29.97fps");
    let candidate = word_candidate(&report, "w1", SpeechCandidateDecision::Delete);
    let window = candidate.safe_window.as_ref().expect("safe window");
    assert_eq!(window.source_range, SpeechFrameRange::new(100, 110));
    assert_eq!(window.timeline_range, SpeechFrameRange::new(100, 110));
    assert_eq!(window.source_margin_before_frames, 100);
    assert_eq!(window.source_margin_after_frames, 53_836);
    assert_eq!(window.timeline_margin_before_frames, 100);
    assert_eq!(window.timeline_margin_after_frames, 53_836);

    let mut ntsc_too_long = ntsc_ok.clone();
    ntsc_too_long["timing"]["clips"][0]["source_out_frame"] = json!(53_947);
    ntsc_too_long["timing"]["clips"][0]["timeline_end_frame"] = json!(53_947);
    let error = generate_speech_candidates(&input_from(&ntsc_too_long))
        .expect_err("53947 frames exceed 1800s at 29.97fps");
    assert_eq!(error.code, SpeechCandidateErrorCode::InvalidTiming);
    assert_eq!(error.path, "$.timing.clips");
    assert_eq!(error.context["max_frames"], 53_946);
    assert_eq!(error.context["max_seconds"], 1800);

    // 1800s @ 25fps = exactly 45,000 frames.
    let pal_words = vec![TestWord::new("w1", "呃", 100, 110).conf(0.95)];
    let mut pal_ok = single_sentence_value(&pal_words, 45_000);
    pal_ok["timing"]["rate"] = json!({"num": 25, "den": 1});
    let pal_input = input_from(&pal_ok);
    assert!(generate_speech_candidates(&pal_input).is_ok());
    let mut pal_too_long = pal_ok.clone();
    pal_too_long["timing"]["clips"][0]["source_out_frame"] = json!(45_001);
    pal_too_long["timing"]["clips"][0]["timeline_end_frame"] = json!(45_001);
    let error = generate_speech_candidates(&input_from(&pal_too_long))
        .expect_err("45001 frames exceed 1800s at 25fps");
    assert_eq!(error.code, SpeechCandidateErrorCode::InvalidTiming);
    assert_eq!(error.context["max_frames"], 45_000);
}

#[test]
fn empty_input_succeeds_and_reports_empty_with_json_roundtrip() {
    let value = json!({
        "snapshot": {
            "snapshot_id": "idx0",
            "project_id": "p1",
            "revision_id": "v0",
            "clips": [],
            "joins": [],
            "shots": []
        },
        "timing": {
            "snapshot_id": "idx0",
            "project_id": "p1",
            "revision_id": "v0",
            "rate": {"num": 25, "den": 1},
            "clips": [],
            "joins": [],
            "shots": []
        },
        "words": [],
        "pauses": [],
        "recording_demo_ranges": [],
        "protected_ranges": []
    });
    let input = input_from(&value);
    let before = input.clone();
    let report = generate_speech_candidates(&input).expect("empty input succeeds");
    assert_eq!(input, before);
    assert_eq!(report.schema_version, SPEECH_CANDIDATES_SCHEMA_V1);
    assert_eq!(report.snapshot_id, "idx0");
    assert_eq!(report.revision_id, "v0");
    assert_eq!(report.mode, SpeechRhythmMode::Natural);
    assert!(report.candidates.is_empty());
    assert_eq!(report.summary.total_words, 0);
    assert_eq!(report.summary.total_candidates, 0);
    assert_eq!(report.summary.keep_candidates, 0);
    assert_eq!(report.summary.delete_candidates, 0);
    assert_eq!(report.summary.review_candidates, 0);
    assert_eq!(report.summary.protected_set_false_deletes, 0);
    assert_eq!(report.summary.candidate_to_execution_deviation, 0);
    assert!(
        report
            .to_remove_words_request("p1", "req-empty")
            .expect("conversion")
            .is_none()
    );
    let serialized = serde_json::to_value(&report).expect("report serializes");
    let roundtrip: SpeechCandidateReport =
        serde_json::from_value(serialized).expect("report roundtrips");
    assert_eq!(roundtrip, report);
}

#[test]
fn non_natural_modes_are_structured_unsupported_errors() {
    let base = single_sentence_value(
        &[TestWord::new("w1", "呃", 10, 13).conf(0.95)],
        60,
    );
    for mode in ["tight", "preserve_original"] {
        let mut value = base.clone();
        value["mode"] = json!(mode);
        let input = input_from(&value);
        let before = input.clone();
        let error = generate_speech_candidates(&input).expect_err("T13-B mode unsupported");
        assert_eq!(error.code, SpeechCandidateErrorCode::UnsupportedMode);
        assert_eq!(error.path, "$.mode");
        assert_eq!(error.context["actual"], mode);
        assert_eq!(error.context["allowed"], json!(["natural"]));
        assert_eq!(input, before);
        let serialized = serde_json::to_value(&error).expect("error serializes");
        assert_eq!(serialized["code"], "unsupported_mode");
    }
    let natural = input_from(&base);
    assert_eq!(natural.mode, SpeechRhythmMode::Natural);
    let report = generate_speech_candidates(&natural).expect("natural default works");
    assert_eq!(report.mode, SpeechRhythmMode::Natural);
}

#[test]
fn duplicate_missing_and_unknown_ids_are_structured_errors() {
    let base_words = vec![
        TestWord::new("w1", "嗯", 10, 13).conf(0.95),
        TestWord::new("w2", "呃", 15, 18).conf(0.95),
    ];
    let base = single_sentence_value(&base_words, 60);

    // Duplicate text entry ID.
    let mut duplicate_text = base.clone();
    duplicate_text["words"].as_array_mut().unwrap().push(json!({
        "id": "w1",
        "text": "嗯",
        "confidence": 0.95
    }));
    let error = generate_speech_candidates(&input_from(&duplicate_text)).expect_err("duplicate");
    assert_eq!(error.code, SpeechCandidateErrorCode::DuplicateId);
    assert_eq!(error.path, "$.words[2].id");

    // Unknown text entry word.
    let mut unknown_text = base.clone();
    unknown_text["words"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "w9", "text": "多余"}));
    let error = generate_speech_candidates(&input_from(&unknown_text)).expect_err("unknown");
    assert_eq!(error.code, SpeechCandidateErrorCode::UnknownWord);
    assert_eq!(error.path, "$.words[2].id");

    // Missing word text entry.
    let mut missing_text = base.clone();
    missing_text["words"].as_array_mut().unwrap().pop();
    let error = generate_speech_candidates(&input_from(&missing_text)).expect_err("missing");
    assert_eq!(error.code, SpeechCandidateErrorCode::MissingWordText);
    assert_eq!(error.path, "$.words");

    // Duplicate snapshot word IDs (global namespace).
    let mut duplicate_snapshot = base.clone();
    duplicate_snapshot["snapshot"]["clips"][0]["sentences"][0]["words"][1]["id"] = json!("w1");
    let error =
        generate_speech_candidates(&input_from(&duplicate_snapshot)).expect_err("snapshot dup");
    assert_eq!(error.code, SpeechCandidateErrorCode::InvalidSnapshot);
    assert_eq!(error.context["reason"], "duplicate_id");

    // Duplicate pause IDs.
    let mut duplicate_pause = base.clone();
    duplicate_pause["pauses"] = json!([
        {"id": "p1", "timeline_start_frame": 20, "timeline_end_frame": 25, "confidence": 0.9},
        {"id": "p1", "timeline_start_frame": 30, "timeline_end_frame": 35, "confidence": 0.9}
    ]);
    let error =
        generate_speech_candidates(&input_from(&duplicate_pause)).expect_err("pause dup");
    assert_eq!(error.code, SpeechCandidateErrorCode::DuplicateId);
    assert_eq!(error.context["kind"], "pause");

    // Unknown protected range word and sentence.
    let mut unknown_protected_word = base.clone();
    unknown_protected_word["protected_ranges"] = json!([
        {"id": "r1", "word_ids": ["w_missing"]}
    ]);
    let error = generate_speech_candidates(&input_from(&unknown_protected_word))
        .expect_err("unknown protected word");
    assert_eq!(error.code, SpeechCandidateErrorCode::UnknownWord);
    assert_eq!(error.path, "$.protected_ranges[0].word_ids[0]");

    let mut unknown_protected_sentence = base.clone();
    unknown_protected_sentence["protected_ranges"] = json!([
        {"id": "r1", "sentence_ids": ["s_missing"]}
    ]);
    let error = generate_speech_candidates(&input_from(&unknown_protected_sentence))
        .expect_err("unknown protected sentence");
    assert_eq!(error.code, SpeechCandidateErrorCode::UnknownSentence);
    assert_eq!(error.path, "$.protected_ranges[0].sentence_ids[0]");
}

#[test]
fn invalid_ranges_rates_speeds_confidence_and_extremes_never_panic() {
    let base = single_sentence_value(
        &[
            TestWord::new("w1", "嗯", 10, 13).conf(0.95),
            TestWord::new("w2", "呃", 15, 18).conf(0.95),
        ],
        60,
    );

    // Invalid pause ranges / overlaps / partial source.
    let mut bad_pause = base.clone();
    bad_pause["pauses"] = json!([
        {"id": "p1", "timeline_start_frame": 25, "timeline_end_frame": 25}
    ]);
    let error = generate_speech_candidates(&input_from(&bad_pause)).expect_err("pause range");
    assert_eq!(error.code, SpeechCandidateErrorCode::InvalidRange);

    let mut overlap_pause = base.clone();
    overlap_pause["pauses"] = json!([
        {"id": "p1", "timeline_start_frame": 11, "timeline_end_frame": 14}
    ]);
    let error = generate_speech_candidates(&input_from(&overlap_pause))
        .expect_err("pause overlaps word");
    assert_eq!(error.code, SpeechCandidateErrorCode::InvalidRange);
    assert_eq!(error.context["reason"], "pause_overlaps_word");

    let mut out_pause = base.clone();
    out_pause["pauses"] = json!([
        {"id": "p1", "timeline_start_frame": 50, "timeline_end_frame": 70}
    ]);
    let error = generate_speech_candidates(&input_from(&out_pause))
        .expect_err("pause out of timeline");
    assert_eq!(error.code, SpeechCandidateErrorCode::InvalidRange);

    let mut partial_source_pause = base.clone();
    partial_source_pause["pauses"] = json!([
        {
            "id": "p1",
            "timeline_start_frame": 20,
            "timeline_end_frame": 25,
            "source_start_frame": 20
        }
    ]);
    let error = generate_speech_candidates(&input_from(&partial_source_pause))
        .expect_err("partial pause source");
    assert_eq!(error.code, SpeechCandidateErrorCode::InvalidRange);

    // Invalid demo/protected ranges and empty protected selector.
    let mut bad_demo = base.clone();
    bad_demo["recording_demo_ranges"] = json!([
        {"id": "d1", "timeline_start_frame": 50, "timeline_end_frame": 61}
    ]);
    let error = generate_speech_candidates(&input_from(&bad_demo)).expect_err("demo range");
    assert_eq!(error.code, SpeechCandidateErrorCode::InvalidRange);

    let mut empty_protected = base.clone();
    empty_protected["protected_ranges"] = json!([{"id": "r1"}]);
    let error =
        generate_speech_candidates(&input_from(&empty_protected)).expect_err("empty selector");
    assert_eq!(error.code, SpeechCandidateErrorCode::InvalidValue);

    // Invalid speed values.
    for bad_speed in [0.0_f32, -1.0, 4.5, f32::NAN, f32::INFINITY] {
        let input = input_from(&base);
        let mut bad = input.clone();
        bad.timing.clips[0].speed = bad_speed;
        let before = bad.clone();
        let error = generate_speech_candidates(&bad).expect_err("bad speed");
        assert_eq!(error.code, SpeechCandidateErrorCode::InvalidSpeed);
        assert_eq!(error.path, "$.timing.clips[0].speed");
        assert_eq!(bad.words, before.words);
        assert_eq!(bad.snapshot, before.snapshot);
        assert_eq!(
            bad.timing.clips[0].source_out_frame,
            before.timing.clips[0].source_out_frame
        );
    }

    // Invalid rate (zero or outside project domain).
    for (num, den) in [(0u32, 1u32), (1, 0), (7, 3)] {
        let mut value = base.clone();
        value["timing"]["rate"] = json!({"num": num, "den": den});
        let error = generate_speech_candidates(&input_from(&value)).expect_err("bad rate");
        assert_eq!(error.code, SpeechCandidateErrorCode::InvalidRate);
        assert_eq!(error.path, "$.timing.rate");
    }

    // Invalid confidence values (including NaN directly on the typed input).
    let mut bad_conf = input_from(&base);
    bad_conf.words[0].confidence = Some(1.5);
    let error = generate_speech_candidates(&bad_conf).expect_err("confidence > 1");
    assert_eq!(error.code, SpeechCandidateErrorCode::InvalidConfidence);
    assert_eq!(error.path, "$.words[0].confidence");
    bad_conf.words[0].confidence = Some(f32::NAN);
    let error = generate_speech_candidates(&bad_conf).expect_err("NaN confidence");
    assert_eq!(error.code, SpeechCandidateErrorCode::InvalidConfidence);

    // Timing mismatch and extremes produce structured errors, not panics.
    let mut mismatch = base.clone();
    mismatch["timing"]["clips"][0]["sentences"][0]["words"][0]["timeline_start_frame"] = json!(11);
    let error = generate_speech_candidates(&input_from(&mismatch)).expect_err("timing mismatch");
    assert_eq!(error.code, SpeechCandidateErrorCode::TimingMismatch);

    let mut negative = input_from(&base);
    negative.timing.clips[0].sentences[0].words[0].source_start_frame = i64::MIN;
    let error = generate_speech_candidates(&negative).expect_err("negative extreme");
    assert_eq!(error.code, SpeechCandidateErrorCode::InvalidRange);

    let mut extreme = input_from(&base);
    extreme.timing.clips[0].source_out_frame = i64::MAX;
    extreme.timing.clips[0].timeline_end_frame = i64::MAX;
    let error = generate_speech_candidates(&extreme).expect_err("extreme timeline");
    assert!(matches!(
        error.code,
        SpeechCandidateErrorCode::TimingMismatch
            | SpeechCandidateErrorCode::InvalidTiming
            | SpeechCandidateErrorCode::InvalidRange
    ));
    assert!(error.context.is_object());

    // Invalid stale current revision.
    let mut stale = input_from(&base);
    stale.timing.current_revision_id = Some("v2".to_string());
    let error = generate_speech_candidates(&stale).expect_err("stale snapshot");
    assert_eq!(error.code, SpeechCandidateErrorCode::StaleSnapshot);
    assert_eq!(error.path, "$.timing.current_revision_id");
}

#[test]
fn control_chars_long_chinese_and_evidence_sanitization() {
    let long_text = format!("\u{0000}不{}", "很长的中文片段".repeat(500));
    let words = vec![
        TestWord::new("w1", "\u{0000}呃\u{0007}", 10, 13).conf(0.95),
        TestWord::new("w2", &long_text, 15, 20),
    ];
    let report = report_from(&single_sentence_value(&words, 100));
    let filler = word_candidate(&report, "w1", SpeechCandidateDecision::Delete);
    assert!(!filler.evidence.snippet.chars().any(|ch| ch.is_control()));
    assert_eq!(filler.evidence.snippet, "呃");
    assert!(!filler.evidence.truncated);

    let protected = word_candidate(&report, "w2", SpeechCandidateDecision::Keep);
    assert!(protected.protected);
    assert!(
        protected
            .reason_codes
            .contains(&SpeechReasonCode::NegationProtected)
    );
    assert!(protected.evidence.truncated);
    assert!(protected.evidence.snippet.chars().count() <= 81);
    assert!(protected.evidence.snippet.ends_with('…'));
    assert!(
        !protected
            .evidence
            .snippet
            .chars()
            .any(|ch| ch.is_control())
    );
}

#[test]
fn all_low_confidence_fillers_are_kept_and_never_convert() {
    let words = vec![
        TestWord::new("w1", "呃", 10, 13).conf(0.2),
        TestWord::new("w2", "额", 15, 18).conf(0.5),
        TestWord::new("w3", "那个", 20, 23)
            .conf(0.3)
            .role("filler"),
    ];
    let report = report_from(&single_sentence_value(&words, 60));
    assert_eq!(report.summary.delete_candidates, 0);
    assert_eq!(report.summary.low_confidence_deletes, 0);
    assert_eq!(report.summary.protected_set_false_deletes, 0);
    for id in ["w1", "w2", "w3"] {
        let candidate = word_candidate(&report, id, SpeechCandidateDecision::Keep);
        assert_eq!(candidate.kind, SpeechCandidateKind::Filler);
        assert_eq!(candidate.action, SpeechCandidateAction::KeepWord);
        assert!(candidate.reason_codes.contains(&SpeechReasonCode::LowConfidence));
        assert!(candidate.safe_window.is_none());
        assert!(!candidate.protected);
    }
    assert!(
        report
            .to_remove_words_request("p1", "req-low")
            .expect("conversion")
            .is_none()
    );
}

#[test]
fn stable_sort_json_roundtrip_readability_and_request_conversion_filters() {
    let words = vec![
        TestWord::new("w1", "我", 10, 13),
        TestWord::new("w2", "嗯", 15, 18).conf(0.95),
        TestWord::new("w3", "同意", 20, 25),
        TestWord::new("w4", "呃", 27, 30).conf(0.4),
        TestWord::new("w5", "方案", 32, 36),
        TestWord::new("w6", "呃", 38, 41).conf(0.95),
    ];
    let mut value = single_sentence_value(&words, 100);
    value["pauses"] = json!([
        {
            "id": "p_high",
            "timeline_start_frame": 50,
            "timeline_end_frame": 56,
            "confidence": 0.95
        },
        {
            "id": "p_low",
            "timeline_start_frame": 60,
            "timeline_end_frame": 64,
            "confidence": 0.4
        }
    ]);
    let input = input_from(&value);
    let before = input.clone();
    let report = generate_speech_candidates(&input).expect("candidates");
    let again = generate_speech_candidates(&input).expect("candidates repeat");
    assert_eq!(report, again, "deterministic output");
    assert_eq!(input, before, "input immutable");

    // Stable sorted order by timeline start/end/kind/decision.
    for pair in report.candidates.windows(2) {
        let a_start = pair[0].timeline_range.map(|range| range.start_frame).unwrap_or(i64::MAX);
        let b_start = pair[1].timeline_range.map(|range| range.start_frame).unwrap_or(i64::MAX);
        assert!(a_start <= b_start, "candidates must be ordered: {pair:?}");
    }
    for (index, candidate) in report.candidates.iter().enumerate() {
        assert_eq!(candidate.candidate_id, format!("cand-{:04}", index + 1));
    }

    let json_value = serde_json::to_value(&report).expect("serialize report");
    let roundtrip: SpeechCandidateReport =
        serde_json::from_value(json_value).expect("deserialize report");
    assert_eq!(roundtrip, report);
    let pretty = serde_json::to_string_pretty(&report).expect("pretty report");
    assert!(pretty.contains("\"schema_version\": \"cutline.speech.candidates.v1\""));
    assert!(pretty.contains("delete_candidates"));
    assert!(
        report
            .candidates
            .iter()
            .all(|candidate| !candidate.explanation.trim().is_empty())
    );

    let expected_delete_edits = report
        .candidates
        .iter()
        .filter(|candidate| {
            candidate.decision == SpeechCandidateDecision::Delete
                && candidate.action == SpeechCandidateAction::RemoveWords
                && candidate
                    .safe_window
                    .as_ref()
                    .is_some_and(|window| window.executable && window.roundtrip_exact)
        })
        .count();
    assert_eq!(expected_delete_edits, 2);
    let request = report
        .to_remove_words_request("p1", "req-mixed")
        .expect("request conversion")
        .expect("has delete candidates");
    assert_eq!(request.edits.len(), expected_delete_edits);
    assert_eq!(request.schema, "cutline.speech.v1");
    assert_eq!(request.project_id, "p1");
    assert_eq!(request.expected_revision, "v1");
    assert_eq!(request.index_snapshot, "idx1");
    assert_eq!(request.request_id, "req-mixed");
    // Pause trim delete is not representable as T29 remove_words.
    assert!(
        request
            .edits
            .iter()
            .all(|edit| matches!(edit, SpeechEdit::RemoveWords { .. }))
    );
    validate_speech_request(&request, &input.snapshot).expect("converted request valid");
    let plan = compile_speech_request(
        &request,
        &SpeechCompileInput::new(&input.snapshot, &input.timing),
    )
    .expect("converted request compiles");
    assert_eq!(
        plan.removed_timeline_ranges,
        vec![
            SpeechFrameRange::new(15, 18),
            SpeechFrameRange::new(38, 41)
        ]
    );

    // Pause trim candidate cannot convert to remove_words edit.
    let pause_candidate = report
        .candidates
        .iter()
        .find(|candidate| candidate.pause_id.as_deref() == Some("p_high"))
        .expect("pause candidate");
    assert_eq!(pause_candidate.decision, SpeechCandidateDecision::Delete);
    assert_eq!(pause_candidate.action, SpeechCandidateAction::PauseTrim);
    let error = pause_candidate
        .to_remove_words_edit()
        .expect_err("pause trim not convertible");
    assert_eq!(error.code, SpeechCandidateErrorCode::CandidateNotExecutable);

    // Low-confidence keep candidate also cannot convert.
    let keep_candidate = word_candidate(&report, "w4", SpeechCandidateDecision::Keep);
    let error = keep_candidate
        .to_remove_words_edit()
        .expect_err("keep not convertible");
    assert_eq!(error.code, SpeechCandidateErrorCode::CandidateNotExecutable);

    // Request envelope validation.
    let error = report
        .to_remove_words_request("", "req")
        .expect_err("empty project_id");
    assert_eq!(error.code, SpeechCandidateErrorCode::RequestEnvelopeInvalid);
    assert_eq!(error.path, "$.project_id");
    let error = report
        .to_remove_words_request("p1", " req")
        .expect_err("padded request_id");
    assert_eq!(error.code, SpeechCandidateErrorCode::RequestEnvelopeInvalid);
    assert_eq!(error.path, "$.request_id");
}

#[test]
fn public_types_roundtrip_and_rules_do_not_trust_delete_hints_alone() {
    // A plain content word with delete_hint + high confidence but no filler/
    // restatement text evidence must not be deleted.
    let words = vec![
        TestWord::new("cw1", "关键", 10, 14)
            .conf(0.99)
            .role("filler")
            .delete_hint(),
        TestWord::new("cw2", "结论", 16, 20).conf(0.99),
    ];
    let value = single_sentence_value(&words, 60);
    let input = input_from(&value);
    assert_eq!(input.mode, SpeechRhythmMode::Natural);
    assert_eq!(input.words[0].roles, vec![SpeechWordRole::Filler]);
    assert_eq!(input.words[0].delete_hint, Some(true));
    // Deserialize/serialize input roundtrip keeps the same shape.
    let serialized = serde_json::to_value(&input).expect("input serializes");
    let roundtrip: SpeechCandidateInput =
        serde_json::from_value(serialized).expect("input roundtrips");
    assert_eq!(roundtrip, input);

    let report = generate_speech_candidates(&input).expect("candidates");
    assert_eq!(report.summary.delete_candidates, 0);
    assert!(report.candidates.iter().all(|candidate| {
        candidate.decision != SpeechCandidateDecision::Delete
    }));
    assert_eq!(report.summary.protected_set_false_deletes, 0);

    // Public pause/protected/demo structs JSON roundtrip.
    let pause = SpeechPauseWindow {
        id: "p1".to_string(),
        timeline_start_frame: 30,
        timeline_end_frame: 35,
        source_start_frame: None,
        source_end_frame: None,
        confidence: Some(0.9),
        protected: false,
        demo: false,
        sentence_id: None,
    };
    let pause_roundtrip: SpeechPauseWindow =
        serde_json::from_value(serde_json::to_value(&pause).unwrap()).unwrap();
    assert_eq!(pause_roundtrip, pause);

    let demo = SpeechRecordingDemoRange {
        id: "d1".to_string(),
        timeline_start_frame: 40,
        timeline_end_frame: 50,
        label: Some("录屏".to_string()),
    };
    let demo_roundtrip: SpeechRecordingDemoRange =
        serde_json::from_value(serde_json::to_value(&demo).unwrap()).unwrap();
    assert_eq!(demo_roundtrip, demo);

    let protected = SpeechProtectedRange {
        id: "r1".to_string(),
        locked: true,
        reason: Some("人工".to_string()),
        word_ids: vec!["cw1".to_string()],
        sentence_ids: vec![],
        timeline_start_frame: None,
        timeline_end_frame: None,
    };
    let protected_roundtrip: SpeechProtectedRange =
        serde_json::from_value(serde_json::to_value(&protected).unwrap()).unwrap();
    assert_eq!(protected_roundtrip, protected);

    let candidate_word = SpeechCandidateWord {
        id: "c1".to_string(),
        text: "关键".to_string(),
        confidence: Some(0.9),
        roles: vec![SpeechWordRole::Filler],
        delete_hint: Some(true),
        keep_hint: None,
    };
    let candidate_word_roundtrip: SpeechCandidateWord =
        serde_json::from_value(serde_json::to_value(&candidate_word).unwrap()).unwrap();
    assert_eq!(candidate_word_roundtrip, candidate_word);
}

#[test]
fn snapshot_flags_sentence_ids_and_keep_hint_are_always_kept() {
    let words = vec![
        TestWord::new("p1", "呃", 10, 13).conf(0.99).protected(),
        TestWord::new("p2", "额", 15, 18).conf(0.99),
        TestWord::new("p3", "唔", 20, 23).conf(0.99).keep_hint(),
        TestWord::new("p4", "结束", 25, 30),
    ];
    let report = report_from(&single_sentence_value(&words, 60));
    let word_protected = word_candidate(&report, "p1", SpeechCandidateDecision::Keep);
    assert!(word_protected.protected);
    assert!(
        word_protected
            .reason_codes
            .contains(&SpeechReasonCode::ProtectedContext)
    );
    assert_eq!(
        word_protected.protection.as_ref().map(|p| p.reason),
        Some(SpeechProtectionReason::Protected)
    );
    assert_eq!(
        word_protected
            .protection
            .as_ref()
            .and_then(|p| p.source_id.as_deref()),
        Some("p1")
    );
    let keep_hint = word_candidate(&report, "p3", SpeechCandidateDecision::Keep);
    assert!(keep_hint.protected);
    assert!(
        keep_hint
            .reason_codes
            .contains(&SpeechReasonCode::ProtectedContext)
    );
    assert_no_delete_touches(&report, &["p1", "p3"]);
    // p2 is a plain mid-sentence filler with high confidence and margins -> delete.
    let plain = word_candidate(&report, "p2", SpeechCandidateDecision::Delete);
    assert_eq!(plain.kind, SpeechCandidateKind::Filler);
    assert_eq!(report.summary.protected_set_false_deletes, 0);

    // Explicit sentence_ids selector protects every word in the sentence.
    let mut sentence_range = single_sentence_value(
        &[
            TestWord::new("q1", "呃", 10, 13).conf(0.99),
            TestWord::new("q2", "结束", 15, 20),
        ],
        60,
    );
    sentence_range["protected_ranges"] =
        json!([{"id": "r_sentence", "sentence_ids": ["s1"]}]);
    let sentence_report = report_from(&sentence_range);
    assert_eq!(sentence_report.summary.delete_candidates, 0);
    for id in ["q1", "q2"] {
        let candidate = word_candidate(&sentence_report, id, SpeechCandidateDecision::Keep);
        assert!(candidate.protected);
        assert_eq!(
            candidate
                .protection
                .as_ref()
                .and_then(|p| p.source_id.as_deref()),
            Some("r_sentence")
        );
    }

    // Snapshot sentence locked flag protects all words.
    let mut sentence_locked = single_sentence_value(
        &[
            TestWord::new("l1", "呃", 10, 13).conf(0.99),
            TestWord::new("l2", "结束", 15, 20),
        ],
        60,
    );
    sentence_locked["snapshot"]["clips"][0]["sentences"][0]["locked"] = json!(true);
    let locked_report = report_from(&sentence_locked);
    assert_eq!(locked_report.summary.delete_candidates, 0);
    let l1 = word_candidate(&locked_report, "l1", SpeechCandidateDecision::Keep);
    assert!(l1.protected);
    assert!(l1.reason_codes.contains(&SpeechReasonCode::LockedProtected));
    assert_eq!(
        l1.protection.as_ref().and_then(|p| p.source_id.as_deref()),
        Some("s1")
    );
}

#[test]
fn pauses_in_locked_or_protected_clip_sentence_and_range_stay_keep() {
    let base_words = vec![
        TestWord::new("w1", "开始", 10, 14),
        TestWord::new("w2", "结束", 16, 20),
    ];

    // clip locked/protected, pause without sentence_id.
    for (field, expected_reason, expected_code, expected_locked) in [
        (
            "locked",
            SpeechProtectionReason::Locked,
            SpeechReasonCode::LockedProtected,
            true,
        ),
        (
            "protected",
            SpeechProtectionReason::Protected,
            SpeechReasonCode::ProtectedContext,
            false,
        ),
    ] {
        let mut value = single_sentence_value(&base_words, 60);
        value["snapshot"]["clips"][0][field] = json!(true);
        value["pauses"] = json!([{
            "id": "p_clip",
            "timeline_start_frame": 24,
            "timeline_end_frame": 30,
            "confidence": 0.99
        }]);
        let report = report_from(&value);
        let candidate = pause_candidate(&report, "p_clip");
        assert_eq!(candidate.decision, SpeechCandidateDecision::Keep);
        assert_eq!(candidate.action, SpeechCandidateAction::KeepPause);
        assert!(candidate.protected);
        assert!(candidate.safe_window.is_none());
        let protection = candidate.protection.as_ref().expect("protection");
        assert_eq!(protection.reason, expected_reason);
        assert_eq!(protection.source_id.as_deref(), Some("c1"));
        assert_eq!(protection.locked, expected_locked);
        assert!(candidate.reason_codes.contains(&expected_code));
        assert!(report.summary.protected_pause_candidates >= 1);
        assert_eq!(report.summary.protected_set_false_deletes, 0);
        assert!(
            report
                .candidates
                .iter()
                .all(|c| c.pause_id.as_deref() != Some("p_clip")
                    || c.decision != SpeechCandidateDecision::Delete)
        );
    }

    // sentence locked/protected: pause inside sentence span without sentence_id,
    // and pause with sentence_id outside the span.
    for (field, expected_reason, expected_code, expected_locked) in [
        (
            "locked",
            SpeechProtectionReason::Locked,
            SpeechReasonCode::LockedProtected,
            true,
        ),
        (
            "protected",
            SpeechProtectionReason::Protected,
            SpeechReasonCode::ProtectedContext,
            false,
        ),
    ] {
        let mut value = single_sentence_value(&base_words, 60);
        value["snapshot"]["clips"][0]["sentences"][0][field] = json!(true);
        value["pauses"] = json!([
            {
                "id": "p_sentence_span",
                "timeline_start_frame": 14,
                "timeline_end_frame": 16,
                "confidence": 0.99
            },
            {
                "id": "p_sentence_id",
                "timeline_start_frame": 24,
                "timeline_end_frame": 30,
                "confidence": 0.99,
                "sentence_id": "s1"
            }
        ]);
        let report = report_from(&value);
        for pause_id in ["p_sentence_span", "p_sentence_id"] {
            let candidate = pause_candidate(&report, pause_id);
            assert_eq!(candidate.decision, SpeechCandidateDecision::Keep);
            assert_eq!(candidate.action, SpeechCandidateAction::KeepPause);
            assert!(candidate.protected);
            assert!(candidate.safe_window.is_none());
            let protection = candidate.protection.as_ref().expect("protection");
            assert_eq!(protection.reason, expected_reason);
            assert_eq!(protection.source_id.as_deref(), Some("s1"));
            assert_eq!(protection.locked, expected_locked);
            assert!(candidate.reason_codes.contains(&expected_code));
        }
        assert!(report.summary.protected_pause_candidates >= 2);
        assert_eq!(report.summary.protected_set_false_deletes, 0);
    }

    // protected_ranges.sentence_ids: span-based match without sentence_id and
    // direct sentence_id match; respect locked flag.
    for (locked, expected_reason, expected_code) in [
        (
            false,
            SpeechProtectionReason::ExplicitRange,
            SpeechReasonCode::ExplicitRangeProtected,
        ),
        (
            true,
            SpeechProtectionReason::Locked,
            SpeechReasonCode::LockedProtected,
        ),
    ] {
        let mut value = single_sentence_value(&base_words, 60);
        value["protected_ranges"] = json!([{
            "id": "r_sentence",
            "locked": locked,
            "sentence_ids": ["s1"]
        }]);
        value["pauses"] = json!([
            {
                "id": "p_range_span",
                "timeline_start_frame": 14,
                "timeline_end_frame": 16,
                "confidence": 0.99
            },
            {
                "id": "p_range_sid",
                "timeline_start_frame": 24,
                "timeline_end_frame": 30,
                "confidence": 0.99,
                "sentence_id": "s1"
            }
        ]);
        let report = report_from(&value);
        for pause_id in ["p_range_span", "p_range_sid"] {
            let candidate = pause_candidate(&report, pause_id);
            assert_eq!(candidate.decision, SpeechCandidateDecision::Keep);
            assert_eq!(candidate.action, SpeechCandidateAction::KeepPause);
            assert!(candidate.protected);
            assert!(candidate.safe_window.is_none());
            let protection = candidate.protection.as_ref().expect("protection");
            assert_eq!(protection.reason, expected_reason);
            assert_eq!(protection.source_id.as_deref(), Some("r_sentence"));
            assert_eq!(protection.locked, locked);
            assert!(candidate.reason_codes.contains(&expected_code));
        }
        assert!(report.summary.protected_pause_candidates >= 2);
        assert_eq!(report.summary.protected_set_false_deletes, 0);
    }
}

#[test]
fn restatement_final_low_confidence_blocks_delete_and_reports_real_scores() {
    let make_value = |old_conf: f32,
                      final_confs: [Option<f32>; 4],
                      uncertain_final: Option<usize>|
     -> Value {
        let mut words = vec![
            TestWord::new("w1", "我们", 10, 15).conf(old_conf),
            TestWord::new("w2", "今天", 15, 20).conf(old_conf),
            TestWord::new("w3", "我们", 24, 29),
            TestWord::new("w4", "今天", 29, 34),
            TestWord::new("w5", "讲", 34, 37),
            TestWord::new("w6", "问题", 37, 41),
        ];
        for (offset, confidence) in final_confs.into_iter().enumerate() {
            if let Some(confidence) = confidence {
                words[2 + offset].confidence = Some(confidence);
            }
        }
        if let Some(index) = uncertain_final {
            words[2 + index].roles.push("uncertain");
        }
        single_sentence_value(&words, 80)
    };

    // All final words very low (0.10): old high-confidence prefix -> Review, not Delete.
    let all_low = report_from(&make_value(0.99, [Some(0.10); 4], None));
    assert_eq!(all_low.summary.delete_candidates, 0);
    assert_eq!(all_low.summary.protected_set_false_deletes, 0);
    let old_candidates = candidate_for_word(&all_low, "w1");
    assert!(old_candidates
        .iter()
        .all(|candidate| candidate.decision != SpeechCandidateDecision::Delete));
    let old = old_candidates
        .iter()
        .find(|candidate| candidate.kind == SpeechCandidateKind::Restatement)
        .expect("old restatement candidate");
    assert_eq!(old.decision, SpeechCandidateDecision::Review);
    assert_eq!(old.action, SpeechCandidateAction::Review);
    assert!(old.safe_window.is_none());
    assert!(old.reason_codes.contains(&SpeechReasonCode::LowConfidence));
    assert!(old.confidence.score <= 0.11);
    let final_candidate = word_candidate(&all_low, "w3", SpeechCandidateDecision::Keep);
    assert_eq!(final_candidate.kind, SpeechCandidateKind::Restatement);
    assert!(final_candidate.confidence.score <= 0.11);
    assert_eq!(final_candidate.confidence.level, SpeechConfidenceLevel::Low);
    assert!(final_candidate
        .reason_codes
        .contains(&SpeechReasonCode::FinalCompleteRestatement));
    assert!(final_candidate
        .reason_codes
        .contains(&SpeechReasonCode::LowConfidence));
    assert!(all_low.to_remove_words_request("p1", "req-low").unwrap().is_none());

    // Mixed final sentence with one low-confidence word: still Review/Keep, no Delete.
    let mixed = report_from(&make_value(
        0.99,
        [Some(0.99), Some(0.20), Some(0.99), Some(0.99)],
        None,
    ));
    assert_eq!(mixed.summary.delete_candidates, 0);
    let mixed_old = candidate_for_word(&mixed, "w1");
    assert!(mixed_old
        .iter()
        .all(|candidate| candidate.decision != SpeechCandidateDecision::Delete));
    let mixed_final = word_candidate(&mixed, "w3", SpeechCandidateDecision::Keep);
    assert!(mixed_final.confidence.score <= 0.21);
    assert_eq!(mixed_final.confidence.level, SpeechConfidenceLevel::Low);
    assert!(mixed_final
        .reason_codes
        .contains(&SpeechReasonCode::LowConfidence));

    // Uncertain role in final sentence: also caps effective confidence and blocks delete.
    let uncertain = report_from(&make_value(
        0.99,
        [Some(0.99), Some(0.99), None, Some(0.99)],
        Some(2),
    ));
    assert_eq!(uncertain.summary.delete_candidates, 0);
    let uncertain_final = word_candidate(&uncertain, "w3", SpeechCandidateDecision::Keep);
    assert!(uncertain_final.confidence.score <= 0.51);
    assert_eq!(uncertain_final.confidence.level, SpeechConfidenceLevel::Low);
    let uncertain_old = candidate_for_word(&uncertain, "w1");
    assert!(uncertain_old
        .iter()
        .all(|candidate| candidate.decision != SpeechCandidateDecision::Delete));

    // High-confidence final: normal delete of old take; final Keep reflects input score.
    let high = report_from(&make_value(0.99, [Some(0.99); 4], None));
    assert_eq!(high.summary.delete_candidates, 1);
    let high_old = word_candidate(&high, "w1", SpeechCandidateDecision::Delete);
    assert!(high_old.safe_window.is_some());
    assert!(high_old.reason_codes.contains(&SpeechReasonCode::RestatementIncomplete));
    let high_final = word_candidate(&high, "w3", SpeechCandidateDecision::Keep);
    assert!(high_final.confidence.score >= 0.98);
    assert_eq!(high_final.confidence.level, SpeechConfidenceLevel::High);
    assert!(!high_final
        .reason_codes
        .contains(&SpeechReasonCode::LowConfidence));
}

#[test]
fn long_repeated_prefix_over_four_words_is_still_detected_and_deleted() {
    let words = vec![
        TestWord::new("w1", "我们", 10, 15),
        TestWord::new("w2", "今天", 15, 20),
        TestWord::new("w3", "来", 20, 23),
        TestWord::new("w4", "讲", 23, 26),
        TestWord::new("w5", "一下", 26, 30),
        TestWord::new("w6", "我们", 34, 39),
        TestWord::new("w7", "今天", 39, 44),
        TestWord::new("w8", "来", 44, 47),
        TestWord::new("w9", "讲", 47, 50),
        TestWord::new("w10", "一下", 50, 54),
        TestWord::new("w11", "功能", 56, 60),
    ];
    let report = report_from(&single_sentence_value(&words, 80));
    let old = word_candidate(&report, "w1", SpeechCandidateDecision::Delete);
    assert_eq!(old.kind, SpeechCandidateKind::Restatement);
    assert_eq!(
        old.word_ids,
        vec!["w1", "w2", "w3", "w4", "w5"]
    );
    assert_eq!(old.first_word_id.as_deref(), Some("w1"));
    assert_eq!(old.last_word_id.as_deref(), Some("w5"));
    assert_eq!(old.source_range, Some(SpeechFrameRange::new(10, 30)));
    assert!(old.safe_window.as_ref().is_some_and(|w| w.executable));
    assert!(old
        .reason_codes
        .contains(&SpeechReasonCode::RestatementIncomplete));
    let final_keep = word_candidate(&report, "w6", SpeechCandidateDecision::Keep);
    assert_eq!(final_keep.kind, SpeechCandidateKind::Restatement);
    assert_eq!(
        final_keep.word_ids,
        vec!["w6", "w7", "w8", "w9", "w10", "w11"]
    );
    assert_no_delete_touches(&report, &["w6", "w7", "w8", "w9", "w10", "w11"]);
    let request = report
        .to_remove_words_request("p1", "req-long-prefix")
        .expect("convert")
        .expect("delete candidate");
    assert_eq!(request.edits.len(), 1);
    assert_eq!(
        request.edits[0],
        SpeechEdit::RemoveWords {
            clip: "c1".to_string(),
            first: "w1".to_string(),
            last_inclusive: "w5".to_string(),
        }
    );
}

#[test]
fn chinese_number_and_unit_forms_are_protected_and_block_restatement() {
    let forms = [
        ("n1", "三分钟"),
        ("n2", "百分之五"),
        ("n3", "百分之五十"),
        ("n4", "十块钱"),
        ("n5", "五毛钱"),
        ("n6", "三百美元"),
        ("n7", "负五"),
        ("n8", "5kg"),
        ("n9", "3.5kg"),
        ("n10", "百分比"),
    ];
    let mut words = Vec::new();
    for (index, (id, text)) in forms.iter().enumerate() {
        let start = 10 + index as i64 * 8;
        words.push(
            TestWord::new(id, text, start, start + 5)
                .conf(0.99)
                .delete_hint(),
        );
    }
    let report = report_from(&single_sentence_value(&words, 100));
    for (id, text) in forms {
        let candidate = word_candidate(&report, id, SpeechCandidateDecision::Keep);
        assert!(candidate.protected, "{text} must be protected");
        assert!(
            candidate
                .reason_codes
                .contains(&SpeechReasonCode::NumberProtected),
            "{text} missing NumberProtected: {candidate:?}"
        );
        assert!(candidate.safe_window.is_none());
    }
    assert_no_delete_touches(
        &report,
        &["n1", "n2", "n3", "n4", "n5", "n6", "n7", "n8", "n9", "n10"],
    );
    assert_eq!(report.summary.delete_candidates, 0);
    assert_eq!(report.summary.protected_set_false_deletes, 0);

    // Restatement old prefix containing "三分钟" must not be deleted.
    let protected_restatement = vec![
        TestWord::new("a1", "需要", 10, 14),
        TestWord::new("a2", "三分钟", 14, 20).conf(0.99),
        TestWord::new("a3", "需要", 24, 28),
        TestWord::new("a4", "三分钟", 28, 34).conf(0.99),
        TestWord::new("a5", "准备", 36, 40),
    ];
    let report = report_from(&single_sentence_value(&protected_restatement, 80));
    let old = word_candidate(&report, "a1", SpeechCandidateDecision::Keep);
    assert!(old.protected);
    assert!(old
        .reason_codes
        .contains(&SpeechReasonCode::NumberProtected));
    assert!(old.safe_window.is_none());
    assert_no_delete_touches(&report, &["a1", "a2"]);
    assert_eq!(report.summary.delete_candidates, 0);
}

#[test]
fn negation_false_positives_do_not_protect_ordinary_words_or_block_restatement() {
    let ordinary = [
        ("o1", "未来"),
        ("o2", "非常"),
        ("o3", "不错"),
        ("o4", "无论"),
        ("o5", "别人"),
        ("o6", "一样"),
        ("o7", "一下"),
        ("o8", "一定"),
        ("o9", "一起"),
        ("o10", "无奈"),
        ("o11", "无数"),
    ];
    let mut words = Vec::new();
    for (index, (id, text)) in ordinary.iter().enumerate() {
        let start = 10 + index as i64 * 6;
        words.push(TestWord::new(id, text, start, start + 4));
    }
    let report = report_from(&single_sentence_value(&words, 80));
    assert!(report.candidates.is_empty(), "ordinary words produced candidates: {:#?}", report.candidates);
    assert_eq!(report.summary.protected_word_count, 0);
    assert_eq!(report.summary.protected_candidates, 0);
    assert_eq!(report.summary.delete_candidates, 0);

    // A legal restatement containing previously false-positive words is still deleted.
    let restatement = vec![
        TestWord::new("r1", "未来", 10, 14),
        TestWord::new("r2", "非常", 14, 18),
        TestWord::new("r3", "不错", 18, 22),
        TestWord::new("r4", "无论", 22, 26),
        TestWord::new("r5", "别人", 26, 30),
        TestWord::new("r6", "未来", 34, 38),
        TestWord::new("r7", "非常", 38, 42),
        TestWord::new("r8", "不错", 42, 46),
        TestWord::new("r9", "无论", 46, 50),
        TestWord::new("r10", "别人", 50, 54),
        TestWord::new("r11", "继续", 56, 60),
    ];
    let report = report_from(&single_sentence_value(&restatement, 80));
    let old = word_candidate(&report, "r1", SpeechCandidateDecision::Delete);
    assert_eq!(old.kind, SpeechCandidateKind::Restatement);
    assert_eq!(old.word_ids, vec!["r1", "r2", "r3", "r4", "r5"]);
    assert!(!old.reason_codes.contains(&SpeechReasonCode::NegationProtected));
    assert!(!old.reason_codes.contains(&SpeechReasonCode::NumberProtected));
    let final_keep = word_candidate(&report, "r6", SpeechCandidateDecision::Keep);
    assert_eq!(final_keep.kind, SpeechCandidateKind::Restatement);
    assert_eq!(report.summary.delete_candidates, 1);
}

#[test]
fn pause_confidence_level_and_evidence_truncation_are_consistent() {
    // Low-confidence protected demo pause: score and level must agree.
    let mut demo_value = single_sentence_value(
        &[TestWord::new("w1", "结束", 10, 15)],
        60,
    );
    demo_value["recording_demo_ranges"] = json!([{
        "id": "demo1",
        "timeline_start_frame": 30,
        "timeline_end_frame": 50,
        "label": "录屏"
    }]);
    demo_value["pauses"] = json!([{
        "id": "p_demo_low",
        "timeline_start_frame": 35,
        "timeline_end_frame": 40,
        "confidence": 0.2
    }]);
    let demo_report = report_from(&demo_value);
    let demo_pause = pause_candidate(&demo_report, "p_demo_low");
    assert_eq!(demo_pause.kind, SpeechCandidateKind::DemoPause);
    assert_eq!(demo_pause.decision, SpeechCandidateDecision::Keep);
    assert_eq!(demo_pause.action, SpeechCandidateAction::KeepPause);
    assert!(demo_pause.protected);
    assert!((demo_pause.confidence.score - 0.2).abs() < 1e-6);
    assert_eq!(demo_pause.confidence.level, SpeechConfidenceLevel::Low);
    assert!(demo_pause
        .reason_codes
        .contains(&SpeechReasonCode::DemoPauseProtected));
    assert!(demo_pause
        .reason_codes
        .contains(&SpeechReasonCode::RecordingOperationProtected));
    assert!(demo_pause.safe_window.is_none());

    // Long pause ID truncates evidence and records the real truncated flag.
    let long_id = format!("pause-{}", "长".repeat(100));
    let mut long_value = single_sentence_value(
        &[TestWord::new("w1", "结束", 10, 15)],
        80,
    );
    long_value["pauses"] = json!([{
        "id": long_id,
        "timeline_start_frame": 30,
        "timeline_end_frame": 36,
        "confidence": 0.95
    }]);
    let long_report = report_from(&long_value);
    let long_pause = pause_candidate(&long_report, &long_id);
    assert!(long_pause.evidence.truncated);
    assert!(long_pause.evidence.snippet.chars().count() <= 81);
    assert!(long_pause.evidence.snippet.ends_with('…'));
    assert!(!long_pause.evidence.snippet.chars().any(|ch| ch.is_control()));
    assert!(!long_report.summary.execution_performed);
    assert_eq!(long_report.summary.executed_edits, 0);
    assert_eq!(long_report.summary.swallowed_words, 0);
    assert_eq!(long_report.summary.restored_pauses, 0);
    assert_eq!(long_report.summary.candidate_to_execution_deviation, 0);
}

#[test]
fn empty_derived_pause_source_and_overlapping_pauses_are_rejected() {
    // 0.25x: timeline pause [2,3) derives source [1,1) (empty) -> reject.
    let mut speed_value = single_sentence_value(
        &[TestWord::new("w1", "结束", 10, 12).conf(0.99)],
        20,
    );
    speed_value["timing"]["clips"][0]["speed"] = json!(0.25);
    speed_value["timing"]["clips"][0]["timeline_end_frame"] = json!(80);
    speed_value["timing"]["clips"][0]["sentences"][0]["words"][0]
        ["timeline_start_frame"] = json!(40);
    speed_value["timing"]["clips"][0]["sentences"][0]["words"][0]
        ["timeline_end_frame"] = json!(48);
    speed_value["pauses"] = json!([{
        "id": "p_empty",
        "timeline_start_frame": 2,
        "timeline_end_frame": 3,
        "confidence": 0.95
    }]);
    let error = generate_speech_candidates(&input_from(&speed_value))
        .expect_err("empty derived source range must not become executable pause");
    assert_eq!(error.code, SpeechCandidateErrorCode::InvalidRange);
    assert_eq!(error.path, "$.pauses[0].timeline_start_frame");
    assert_eq!(error.context["reason"], "empty_derived_source_range");

    // Overlapping pauses must not both become Delete/PauseTrim candidates.
    let base_words = vec![TestWord::new("w1", "结束", 10, 15)];
    let mut overlap_value = single_sentence_value(&base_words, 80);
    overlap_value["pauses"] = json!([
        {
            "id": "p1",
            "timeline_start_frame": 50,
            "timeline_end_frame": 70,
            "confidence": 0.95
        },
        {
            "id": "p2",
            "timeline_start_frame": 60,
            "timeline_end_frame": 80,
            "confidence": 0.95
        }
    ]);
    let error = generate_speech_candidates(&input_from(&overlap_value))
        .expect_err("overlapping pauses must be rejected");
    assert_eq!(error.code, SpeechCandidateErrorCode::InvalidRange);
    assert_eq!(error.path, "$.pauses[1].timeline_start_frame");
    assert_eq!(error.context["reason"], "pause_overlap");
    assert_eq!(error.context["existing_pause_id"], "p1");

    // Adjacent (non-overlapping) pauses are still allowed and have disjoint windows.
    let mut adjacent_value = single_sentence_value(&base_words, 80);
    adjacent_value["pauses"] = json!([
        {
            "id": "p1",
            "timeline_start_frame": 40,
            "timeline_end_frame": 50,
            "confidence": 0.95
        },
        {
            "id": "p2",
            "timeline_start_frame": 50,
            "timeline_end_frame": 60,
            "confidence": 0.95
        }
    ]);
    let report = report_from(&adjacent_value);
    let p1 = pause_candidate(&report, "p1");
    let p2 = pause_candidate(&report, "p2");
    assert_eq!(p1.decision, SpeechCandidateDecision::Delete);
    assert_eq!(p2.decision, SpeechCandidateDecision::Delete);
    let w1 = p1.safe_window.as_ref().expect("p1 window");
    let w2 = p2.safe_window.as_ref().expect("p2 window");
    assert_eq!(w1.timeline_range, SpeechFrameRange::new(40, 50));
    assert_eq!(w2.timeline_range, SpeechFrameRange::new(50, 60));
    assert!(w1.timeline_range.end_frame <= w2.timeline_range.start_frame);
}

#[test]
fn request_conversion_checks_project_id_and_projected_segment_limit() {
    let base = single_sentence_value(
        &[
            TestWord::new("w1", "我", 10, 13),
            TestWord::new("w2", "呃", 15, 18).conf(0.95),
            TestWord::new("w3", "结束", 20, 25),
        ],
        60,
    );
    let report = report_from(&base);
    assert_eq!(report.project_id, "p1");
    assert_eq!(report.summary.source_clip_count, 1);
    assert!(!report.summary.execution_performed);
    assert_eq!(report.summary.executed_edits, 0);
    assert_eq!(report.summary.swallowed_words, 0);
    assert_eq!(report.summary.restored_pauses, 0);
    assert_eq!(report.summary.candidate_to_execution_deviation, 0);

    let error = report
        .to_remove_words_request("p2", "req-wrong-project")
        .expect_err("wrong project_id must be rejected");
    assert_eq!(error.code, SpeechCandidateErrorCode::RequestEnvelopeInvalid);
    assert_eq!(error.path, "$.project_id");
    assert_eq!(error.context["reason"], "project_id_mismatch");
    assert_eq!(error.context["report_project_id"], "p1");
    assert_eq!(error.context["provided_project_id"], "p2");
    assert!(report
        .to_remove_words_request("p1", "req-right-project")
        .expect("right project converts")
        .is_some());

    // Backward compatibility: old JSON without report.project_id still deserializes.
    let mut old_report_value = serde_json::to_value(&report).expect("serialize");
    old_report_value
        .as_object_mut()
        .unwrap()
        .remove("project_id");
    let old_report: SpeechCandidateReport =
        serde_json::from_value(old_report_value).expect("old report deserializes");
    assert!(old_report.project_id.is_empty());
    assert!(old_report
        .to_remove_words_request("p9", "req-old-report")
        .expect("old report conversion skips project check")
        .is_some());

    // 129 clips with one interior deletion each -> would be 258 projected segments.
    let many = report_from(&many_clips_value(129, 1));
    assert_eq!(many.summary.source_clip_count, 129);
    assert_eq!(many.summary.delete_candidates, 129);
    assert_eq!(many.summary.protected_set_false_deletes, 0);
    let error = many
        .to_remove_words_request("p1", "req-129")
        .expect_err("projected segment limit must be prechecked");
    assert_eq!(error.code, SpeechCandidateErrorCode::ProjectionLimitExceeded);
    assert_eq!(error.path, "$.edits");
    assert_eq!(error.context["reason"], "too_many_projected_segments_precheck");
    assert_eq!(error.context["max_clips"], 256);
    assert_eq!(error.context["source_clip_count"], 129);
    assert_eq!(error.context["removal_group_count"], 129);
    assert_eq!(error.context["projected_segment_upper_bound"], 258);
}

#[test]
fn compound_number_units_are_protected_and_block_restatement() {
    let forms = [
        ("n1", "三平方米"),
        ("n2", "三百欧元"),
        ("n3", "三十摄氏度"),
        ("n4", "三十英寸"),
        ("n5", "三英寸"),
        ("n6", "三英尺"),
        ("n7", "三磅"),
        ("n8", "三千瓦"),
        ("n9", "三瓦"),
        ("n10", "三百港币"),
    ];
    let mut words = Vec::new();
    for (index, (id, text)) in forms.iter().enumerate() {
        let start = 10 + index as i64 * 8;
        words.push(
            TestWord::new(id, text, start, start + 5)
                .conf(0.99)
                .delete_hint(),
        );
    }
    let report = report_from(&single_sentence_value(&words, 100));
    for (id, text) in forms {
        let candidate = word_candidate(&report, id, SpeechCandidateDecision::Keep);
        assert!(candidate.protected, "{text} must be protected");
        assert!(
            candidate
                .reason_codes
                .contains(&SpeechReasonCode::NumberProtected),
            "{text} missing NumberProtected: {candidate:?}"
        );
        assert!(candidate.safe_window.is_none());
    }
    assert_no_delete_touches(
        &report,
        &["n1", "n2", "n3", "n4", "n5", "n6", "n7", "n8", "n9", "n10"],
    );
    assert_eq!(report.summary.delete_candidates, 0);
    assert_eq!(report.summary.protected_set_false_deletes, 0);

    // Each listed compound amount/unit blocks deletion of the old restatement take.
    for (index, (_, text)) in forms.iter().enumerate() {
        let unit_id = format!("u{index}");
        let restatement = vec![
            TestWord::new("a1", "需要", 10, 14),
            TestWord::new("a2", text, 14, 22).conf(0.99),
            TestWord::new("a3", "需要", 26, 30),
            TestWord::new("a4", text, 30, 38).conf(0.99),
            TestWord::new("a5", "准备", 40, 44),
        ];
        let value = single_sentence_value(&restatement, 80);
        let report = report_from(&value);
        let old = word_candidate(&report, "a1", SpeechCandidateDecision::Keep);
        assert!(old.protected, "{text} restatement old must be protected");
        assert!(
            old.reason_codes
                .contains(&SpeechReasonCode::NumberProtected),
            "{text} restatement missing NumberProtected: {old:?}"
        );
        assert!(old.safe_window.is_none());
        assert_no_delete_touches(&report, &["a1", "a2"]);
        assert_eq!(report.summary.delete_candidates, 0);
        assert_eq!(report.summary.protected_set_false_deletes, 0);
        let _ = unit_id;
    }
}

#[test]
fn compound_negation_phrases_are_protected_and_block_restatement() {
    let forms = [
        ("g1", "无法理解"),
        ("g2", "并非如此"),
        ("g3", "无关紧要"),
        ("g4", "无效操作"),
        ("g5", "并不是"),
        ("g6", "从来不"),
        ("g7", "从未"),
        ("g8", "绝非如此"),
    ];
    let mut words = Vec::new();
    for (index, (id, text)) in forms.iter().enumerate() {
        let start = 10 + index as i64 * 8;
        words.push(
            TestWord::new(id, text, start, start + 5)
                .conf(0.99)
                .delete_hint(),
        );
    }
    let report = report_from(&single_sentence_value(&words, 100));
    for (id, text) in forms {
        let candidate = word_candidate(&report, id, SpeechCandidateDecision::Keep);
        assert!(candidate.protected, "{text} must be protected");
        assert!(
            candidate
                .reason_codes
                .contains(&SpeechReasonCode::NegationProtected),
            "{text} missing NegationProtected: {candidate:?}"
        );
        assert!(candidate.safe_window.is_none());
    }
    assert_no_delete_touches(
        &report,
        &["g1", "g2", "g3", "g4", "g5", "g6", "g7", "g8"],
    );
    assert_eq!(report.summary.delete_candidates, 0);
    assert_eq!(report.summary.protected_set_false_deletes, 0);

    // Old restatement containing 无法理解 must be Keep/protected, never Delete.
    let restatement = vec![
        TestWord::new("a1", "无法理解", 10, 16),
        TestWord::new("a2", "这个", 16, 20),
        TestWord::new("a3", "问题", 20, 24),
        TestWord::new("a4", "无法理解", 28, 34),
        TestWord::new("a5", "这个", 34, 38),
        TestWord::new("a6", "问题", 38, 42),
        TestWord::new("a7", "继续", 44, 48),
    ];
    let report = report_from(&single_sentence_value(&restatement, 80));
    let old = word_candidate(&report, "a1", SpeechCandidateDecision::Keep);
    assert!(old.protected);
    assert!(old
        .reason_codes
        .contains(&SpeechReasonCode::NegationProtected));
    assert!(old.safe_window.is_none());
    assert_no_delete_touches(&report, &["a1", "a2", "a3"]);
    assert_eq!(report.summary.delete_candidates, 0);
    assert_eq!(report.summary.protected_set_false_deletes, 0);

    // Every compound form also protects its old restatement prefix.
    for (_, text) in forms {
        let restatement = vec![
            TestWord::new("b1", text, 10, 16),
            TestWord::new("b2", "这个", 16, 20),
            TestWord::new("b3", "问题", 20, 24),
            TestWord::new("b4", text, 28, 34),
            TestWord::new("b5", "这个", 34, 38),
            TestWord::new("b6", "问题", 38, 42),
            TestWord::new("b7", "继续", 44, 48),
        ];
        let report = report_from(&single_sentence_value(&restatement, 80));
        let old = word_candidate(&report, "b1", SpeechCandidateDecision::Keep);
        assert!(old.protected, "{text} old restatement must be protected");
        assert!(old
            .reason_codes
            .contains(&SpeechReasonCode::NegationProtected));
        assert_no_delete_touches(&report, &["b1", "b2", "b3"]);
        assert_eq!(report.summary.delete_candidates, 0);
        assert_eq!(report.summary.protected_set_false_deletes, 0);
    }
}

#[test]
fn multiword_emphasis_repeated_blocks_are_reviewed_not_deleted() {
    let assert_not_deleted = |words: &[TestWord],
                              old_ids: &[&str],
                              final_first: &str,
                              expect_delete: bool| {
        let report = report_from(&single_sentence_value(words, 80));
        let old_first = old_ids[0];
        let old_candidates = candidate_for_word(&report, old_first);
        assert!(!old_candidates.is_empty());
        let old = old_candidates
            .iter()
            .find(|candidate| candidate.kind == SpeechCandidateKind::Restatement)
            .unwrap_or_else(|| panic!("missing restatement candidate for {old_first}"));
        if expect_delete {
            assert_eq!(old.decision, SpeechCandidateDecision::Delete);
            assert!(old.safe_window.is_some());
            assert_eq!(report.summary.delete_candidates, 1);
        } else {
            assert_ne!(old.decision, SpeechCandidateDecision::Delete);
            assert_eq!(old.action, SpeechCandidateAction::Review);
            assert!(old.safe_window.is_none());
            assert!(!old.protected);
            assert!(old.reason_codes.contains(&SpeechReasonCode::AmbiguousContext));
            assert!(old.confidence.score < 0.85);
            assert_no_delete_touches(&report, old_ids);
            assert_eq!(report.summary.delete_candidates, 0);
            assert_eq!(report.summary.protected_set_false_deletes, 0);
        }
        let final_keep = word_candidate(&report, final_first, SpeechCandidateDecision::Keep);
        assert_eq!(final_keep.kind, SpeechCandidateKind::Restatement);
        assert!(!old_ids.contains(&final_first));
    };

    // 非常重要 非常重要 请记住 -> Review, not Delete.
    let emphasis_a = vec![
        TestWord::new("a1", "非常", 10, 13),
        TestWord::new("a2", "重要", 13, 17),
        TestWord::new("a3", "非常", 21, 24),
        TestWord::new("a4", "重要", 24, 28),
        TestWord::new("a5", "请", 30, 32),
        TestWord::new("a6", "记住", 32, 36),
    ];
    assert_not_deleted(&emphasis_a, &["a1", "a2"], "a3", false);

    // 真的很重要 真的很重要 你要记住 -> Review, not Delete.
    let emphasis_b = vec![
        TestWord::new("b1", "真的", 10, 13),
        TestWord::new("b2", "很", 13, 15),
        TestWord::new("b3", "重要", 15, 19),
        TestWord::new("b4", "真的", 23, 26),
        TestWord::new("b5", "很", 26, 28),
        TestWord::new("b6", "重要", 28, 32),
        TestWord::new("b7", "你", 34, 36),
        TestWord::new("b8", "要", 36, 38),
        TestWord::new("b9", "记住", 38, 42),
    ];
    assert_not_deleted(&emphasis_b, &["b1", "b2", "b3"], "b4", false);

    // 真的 很 重要 真的 很 重要 (no following words) -> Review too.
    let emphasis_c = vec![
        TestWord::new("e1", "真的", 10, 13),
        TestWord::new("e2", "很", 13, 15),
        TestWord::new("e3", "重要", 15, 19),
        TestWord::new("e4", "真的", 23, 26),
        TestWord::new("e5", "很", 26, 28),
        TestWord::new("e6", "重要", 28, 32),
    ];
    assert_not_deleted(&emphasis_c, &["e1", "e2", "e3"], "e4", false);

    // Explicit Disfluency role allows a normal retake Delete.
    let disfluency = vec![
        TestWord::new("d1", "非常", 10, 13).role("disfluency"),
        TestWord::new("d2", "重要", 13, 17),
        TestWord::new("d3", "非常", 21, 24),
        TestWord::new("d4", "重要", 24, 28),
        TestWord::new("d5", "请", 30, 32),
        TestWord::new("d6", "记住", 32, 36),
    ];
    assert_not_deleted(&disfluency, &["d1", "d2"], "d3", true);
}

#[test]
fn legacy_report_precheck_documented_and_projection_boundaries() {
    // New report: 128 clips x 1 deletion -> 256 projected segments (allowed).
    let value_128x1 = many_clips_value(128, 1);
    let input_128x1 = input_from(&value_128x1);
    let report_128x1 = generate_speech_candidates(&input_128x1).expect("128x1 candidates");
    assert_eq!(report_128x1.summary.source_clip_count, 128);
    assert_eq!(report_128x1.summary.delete_candidates, 128);
    let request_128x1 = report_128x1
        .to_remove_words_request("p1", "req-128x1")
        .expect("128x1 conversion precheck passes")
        .expect("128x1 has edits");
    assert_eq!(request_128x1.edits.len(), 128);
    validate_speech_request(&request_128x1, &input_128x1.snapshot)
        .expect("128x1 request structurally valid");
    let plan_128x1 = compile_speech_request(
        &request_128x1,
        &SpeechCompileInput::new(&input_128x1.snapshot, &input_128x1.timing),
    )
    .expect("128x1 compiles at exact 256-segment boundary");
    assert_eq!(plan_128x1.remove_words.len(), 128);

    // New report: 128 clips x 2 deletions -> 384 projected segments (rejected).
    let value_128x2 = many_clips_value(128, 2);
    let input_128x2 = input_from(&value_128x2);
    let report_128x2 = generate_speech_candidates(&input_128x2).expect("128x2 candidates");
    assert_eq!(report_128x2.summary.source_clip_count, 128);
    assert_eq!(report_128x2.summary.delete_candidates, 256);
    let error = report_128x2
        .to_remove_words_request("p1", "req-128x2")
        .expect_err("128x2 exceeds 256 projected segments");
    assert_eq!(error.code, SpeechCandidateErrorCode::ProjectionLimitExceeded);
    assert_eq!(error.path, "$.edits");
    assert_eq!(error.context["reason"], "too_many_projected_segments_precheck");
    assert_eq!(error.context["source_clip_count"], 128);
    assert_eq!(error.context["removal_group_count"], 256);
    assert_eq!(error.context["projected_segment_upper_bound"], 384);
    assert_eq!(error.context["max_clips"], 256);

    // Legacy 129-clip report missing summary.source_clip_count: precheck skipped
    // (documented compatibility limitation); T29 compile rejects the request.
    let value_129x1 = many_clips_value(129, 1);
    let input_129x1 = input_from(&value_129x1);
    let report_129x1 = generate_speech_candidates(&input_129x1).expect("129x1 candidates");
    let mut legacy_value = serde_json::to_value(&report_129x1).expect("serialize report");
    legacy_value["summary"]
        .as_object_mut()
        .unwrap()
        .remove("source_clip_count");
    let legacy_report: SpeechCandidateReport =
        serde_json::from_value(legacy_value).expect("legacy report deserializes");
    assert_eq!(legacy_report.summary.source_clip_count, 0);
    let legacy_request = legacy_report
        .to_remove_words_request("p1", "req-legacy-129")
        .expect("legacy report skips projection precheck")
        .expect("legacy report has edits");
    assert_eq!(legacy_request.edits.len(), 129);
    validate_speech_request(&legacy_request, &input_129x1.snapshot)
        .expect("legacy request structurally valid");
    let compile_error = compile_speech_request(
        &legacy_request,
        &SpeechCompileInput::new(&input_129x1.snapshot, &input_129x1.timing),
    )
    .expect_err("T29 compile rejects legacy 258 segments");
    assert_eq!(compile_error.code, SpeechEditErrorCode::InvalidTiming);
    assert_eq!(compile_error.context["reason"], "too_many_projected_segments");
    assert_eq!(compile_error.context["segment_count"], 258);
}
