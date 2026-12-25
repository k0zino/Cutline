//! T14-A：接缝结构化风险报告集成测试（离线、纯函数，不依赖音频/FFmpeg/文件/API/Pi）。
//!
//! 覆盖：无音频宿主、文本客户端 top 3、风险证据/缺失项/修复、阈值边界、锁定/保护区、
//! 恢复规则、确认/投票语义、稳定排序、确定性 JSON、安全截断与结构化错误。

use std::collections::BTreeSet;

use cutline::review::{
    AudioEvidenceSource, ConfirmationStatus, DEFAULT_TOP_RISKS, FixCode, MAX_EVIDENCE_CHARS,
    MAX_WORD_PREVIEW_CHARS, MIN_SAFE_PAUSE_MS, MIN_SAFE_PAUSE_MARGIN_FRAMES, MissingInputCode,
    RiskFactorCode, RiskLevel, SEAM_REVIEW_SCHEMA_VERSION, SeamAudioInput, SeamAudioMeasurement,
    SeamClipInput, SeamFrameRange, SeamInput, SeamKind, SeamMsRange, SeamPriorReviewInput, SeamRate,
    SeamReportErrorCode, SeamReviewInput, SeamWordInput, build_seam_report,
    parse_seam_review_input_json, review_seam,
};
use serde_json::{Value, json};

fn r(start: i64, end: i64) -> SeamFrameRange {
    SeamFrameRange::new(start, end)
}

fn word(
    id: &str,
    text: &str,
    source: Option<(i64, i64)>,
    timeline: Option<(i64, i64)>,
    confidence: Option<f32>,
) -> SeamWordInput {
    SeamWordInput {
        id: id.to_owned(),
        text: text.to_owned(),
        source: source.map(|(s, e)| r(s, e)),
        timeline: timeline.map(|(s, e)| r(s, e)),
        confidence,
        locked: false,
        protected: false,
    }
}

fn clip(
    id: &str,
    source_id: &str,
    source: (i64, i64),
    timeline: (i64, i64),
    speed: f32,
) -> SeamClipInput {
    SeamClipInput {
        id: id.to_owned(),
        source_id: source_id.to_owned(),
        source_range: r(source.0, source.1),
        timeline_range: r(timeline.0, timeline.1),
        speed,
        locked: false,
        protected: false,
        protected_ranges: Vec::new(),
        words: Vec::new(),
    }
}

fn base_seam(id: &str, kind: SeamKind, timeline_frame: i64, left: &str, right: &str) -> SeamInput {
    SeamInput {
        id: id.to_owned(),
        kind,
        timeline_frame,
        left_clip: Some(left.to_owned()),
        right_clip: Some(right.to_owned()),
        left_source: None,
        right_source: None,
        left_source_frame: None,
        right_source_frame: None,
        removed_source_range: None,
        restored_source_range: None,
        recoverable_source_range: None,
        recovered: None,
        breath_available: None,
        restore_speed: None,
        related_seam_ids: Vec::new(),
        locked: false,
        protected: false,
        protected_ranges: Vec::new(),
        evidence: None,
    }
}

fn measurement(seam_id: &str) -> SeamAudioMeasurement {
    SeamAudioMeasurement {
        seam_id: seam_id.to_owned(),
        window_start_ms: Some(1500),
        window_end_ms: Some(2500),
        silence_gap_ms: Some(160),
        pause_margin_frames: Some(3),
        peak_db: Some(-6.0),
        pop_db: None,
        pop_detected: Some(false),
        loudness_before_lufs: Some(-18.0),
        loudness_after_lufs: Some(-18.0),
        loudness_jump_lu: None,
        word_boundary_confidence: Some(0.92),
        breath_available: Some(true),
    }
}

fn audio_complete(seam_ids: &[&str]) -> SeamAudioInput {
    SeamAudioInput {
        sample_rate: Some(48_000),
        start_ms: 0,
        duration_ms: 4000,
        total_samples: Some(192_000),
        loudness_lufs: Some(-18.0),
        peak_db: Some(-6.0),
        silence_windows_ms: vec![SeamMsRange::new(2300, 2600)],
        word_boundary_confidence: Some(0.92),
        seams: seam_ids.iter().map(|id| measurement(id)).collect(),
    }
}

fn fixture_clips() -> Vec<SeamClipInput> {
    let mut left = clip("c1", "assetA", (100, 160), (0, 60), 1.0);
    left.words = vec![
        word("w1", "今天", Some((110, 130)), Some((10, 30)), Some(0.9)),
        word("w2", "讲三个", Some((135, 155)), Some((35, 55)), Some(0.9)),
    ];
    let mut right = clip("c2", "assetA", (180, 240), (60, 120), 1.0);
    right.words = vec![
        word("w3", "问题", Some((185, 205)), Some((65, 85)), Some(0.9)),
        word("w4", "很简单", Some((210, 230)), Some((90, 110)), Some(0.9)),
    ];
    vec![left, right]
}

fn normal_seam() -> SeamInput {
    let mut seam = base_seam("s1", SeamKind::RemoveWords, 60, "c1", "c2");
    seam.left_source = Some("assetA".to_owned());
    seam.right_source = Some("assetA".to_owned());
    seam.left_source_frame = Some(160);
    seam.right_source_frame = Some(180);
    seam.removed_source_range = Some(r(160, 180));
    seam.recoverable_source_range = Some(r(160, 180));
    seam.evidence = Some("句尾停顿：人工检查".to_owned());
    seam
}

fn base_input() -> SeamReviewInput {
    SeamReviewInput {
        revision_id: "v7".to_owned(),
        snapshot_id: Some("idx7".to_owned()),
        generated_for: Some("text-only-host".to_owned()),
        rate: Some(SeamRate::new(25, 1)),
        clips: fixture_clips(),
        seams: vec![normal_seam()],
        audio: None,
        prior_review: None,
    }
}

fn has_missing(risk: &cutline::review::SeamRisk, code: MissingInputCode) -> bool {
    risk.missing_items.iter().any(|item| item.code == code)
}

fn report_missing(report: &cutline::review::SeamReviewReport, code: MissingInputCode) -> bool {
    report.missing_inputs.iter().any(|item| item.code == code)
}

fn has_factor(risk: &cutline::review::SeamRisk, code: RiskFactorCode) -> bool {
    risk.risk_factors.iter().any(|factor| factor.code == code)
}

#[test]
fn normal_25fps_without_audio_reports_unknown_missing_and_unconfirmed() {
    let input = base_input();
    let before = input.clone();
    let report = build_seam_report(&input).expect("report must build without audio");
    assert_eq!(input, before, "build_seam_report must not mutate input");

    assert_eq!(report.schema_version, SEAM_REVIEW_SCHEMA_VERSION);
    assert_eq!(report.revision_id, "v7");
    assert_eq!(report.snapshot_id.as_deref(), Some("idx7"));
    assert_eq!(report.generated_for.as_deref(), Some("text-only-host"));
    assert_eq!(report.rate, Some(SeamRate::new(25, 1)));
    assert_eq!(report.seams.len(), 1);
    let risk = &report.seams[0];
    assert_eq!(risk.seam_id, "s1");
    assert_eq!(risk.kind, SeamKind::RemoveWords);
    assert_eq!(risk.timeline_frame, 60);
    assert_eq!(risk.left_clip.as_deref(), Some("c1"));
    assert_eq!(risk.right_clip.as_deref(), Some("c2"));
    assert_eq!(risk.risk_level, RiskLevel::Unknown);
    assert!(risk.score > 0);
    assert!(has_factor(risk, RiskFactorCode::AudioAnalysisMissing));
    assert!(has_missing(risk, MissingInputCode::AudioUnavailable));
    assert!(has_missing(risk, MissingInputCode::ListeningNotDone));
    assert!(has_missing(risk, MissingInputCode::HumanConfirmationMissing));
    assert!(has_missing(risk, MissingInputCode::NoRealVotes));
    assert!(report_missing(&report, MissingInputCode::AudioUnavailable));
    assert!(report_missing(&report, MissingInputCode::NoRealVotes));
    assert!(risk.evidence.audio.is_none());
    assert!(!risk.confirmed_by_human);

    assert!(!report.confirmation.confirmed_by_human);
    assert!(!report.confirmation.human_verified);
    assert!(!report.confirmation.listened);
    assert_eq!(report.confirmation.status, ConfirmationStatus::Unconfirmed);
    assert_eq!(report.confirmation.real_vote_count, 0);
    assert!(!report.confirmation.has_real_votes);
    assert!(report.summary.unknown_risk == 1);
    assert!(report.summary.requires_listening);
    assert!(!report.summary.confirmed_by_human);

    assert_eq!(report.top_risks.len(), 1);
    assert_eq!(report.top_risks[0].seam_id, "s1");
    assert_eq!(report.top_risks[0].risk_level, RiskLevel::Unknown);
    assert_eq!(report.top_risks[0].rank, 1);
    assert!(
        report.top_risks[0]
            .missing_items
            .contains(&MissingInputCode::AudioUnavailable)
    );
    assert_eq!(report.top_risks_default(), report.top_risks);

    let text = report.text_summary();
    assert!(text.contains("s1"));
    assert!(text.contains("frame=60"));
    assert!(text.contains("risk=unknown"));
    assert!(text.contains("audio_unavailable"));
    assert!(text.contains("未确认"));
    assert!(!text.contains("通过"), "text must not claim pass: {text}");
    let full = report.to_text();
    assert!(full.contains("s1"));
    assert!(full.contains("risk=unknown"));
    assert!(!full.contains("通过"));

    // Deterministic JSON roundtrip.
    let json1 = serde_json::to_string(&report).expect("report serializes");
    let json2 = serde_json::to_string(&report).expect("report serializes deterministically");
    assert_eq!(json1, json2);
    let parsed: cutline::review::SeamReviewReport =
        serde_json::from_str(&json1).expect("report deserializes");
    assert_eq!(parsed, report);
    let serialized_again = serde_json::to_string(&parsed).unwrap();
    assert_eq!(serialized_again, json1);

    // Input JSON roundtrip and unknown-field rejection.
    let input_json = serde_json::to_value(&input).unwrap();
    let parsed_input: SeamReviewInput = serde_json::from_value(input_json).unwrap();
    assert_eq!(parsed_input, input);
    let mut unknown = serde_json::to_value(&input).unwrap();
    unknown["unexpected"] = json!(1);
    let err = parse_seam_review_input_json(&serde_json::to_string(&unknown).unwrap()).unwrap_err();
    assert_eq!(err.code, SeamReportErrorCode::InvalidJson);
    let err_value = serde_json::to_value(&err).unwrap();
    assert_eq!(err_value["code"], "invalid_json");

    // review_seam single-seam API reuses the batch evaluation.
    let single = review_seam(&input, "s1").expect("known seam");
    assert_eq!(single, *risk);
    let err = review_seam(&input, "missing").unwrap_err();
    assert_eq!(err.code, SeamReportErrorCode::UnknownSeam);
}

#[test]
fn no_audio_host_with_multiple_seams_gets_three_stable_top_risks_in_text() {
    let mut input = base_input();
    let mut seams = Vec::new();
    for id in ["seam_d", "seam_b", "seam_c", "seam_a"] {
        let mut seam = normal_seam();
        seam.id = id.to_owned();
        seams.push(seam);
    }
    input.seams = seams;
    let report = build_seam_report(&input).unwrap();
    assert_eq!(report.seams.len(), 4);
    assert!(report.seams.iter().all(|s| s.risk_level == RiskLevel::Unknown));
    assert!(report.seams.iter().all(|s| has_missing(s, MissingInputCode::AudioUnavailable)));
    assert!(!report.confirmation.confirmed_by_human);

    let top3 = report.top_risks(3);
    assert_eq!(top3.len(), 3);
    let ids: Vec<&str> = top3.iter().map(|t| t.seam_id.as_str()).collect();
    assert_eq!(ids, vec!["seam_a", "seam_b", "seam_c"]);
    assert_eq!(report.top_risks.len(), 3);
    assert_eq!(report.top_risks, top3);

    let text = report.text_summary();
    for id in ["seam_a", "seam_b", "seam_c"] {
        assert!(text.contains(id), "missing {id} in {text}");
    }
    assert!(!text.contains("seam_d"), "fourth risk must not be in top-three summary: {text}");
    assert!(text.contains("audio_unavailable"));
    assert!(text.contains("未确认"));
    assert!(!text.contains("通过"));
}

#[test]
fn ntsc_rate_aligns_frames_to_milliseconds_and_roundtrips() {
    let mut input = base_input();
    input.rate = Some(SeamRate::new(30000, 1001));
    input.audio = Some(audio_complete(&["s1"]));
    let report = build_seam_report(&input).expect("30000/1001 report");
    assert_eq!(report.rate, Some(SeamRate::new(30000, 1001)));
    let risk = &report.seams[0];
    // frame 60 at 30000/1001 -> 2002 ms (same rounding as project/audio mix).
    assert_eq!(risk.evidence.seam_timeline_ms, Some(2002));
    let audio = risk.evidence.audio.as_ref().expect("audio evidence");
    assert_eq!(audio.source, AudioEvidenceSource::PerSeam);
    assert_eq!(audio.seam_timeline_ms, Some(2002));
    assert_eq!(audio.peak_db, Some(-6.0));
    // Complete clean analysis with no risky factor => risk none, still unconfirmed.
    assert_eq!(risk.risk_level, RiskLevel::None);
    assert!(risk.risk_factors.is_empty());
    assert!(!report.confirmation.confirmed_by_human);
    assert!(!has_missing(risk, MissingInputCode::AudioUnavailable));
    assert!(!has_missing(risk, MissingInputCode::AudioAnalysisIncomplete));
    assert!(has_missing(risk, MissingInputCode::ListeningNotDone));
    assert!(!report_missing(&report, MissingInputCode::AudioUnavailable));

    let json = serde_json::to_string(&report).unwrap();
    let parsed: cutline::review::SeamReviewReport = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, report);
}

#[test]
fn top_three_risks_have_stable_severity_order_and_limit_behavior() {
    let clips = fixture_clips();
    let mut s_high = normal_seam();
    s_high.id = "s_high".to_owned();
    s_high.removed_source_range = Some(r(100, 130)); // touches c1 source start => zero margin
    s_high.recoverable_source_range = Some(r(100, 130));

    let mut s_med = normal_seam();
    s_med.id = "s_med".to_owned();

    let mut s_low = normal_seam();
    s_low.id = "s_low".to_owned();

    let mut s_none = normal_seam();
    s_none.id = "s_none".to_owned();

    let mut s_tie_b = normal_seam();
    s_tie_b.id = "s_tie_b".to_owned();
    let mut s_tie_a = normal_seam();
    s_tie_a.id = "s_tie_a".to_owned();

    let mut audio = audio_complete(&["s_high", "s_low", "s_none"]);
    let mut med_audio = measurement("s_med");
    med_audio.silence_gap_ms = Some(60);
    med_audio.peak_db = Some(-0.5);
    med_audio.loudness_before_lufs = Some(-18.0);
    med_audio.loudness_after_lufs = Some(-14.0);
    audio.seams.push(med_audio);
    // s_tie_a / s_tie_b have no per-seam measurement -> audio incomplete unknown, equal score.
    for m in &mut audio.seams {
        if m.seam_id == "s_low" {
            m.pause_margin_frames = Some(1);
        }
    }

    let input = SeamReviewInput {
        revision_id: "v8".to_owned(),
        snapshot_id: None,
        generated_for: None,
        rate: Some(SeamRate::new(25, 1)),
        clips,
        seams: vec![s_high, s_med, s_low, s_none, s_tie_b, s_tie_a],
        audio: Some(audio),
        prior_review: None,
    };
    let report = build_seam_report(&input).unwrap();
    let by_id = |id: &str| report.seams.iter().find(|s| s.seam_id == id).unwrap();
    assert_eq!(by_id("s_high").risk_level, RiskLevel::High);
    assert_eq!(by_id("s_med").risk_level, RiskLevel::Medium);
    assert_eq!(by_id("s_low").risk_level, RiskLevel::Low);
    assert_eq!(by_id("s_none").risk_level, RiskLevel::None);
    assert_eq!(by_id("s_tie_a").risk_level, RiskLevel::Unknown);
    assert_eq!(by_id("s_tie_b").risk_level, RiskLevel::Unknown);
    assert_eq!(by_id("s_tie_a").score, by_id("s_tie_b").score);
    assert!(by_id("s_high").score > by_id("s_med").score);
    assert!(by_id("s_med").score > by_id("s_tie_a").score);
    assert!(by_id("s_tie_a").score > by_id("s_low").score);
    assert!(by_id("s_low").score > by_id("s_none").score);

    assert_eq!(report.top_risks.len(), DEFAULT_TOP_RISKS);
    let top_ids: Vec<&str> = report.top_risks.iter().map(|t| t.seam_id.as_str()).collect();
    assert_eq!(top_ids, vec!["s_high", "s_med", "s_tie_a"]);
    let ranks: Vec<usize> = report.top_risks.iter().map(|t| t.rank).collect();
    assert_eq!(ranks, vec![1, 2, 3]);
    assert_eq!(report.top_risks(0), Vec::new());
    assert_eq!(report.top_risks(1).len(), 1);
    assert_eq!(report.top_risks(1)[0].seam_id, "s_high");
    let all_four = report.top_risks(4);
    assert_eq!(all_four.len(), 4);
    assert_eq!(all_four[3].seam_id, "s_tie_b");
    let all = report.top_risks(99);
    assert_eq!(all.len(), 6);
    assert_eq!(all.last().unwrap().seam_id, "s_none");
    assert_eq!(report.top_risks(99), report.top_risks(99), "stable ordering");

    let text = report.text_summary();
    assert!(text.contains("s_high"));
    assert!(text.contains("s_med"));
    assert!(text.contains("s_tie_a"));
    assert!(!text.contains("s_tie_b"), "only top 3 shown: {text}");
    assert!(text.contains("未确认"));
}

#[test]
fn high_risk_examples_produce_evidence_factors_and_feasible_fixes() {
    // Zero margin / deleted word boundary touching clip edge.
    let mut c = clip("c1", "assetA", (100, 160), (0, 60), 1.0);
    c.words = vec![word("w1", "保留", Some((135, 155)), Some((35, 55)), Some(0.9))];
    let mut zero_seam = base_seam("s_zero", SeamKind::RemoveWords, 60, "c1", "c1");
    zero_seam.removed_source_range = Some(r(100, 130)); // touches clip start
    let input = SeamReviewInput {
        revision_id: "v1".to_owned(),
        snapshot_id: None,
        generated_for: None,
        rate: Some(SeamRate::new(25, 1)),
        clips: vec![c],
        seams: vec![zero_seam],
        audio: Some(audio_complete(&["s_zero"])),
        prior_review: None,
    };
    let report = build_seam_report(&input).unwrap();
    let risk = &report.seams[0];
    assert_eq!(risk.risk_level, RiskLevel::High);
    assert!(has_factor(risk, RiskFactorCode::DeletedWordAtClipEdge));
    assert!(has_factor(risk, RiskFactorCode::ZeroSourceMargin));
    assert!(has_factor(risk, RiskFactorCode::NoSafeWindow));
    assert_eq!(risk.evidence.source_margin_before_frames, Some(0));
    assert_eq!(risk.evidence.source_margin_after_frames, Some(30));
    assert!(risk.feasible_fixes.iter().any(|f| f.code == FixCode::KeepLongerExpression));
    assert!(risk.feasible_fixes.iter().any(|f| f.code == FixCode::WidenSourceMargin));
    assert!(risk.feasible_fixes.iter().any(|f| f.code == FixCode::RestoreMorePause));
    assert!(risk.feasible_fixes.iter().any(|f| f.code == FixCode::ManualListeningReview && f.requires_human));
    assert!(risk.feasible_fixes.iter().all(|f| !f.blocked_by_protection));

    // Missing word boundaries.
    let mut left = clip("c1", "assetA", (0, 50), (0, 50), 1.0);
    let right = clip("c2", "assetA", (60, 110), (50, 100), 1.0);
    left.words.clear();
    let mut seam = base_seam("s_words", SeamKind::RemoveWords, 50, "c1", "c2");
    seam.removed_source_range = Some(r(50, 60));
    let input2 = SeamReviewInput {
        revision_id: "v1".to_owned(),
        snapshot_id: None,
        generated_for: None,
        rate: Some(SeamRate::new(25, 1)),
        clips: vec![left, right],
        seams: vec![seam],
        audio: Some(audio_complete(&["s_words"])),
        prior_review: None,
    };
    let report2 = build_seam_report(&input2).unwrap();
    let risk2 = &report2.seams[0];
    assert_eq!(risk2.risk_level, RiskLevel::High);
    assert!(has_factor(risk2, RiskFactorCode::MissingWordBoundary));
    assert!(has_missing(risk2, MissingInputCode::WordBoundaryMissing));
    assert!(risk2.feasible_fixes.iter().any(|f| f.code == FixCode::RecalibrateWordBoundaries));

    // Cross-seam word.
    let mut left3 = clip("c1", "assetA", (0, 100), (0, 50), 1.0);
    left3.words = vec![word("w_cross", "跨缝词", Some((40, 60)), Some((40, 60)), Some(0.9))];
    let right3 = clip("c2", "assetA", (100, 200), (50, 100), 1.0);
    let mut seam3 = base_seam("s_cross", SeamKind::RemoveWords, 50, "c1", "c2");
    seam3.removed_source_range = Some(r(100, 110));
    let input3 = SeamReviewInput {
        revision_id: "v1".to_owned(),
        snapshot_id: None,
        generated_for: None,
        rate: Some(SeamRate::new(25, 1)),
        clips: vec![left3, right3],
        seams: vec![seam3],
        audio: Some(audio_complete(&["s_cross"])),
        prior_review: None,
    };
    let report3 = build_seam_report(&input3).unwrap();
    let risk3 = &report3.seams[0];
    assert!(has_factor(risk3, RiskFactorCode::CrossSeamWord));
    assert_eq!(risk3.risk_level, RiskLevel::High);
    assert!(risk3.evidence.word_evidence.iter().any(|w| w.word_id == "w_cross"));
    assert!(risk3.feasible_fixes.iter().any(|f| f.code == FixCode::RecalibrateWordBoundaries));

    // Low confidence boundary (0.5 -> medium, 0.2 -> high).
    for (confidence, expected_level) in [(0.5, RiskLevel::Medium), (0.2, RiskLevel::High)] {
        let mut c = clip("c1", "assetA", (0, 50), (0, 50), 1.0);
        c.words = vec![word("w1", "低置信", Some((5, 20)), Some((5, 20)), Some(confidence))];
        let mut s = base_seam("s_conf", SeamKind::RemoveWords, 50, "c1", "c1");
        s.removed_source_range = Some(r(25, 30));
        let input = SeamReviewInput {
            revision_id: "v1".to_owned(),
            snapshot_id: None,
            generated_for: None,
            rate: Some(SeamRate::new(25, 1)),
            clips: vec![c],
            seams: vec![s],
            audio: Some(audio_complete(&["s_conf"])),
            prior_review: None,
        };
        let report = build_seam_report(&input).unwrap();
        let risk = &report.seams[0];
        assert_eq!(risk.risk_level, expected_level);
        assert!(has_factor(risk, RiskFactorCode::LowWordBoundaryConfidence));
    }
}

#[test]
fn speed_mapping_and_timeline_mismatch_are_detected_with_round_rules() {
    // Clip duration mismatch: 30 source frames @1.5x -> 20 timeline frames, provided 19.
    let mut c = clip("c1", "assetA", (100, 130), (0, 19), 1.5);
    c.words = vec![word("w1", "对齐", Some((104, 110)), Some((2, 7)), Some(0.9))];
    let mut s = base_seam("s_speed", SeamKind::RemoveWords, 19, "c1", "c1");
    s.removed_source_range = Some(r(104, 108)); // offset 4 @1.5 -> 3 -> roundtrip 5 != 4
    let input = SeamReviewInput {
        revision_id: "v1".to_owned(),
        snapshot_id: None,
        generated_for: None,
        rate: Some(SeamRate::new(25, 1)),
        clips: vec![c],
        seams: vec![s],
        audio: Some(audio_complete(&["s_speed"])),
        prior_review: None,
    };
    let report = build_seam_report(&input).unwrap();
    let risk = &report.seams[0];
    assert_eq!(risk.risk_level, RiskLevel::High);
    assert!(has_factor(risk, RiskFactorCode::SpeedAlignmentMismatch));
    assert!(has_factor(risk, RiskFactorCode::TimelineSourceMappingMismatch));
    assert!(risk.evidence.speed_checks.iter().any(|check| check.target == "clip:c1" && !check.aligned));
    assert!(
        risk.evidence
            .speed_checks
            .iter()
            .any(|check| check.target.starts_with("removed_range") && !check.aligned)
    );
    assert!(risk.evidence.clip_geometry.iter().any(|g| g.clip_id == "c1" && g.duration_matches_speed == Some(false)));

    // Word timeline/source mapping mismatch at 1.5x.
    let mut c2 = clip("c2", "assetA", (100, 130), (0, 20), 1.5);
    c2.words = vec![word("w_bad", "映射", Some((104, 110)), Some((2, 7)), Some(0.9))];
    let mut s2 = base_seam("s_map", SeamKind::RemoveWords, 20, "c2", "c2");
    s2.removed_source_range = Some(r(120, 126));
    let input2 = SeamReviewInput {
        revision_id: "v1".to_owned(),
        snapshot_id: None,
        generated_for: None,
        rate: Some(SeamRate::new(25, 1)),
        clips: vec![c2],
        seams: vec![s2],
        audio: Some(audio_complete(&["s_map"])),
        prior_review: None,
    };
    let report2 = build_seam_report(&input2).unwrap();
    let risk2 = &report2.seams[0];
    assert!(has_factor(risk2, RiskFactorCode::TimelineSourceMappingMismatch));
    let word_ev = risk2.evidence.word_evidence.iter().find(|w| w.word_id == "w_bad").unwrap();
    assert!(word_ev.notes.contains(&"mapping_mismatch".to_owned()));
}

#[test]
fn restore_seams_cover_missing_range_cross_source_and_non_integral_frames() {
    fn restore_fixture(seam: SeamInput, clips: Vec<SeamClipInput>, audio_seam_id: &str) -> cutline::review::SeamReviewReport {
        let input = SeamReviewInput {
            revision_id: "vr".to_owned(),
            snapshot_id: None,
            generated_for: None,
            rate: Some(SeamRate::new(25, 1)),
            clips,
            seams: vec![seam],
            audio: Some(audio_complete(&[audio_seam_id])),
            prior_review: None,
        };
        build_seam_report(&input).unwrap()
    }

    let mut left = clip("c1", "assetA", (0, 60), (0, 60), 1.0);
    left.words = vec![word("w1", "左", Some((50, 55)), Some((50, 55)), Some(0.9))];
    let mut right = clip("c2", "assetA", (72, 120), (60, 108), 1.0);
    right.words = vec![word("w2", "右", Some((80, 90)), Some((68, 78)), Some(0.9))];

    // Missing restored/recoverable range.
    let mut missing = base_seam("s_missing", SeamKind::RestorePause, 60, "c1", "c2");
    missing.breath_available = Some(true);
    let report = restore_fixture(missing, vec![left.clone(), right.clone()], "s_missing");
    let risk = &report.seams[0];
    assert_eq!(risk.risk_level, RiskLevel::High);
    assert!(has_factor(risk, RiskFactorCode::RestoreRangeMissing));
    assert!(has_factor(risk, RiskFactorCode::RecoverableRangeMissing));
    assert!(has_missing(risk, MissingInputCode::RestoreRangeMissing));
    assert!(has_missing(risk, MissingInputCode::RecoverableRangeMissing));
    assert!(risk.feasible_fixes.iter().any(|f| f.code == FixCode::RejectUnsafeRestore));

    // Recoverable range insufficient.
    let mut insufficient = base_seam("s_insufficient", SeamKind::RestorePause, 60, "c1", "c2");
    insufficient.left_source_frame = Some(60);
    insufficient.right_source_frame = Some(72);
    insufficient.restored_source_range = Some(r(60, 72));
    insufficient.recoverable_source_range = Some(r(62, 72));
    insufficient.breath_available = Some(true);
    let report = restore_fixture(insufficient, vec![left.clone(), right.clone()], "s_insufficient");
    let risk = &report.seams[0];
    assert_eq!(risk.risk_level, RiskLevel::High);
    assert!(has_factor(risk, RiskFactorCode::RecoverableRangeInsufficient));
    assert!(has_missing(risk, MissingInputCode::RecoverableRangeInsufficient));

    // Cross-source restore.
    let right_b = clip("c2", "assetB", (72, 120), (60, 108), 1.0);
    let mut cross = base_seam("s_cross", SeamKind::RestorePause, 60, "c1", "c2");
    cross.left_source = Some("assetA".to_owned());
    cross.right_source = Some("assetB".to_owned());
    cross.left_source_frame = Some(60);
    cross.right_source_frame = Some(72);
    cross.restored_source_range = Some(r(60, 72));
    cross.recoverable_source_range = Some(r(60, 72));
    cross.breath_available = Some(true);
    let report = restore_fixture(cross, vec![left.clone(), right_b], "s_cross");
    let risk = &report.seams[0];
    assert_eq!(risk.risk_level, RiskLevel::High);
    assert!(has_factor(risk, RiskFactorCode::RestoreCrossSource));

    // Non-integral restore duration at 1.5x (4 source frames -> 3 timeline -> roundtrip 5).
    let mut left_sp = clip("c1", "assetA", (0, 60), (0, 40), 1.5);
    left_sp.words = vec![word("w1", "左", Some((0, 3)), Some((0, 2)), Some(0.9))];
    let mut right_sp = clip("c2", "assetA", (64, 124), (40, 80), 1.5);
    right_sp.words = vec![word("w2", "右", Some((64, 67)), Some((40, 42)), Some(0.9))];
    let mut non_integral = base_seam("s_nonint", SeamKind::RestorePause, 40, "c1", "c2");
    non_integral.left_source_frame = Some(60);
    non_integral.right_source_frame = Some(64);
    non_integral.restored_source_range = Some(r(60, 64));
    non_integral.recoverable_source_range = Some(r(60, 64));
    non_integral.restore_speed = Some(1.5);
    non_integral.breath_available = Some(true);
    let report = restore_fixture(non_integral, vec![left_sp, right_sp], "s_nonint");
    let risk = &report.seams[0];
    assert_eq!(risk.risk_level, RiskLevel::High);
    assert!(has_factor(risk, RiskFactorCode::RestoreNonIntegralFrame));
    let check = risk
        .evidence
        .speed_checks
        .iter()
        .find(|check| check.target == "restored_range")
        .expect("restored speed check");
    assert!(!check.aligned);
    assert_eq!(check.source_frames, Some(4));
    assert_eq!(check.rounded_timeline_frames, Some(3));
    assert_eq!(check.roundtrip_source_frames, Some(5));

    // No breath available.
    let mut no_breath = base_seam("s_breath", SeamKind::RestorePause, 60, "c1", "c2");
    no_breath.left_source_frame = Some(60);
    no_breath.right_source_frame = Some(72);
    no_breath.restored_source_range = Some(r(60, 72));
    no_breath.recoverable_source_range = Some(r(60, 72));
    no_breath.breath_available = Some(false);
    let report = restore_fixture(no_breath, vec![left, right], "s_breath");
    assert!(has_factor(&report.seams[0], RiskFactorCode::NoBreathAvailable));
    assert_eq!(report.seams[0].risk_level, RiskLevel::High);
}

#[test]
fn audio_threshold_boundaries_grade_as_expected() {
    fn grade(mutate: impl FnOnce(&mut SeamAudioMeasurement)) -> RiskLevel {
        let mut input = base_input();
        let mut audio = audio_complete(&["s1"]);
        mutate(&mut audio.seams[0]);
        input.audio = Some(audio);
        let report = build_seam_report(&input).unwrap();
        report.seams[0].risk_level
    }

    // Silence gap ms threshold: 0 high, 119 medium, 120/121/300 none.
    assert_eq!(grade(|m| m.silence_gap_ms = Some(0)), RiskLevel::High);
    assert_eq!(grade(|m| m.silence_gap_ms = Some(MIN_SAFE_PAUSE_MS - 1)), RiskLevel::Medium);
    assert_eq!(grade(|m| m.silence_gap_ms = Some(MIN_SAFE_PAUSE_MS)), RiskLevel::None);
    assert_eq!(grade(|m| m.silence_gap_ms = Some(MIN_SAFE_PAUSE_MS + 1)), RiskLevel::None);
    assert_eq!(grade(|m| m.silence_gap_ms = Some(300)), RiskLevel::None);
    let mut input = base_input();
    let mut audio = audio_complete(&["s1"]);
    audio.seams[0].silence_gap_ms = Some(0);
    input.audio = Some(audio);
    let zero_report = build_seam_report(&input).unwrap();
    assert!(has_factor(&zero_report.seams[0], RiskFactorCode::ZeroSilenceGap));
    assert!(has_factor(&zero_report.seams[0], RiskFactorCode::NoSafeWindow));

    // Peak dB threshold: <= -1 ok, (-1, 0) medium, >= 0 high.
    assert_eq!(grade(|m| m.peak_db = Some(-1.1)), RiskLevel::None);
    assert_eq!(grade(|m| m.peak_db = Some(-1.0)), RiskLevel::None);
    assert_eq!(grade(|m| m.peak_db = Some(-0.5)), RiskLevel::Medium);
    assert_eq!(grade(|m| m.peak_db = Some(0.0)), RiskLevel::High);
    assert_eq!(grade(|m| m.peak_db = Some(1.5)), RiskLevel::High);
    let mut input = base_input();
    let mut audio = audio_complete(&["s1"]);
    audio.seams[0].peak_db = Some(0.0);
    input.audio = Some(audio);
    let peak_report = build_seam_report(&input).unwrap();
    assert!(has_factor(&peak_report.seams[0], RiskFactorCode::PeakClipping));

    // Loudness jump threshold: <= 3 ok, (3,6] medium, >6 high (both explicit and before/after).
    assert_eq!(
        grade(|m| {
            m.loudness_before_lufs = Some(-18.0);
            m.loudness_after_lufs = Some(-15.0);
        }),
        RiskLevel::None
    );
    assert_eq!(
        grade(|m| {
            m.loudness_before_lufs = Some(-18.0);
            m.loudness_after_lufs = Some(-14.99);
        }),
        RiskLevel::Medium
    );
    assert_eq!(
        grade(|m| {
            m.loudness_before_lufs = Some(-18.0);
            m.loudness_after_lufs = Some(-12.0);
        }),
        RiskLevel::Medium
    );
    assert_eq!(
        grade(|m| {
            m.loudness_before_lufs = Some(-18.0);
            m.loudness_after_lufs = Some(-11.99);
        }),
        RiskLevel::High
    );
    assert_eq!(grade(|m| m.loudness_jump_lu = Some(6.5)), RiskLevel::High);
    assert_eq!(
        grade(|m| {
            m.loudness_jump_lu = Some(3.0);
            m.loudness_before_lufs = Some(-18.0);
            m.loudness_after_lufs = Some(-15.0); // consistent 3 LU
        }),
        RiskLevel::None
    );

    // Pop / transient detection.
    assert_eq!(grade(|m| m.pop_detected = Some(true)), RiskLevel::High);
    assert_eq!(grade(|m| m.pop_detected = Some(false)), RiskLevel::None);
    assert_eq!(grade(|m| m.pop_db = Some(0.2)), RiskLevel::High);
    assert_eq!(grade(|m| m.pop_db = Some(-0.5)), RiskLevel::Medium);
    assert_eq!(grade(|m| m.pop_db = Some(-1.0)), RiskLevel::None);

    // Pause margin frames: 0 high, 1 low, 2+ none.
    assert!(MIN_SAFE_PAUSE_MARGIN_FRAMES == 2);
    assert_eq!(grade(|m| m.pause_margin_frames = Some(0)), RiskLevel::High);
    assert_eq!(grade(|m| m.pause_margin_frames = Some(1)), RiskLevel::Low);
    assert_eq!(grade(|m| m.pause_margin_frames = Some(2)), RiskLevel::None);
    assert_eq!(grade(|m| m.pause_margin_frames = Some(8)), RiskLevel::None);
    let mut input = base_input();
    let mut audio = audio_complete(&["s1"]);
    audio.seams[0].pause_margin_frames = Some(0);
    input.audio = Some(audio);
    let margin_report = build_seam_report(&input).unwrap();
    assert!(has_factor(&margin_report.seams[0], RiskFactorCode::ZeroPauseMargin));
    assert!(has_factor(&margin_report.seams[0], RiskFactorCode::NoSafeWindow));
}

#[test]
fn missing_or_empty_audio_is_never_graded_low_or_confirmed() {
    // audio: None
    let input_none = base_input();
    let report_none = build_seam_report(&input_none).unwrap();
    assert_eq!(report_none.seams[0].risk_level, RiskLevel::Unknown);
    assert!(report_none.seams[0].evidence.audio.is_none());
    assert!(has_missing(&report_none.seams[0], MissingInputCode::AudioUnavailable));
    assert!(report_missing(&report_none, MissingInputCode::AudioUnavailable));
    assert!(!report_none.confirmation.confirmed_by_human);

    // audio: Some with empty analysis (no measurements at all).
    let mut input_empty = base_input();
    input_empty.audio = Some(SeamAudioInput {
        duration_ms: 4000,
        sample_rate: Some(48_000),
        ..Default::default()
    });
    let report_empty = build_seam_report(&input_empty).unwrap();
    assert_eq!(report_empty.seams[0].risk_level, RiskLevel::Unknown);
    assert!(has_missing(&report_empty.seams[0], MissingInputCode::AudioAnalysisEmpty));
    assert!(report_missing(&report_empty, MissingInputCode::AudioAnalysisEmpty));
    assert!(!report_empty.confirmation.confirmed_by_human);
    let json_text = serde_json::to_string(&report_empty).unwrap();
    assert!(!json_text.contains("\"risk_level\":\"low\""));

    // audio: Some but missing required measurements for the seam.
    let mut input_partial = base_input();
    input_partial.audio = Some(SeamAudioInput {
        sample_rate: Some(48_000),
        duration_ms: 4000,
        peak_db: Some(-3.0),
        ..Default::default()
    });
    let report_partial = build_seam_report(&input_partial).unwrap();
    let risk = &report_partial.seams[0];
    assert_eq!(risk.risk_level, RiskLevel::Unknown);
    assert!(has_factor(risk, RiskFactorCode::AudioAnalysisIncomplete));
    assert!(has_missing(risk, MissingInputCode::AudioAnalysisIncomplete));
    assert!(has_missing(risk, MissingInputCode::PauseMeasurementMissing));
    assert!(has_missing(risk, MissingInputCode::LoudnessJumpMeasurementMissing));
    assert!(!has_missing(risk, MissingInputCode::PeakMeasurementMissing));
    assert!(!report_partial.confirmation.confirmed_by_human);

    // Providing complete analysis removes audio missing items and grades per threshold.
    let mut input_full = base_input();
    input_full.audio = Some(audio_complete(&["s1"]));
    let report_full = build_seam_report(&input_full).unwrap();
    let risk_full = &report_full.seams[0];
    assert_eq!(risk_full.risk_level, RiskLevel::None);
    assert!(!has_missing(risk_full, MissingInputCode::AudioUnavailable));
    assert!(!has_missing(risk_full, MissingInputCode::AudioAnalysisEmpty));
    assert!(!has_missing(risk_full, MissingInputCode::AudioAnalysisIncomplete));
    assert!(!report_missing(&report_full, MissingInputCode::AudioUnavailable));
    // Still unconfirmed without explicit human review/votes.
    assert!(!report_full.confirmation.confirmed_by_human);
    assert!(has_missing(risk_full, MissingInputCode::ListeningNotDone));
}

#[test]
fn confirmation_votes_and_review_staleness_are_explicit_never_inferred() {
    // Default: no prior review => unconfirmed, no_real_votes.
    let input = base_input();
    let report = build_seam_report(&input).unwrap();
    assert!(!report.confirmation.confirmed_by_human);
    assert_eq!(report.confirmation.status, ConfirmationStatus::Unconfirmed);
    assert!(report_missing(&report, MissingInputCode::NoRealVotes));
    assert!(report_missing(&report, MissingInputCode::ListeningNotDone));
    assert!(report_missing(&report, MissingInputCode::HumanConfirmationMissing));
    let text = report.text_summary();
    assert!(text.contains("unconfirmed"));
    assert!(text.contains("no_real_votes"));
    assert!(text.contains("未确认"));
    assert!(!text.contains("通过"));

    // Explicit claim without listening/votes is recorded but not promoted.
    let mut input_claim = base_input();
    input_claim.prior_review = Some(SeamPriorReviewInput {
        confirmed_by_human: true,
        human_verified: true,
        listened: false,
        real_vote_count: 0,
        reviewed_revision: Some("v7".to_owned()),
        reviewer: Some("alice".to_owned()),
        notes: None,
    });
    let report_claim = build_seam_report(&input_claim).unwrap();
    assert!(report_claim.confirmation.declared_confirmed_by_human);
    assert!(report_claim.confirmation.declared_human_verified);
    assert!(!report_claim.confirmation.confirmed_by_human);
    assert!(!report_claim.confirmation.human_verified);
    assert_eq!(report_claim.confirmation.status, ConfirmationStatus::DeclaredWithoutEvidence);
    assert!(report_missing(&report_claim, MissingInputCode::NoRealVotes));
    assert!(!report_claim.seams[0].confirmed_by_human);

    // Votes alone do not auto-confirm.
    let mut input_votes = base_input();
    input_votes.prior_review = Some(SeamPriorReviewInput {
        confirmed_by_human: false,
        human_verified: false,
        listened: true,
        real_vote_count: 3,
        reviewed_revision: Some("v7".to_owned()),
        reviewer: None,
        notes: None,
    });
    let report_votes = build_seam_report(&input_votes).unwrap();
    assert!(report_votes.confirmation.has_real_votes);
    assert_eq!(report_votes.confirmation.real_vote_count, 3);
    assert!(!report_votes.confirmation.confirmed_by_human);
    assert!(!report_missing(&report_votes, MissingInputCode::NoRealVotes));
    assert!(report_missing(&report_votes, MissingInputCode::HumanConfirmationMissing));

    // Explicit human confirmation + listening is recorded, but still no automatic "pass" wording.
    let mut input_confirmed = base_input();
    input_confirmed.prior_review = Some(SeamPriorReviewInput {
        confirmed_by_human: true,
        human_verified: true,
        listened: true,
        real_vote_count: 2,
        reviewed_revision: Some("v7".to_owned()),
        reviewer: Some("alice".to_owned()),
        notes: Some("听感可接受".to_owned()),
    });
    let report_confirmed = build_seam_report(&input_confirmed).unwrap();
    assert!(report_confirmed.confirmation.confirmed_by_human);
    assert!(report_confirmed.confirmation.human_verified);
    assert!(report_confirmed.confirmation.listened);
    assert!(report_confirmed.confirmation.has_real_votes);
    assert_eq!(report_confirmed.confirmation.status, ConfirmationStatus::ConfirmedByHuman);
    assert!(report_confirmed.seams[0].confirmed_by_human);
    assert!(!report_missing(&report_confirmed, MissingInputCode::NoRealVotes));
    assert!(!report_missing(&report_confirmed, MissingInputCode::ListeningNotDone));
    assert!(!report_missing(&report_confirmed, MissingInputCode::HumanConfirmationMissing));
    let confirmed_text = report_confirmed.to_text();
    assert!(!confirmed_text.contains("通过"));

    // Stale prior review does not confirm the new revision.
    let mut input_stale = input_confirmed.clone();
    input_stale.revision_id = "v8".to_owned();
    input_stale.prior_review.as_mut().unwrap().reviewed_revision = Some("v7".to_owned());
    let report_stale = build_seam_report(&input_stale).unwrap();
    assert!(report_stale.confirmation.stale);
    assert!(!report_stale.confirmation.confirmed_by_human);
    assert_eq!(report_stale.confirmation.status, ConfirmationStatus::StaleReview);
    assert!(report_missing(&report_stale, MissingInputCode::PriorReviewStale));
    assert!(report_missing(&report_stale, MissingInputCode::NoRealVotes));
}

#[test]
fn locked_and_protected_seams_are_preserved_and_only_get_manual_or_keep_fixes() {
    let mut input = base_input();
    input.seams[0].locked = true;
    input.clips[0].locked = true;
    input.clips[1].protected = true;
    input.clips[0].protected_ranges = vec![r(50, 70)];
    let mut protected_word = input.clips[1].words[0].clone();
    protected_word.protected = true;
    protected_word.source = Some(r(180, 200));
    protected_word.timeline = Some(r(60, 80));
    input.clips[1].words[0] = protected_word;
    input.audio = Some(audio_complete(&["s1"]));
    input.audio.as_mut().unwrap().seams[0].peak_db = Some(0.5); // would normally suggest gain fix
    let before = input.clone();
    let report = build_seam_report(&input).unwrap();
    assert_eq!(input, before, "report must not alter protection or input");
    let risk = &report.seams[0];
    assert!(risk.protected_or_locked.locked);
    assert!(risk.protected_or_locked.protected);
    assert!(risk.protected_or_locked.preserved_as_is);
    assert!(!risk.protected_or_locked.auto_modification_allowed);
    assert!(risk.protected_or_locked.manual_action_required);
    assert!(risk.evidence.protection.seam_locked);
    assert!(risk.evidence.protection.intersects_locked);
    assert!(risk.evidence.protection.intersects_protected);
    assert!(risk.evidence.protection.locked_clips.contains(&"c1".to_owned()));
    assert!(risk.evidence.protection.protected_clips.contains(&"c2".to_owned()));
    assert!(
        risk.evidence
            .protection
            .protected_ranges
            .contains(&r(50, 70))
    );
    assert!(risk.evidence.protection.protected_words.contains(&"w3".to_owned()));
    assert!(has_factor(risk, RiskFactorCode::LockedRegion));
    assert!(has_factor(risk, RiskFactorCode::ProtectedRegion));
    assert!(has_factor(risk, RiskFactorCode::PeakClipping));
    let codes: BTreeSet<FixCode> = risk.feasible_fixes.iter().map(|f| f.code).collect();
    assert_eq!(
        codes,
        BTreeSet::from([FixCode::KeepAsIs, FixCode::ManualUnlockAndReview]),
        "protected seams must not get destructive/automatic fixes"
    );
    let manual = risk
        .feasible_fixes
        .iter()
        .find(|f| f.code == FixCode::ManualUnlockAndReview)
        .unwrap();
    assert!(manual.requires_human);
    assert!(manual.blocked_by_protection);
    let keep = risk
        .feasible_fixes
        .iter()
        .find(|f| f.code == FixCode::KeepAsIs)
        .unwrap();
    assert!(!keep.requires_human);
    assert!(!keep.blocked_by_protection);
    assert!(risk.evidence.protection.protected_ranges.contains(&r(50, 70)));
}

#[test]
fn pure_report_does_not_mutate_input_and_restoring_one_seam_leaves_other_seams_unchanged() {
    let mut clips = fixture_clips();
    // Add a second clip pair + seam to verify per-seam independence.
    let mut c3 = clip("c3", "assetB", (0, 50), (120, 170), 1.0);
    c3.words = vec![word("w5", "第二", Some((5, 25)), Some((125, 145)), Some(0.9))];
    let mut c4 = clip("c4", "assetB", (60, 110), (170, 220), 1.0);
    c4.words = vec![word("w6", "接缝", Some((70, 90)), Some((180, 200)), Some(0.9))];
    clips.push(c3);
    clips.push(c4);

    let mut s2 = base_seam("s2", SeamKind::RestorePause, 170, "c3", "c4");
    s2.left_source = Some("assetB".to_owned());
    s2.right_source = Some("assetB".to_owned());
    s2.left_source_frame = Some(50);
    s2.right_source_frame = Some(60);
    s2.restored_source_range = Some(r(50, 60));
    s2.recoverable_source_range = Some(r(50, 60));
    s2.breath_available = Some(true);
    s2.restore_speed = Some(1.0);

    let mut input = base_input();
    input.clips = clips;
    input.seams.push(s2);
    input.audio = Some(audio_complete(&["s1", "s2"]));

    let before = input.clone();
    let report1 = build_seam_report(&input).unwrap();
    assert_eq!(input, before, "pure build must not mutate input");
    let s2_before = report1.seams[1].clone();
    let s1_before = report1.seams[0].clone();

    // Mark s1 as recovered/changed in a cloned input; s2's report must be unchanged.
    let mut changed = input.clone();
    changed.seams[0].recovered = Some(true);
    let report2 = build_seam_report(&changed).unwrap();
    assert_eq!(report2.seams[1], s2_before, "restoring/changing s1 must not alter s2 choice");
    assert_eq!(report2.seams[0].evidence.recovered, Some(true));
    assert_eq!(report1.seams[0], s1_before);
    assert_eq!(input, before, "original input remains unchanged");

    // Single-seam API agrees with batch evaluation.
    assert_eq!(review_seam(&input, "s1").unwrap(), s1_before);
    assert_eq!(review_seam(&input, "s2").unwrap(), s2_before);
}

#[test]
fn empty_seams_long_text_control_chars_and_stable_json_are_safe() {
    // Empty seams (even with no clips) is valid and deterministic.
    let empty = SeamReviewInput {
        revision_id: "v-empty".to_owned(),
        snapshot_id: None,
        generated_for: None,
        rate: Some(SeamRate::new(25, 1)),
        clips: Vec::new(),
        seams: Vec::new(),
        audio: None,
        prior_review: None,
    };
    let report = build_seam_report(&empty).unwrap();
    assert!(report.seams.is_empty());
    assert!(report.top_risks.is_empty());
    assert!(report.top_risks(3).is_empty());
    assert_eq!(report.summary.total_seams, 0);
    assert_eq!(report.summary.none_risk, 0);
    assert!(!report.confirmation.confirmed_by_human);
    assert!(report_missing(&report, MissingInputCode::AudioUnavailable));
    assert!(report_missing(&report, MissingInputCode::NoRealVotes));
    let text = report.text_summary();
    assert!(text.contains("top_risks (0)"));
    assert!(text.contains("未确认"));
    let json = serde_json::to_string(&report).unwrap();
    assert_eq!(json, serde_json::to_string(&build_seam_report(&empty).unwrap()).unwrap());
    let parsed: cutline::review::SeamReviewReport = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, report);

    // Stable tie ordering: same risk/score/frame, seam id lexicographic regardless of input order.
    let mut input_tie = base_input();
    let mut seam_b = normal_seam();
    seam_b.id = "s_b".to_owned();
    let mut seam_a = normal_seam();
    seam_a.id = "s_a".to_owned();
    input_tie.seams = vec![seam_b, seam_a];
    let report_tie = build_seam_report(&input_tie).unwrap();
    assert_eq!(report_tie.seams[0].seam_id, "s_b", "seams output follows input order");
    let top = report_tie.top_risks(2);
    assert_eq!(top[0].seam_id, "s_a");
    assert_eq!(top[1].seam_id, "s_b");
    assert_eq!(top[0].score, top[1].score);
    assert_eq!(top[0].risk_level, top[1].risk_level);
    assert_eq!(top[0].timeline_frame, top[1].timeline_frame);

    // Long Chinese + control characters in free text are sanitized/truncated; IDs stay safe.
    let mut weird = normal_seam();
    weird.id = "s_中文_控制".to_owned();
    weird.evidence = Some(format!("第一行\n\u{0007}第二行\t{}", "长中文".repeat(300)));
    let mut weird_input = base_input();
    weird_input.clips[0].words[0].text = format!("\n\t{}\u{0008}", "超长词文本".repeat(100));
    weird_input.seams = vec![weird];
    let before = weird_input.clone();
    let report_weird = build_seam_report(&weird_input).unwrap();
    assert_eq!(weird_input, before);
    let risk = &report_weird.seams[0];
    let user_evidence = risk.evidence.user_evidence.as_ref().unwrap();
    assert!(!user_evidence.chars().any(char::is_control));
    assert!(user_evidence.chars().count() <= MAX_EVIDENCE_CHARS + 1);
    let word_preview = &risk.evidence.word_evidence[0].text_preview;
    assert!(!word_preview.chars().any(char::is_control));
    assert!(word_preview.chars().count() <= MAX_WORD_PREVIEW_CHARS + 1);
    let text_weird = report_weird.text_summary();
    assert!(text_weird.contains("未确认"));
    let json_weird = serde_json::to_string(&report_weird).unwrap();
    let parsed_weird: cutline::review::SeamReviewReport = serde_json::from_str(&json_weird).unwrap();
    assert_eq!(parsed_weird, report_weird);
}

#[test]
fn invalid_inputs_return_structured_errors_without_panicking() {
    let expect_err = |input: &SeamReviewInput, code: SeamReportErrorCode, path_fragment: &str| {
        let err = build_seam_report(input).expect_err("input must be rejected");
        assert_eq!(err.code, code, "unexpected error: {err:?}");
        assert!(err.path.contains(path_fragment), "path {:?} missing {path_fragment}", err.path);
        assert!(!err.message.trim().is_empty());
        assert!(err.context.is_object());
        let value = serde_json::to_value(&err).unwrap();
        assert_eq!(value["code"], code.as_str());
        err
    };

    // Invalid identifiers: empty, padded, too long, control.
    let mut input = base_input();
    input.revision_id = "   ".to_owned();
    expect_err(&input, SeamReportErrorCode::InvalidIdentifier, "revision_id");
    let mut input = base_input();
    input.revision_id = "中".repeat(129);
    expect_err(&input, SeamReportErrorCode::InvalidIdentifier, "revision_id");
    let mut input = base_input();
    input.seams[0].id = "bad\nid".to_owned();
    expect_err(&input, SeamReportErrorCode::InvalidIdentifier, "seams[0].id");

    // Invalid rate: zero, non-domain, extreme.
    for rate in [
        SeamRate::new(0, 1),
        SeamRate::new(25, 0),
        SeamRate::new(121, 1),
        SeamRate::new(24000, 999),
        SeamRate::new(u32::MAX, 1),
    ] {
        let mut input = base_input();
        input.rate = Some(rate);
        expect_err(&input, SeamReportErrorCode::InvalidRate, "rate");
    }

    // Invalid/clip duplicate IDs and ranges.
    let mut input = base_input();
    input.clips[1].id = "c1".to_owned();
    expect_err(&input, SeamReportErrorCode::DuplicateClipId, "clips[1].id");
    let mut input = base_input();
    input.clips[0].source_range = r(10, 10);
    expect_err(&input, SeamReportErrorCode::InvalidFrameRange, "source_range");
    let mut input = base_input();
    input.clips[0].timeline_range = r(-1, 10);
    expect_err(&input, SeamReportErrorCode::InvalidFrameRange, "timeline_range");
    let mut input = base_input();
    input.clips[0].speed = 0.1;
    expect_err(&input, SeamReportErrorCode::InvalidSpeed, "speed");
    let mut input = base_input();
    input.clips[0].speed = f32::NAN;
    expect_err(&input, SeamReportErrorCode::InvalidSpeed, "speed");
    let mut input = base_input();
    input.clips[0].words[1].id = "w1".to_owned();
    expect_err(&input, SeamReportErrorCode::DuplicateWordId, "words[1].id");
    let mut input = base_input();
    input.clips[0].words[0].confidence = Some(1.2);
    expect_err(&input, SeamReportErrorCode::InvalidValue, "confidence");

    // Duplicate/unknown seam, clip, related seam, audio seam.
    let mut input = base_input();
    input.seams.push(normal_seam());
    expect_err(&input, SeamReportErrorCode::DuplicateSeamId, "seams[1].id");
    let mut input = base_input();
    input.seams[0].left_clip = Some("missing".to_owned());
    expect_err(&input, SeamReportErrorCode::UnknownClip, "seams[0].left_clip");
    let mut input = base_input();
    input.seams[0].right_clip = Some("nope".to_owned());
    expect_err(&input, SeamReportErrorCode::UnknownClip, "seams[0].right_clip");
    let mut input = base_input();
    input.seams[0].related_seam_ids = vec!["ghost".to_owned()];
    expect_err(&input, SeamReportErrorCode::UnknownRelatedSeam, "related_seam_ids");
    let mut input = base_input();
    input.seams[0].related_seam_ids = vec!["s1".to_owned()];
    expect_err(&input, SeamReportErrorCode::InvalidValue, "related_seam_ids");
    let mut input = base_input();
    input.audio = Some(SeamAudioInput {
        seams: vec![measurement("ghost")],
        ..Default::default()
    });
    expect_err(&input, SeamReportErrorCode::UnknownSeam, "audio.seams[0].seam_id");
    let mut input = base_input();
    let mut dup_audio = audio_complete(&["s1"]);
    dup_audio.seams.push(measurement("s1"));
    input.audio = Some(dup_audio);
    expect_err(
        &input,
        SeamReportErrorCode::DuplicateAudioMeasurement,
        "audio.seams[1].seam_id",
    );

    // Invalid timeline/source frame ranges and extreme values.
    let mut input = base_input();
    input.seams[0].timeline_frame = -1;
    expect_err(&input, SeamReportErrorCode::InvalidTimeline, "timeline_frame");
    let mut input = base_input();
    input.seams[0].timeline_frame = i64::MAX;
    expect_err(&input, SeamReportErrorCode::InvalidTimeline, "timeline_frame");
    let mut input = base_input();
    input.seams[0].left_source_frame = Some(200);
    input.seams[0].right_source_frame = Some(180);
    expect_err(&input, SeamReportErrorCode::InvalidFrameRange, "right_source_frame");
    let mut input = base_input();
    input.seams[0].removed_source_range = Some(r(200, 100));
    expect_err(&input, SeamReportErrorCode::InvalidFrameRange, "removed_source_range");
    let mut input = base_input();
    input.clips[0].timeline_range = r(0, i64::MAX);
    input.rate = Some(SeamRate::new(25, 1));
    expect_err(&input, SeamReportErrorCode::InvalidTimeline, "timeline_range.end_frame");

    // Audio sample/time inconsistency and invalid windows/measurements.
    let mut input = base_input();
    input.audio = Some(SeamAudioInput {
        sample_rate: Some(48_000),
        duration_ms: 1000,
        total_samples: Some(123),
        ..Default::default()
    });
    expect_err(
        &input,
        SeamReportErrorCode::AudioTimingInconsistent,
        "audio.total_samples",
    );
    let mut input = base_input();
    input.audio = Some(SeamAudioInput {
        sample_rate: Some(0),
        duration_ms: 1000,
        ..Default::default()
    });
    expect_err(&input, SeamReportErrorCode::InvalidAudio, "audio.sample_rate");
    let mut input = base_input();
    input.audio = Some(SeamAudioInput {
        duration_ms: 1000,
        silence_windows_ms: vec![SeamMsRange::new(500, 1500)],
        ..Default::default()
    });
    expect_err(&input, SeamReportErrorCode::InvalidAudio, "silence_windows_ms[0]");
    let mut input = base_input();
    input.audio = Some(SeamAudioInput {
        duration_ms: 4000,
        seams: vec![SeamAudioMeasurement {
            window_start_ms: Some(10),
            window_end_ms: None,
            ..measurement("s1")
        }],
        ..Default::default()
    });
    expect_err(&input, SeamReportErrorCode::InvalidAudio, "audio.seams[0]");

    // Extreme no-rate coordinates must not panic (structured error or safe report).
    let mut no_rate = base_input();
    no_rate.rate = None;
    no_rate.seams[0].timeline_frame = i64::MAX;
    no_rate.seams[0].left_clip = None;
    no_rate.seams[0].right_clip = None;
    let no_rate_report = build_seam_report(&no_rate).expect("no-rate extreme frame handled without panic");
    assert!(no_rate_report.seams[0].evidence.seam_timeline_ms.is_none());
    assert!(report_missing(&no_rate_report, MissingInputCode::SequenceRateMissing));

    // Extreme clip frames without a rate also build/fail without panicking.
    let mut extreme_clips = base_input();
    extreme_clips.rate = None;
    extreme_clips.clips[0].source_range = r(0, i64::MAX);
    extreme_clips.clips[0].timeline_range = r(0, i64::MAX);
    extreme_clips.seams[0].removed_source_range = Some(r(0, i64::MAX));
    let extreme_report = build_seam_report(&extreme_clips).expect("extreme clip frames handled safely");
    assert!(extreme_report.seams[0].evidence.seam_timeline_ms.is_none());
    let mut extreme_restore = base_input();
    extreme_restore.rate = Some(SeamRate::new(25, 1));
    extreme_restore.seams[0].kind = SeamKind::RestorePause;
    extreme_restore.seams[0].restored_source_range = Some(r(0, i64::MAX));
    extreme_restore.seams[0].recoverable_source_range = Some(r(0, i64::MAX));
    let extreme_restore_report = build_seam_report(&extreme_restore).expect("extreme restore handled safely");
    assert!(
        extreme_restore_report.seams[0]
            .risk_factors
            .iter()
            .any(|factor| factor.code == RiskFactorCode::RestoreNonIntegralFrame)
            || extreme_restore_report.seams[0].risk_level == RiskLevel::High
    );

    // Invalid JSON and unknown fields are structured.
    let err = parse_seam_review_input_json("{not json").unwrap_err();
    assert_eq!(err.code, SeamReportErrorCode::InvalidJson);
    let mut value: Value = serde_json::to_value(base_input()).unwrap();
    value["clips"][0]["unknown_field"] = json!(true);
    let err = parse_seam_review_input_json(&serde_json::to_string(&value).unwrap()).unwrap_err();
    assert_eq!(err.code, SeamReportErrorCode::InvalidJson);
    let value = serde_json::to_value(base_input()).unwrap();
    assert!(serde_json::from_value::<SeamReviewInput>(value.clone()).is_ok());
}

#[test]
fn r1_missing_or_mismatched_reviewed_revision_invalidates_confirmation_and_votes() {
    let mut input = base_input();
    input.audio = Some(audio_complete(&["s1"]));
    input.prior_review = Some(SeamPriorReviewInput {
        confirmed_by_human: true,
        human_verified: true,
        listened: true,
        real_vote_count: 3,
        reviewed_revision: None,
        reviewer: Some("alice".to_owned()),
        notes: Some("旧记录未写版本".to_owned()),
    });
    let report = build_seam_report(&input).unwrap();
    assert!(
        report.confirmation.stale,
        "missing reviewed_revision must be stale"
    );
    assert!(report.confirmation.declared_confirmed_by_human);
    assert!(report.confirmation.declared_human_verified);
    assert!(!report.confirmation.confirmed_by_human);
    assert!(!report.confirmation.human_verified);
    assert!(!report.confirmation.listened);
    assert!(!report.confirmation.has_real_votes);
    assert_eq!(report.confirmation.real_vote_count, 3);
    assert_eq!(report.confirmation.status, ConfirmationStatus::StaleReview);
    assert!(!report.seams[0].confirmed_by_human);
    assert!(report_missing(&report, MissingInputCode::PriorReviewStale));
    assert!(report_missing(&report, MissingInputCode::NoRealVotes));
    assert!(report_missing(&report, MissingInputCode::ListeningNotDone));
    assert!(report_missing(&report, MissingInputCode::HumanConfirmationMissing));
    assert!(report.seams[0]
        .missing_items
        .iter()
        .any(|item| item.code == MissingInputCode::NoRealVotes));
    assert!(report.seams[0]
        .missing_items
        .iter()
        .any(|item| item.code == MissingInputCode::PriorReviewStale));
    let text = report.text_summary();
    assert!(text.contains("未确认"));
    assert!(text.contains("no_real_votes"));
    assert!(!text.contains("通过"));

    // Explicitly mismatched revision behaves the same.
    let mut mismatched = input.clone();
    mismatched.prior_review.as_mut().unwrap().reviewed_revision = Some("v6".to_owned());
    let report_mismatch = build_seam_report(&mismatched).unwrap();
    assert!(report_mismatch.confirmation.stale);
    assert!(!report_mismatch.confirmation.confirmed_by_human);
    assert!(!report_mismatch.confirmation.has_real_votes);
    assert!(report_missing(&report_mismatch, MissingInputCode::NoRealVotes));
    assert_eq!(
        report_mismatch.confirmation.status,
        ConfirmationStatus::StaleReview
    );
}

#[test]
fn r2_protected_ranges_intersect_affected_timeline_ranges_not_just_seam_frame() {
    // (a) Protected range inside the mapped deleted source interval, not covering
    // the seam frame itself; peak conflict must NOT get gain/fade fixes.
    let mut c = clip("c1", "assetA", (0, 100), (0, 100), 1.0);
    c.words = vec![word("w1", "保留", Some((65, 75)), Some((65, 75)), Some(0.9))];
    c.protected_ranges = vec![r(45, 50)];
    let mut seam = base_seam("s_delprot", SeamKind::RemoveWords, 20, "c1", "c1");
    seam.removed_source_range = Some(r(40, 60));
    seam.recoverable_source_range = Some(r(40, 60));
    seam.protected_ranges = vec![r(55, 58)];
    let mut audio = audio_complete(&["s_delprot"]);
    audio.seams[0].window_start_ms = Some(500);
    audio.seams[0].window_end_ms = Some(1500);
    audio.seams[0].peak_db = Some(0.5); // would normally add ReduceSeamGain/AddShortFade
    let input = SeamReviewInput {
        revision_id: "vp".to_owned(),
        snapshot_id: None,
        generated_for: None,
        rate: Some(SeamRate::new(25, 1)),
        clips: vec![c],
        seams: vec![seam],
        audio: Some(audio),
        prior_review: None,
    };
    let report = build_seam_report(&input).unwrap();
    let risk = &report.seams[0];
    assert!(risk.protected_or_locked.protected);
    assert!(!risk.protected_or_locked.locked);
    assert!(risk.protected_or_locked.preserved_as_is);
    assert!(!risk.protected_or_locked.auto_modification_allowed);
    assert!(risk.protected_or_locked.manual_action_required);
    assert!(risk.evidence.protection.affected_timeline_ranges.contains(&r(40, 60)));
    assert!(risk.evidence.protection.intersecting_protected_ranges.contains(&r(45, 50)));
    assert!(risk.evidence.protection.intersecting_protected_ranges.contains(&r(55, 58)));
    assert!(!risk.evidence.protection.intersecting_protected_ranges.contains(&r(20, 21)));
    assert!(has_factor(risk, RiskFactorCode::ProtectedRegion));
    assert!(has_factor(risk, RiskFactorCode::PeakClipping));
    let codes: BTreeSet<FixCode> = risk.feasible_fixes.iter().map(|f| f.code).collect();
    assert_eq!(
        codes,
        BTreeSet::from([FixCode::KeepAsIs, FixCode::ManualUnlockAndReview]),
        "protected seam must not receive gain/fade or automatic fixes"
    );
    assert!(!codes.contains(&FixCode::ReduceSeamGain));
    assert!(!codes.contains(&FixCode::AddShortFade));

    // (b) Protected range inside the restored insertion interval [60, 72), not
    // covering frame 60.
    let mut left = clip("c1", "assetA", (0, 60), (0, 60), 1.0);
    left.words = vec![word("w1", "左", Some((50, 55)), Some((50, 55)), Some(0.9))];
    let mut right = clip("c2", "assetA", (72, 120), (60, 108), 1.0);
    right.words = vec![word("w2", "右", Some((80, 90)), Some((68, 78)), Some(0.9))];
    right.protected_ranges = vec![r(65, 70)];
    let mut restore = base_seam("s_restprot", SeamKind::RestorePause, 60, "c1", "c2");
    restore.left_source_frame = Some(60);
    restore.right_source_frame = Some(72);
    restore.restored_source_range = Some(r(60, 72));
    restore.recoverable_source_range = Some(r(60, 72));
    restore.breath_available = Some(true);
    let mut audio2 = audio_complete(&["s_restprot"]);
    audio2.seams[0].peak_db = Some(0.5);
    let input2 = SeamReviewInput {
        revision_id: "vp".to_owned(),
        snapshot_id: None,
        generated_for: None,
        rate: Some(SeamRate::new(25, 1)),
        clips: vec![left.clone(), right.clone()],
        seams: vec![restore],
        audio: Some(audio2),
        prior_review: None,
    };
    let report2 = build_seam_report(&input2).unwrap();
    let risk2 = &report2.seams[0];
    assert!(risk2.protected_or_locked.protected);
    assert!(!risk2.protected_or_locked.auto_modification_allowed);
    assert!(risk2.evidence.protection.affected_timeline_ranges.contains(&r(60, 72)));
    assert!(risk2.evidence.protection.intersecting_protected_ranges.contains(&r(65, 70)));
    let codes2: BTreeSet<FixCode> = risk2.feasible_fixes.iter().map(|f| f.code).collect();
    assert_eq!(
        codes2,
        BTreeSet::from([FixCode::KeepAsIs, FixCode::ManualUnlockAndReview])
    );
    assert!(!codes2.contains(&FixCode::ReduceSeamGain));
    assert!(!codes2.contains(&FixCode::AddShortFade));

    // (c) Right-side protected range starts exactly at the seam frame (closed-open
    // [60, 70) intersects boundary impact [60, 61)).
    let mut right_boundary = base_input();
    right_boundary.audio = Some(audio_complete(&["s1"]));
    right_boundary.clips[1].protected_ranges = vec![r(60, 70)];
    let report_rb = build_seam_report(&right_boundary).unwrap();
    let risk_rb = &report_rb.seams[0];
    assert!(risk_rb.protected_or_locked.protected);
    assert!(risk_rb.evidence.protection.affected_timeline_ranges.contains(&r(60, 61)));
    assert!(
        risk_rb
            .evidence
            .protection
            .intersecting_protected_ranges
            .contains(&r(60, 70))
    );
    let codes_rb: BTreeSet<FixCode> = risk_rb.feasible_fixes.iter().map(|f| f.code).collect();
    assert_eq!(
        codes_rb,
        BTreeSet::from([FixCode::KeepAsIs, FixCode::ManualUnlockAndReview])
    );

    // Left-side range ending exactly at the seam frame does not intersect [60, 61).
    let mut left_ending = base_input();
    left_ending.audio = Some(audio_complete(&["s1"]));
    left_ending.clips[0].protected_ranges = vec![r(50, 60)];
    let report_le = build_seam_report(&left_ending).unwrap();
    let risk_le = &report_le.seams[0];
    assert!(!risk_le.protected_or_locked.protected);
    assert!(risk_le.protected_or_locked.auto_modification_allowed);
    assert!(risk_le.feasible_fixes.iter().all(|f| f.code != FixCode::ManualUnlockAndReview));

    // (d) Unmappable restore range with protection info is conservatively protected.
    let mut unmappable = base_seam("s_unmap", SeamKind::RestorePause, 60, "c1", "c2");
    // No restored_source_range and no left/right frame gap => mapping impossible.
    unmappable.recoverable_source_range = Some(r(60, 72));
    unmappable.breath_available = Some(true);
    let mut right_prot = right.clone();
    right_prot.protected_ranges = vec![r(60, 65)];
    let input_unmap = SeamReviewInput {
        revision_id: "vp".to_owned(),
        snapshot_id: None,
        generated_for: None,
        rate: Some(SeamRate::new(25, 1)),
        clips: vec![left, right_prot],
        seams: vec![unmappable],
        audio: Some(audio_complete(&["s_unmap"])),
        prior_review: None,
    };
    let report_unmap = build_seam_report(&input_unmap).unwrap();
    let risk_unmap = &report_unmap.seams[0];
    assert!(risk_unmap.evidence.protection.mapping_unknown);
    assert!(risk_unmap.protected_or_locked.protected);
    assert!(has_factor(risk_unmap, RiskFactorCode::RestoreRangeMissing));
    assert!(has_factor(risk_unmap, RiskFactorCode::ProtectedRangeMappingUnknown));
    let codes_unmap: BTreeSet<FixCode> = risk_unmap.feasible_fixes.iter().map(|f| f.code).collect();
    assert_eq!(
        codes_unmap,
        BTreeSet::from([FixCode::KeepAsIs, FixCode::ManualUnlockAndReview])
    );
}

fn restore_fixture_with_breath(
    seam_breath: Option<bool>,
    measurement_breath: Option<bool>,
) -> cutline::review::SeamReviewReport {
    let mut left = clip("c1", "assetA", (0, 60), (0, 60), 1.0);
    left.words = vec![word("w1", "左", Some((50, 55)), Some((50, 55)), Some(0.9))];
    let mut right = clip("c2", "assetA", (72, 120), (60, 108), 1.0);
    right.words = vec![word("w2", "右", Some((80, 90)), Some((68, 78)), Some(0.9))];
    let mut seam = base_seam("s_breath", SeamKind::RestorePause, 60, "c1", "c2");
    seam.left_source_frame = Some(60);
    seam.right_source_frame = Some(72);
    seam.restored_source_range = Some(r(60, 72));
    seam.recoverable_source_range = Some(r(60, 72));
    seam.breath_available = seam_breath;
    let mut audio = audio_complete(&["s_breath"]);
    audio.seams[0].breath_available = measurement_breath;
    let input = SeamReviewInput {
        revision_id: "vb".to_owned(),
        snapshot_id: None,
        generated_for: None,
        rate: Some(SeamRate::new(25, 1)),
        clips: vec![left, right],
        seams: vec![seam],
        audio: Some(audio),
        prior_review: None,
    };
    build_seam_report(&input).unwrap()
}

#[test]
fn r3_breath_conflicts_use_false_wins_and_keep_evidence_consistent() {
    // seam false, measurement true => false wins.
    let report = restore_fixture_with_breath(Some(false), Some(true));
    let risk = &report.seams[0];
    assert!(has_factor(risk, RiskFactorCode::NoBreathAvailable));
    assert_eq!(risk.risk_level, RiskLevel::High);
    assert_eq!(risk.evidence.breath_available, Some(false));
    assert_eq!(risk.evidence.audio.as_ref().unwrap().breath_available, Some(false));
    let factor = risk
        .risk_factors
        .iter()
        .find(|factor| factor.code == RiskFactorCode::NoBreathAvailable)
        .unwrap();
    assert!(factor.evidence.contains("effective=false"));
    assert!(factor.evidence.contains("seam.breath_available=Some(false)"));
    assert!(factor.evidence.contains("measurement.breath_available=Some(true)"));

    // seam true, measurement false => false still wins (no hiding false).
    let report = restore_fixture_with_breath(Some(true), Some(false));
    let risk = &report.seams[0];
    assert!(has_factor(risk, RiskFactorCode::NoBreathAvailable));
    assert_eq!(risk.risk_level, RiskLevel::High);
    assert_eq!(risk.evidence.breath_available, Some(false));
    assert_eq!(risk.evidence.audio.as_ref().unwrap().breath_available, Some(false));

    // Both true => clean none.
    let report = restore_fixture_with_breath(Some(true), Some(true));
    let risk = &report.seams[0];
    assert!(!has_factor(risk, RiskFactorCode::NoBreathAvailable));
    assert_eq!(risk.risk_level, RiskLevel::None);
    assert_eq!(risk.evidence.breath_available, Some(true));

    // All None => unknown + missing breath evidence.
    let report = restore_fixture_with_breath(None, None);
    let risk = &report.seams[0];
    assert!(has_factor(risk, RiskFactorCode::BreathAvailabilityUnknown));
    assert_eq!(risk.risk_level, RiskLevel::Unknown);
    assert!(has_missing(risk, MissingInputCode::BreathAvailabilityMissing));
    assert_eq!(risk.evidence.breath_available, None);
}

#[test]
fn r4_loudness_jump_uses_max_of_explicit_and_before_after_with_conflict_evidence() {
    let mut input = base_input();
    let mut audio = audio_complete(&["s1"]);
    audio.seams[0].loudness_jump_lu = Some(2.0);
    audio.seams[0].loudness_before_lufs = Some(-18.0);
    audio.seams[0].loudness_after_lufs = Some(-8.0); // diff 10 LU hides under jump=2
    input.audio = Some(audio);
    let report = build_seam_report(&input).unwrap();
    let risk = &report.seams[0];
    assert_eq!(risk.risk_level, RiskLevel::High);
    assert!(has_factor(risk, RiskFactorCode::LoudnessJump));
    assert!(has_factor(risk, RiskFactorCode::LoudnessEvidenceConflict));
    let evidence = risk.evidence.audio.as_ref().unwrap();
    assert_eq!(evidence.loudness_jump_lu, Some(10.0));
    assert_eq!(evidence.reported_loudness_jump_lu, Some(2.0));
    assert_eq!(evidence.before_after_loudness_difference_lu, Some(10.0));
    assert!(evidence.loudness_evidence_conflict);
    let factor = risk
        .risk_factors
        .iter()
        .find(|factor| factor.code == RiskFactorCode::LoudnessJump)
        .unwrap();
    assert!(factor.evidence.contains("loudness_jump_lu=10"));

    // Consistent low jump remains none (structured evidence still records both values).
    let mut input2 = base_input();
    let mut audio2 = audio_complete(&["s1"]);
    audio2.seams[0].loudness_jump_lu = Some(2.0);
    audio2.seams[0].loudness_before_lufs = Some(-18.0);
    audio2.seams[0].loudness_after_lufs = Some(-16.0); // diff 2 LU
    input2.audio = Some(audio2);
    let report2 = build_seam_report(&input2).unwrap();
    let risk2 = &report2.seams[0];
    assert_eq!(risk2.risk_level, RiskLevel::None);
    assert!(!has_factor(risk2, RiskFactorCode::LoudnessJump));
    assert!(!has_factor(risk2, RiskFactorCode::LoudnessEvidenceConflict));
    let evidence2 = risk2.evidence.audio.as_ref().unwrap();
    assert_eq!(evidence2.loudness_jump_lu, Some(2.0));
    assert_eq!(evidence2.reported_loudness_jump_lu, Some(2.0));
    assert_eq!(evidence2.before_after_loudness_difference_lu, Some(2.0));
    assert!(!evidence2.loudness_evidence_conflict);
}

#[test]
fn r5_partial_missing_word_confidence_cannot_grade_none() {
    let mut input = base_input();
    input.clips[0].words[1].confidence = None; // w2 missing, w1/w3/w4 and audio have confidence
    input.audio = Some(audio_complete(&["s1"]));
    let report = build_seam_report(&input).unwrap();
    let risk = &report.seams[0];
    assert!(has_missing(risk, MissingInputCode::WordBoundaryConfidenceMissing));
    assert!(report_missing(&report, MissingInputCode::WordBoundaryConfidenceMissing));
    assert!(has_factor(risk, RiskFactorCode::MissingWordBoundaryConfidence));
    assert_eq!(risk.risk_level, RiskLevel::Unknown);
    assert!(!risk.confirmed_by_human);

    // All word confidences present => clean none with complete audio.
    let mut clean = base_input();
    clean.audio = Some(audio_complete(&["s1"]));
    let clean_report = build_seam_report(&clean).unwrap();
    assert_eq!(clean_report.seams[0].risk_level, RiskLevel::None);
    assert!(!has_missing(
        &clean_report.seams[0],
        MissingInputCode::WordBoundaryConfidenceMissing
    ));
}

#[test]
fn r6_audio_duration_and_window_coverage_rules_are_not_clean_none() {
    // duration_ms=0 with a per-seam measurement (no window) is rejected InvalidAudio.
    let mut no_window = measurement("s1");
    no_window.window_start_ms = None;
    no_window.window_end_ms = None;
    let mut zero_measure = base_input();
    zero_measure.audio = Some(SeamAudioInput {
        sample_rate: Some(48_000),
        duration_ms: 0,
        peak_db: Some(-6.0),
        seams: vec![no_window],
        ..Default::default()
    });
    let err = build_seam_report(&zero_measure).unwrap_err();
    assert_eq!(err.code, SeamReportErrorCode::InvalidAudio);
    assert_eq!(err.path, "$.audio.duration_ms");
    assert_eq!(serde_json::to_value(&err).unwrap()["code"], "invalid_audio");

    // duration_ms=0 with a measurement window is also rejected.
    let mut zero_window = base_input();
    zero_window.audio = Some(SeamAudioInput {
        sample_rate: Some(48_000),
        duration_ms: 0,
        seams: vec![measurement("s1")],
        ..Default::default()
    });
    let err = build_seam_report(&zero_window).unwrap_err();
    assert_eq!(err.code, SeamReportErrorCode::InvalidAudio);

    // Empty analysis duration_ms=0 without measurements stays Unknown + missing.
    let mut empty_zero = base_input();
    empty_zero.audio = Some(SeamAudioInput::default());
    let report_empty = build_seam_report(&empty_zero).unwrap();
    assert_eq!(report_empty.seams[0].risk_level, RiskLevel::Unknown);
    assert!(has_missing(&report_empty.seams[0], MissingInputCode::AudioAnalysisEmpty));
    assert!(has_factor(&report_empty.seams[0], RiskFactorCode::AudioAnalysisIncomplete));

    // Window 0..1000ms does not cover seam at frame 60 (2400ms at 25fps).
    let mut short_window = base_input();
    let mut audio = audio_complete(&["s1"]);
    audio.duration_ms = 1000;
    audio.total_samples = Some(48_000);
    audio.silence_windows_ms.clear();
    audio.seams[0].window_start_ms = Some(0);
    audio.seams[0].window_end_ms = Some(1000);
    short_window.audio = Some(audio);
    let report_short = build_seam_report(&short_window).unwrap();
    let risk_short = &report_short.seams[0];
    assert_eq!(risk_short.risk_level, RiskLevel::Unknown);
    assert!(has_factor(risk_short, RiskFactorCode::MeasurementWindowNotCoveringSeam));
    assert!(has_missing(risk_short, MissingInputCode::MeasurementWindowNotCoveringSeam));
    assert!(report_missing(&report_short, MissingInputCode::MeasurementWindowNotCoveringSeam));

    // Global window covers seam but per-seam local window does not.
    let mut local_short = base_input();
    let mut audio_local = audio_complete(&["s1"]);
    audio_local.seams[0].window_start_ms = Some(0);
    audio_local.seams[0].window_end_ms = Some(1000);
    local_short.audio = Some(audio_local);
    let report_local = build_seam_report(&local_short).unwrap();
    assert_eq!(report_local.seams[0].risk_level, RiskLevel::Unknown);
    assert!(has_factor(
        &report_local.seams[0],
        RiskFactorCode::MeasurementWindowNotCoveringSeam
    ));

    // Missing rate: cannot convert timeline frame to ms for coverage => Unknown.
    let mut no_rate = base_input();
    no_rate.rate = None;
    no_rate.audio = Some(audio_complete(&["s1"]));
    let report_no_rate = build_seam_report(&no_rate).unwrap();
    assert_eq!(report_no_rate.seams[0].risk_level, RiskLevel::Unknown);
    assert!(has_factor(&report_no_rate.seams[0], RiskFactorCode::AudioWindowCoverageUnknown));
    assert!(has_missing(&report_no_rate.seams[0], MissingInputCode::SequenceRateMissing));
    assert!(report_missing(&report_no_rate, MissingInputCode::SequenceRateMissing));

    // total_samples without sample_rate is surfaced as an Unknown seam risk.
    let mut no_sample_rate = base_input();
    let mut audio_rate = audio_complete(&["s1"]);
    audio_rate.sample_rate = None;
    audio_rate.total_samples = Some(192_000);
    no_sample_rate.audio = Some(audio_rate);
    let report_rate = build_seam_report(&no_sample_rate).unwrap();
    assert_eq!(report_rate.seams[0].risk_level, RiskLevel::Unknown);
    assert!(has_factor(&report_rate.seams[0], RiskFactorCode::AudioSampleRateMissing));
    assert!(has_missing(&report_rate.seams[0], MissingInputCode::AudioSampleRateMissing));
    assert!(report_missing(&report_rate, MissingInputCode::AudioSampleRateMissing));
}

#[test]
fn r7_seam_frame_outside_referenced_clip_timeline_rejected_but_boundaries_allowed() {
    // Same clip remove_words with timeline 0..60 and seam frame 999.
    let mut c = clip("c1", "assetA", (0, 60), (0, 60), 1.0);
    c.words = vec![word("w1", "保留", Some((10, 20)), Some((10, 20)), Some(0.9))];
    let seam_at = |frame: i64| {
        let mut s = base_seam("s_frame", SeamKind::RemoveWords, frame, "c1", "c1");
        s.removed_source_range = Some(r(30, 35));
        s
    };
    let input_999 = SeamReviewInput {
        revision_id: "vt".to_owned(),
        snapshot_id: None,
        generated_for: None,
        rate: Some(SeamRate::new(25, 1)),
        clips: vec![c.clone()],
        seams: vec![seam_at(999)],
        audio: None,
        prior_review: None,
    };
    let err = build_seam_report(&input_999).unwrap_err();
    assert_eq!(err.code, SeamReportErrorCode::InvalidTimeline);
    assert_eq!(err.path, "$.seams[0].timeline_frame");
    assert_eq!(err.context["reason"], "seam_frame_outside_clip_timeline");
    assert_eq!(
        serde_json::to_value(&err).unwrap()["code"],
        "invalid_timeline"
    );

    // Normal boundaries/interior are accepted (0, end, interior).
    for frame in [0, 30, 60] {
        let input_ok = SeamReviewInput {
            revision_id: "vt".to_owned(),
            snapshot_id: None,
            generated_for: None,
            rate: Some(SeamRate::new(25, 1)),
            clips: vec![c.clone()],
            seams: vec![seam_at(frame)],
            audio: Some(audio_complete(&["s_frame"])),
            prior_review: None,
        };
        let report = build_seam_report(&input_ok)
            .unwrap_or_else(|error| panic!("frame {frame} should be accepted: {error:?}"));
        assert_eq!(report.seams[0].timeline_frame, frame);
    }

    // Multi-clip boundary frame 60 and start/end boundaries are accepted.
    for frame in [0, 60, 120] {
        let mut input_multi = base_input();
        input_multi.seams[0].timeline_frame = frame;
        input_multi.audio = Some(audio_complete(&["s1"]));
        let report = build_seam_report(&input_multi)
            .unwrap_or_else(|error| panic!("boundary frame {frame} should be accepted: {error:?}"));
        assert_eq!(report.seams[0].timeline_frame, frame);
    }

    // Distinct clips far outside both timelines are rejected as well.
    let mut outside_multi = base_input();
    outside_multi.seams[0].timeline_frame = 999;
    let err2 = build_seam_report(&outside_multi).unwrap_err();
    assert_eq!(err2.code, SeamReportErrorCode::InvalidTimeline);
    assert_eq!(err2.path, "$.seams[0].timeline_frame");
}

#[test]
fn r8_explicit_empty_restore_range_sanitize_bidi_and_unprotected_semantics() {
    // Explicit restored_source_range (60,60) must not fall back to left/right frames 60/72.
    let mut left = clip("c1", "assetA", (0, 60), (0, 60), 1.0);
    left.words = vec![word("w1", "左", Some((50, 55)), Some((50, 55)), Some(0.9))];
    let mut right = clip("c2", "assetA", (72, 120), (60, 108), 1.0);
    right.words = vec![word("w2", "右", Some((80, 90)), Some((68, 78)), Some(0.9))];
    let mut seam = base_seam("s_empty_restore", SeamKind::RestorePause, 60, "c1", "c2");
    seam.left_source_frame = Some(60);
    seam.right_source_frame = Some(72);
    seam.restored_source_range = Some(r(60, 60)); // explicit empty
    seam.recoverable_source_range = Some(r(60, 72));
    seam.breath_available = Some(true);
    let input = SeamReviewInput {
        revision_id: "ve".to_owned(),
        snapshot_id: None,
        generated_for: None,
        rate: Some(SeamRate::new(25, 1)),
        clips: vec![left, right],
        seams: vec![seam],
        audio: Some(audio_complete(&["s_empty_restore"])),
        prior_review: None,
    };
    let report = build_seam_report(&input).unwrap();
    let risk = &report.seams[0];
    assert_eq!(risk.risk_level, RiskLevel::High);
    assert!(has_factor(risk, RiskFactorCode::RestoreRangeMissing));
    assert!(has_missing(risk, MissingInputCode::RestoreRangeMissing));
    assert_eq!(risk.evidence.effective_source_range, None);
    assert_eq!(risk.evidence.restored_source_range, Some(r(60, 60)));
    assert!(risk.feasible_fixes.iter().any(|f| f.code == FixCode::RejectUnsafeRestore));

    // Unicode format/bidi controls (Cf) are removed in free text, rejected in IDs.
    let mut weird = base_input();
    let weird_input = format!(
        "中文😀\u{FE0F}\u{0600}\u{0605}\u{06DD}\u{070F}\u{0890}\u{0891}\u{08E2}\u{110BD}\u{110CD}\u{13430}\u{1343F}\u{1BCA0}\u{1D173}\u{1D17A}\u{2065}\u{FFF9}前\u{202E}后\u{2066}中\u{2069}\u{200E}\u{202A}尾{}",
        "长中文".repeat(200)
    );
    weird.seams[0].evidence = Some(weird_input);
    weird.clips[0].words[0].text = format!(
        "中文😀\u{FE0F}\u{0600}\u{06DD}\u{070F}\u{0890}\u{08E2}\u{110BD}\u{13430}\u{1BCA0}\u{1D173}\u{2065}\u{202E}\u{2066}词\u{2069}\u{200F}\u{202A}{}",
        "超长词".repeat(100)
    );
    let report_weird = build_seam_report(&weird).unwrap();
    let risk_weird = &report_weird.seams[0];
    let user_evidence = risk_weird.evidence.user_evidence.as_ref().unwrap();
    let preview = &risk_weird.evidence.word_evidence[0].text_preview;
    assert!(user_evidence.contains("中文😀\u{FE0F}"));
    assert!(preview.contains("中文😀\u{FE0F}"));
    let forbidden = [
        '\u{202E}', '\u{2066}', '\u{2069}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{0600}',
        '\u{0605}', '\u{06DD}', '\u{070F}', '\u{0890}', '\u{0891}', '\u{08E2}', '\u{110BD}',
        '\u{110CD}', '\u{13430}', '\u{1343F}', '\u{1BCA0}', '\u{1D173}', '\u{1D17A}',
        '\u{2065}', '\u{FFF9}',
    ];
    for ch in forbidden {
        assert!(!user_evidence.contains(ch), "user evidence leaked {ch:?}");
        assert!(!preview.contains(ch), "word preview leaked {ch:?}");
    }
    let text_weird = report_weird.to_text();
    let summary_weird = report_weird.text_summary();
    let json_weird = serde_json::to_string(&report_weird).unwrap();
    for ch in forbidden {
        assert!(!text_weird.contains(ch));
        assert!(!summary_weird.contains(ch));
        assert!(!json_weird.contains(ch));
    }
    let parsed_weird: cutline::review::SeamReviewReport =
        serde_json::from_str(&json_weird).unwrap();
    assert_eq!(parsed_weird, report_weird);

    let mut bad_id = base_input();
    bad_id.seams[0].id = "s\u{202E}poof".to_owned();
    let err = build_seam_report(&bad_id).unwrap_err();
    assert_eq!(err.code, SeamReportErrorCode::InvalidIdentifier);
    assert_eq!(err.path, "$.seams[0].id");
    for bad_char in ['\u{0600}', '\u{06DD}', '\u{070F}', '\u{13430}', '\u{1BCA0}', '\u{1D173}', '\u{2065}'] {
        let mut bad_id = base_input();
        bad_id.seams[0].id = format!("s{bad_char}id");
        let err = build_seam_report(&bad_id).unwrap_err();
        assert_eq!(err.code, SeamReportErrorCode::InvalidIdentifier, "char {bad_char:?}");
        assert_eq!(err.path, "$.seams[0].id");
    }

    // Unprotected seam semantics: not falsely marked preserved/protected.
    let mut clean = base_input();
    clean.audio = Some(audio_complete(&["s1"]));
    let report_clean = build_seam_report(&clean).unwrap();
    let clean_risk = &report_clean.seams[0];
    assert!(!clean_risk.protected_or_locked.locked);
    assert!(!clean_risk.protected_or_locked.protected);
    assert!(!clean_risk.protected_or_locked.preserved_as_is);
    assert!(clean_risk.protected_or_locked.auto_modification_allowed);
    assert!(!clean_risk.protected_or_locked.manual_action_required);

    // Related-seam cycles are allowed as documented and do not change per-seam choices.
    let mut cycle = base_input();
    let mut seam2 = normal_seam();
    seam2.id = "s2".to_owned();
    cycle.seams[0].related_seam_ids = vec!["s2".to_owned()];
    cycle.seams.push(seam2);
    cycle.seams[1].related_seam_ids = vec!["s1".to_owned()];
    let report_cycle = build_seam_report(&cycle).unwrap();
    assert_eq!(report_cycle.seams.len(), 2);
    assert_eq!(report_cycle.seams[0].evidence.related_seam_ids, vec!["s2"]);
    assert_eq!(report_cycle.seams[1].evidence.related_seam_ids, vec!["s1"]);
    assert_eq!(report_cycle.seams[0].risk_level, RiskLevel::Unknown);
    assert_eq!(report_cycle.seams[1].risk_level, RiskLevel::Unknown);
    assert_eq!(report_cycle.seams[0].score, report_cycle.seams[1].score);
}

#[test]
fn r9_loudness_conflict_factor_is_bidirectional_with_half_lu_boundaries() {
    fn report_for(reported: Option<f32>, before: f32, after: f32) -> cutline::review::SeamReviewReport {
        let mut input = base_input();
        let mut audio = audio_complete(&["s1"]);
        audio.seams[0].loudness_jump_lu = reported;
        audio.seams[0].loudness_before_lufs = Some(before);
        audio.seams[0].loudness_after_lufs = Some(after);
        input.audio = Some(audio);
        build_seam_report(&input).unwrap()
    }

    // Reported larger than before/after (reviewer counterexample: 2.2 vs 1.2 LU).
    let report = report_for(Some(2.2), -18.0, -16.8);
    let risk = &report.seams[0];
    assert!(has_factor(risk, RiskFactorCode::LoudnessEvidenceConflict));
    assert_eq!(risk.risk_level, RiskLevel::Unknown);
    let evidence = risk.evidence.audio.as_ref().unwrap();
    assert!(evidence.loudness_evidence_conflict);
    assert!((evidence.loudness_jump_lu.unwrap() - 2.2).abs() < 1e-4);
    assert!((evidence.reported_loudness_jump_lu.unwrap() - 2.2).abs() < 1e-4);
    assert!((evidence.before_after_loudness_difference_lu.unwrap() - 1.2).abs() < 1e-4);

    // Boundary |reported - before_after| == 0.5 in reported-larger direction: no conflict.
    let report = report_for(Some(1.0), -18.0, -17.5);
    let risk = &report.seams[0];
    assert!(!risk.evidence.audio.as_ref().unwrap().loudness_evidence_conflict);
    assert!(!has_factor(risk, RiskFactorCode::LoudnessEvidenceConflict));
    assert_eq!(risk.risk_level, RiskLevel::None);

    // 0.5001 in reported-larger direction: conflict factor + unknown, max stays reported.
    let report = report_for(Some(1.0001), -18.0, -17.5);
    let risk = &report.seams[0];
    assert!(risk.evidence.audio.as_ref().unwrap().loudness_evidence_conflict);
    assert!(has_factor(risk, RiskFactorCode::LoudnessEvidenceConflict));
    assert_eq!(risk.risk_level, RiskLevel::Unknown);
    assert!((risk.evidence.audio.as_ref().unwrap().loudness_jump_lu.unwrap() - 1.0001).abs() < 1e-4);
    assert!(!has_factor(risk, RiskFactorCode::LoudnessJump));

    // Boundary |reported - before_after| == 0.5 in before/after-larger direction: no conflict.
    let report = report_for(Some(1.0), -18.0, -16.5);
    let risk = &report.seams[0];
    assert!(!risk.evidence.audio.as_ref().unwrap().loudness_evidence_conflict);
    assert!(!has_factor(risk, RiskFactorCode::LoudnessEvidenceConflict));
    assert_eq!(risk.risk_level, RiskLevel::None);

    // 0.5001 in before/after-larger direction: conflict factor + unknown.
    let report = report_for(Some(1.0), -18.0, -16.4999);
    let risk = &report.seams[0];
    assert!(risk.evidence.audio.as_ref().unwrap().loudness_evidence_conflict);
    assert!(has_factor(risk, RiskFactorCode::LoudnessEvidenceConflict));
    assert_eq!(risk.risk_level, RiskLevel::Unknown);
    assert!((risk.evidence.audio.as_ref().unwrap().loudness_jump_lu.unwrap() - 1.5001).abs() < 1e-3);
    assert!(!has_factor(risk, RiskFactorCode::LoudnessJump));

    // Before/after larger and over high threshold: both LoudnessJump high + conflict unknown.
    let report = report_for(Some(2.0), -18.0, -8.0);
    let risk = &report.seams[0];
    assert_eq!(risk.risk_level, RiskLevel::High);
    assert!(has_factor(risk, RiskFactorCode::LoudnessJump));
    assert!(has_factor(risk, RiskFactorCode::LoudnessEvidenceConflict));
}

fn restore_ambiguous_speed_report(
    left_speed: f32,
    right_speed: f32,
    restore_speed: Option<f32>,
    protected_ranges: Vec<SeamFrameRange>,
) -> cutline::review::SeamReviewReport {
    fn round_i64(value: f64) -> i64 {
        value.round() as i64
    }
    fn map_source_to_timeline(clip: &SeamClipInput, source: i64) -> i64 {
        let offset = source - clip.source_range.start_frame;
        let timeline_offset = if (clip.speed - 1.0).abs() < 1e-4 {
            offset
        } else {
            round_i64(offset as f64 / f64::from(clip.speed))
        };
        clip.timeline_range.start_frame + timeline_offset
    }
    let left_source_len = round_i64(20.0 * f64::from(left_speed));
    let right_source_len = round_i64(60.0 * f64::from(right_speed));
    let restored_source_len = 42i64; // left 1.5x -> 28f, right 1.0x -> 42f
    let left_source_end = left_source_len;
    let right_source_start = left_source_end + restored_source_len;
    let mut left = clip(
        "c1",
        "assetA",
        (0, left_source_len),
        (0, 20),
        left_speed,
    );
    let left_word_source = (1, 3);
    left.words = vec![word(
        "w1",
        "左",
        Some(left_word_source),
        Some((
            map_source_to_timeline(&left, left_word_source.0),
            map_source_to_timeline(&left, left_word_source.1),
        )),
        Some(0.9),
    )];
    let mut right = clip(
        "c2",
        "assetA",
        (right_source_start, right_source_start + right_source_len),
        (20, 80),
        right_speed,
    );
    let right_word_source = (right_source_start + 8, right_source_start + 18);
    right.words = vec![word(
        "w2",
        "右",
        Some(right_word_source),
        Some((
            map_source_to_timeline(&right, right_word_source.0),
            map_source_to_timeline(&right, right_word_source.1),
        )),
        Some(0.9),
    )];
    right.protected_ranges = protected_ranges;

    let mut seam = base_seam("s_amb", SeamKind::RestorePause, 20, "c1", "c2");
    seam.left_source = Some("assetA".to_owned());
    seam.right_source = Some("assetA".to_owned());
    seam.left_source_frame = Some(left_source_end);
    seam.right_source_frame = Some(right_source_start);
    seam.restored_source_range = Some(r(left_source_end, right_source_start));
    seam.recoverable_source_range = Some(r(left_source_end, right_source_start));
    seam.breath_available = Some(true);
    seam.restore_speed = restore_speed;

    let mut audio = audio_complete(&["s_amb"]);
    audio.seams[0].window_start_ms = Some(500);
    audio.seams[0].window_end_ms = Some(1500);
    audio.seams[0].peak_db = Some(0.5); // would add gain/fade fixes unless protected

    let input = SeamReviewInput {
        revision_id: "vamb".to_owned(),
        snapshot_id: None,
        generated_for: None,
        rate: Some(SeamRate::new(25, 1)),
        clips: vec![left, right],
        seams: vec![seam],
        audio: Some(audio),
        prior_review: None,
    };
    build_seam_report(&input).unwrap()
}

#[test]
fn r10_restore_ambiguous_speed_marks_mapping_unknown_and_protects_possible_ranges() {
    // Left 1.5x => [20,48), right 1.0x => [20,62); restore_speed None.
    // Protected range [50,55) is only inside the right-speed candidate interval.
    let report_hit = restore_ambiguous_speed_report(1.5, 1.0, None, vec![r(50, 55)]);
    let risk_hit = &report_hit.seams[0];
    assert!(risk_hit.evidence.protection.mapping_unknown);
    assert!(risk_hit.evidence.protection.mapping_complete);
    assert!(risk_hit.evidence.protection.affected_timeline_ranges.contains(&r(20, 48)));
    assert!(risk_hit.evidence.protection.affected_timeline_ranges.contains(&r(20, 62)));
    assert!(risk_hit.evidence.protection.intersecting_protected_ranges.contains(&r(50, 55)));
    assert!(risk_hit.protected_or_locked.protected);
    assert!(!risk_hit.protected_or_locked.auto_modification_allowed);
    assert!(has_factor(risk_hit, RiskFactorCode::ProtectedRegion));
    assert!(has_factor(risk_hit, RiskFactorCode::ProtectedRangeMappingUnknown));
    assert!(has_factor(risk_hit, RiskFactorCode::SpeedAlignmentMismatch));
    assert!(has_factor(risk_hit, RiskFactorCode::PeakClipping));
    let codes_hit: BTreeSet<FixCode> = risk_hit.feasible_fixes.iter().map(|f| f.code).collect();
    assert_eq!(
        codes_hit,
        BTreeSet::from([FixCode::KeepAsIs, FixCode::ManualUnlockAndReview])
    );
    assert!(!codes_hit.contains(&FixCode::ReduceSeamGain));
    assert!(!codes_hit.contains(&FixCode::AddShortFade));

    // Protected range [70,75) is outside both candidate intervals => not protected
    // even though mapping_unknown (ambiguous speed) is recorded as an Unknown factor.
    let report_miss = restore_ambiguous_speed_report(1.5, 1.0, None, vec![r(70, 75)]);
    let risk_miss = &report_miss.seams[0];
    assert!(risk_miss.evidence.protection.mapping_unknown);
    assert!(risk_miss.evidence.protection.mapping_complete);
    assert!(risk_miss.evidence.protection.intersecting_protected_ranges.is_empty());
    assert!(!risk_miss.protected_or_locked.protected);
    assert!(risk_miss.protected_or_locked.auto_modification_allowed);
    assert!(!has_factor(risk_miss, RiskFactorCode::ProtectedRegion));
    assert!(has_factor(risk_miss, RiskFactorCode::ProtectedRangeMappingUnknown));
    assert!(has_factor(risk_miss, RiskFactorCode::SpeedAlignmentMismatch));
    assert!(
        risk_miss
            .feasible_fixes
            .iter()
            .any(|f| f.code == FixCode::ReduceSeamGain)
    );

    // Explicit restore_speed=1.5 is deterministic [20,48): [50,55) is outside.
    let report_explicit_miss =
        restore_ambiguous_speed_report(1.5, 1.0, Some(1.5), vec![r(50, 55)]);
    let risk_em = &report_explicit_miss.seams[0];
    assert!(!risk_em.evidence.protection.mapping_unknown);
    assert!(risk_em.evidence.protection.mapping_complete);
    assert!(risk_em.evidence.protection.affected_timeline_ranges.contains(&r(20, 48)));
    assert!(!risk_em.evidence.protection.affected_timeline_ranges.contains(&r(20, 62)));
    assert!(!risk_em.protected_or_locked.protected);
    assert!(!has_factor(risk_em, RiskFactorCode::ProtectedRangeMappingUnknown));
    assert!(!has_factor(risk_em, RiskFactorCode::SpeedAlignmentMismatch));
    assert!(
        risk_em
            .feasible_fixes
            .iter()
            .any(|f| f.code == FixCode::ReduceSeamGain)
    );

    // Explicit restore_speed=1.5 with protected [30,40) inside [20,48): protected.
    let report_explicit_hit =
        restore_ambiguous_speed_report(1.5, 1.0, Some(1.5), vec![r(30, 40)]);
    let risk_eh = &report_explicit_hit.seams[0];
    assert!(!risk_eh.evidence.protection.mapping_unknown);
    assert!(risk_eh.protected_or_locked.protected);
    assert!(risk_eh.evidence.protection.intersecting_protected_ranges.contains(&r(30, 40)));
    let codes_eh: BTreeSet<FixCode> = risk_eh.feasible_fixes.iter().map(|f| f.code).collect();
    assert_eq!(
        codes_eh,
        BTreeSet::from([FixCode::KeepAsIs, FixCode::ManualUnlockAndReview])
    );

    // Same speed on both clips is deterministic: duration 42 => [20,62).
    let report_same = restore_ambiguous_speed_report(1.0, 1.0, None, vec![r(50, 55)]);
    let risk_same = &report_same.seams[0];
    assert!(!risk_same.evidence.protection.mapping_unknown);
    assert!(risk_same.evidence.protection.mapping_complete);
    assert!(risk_same.evidence.protection.affected_timeline_ranges.contains(&r(20, 62)));
    assert!(risk_same.protected_or_locked.protected);
    assert!(risk_same.evidence.protection.intersecting_protected_ranges.contains(&r(50, 55)));
    let codes_same: BTreeSet<FixCode> = risk_same.feasible_fixes.iter().map(|f| f.code).collect();
    assert_eq!(
        codes_same,
        BTreeSet::from([FixCode::KeepAsIs, FixCode::ManualUnlockAndReview])
    );
}
