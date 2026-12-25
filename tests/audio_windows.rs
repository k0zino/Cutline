//! T12-A：601 秒以上长输入、重叠窗口索引和源坐标合并回归（纯离线）。
//!
//! 固定显式输入，不读取真实音频/转写/项目，不调用 FFmpeg、模型或网络。
//! T12-B（真实对齐模型对比、缓存失效、真实吞吐/准确性/授权评测）未在这里覆盖。

use std::collections::BTreeSet;

use cutline::audio::Analysis;
use cutline::audio::windows::{
    AUDIO_WINDOWS_SCHEMA_VERSION, AnalysisWindow, DEFAULT_SUMMARY_CHAR_LIMIT,
    DEFAULT_SUMMARY_LINE_LIMIT, EventKind, IndexConflictKind, IndexLayer, MAX_SUMMARY_CHAR_LIMIT,
    MAX_SUMMARY_LINE_LIMIT, SourceSpan, TranscriptSummaryLimits, WindowEvent, WindowIndexErrorCode,
    WindowPlanRequest, WindowSegment, WindowWord, WindowedTranscriptInput, build_overlap_index,
    plan_windows, quiet_events_from_analysis, quiet_events_from_ranges,
    segments_from_transcript_segments, summarize_index, words_from_transcript_words,
};
use cutline::transcribe::{TranscriptSegment, TranscriptWord};
use serde_json::{Value, json};

fn clip_to_window(window: SourceSpan, span: SourceSpan) -> Option<SourceSpan> {
    let start_ms = window.start_ms.max(span.start_ms);
    let end_ms = window.end_ms.min(span.end_ms);
    (start_ms < end_ms).then(|| SourceSpan::new(start_ms, end_ms))
}

fn windows_overlapping<'a>(
    index: &'a cutline::audio::windows::OverlapTranscriptIndex,
    text: &str,
) -> Vec<&'a cutline::audio::windows::IndexedWord> {
    index
        .words
        .iter()
        .filter(|word| word.text == text)
        .collect()
}

/// 601.5 秒固定夹具：24 个 30s/5s 重叠窗口，20 个停顿（第 1 个跨窗截断、
/// 第 17 个在 426s、最后 1 个在 598s），首词在 0ms，末尾台词在 601s，
/// 含跨边界词/句、重复位置同词、重叠重复和文本冲突。
fn long_601s_fixture() -> (WindowedTranscriptInput, cutline::audio::windows::WindowPlan) {
    let duration_ms = 601_500u32;
    let plan = plan_windows(&WindowPlanRequest {
        duration_ms,
        window_ms: 30_000,
        overlap_ms: 5_000,
    })
    .expect("valid 601s plan");

    let words: Vec<(&str, u32, u32, f32)> = vec![
        ("开头", 0, 400, 0.98),
        ("重复词", 1_000, 1_400, 0.95),
        ("重复词", 7_000, 7_400, 0.95),
        ("重叠词", 27_400, 27_800, 0.95),
        ("跨边界", 29_500, 30_300, 0.90),
        ("三百", 100_000, 100_400, 0.85),
        ("三百五", 100_000, 100_400, 0.86),
        ("中段词", 300_000, 300_500, 0.92),
        ("末尾台词", 601_000, 601_350, 0.99),
    ];
    let segments: Vec<(&str, u32, u32, f32)> = vec![
        ("开场白", 0, 600, 0.97),
        ("重叠句", 27_000, 27_900, 0.94),
        ("跨窗句", 54_800, 55_350, 0.91),
        ("最后一句", 601_000, 601_400, 0.99),
    ];
    let mut events: Vec<(EventKind, u32, u32, f32)> = Vec::new();
    events.push((EventKind::Pause, 29_200, 30_400, 0.90));
    for i in 1..=18u32 {
        let start = (i + 1) * 25_000 + 1_000;
        events.push((EventKind::Pause, start, start + 700, 0.93));
    }
    events.push((EventKind::Pause, 598_000, 598_600, 0.88));
    events.push((EventKind::Speech, 0, 400, 0.97));
    events.push((EventKind::Speech, 27_000, 27_600, 0.94));
    events.push((EventKind::Speech, 601_000, 601_450, 0.99));

    let mut windows = Vec::new();
    for planned in &plan.windows {
        let mut window = AnalysisWindow {
            window_id: planned.window_id.clone(),
            span: planned.span,
            engine: Some("fixture-asr".into()),
            model: Some("zh-align-v1".into()),
            language: Some("zh".into()),
            words: Vec::new(),
            segments: Vec::new(),
            events: Vec::new(),
        };
        for &(text, start_ms, end_ms, confidence) in &words {
            if let Some(span) = clip_to_window(planned.span, SourceSpan::new(start_ms, end_ms)) {
                window.words.push(WindowWord {
                    text: text.into(),
                    span,
                    confidence: Some(confidence),
                });
            }
        }
        for &(text, start_ms, end_ms, confidence) in &segments {
            if let Some(span) = clip_to_window(planned.span, SourceSpan::new(start_ms, end_ms)) {
                window.segments.push(WindowSegment {
                    text: text.into(),
                    span,
                    confidence: Some(confidence),
                });
            }
        }
        for &(kind, start_ms, end_ms, confidence) in &events {
            if let Some(span) = clip_to_window(planned.span, SourceSpan::new(start_ms, end_ms)) {
                window.events.push(WindowEvent {
                    kind,
                    span,
                    confidence: Some(confidence),
                });
            }
        }
        windows.push(window);
    }

    (
        WindowedTranscriptInput {
            schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
            source_id: "src-601s".into(),
            duration_ms,
            windows,
        },
        plan,
    )
}

#[test]
fn window_plan_covers_long_input_and_handles_edges_without_panicking() {
    let plan = plan_windows(&WindowPlanRequest {
        duration_ms: 601_500,
        window_ms: 30_000,
        overlap_ms: 5_000,
    })
    .expect("plan");
    assert_eq!(plan.schema_version, AUDIO_WINDOWS_SCHEMA_VERSION);
    assert_eq!(plan.step_ms, 25_000);
    assert_eq!(plan.windows.len(), 24);
    assert_eq!(
        plan.windows.first().unwrap().span,
        SourceSpan::new(0, 30_000)
    );
    assert_eq!(
        plan.windows.last().unwrap().span,
        SourceSpan::new(575_000, 601_500)
    );
    assert_eq!(plan.windows.last().unwrap().span.end_ms, 601_500);
    for (i, window) in plan.windows.iter().enumerate() {
        assert_eq!(window.index, i);
        assert_eq!(window.window_id, format!("w{}", i + 1));
        assert!(window.span.is_valid());
        assert!(window.span.end_ms <= 601_500);
        assert!(window.span.duration_ms() <= 30_000);
        if i > 0 {
            let previous = plan.windows[i - 1].span;
            assert!(window.span.start_ms > previous.start_ms);
            assert!(window.span.start_ms < previous.end_ms, "overlap required");
            assert!(previous.end_ms - window.span.start_ms >= 5_000);
        }
    }
    let roundtrip: cutline::audio::windows::WindowPlan =
        serde_json::from_value(serde_json::to_value(&plan).unwrap()).unwrap();
    assert_eq!(roundtrip, plan);

    // 无重叠：首尾仍完整覆盖，最后窗口允许短于 window_ms，不产生空洞。
    let adjacent = plan_windows(&WindowPlanRequest {
        duration_ms: 601_000,
        window_ms: 30_000,
        overlap_ms: 0,
    })
    .expect("zero-overlap plan");
    assert_eq!(adjacent.windows.len(), 21);
    assert_eq!(
        adjacent.windows.last().unwrap().span,
        SourceSpan::new(600_000, 601_000)
    );
    for pair in adjacent.windows.windows(2) {
        assert_eq!(pair[0].span.end_ms, pair[1].span.start_ms);
    }

    // 单窗口：窗长等于/大于时长、极短时长。
    for (duration_ms, window_ms, overlap_ms, expected) in [
        (1u32, 1u32, 0u32, SourceSpan::new(0, 1)),
        (500, 1_000, 0, SourceSpan::new(0, 500)),
        (500, 1_000, 999, SourceSpan::new(0, 500)),
        (1_000, 1_000, 0, SourceSpan::new(0, 1_000)),
        (1_000, 5_000, 4_999, SourceSpan::new(0, 1_000)),
        (
            u32::MAX,
            u32::MAX,
            u32::MAX - 1,
            SourceSpan::new(0, u32::MAX),
        ),
    ] {
        let single = plan_windows(&WindowPlanRequest {
            duration_ms,
            window_ms,
            overlap_ms,
        })
        .expect("single window");
        assert_eq!(single.windows.len(), 1);
        assert_eq!(single.windows[0].span, expected);
    }

    // 极大参数快速返回结构化错误，不尝试分配巨量窗口。
    for request in [
        WindowPlanRequest {
            duration_ms: u32::MAX,
            window_ms: 60_000,
            overlap_ms: 1_000,
        },
        WindowPlanRequest {
            duration_ms: u32::MAX,
            window_ms: 1_000_000_000,
            overlap_ms: 999_999_999,
        },
        WindowPlanRequest {
            duration_ms: 601_000,
            window_ms: 1,
            overlap_ms: 0,
        },
    ] {
        let error = plan_windows(&request).expect_err("too many windows");
        assert_eq!(error.code, WindowIndexErrorCode::TooManyWindows);
        assert_eq!(error.path, "$.window_ms");
    }

    let error = plan_windows(&WindowPlanRequest {
        duration_ms: 0,
        window_ms: 1_000,
        overlap_ms: 0,
    })
    .unwrap_err();
    assert_eq!(error.code, WindowIndexErrorCode::InvalidDuration);
    let error = plan_windows(&WindowPlanRequest {
        duration_ms: 1_000,
        window_ms: 0,
        overlap_ms: 0,
    })
    .unwrap_err();
    assert_eq!(error.code, WindowIndexErrorCode::InvalidWindowLength);
    for overlap_ms in [1_000, 1_500] {
        let error = plan_windows(&WindowPlanRequest {
            duration_ms: 1_000,
            window_ms: 1_000,
            overlap_ms,
        })
        .unwrap_err();
        assert_eq!(error.code, WindowIndexErrorCode::InvalidOverlap);
        assert_eq!(error.path, "$.overlap_ms");
    }
    let serialized = serde_json::to_value(
        plan_windows(&WindowPlanRequest {
            duration_ms: 1_000,
            window_ms: 0,
            overlap_ms: 0,
        })
        .unwrap_err(),
    )
    .unwrap();
    assert_eq!(serialized["code"], "invalid_window_length");
    assert!(serialized["path"].is_string());
    assert!(
        serde_json::from_value::<WindowPlanRequest>(json!({
            "duration_ms": -1,
            "window_ms": 1_000,
            "overlap_ms": 0
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<WindowPlanRequest>(json!({
            "duration_ms": 1_000,
            "window_ms": 1_000,
            "overlap_ms": 0,
            "extra": 1
        }))
        .is_err()
    );
}

#[test]
fn long_601s_regression_indexes_first_last_and_all_20_pauses_deterministically() {
    let (input, plan) = long_601s_fixture();
    let before = input.clone();
    let index = build_overlap_index(&input).expect("long index");
    assert_eq!(input, before, "input must stay immutable");

    assert_eq!(index.schema_version, AUDIO_WINDOWS_SCHEMA_VERSION);
    assert_eq!(index.source_id, "src-601s");
    assert_eq!(index.duration_ms, 601_500);
    assert_eq!(index.report.window_count, 24);
    assert_eq!(index.report.window_ids.len(), 24);
    assert_eq!(index.report.window_ids[0], "w1");
    assert_eq!(index.report.window_ids[23], "w24");
    assert_eq!(index.metadata.len(), 24);
    assert_eq!(index.metadata[0].span, plan.windows[0].span);
    assert_eq!(index.metadata[23].span, plan.windows[23].span);
    assert!(index.metadata.iter().all(|meta| {
        meta.engine.as_deref() == Some("fixture-asr")
            && meta.model.as_deref() == Some("zh-align-v1")
            && meta.language.as_deref() == Some("zh")
    }));
    assert_eq!(index.report.coverage, vec![SourceSpan::new(0, 601_500)]);
    assert!(index.report.gaps.is_empty());
    assert!(index.report.coverage_complete);
    assert_eq!(index.report.overlapping_window_pairs, 23);
    assert!(index.report.duplicate_window_spans.is_empty());
    assert!(index.report.merged_duplicate_sources > 0);

    assert_eq!(index.words.len(), 9);
    assert_eq!(index.segments.len(), 4);
    assert_eq!(index.events.len(), 23);
    assert_eq!(index.report.pause_count, 20);
    assert_eq!(index.report.speech_count, 3);
    assert_eq!(index.report.word_count, 9);
    assert_eq!(index.report.segment_count, 4);
    assert_eq!(index.report.event_count, 23);

    // 首事件/首词存在且可用于剪辑查询。
    let first_word = &index.words[0];
    assert_eq!(first_word.id, "word-1");
    assert_eq!(first_word.text, "开头");
    assert_eq!(first_word.span, SourceSpan::new(0, 400));
    assert!(first_word.span.contains_ms(0));
    assert!(!first_word.span.contains_ms(400));
    assert!(
        index
            .words_overlapping(SourceSpan::new(0, 1))
            .iter()
            .any(|w| w.id == first_word.id)
    );

    // 第 601 秒末尾台词与末尾语音事件均在完整索引中。
    let last_word = index.words.last().expect("last word");
    assert_eq!(last_word.id, "word-9");
    assert_eq!(last_word.text, "末尾台词");
    assert_eq!(last_word.span, SourceSpan::new(601_000, 601_350));
    assert!(last_word.span.contains_ms(601_000));
    assert!(!last_word.span.contains_ms(601_350));
    assert!(last_word.span.end_ms <= index.duration_ms);
    assert_eq!(last_word.source_window_ids, vec!["w24"]);
    assert!(
        index
            .words_overlapping(SourceSpan::new(601_000, 601_500))
            .iter()
            .any(|word| word.id == last_word.id)
    );
    assert_eq!(index.word_by_id(&last_word.id).unwrap().text, "末尾台词");
    let last_speech = index
        .speech_events()
        .into_iter()
        .find(|event| event.span.start_ms == 601_000)
        .expect("tail speech");
    assert_eq!(last_speech.span, SourceSpan::new(601_000, 601_450));
    assert_eq!(last_speech.source_window_ids, vec!["w24"]);
    assert!(
        index
            .events_overlapping(SourceSpan::new(601_000, 601_500))
            .iter()
            .any(|event| event.id == last_speech.id)
    );

    // 20 个停顿全部按源坐标去重、排序、无重复且第 17 个可定位。
    let pauses = index.pauses();
    assert_eq!(pauses.len(), 20);
    let unique_spans: BTreeSet<(u32, u32)> = pauses
        .iter()
        .map(|event| (event.span.start_ms, event.span.end_ms))
        .collect();
    assert_eq!(unique_spans.len(), 20);
    for pair in pauses.windows(2) {
        assert!(pair[0].span.end_ms <= pair[1].span.start_ms);
        assert!(!pair[0].span.overlaps(pair[1].span));
    }
    let first_pause = pauses[0];
    assert_eq!(first_pause.span, SourceSpan::new(29_200, 30_400));
    assert_eq!(first_pause.evidence.len(), 2);
    assert_eq!(first_pause.source_window_ids, vec!["w1", "w2"]);
    let seventeenth = pauses[16];
    assert_eq!(seventeenth.span, SourceSpan::new(426_000, 426_700));
    assert!(seventeenth.id.starts_with("event-"));
    assert_eq!(
        index.event_by_id(&seventeenth.id).unwrap().span,
        seventeenth.span
    );
    let late_pause = pauses[19];
    assert_eq!(late_pause.span, SourceSpan::new(598_000, 598_600));
    assert_eq!(late_pause.source_window_ids, vec!["w24"]);
    assert!(
        pauses
            .iter()
            .filter(|event| event.evidence.len() == 2)
            .count()
            >= 18
    );
    assert!(pauses.iter().all(|event| !event.needs_review));

    // 重叠窗口重复词/句/语音合并，保留来源窗口证据。
    let overlap_word = windows_overlapping(&index, "重叠词");
    assert_eq!(overlap_word.len(), 1);
    assert_eq!(overlap_word[0].span, SourceSpan::new(27_400, 27_800));
    assert_eq!(overlap_word[0].evidence.len(), 2);
    assert_eq!(overlap_word[0].source_window_ids, vec!["w1", "w2"]);
    let mid_word = windows_overlapping(&index, "中段词");
    assert_eq!(mid_word.len(), 1);
    assert_eq!(mid_word[0].evidence.len(), 2);
    let overlap_speech = index
        .speech_events()
        .into_iter()
        .find(|event| event.span == SourceSpan::new(27_000, 27_600))
        .expect("overlap speech");
    assert_eq!(overlap_speech.evidence.len(), 2);
    let overlap_segment = index
        .segments
        .iter()
        .find(|segment| segment.text == "重叠句")
        .expect("overlap segment");
    assert_eq!(overlap_segment.evidence.len(), 2);
    assert_eq!(overlap_segment.span, SourceSpan::new(27_000, 27_900));

    // 跨窗口边界截断的词、句、停顿合并成完整区间，不重复不丢失。
    let boundary_word = windows_overlapping(&index, "跨边界");
    assert_eq!(boundary_word.len(), 1);
    assert_eq!(boundary_word[0].span, SourceSpan::new(29_500, 30_300));
    assert_eq!(boundary_word[0].evidence.len(), 2);
    assert_eq!(boundary_word[0].source_window_ids, vec!["w1", "w2"]);
    assert!(
        boundary_word[0]
            .evidence
            .iter()
            .any(|evidence| evidence.span == SourceSpan::new(29_500, 30_000))
    );
    assert!(
        boundary_word[0]
            .evidence
            .iter()
            .any(|evidence| evidence.span == SourceSpan::new(29_500, 30_300))
    );
    let boundary_segment = index
        .segments
        .iter()
        .find(|segment| segment.text == "跨窗句")
        .expect("boundary segment");
    assert_eq!(boundary_segment.span, SourceSpan::new(54_800, 55_350));
    assert_eq!(boundary_segment.evidence.len(), 2);
    assert_eq!(boundary_segment.source_window_ids, vec!["w2", "w3"]);
    let last_segment = index.segments.last().expect("last segment");
    assert_eq!(last_segment.text, "最后一句");
    assert_eq!(last_segment.span, SourceSpan::new(601_000, 601_400));

    // 不同位置相同文本不误合并。
    let repeated = windows_overlapping(&index, "重复词");
    assert_eq!(repeated.len(), 2);
    assert_eq!(repeated[0].span, SourceSpan::new(1_000, 1_400));
    assert_eq!(repeated[1].span, SourceSpan::new(7_000, 7_400));
    assert_ne!(repeated[0].id, repeated[1].id);

    // 不同文本冲突不静默覆盖：两条都保留并记录待复核冲突。
    let three = windows_overlapping(&index, "三百");
    let three_five = windows_overlapping(&index, "三百五");
    assert_eq!(three.len(), 1);
    assert_eq!(three_five.len(), 1);
    assert_eq!(three[0].span, SourceSpan::new(100_000, 100_400));
    assert_eq!(three_five[0].span, SourceSpan::new(100_000, 100_400));
    assert!(three[0].needs_review);
    assert!(three_five[0].needs_review);
    assert_eq!(index.conflicts.len(), 1);
    assert_eq!(index.report.conflict_count, 1);
    let conflict = &index.conflicts[0];
    assert_eq!(conflict.kind, IndexConflictKind::TextMismatch);
    assert_eq!(conflict.layer, IndexLayer::Word);
    assert_eq!(conflict.item_ids.len(), 2);
    assert!(conflict.item_ids.contains(&three[0].id));
    assert!(conflict.item_ids.contains(&three_five[0].id));
    assert_eq!(conflict.source_window_ids, vec!["w4", "w5"]);

    // 乱序窗口提交得到相同输出；输入不被修改。
    let mut reversed = input.clone();
    reversed.windows.reverse();
    let reversed_before = reversed.clone();
    let reversed_index = build_overlap_index(&reversed).expect("reversed windows");
    assert_eq!(reversed, reversed_before);
    assert_eq!(reversed_index, index);

    // 完整索引 JSON 往返稳定。
    let json_value = serde_json::to_value(&index).expect("serialize index");
    let restore: cutline::audio::windows::OverlapTranscriptIndex =
        serde_json::from_value(json_value.clone()).expect("deserialize index");
    assert_eq!(restore, index);
    assert_eq!(
        serde_json::to_string(&restore).unwrap(),
        serde_json::to_string(&index).unwrap()
    );

    // 短摘要固定上限、包含末尾提示、不包含全部停顿，且 JSON 往返确定。
    let summary = summarize_index(&index, TranscriptSummaryLimits::default());
    assert_eq!(summary.schema_version, 1);
    assert_eq!(summary.total_words, 9);
    assert_eq!(summary.total_segments, 4);
    assert_eq!(summary.total_events, 23);
    assert_eq!(summary.total_pauses, 20);
    assert_eq!(summary.total_speech_events, 3);
    assert_eq!(summary.total_conflicts, 1);
    assert!(summary.coverage_complete);
    assert_eq!(summary.coverage_gap_count, 0);
    assert_eq!(summary.first_ms, Some(0));
    assert_eq!(summary.last_ms, Some(601_450));
    assert_eq!(summary.max_lines, DEFAULT_SUMMARY_LINE_LIMIT);
    assert_eq!(summary.max_chars, DEFAULT_SUMMARY_CHAR_LIMIT);
    assert!(summary.lines.len() <= DEFAULT_SUMMARY_LINE_LIMIT);
    assert!(summary.summary_chars <= DEFAULT_SUMMARY_CHAR_LIMIT);
    let joined = summary.lines.join("\n");
    assert_eq!(summary.summary_chars, joined.chars().count());
    assert_eq!(joined.lines().count(), summary.lines.len());
    assert!(
        joined.contains("末尾台词"),
        "summary must hint the 601s tail: {joined}"
    );
    assert!(
        joined.contains("601000"),
        "summary must include tail timing: {joined}"
    );
    assert!(
        joined.contains("598000"),
        "summary should include last pause timing: {joined}"
    );
    assert!(
        joined.contains("开头"),
        "summary should include first transcript: {joined}"
    );
    assert!(
        joined.contains("text_mismatch"),
        "summary should mention conflicts: {joined}"
    );
    assert!(summary.truncated);
    assert!(
        !joined.contains("426000"),
        "summary must not list all pauses"
    );

    let summary_again = summarize_index(&index, TranscriptSummaryLimits::default());
    assert_eq!(summary, summary_again);
    let summary_restore: cutline::audio::windows::TranscriptIndexSummary =
        serde_json::from_value(serde_json::to_value(&summary).unwrap()).unwrap();
    assert_eq!(summary_restore, summary);

    let small = summarize_index(&index, TranscriptSummaryLimits::new(2, 80));
    assert!(small.lines.len() <= 2);
    assert!(small.summary_chars <= 80);
    assert_eq!(small.max_lines, 2);
    assert_eq!(small.max_chars, 80);
    assert_eq!(small.summary_chars, small.lines.join("\n").chars().count());

    let huge = summarize_index(&index, TranscriptSummaryLimits::new(99_999, 99_999));
    assert_eq!(huge.max_lines, MAX_SUMMARY_LINE_LIMIT);
    assert_eq!(huge.max_chars, MAX_SUMMARY_CHAR_LIMIT);
    assert!(huge.lines.len() <= MAX_SUMMARY_LINE_LIMIT);
    assert!(huge.summary_chars <= MAX_SUMMARY_CHAR_LIMIT);

    let zero = summarize_index(&index, TranscriptSummaryLimits::new(0, 0));
    assert!(zero.lines.is_empty());
    assert_eq!(zero.summary_chars, 0);
    assert!(zero.truncated);
}

#[test]
fn validation_handles_empty_partial_duplicate_windows_and_bad_values() {
    // 空窗口输入：确定性生成全覆盖缺口，不 panic。
    let empty_input = WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: "empty".into(),
        duration_ms: 1_000,
        windows: Vec::new(),
    };
    let empty_index = build_overlap_index(&empty_input).expect("empty windows are deterministic");
    assert_eq!(empty_index.report.window_count, 0);
    assert!(empty_index.report.coverage.is_empty());
    assert_eq!(empty_index.report.gaps, vec![SourceSpan::new(0, 1_000)]);
    assert!(!empty_index.report.coverage_complete);
    assert!(empty_index.words.is_empty());
    assert!(empty_index.segments.is_empty());
    assert!(empty_index.events.is_empty());
    assert!(empty_index.conflicts.is_empty());
    let empty_summary = summarize_index(&empty_index, TranscriptSummaryLimits::default());
    assert!(!empty_summary.truncated);
    assert_eq!(empty_summary.first_ms, None);
    assert_eq!(empty_summary.last_ms, None);
    assert!(
        empty_summary
            .lines
            .iter()
            .any(|line| line.contains("缺口1"))
    );

    // 乱序 + 缺失窗口：coverage/gaps/缺失报告明确。
    let partial_input = WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: "partial".into(),
        duration_ms: 1_000,
        windows: vec![
            AnalysisWindow {
                window_id: "w3".into(),
                span: SourceSpan::new(400, 600),
                engine: None,
                model: None,
                language: None,
                words: Vec::new(),
                segments: Vec::new(),
                events: vec![WindowEvent {
                    kind: EventKind::Quiet,
                    span: SourceSpan::new(450, 500),
                    confidence: None,
                }],
            },
            AnalysisWindow {
                window_id: "w1".into(),
                span: SourceSpan::new(0, 200),
                engine: None,
                model: None,
                language: None,
                words: vec![WindowWord {
                    text: "首".into(),
                    span: SourceSpan::new(0, 100),
                    confidence: Some(0.9),
                }],
                segments: Vec::new(),
                events: Vec::new(),
            },
        ],
    };
    let partial = build_overlap_index(&partial_input).expect("partial windows");
    assert_eq!(partial.report.window_ids, vec!["w1", "w3"]);
    assert_eq!(
        partial.report.coverage,
        vec![SourceSpan::new(0, 200), SourceSpan::new(400, 600)]
    );
    assert_eq!(
        partial.report.gaps,
        vec![SourceSpan::new(200, 400), SourceSpan::new(600, 1_000)]
    );
    assert!(!partial.report.coverage_complete);
    assert_eq!(partial.report.overlapping_window_pairs, 0);
    assert!(partial.report.duplicate_window_spans.is_empty());
    let partial_summary = summarize_index(&partial, TranscriptSummaryLimits::default());
    assert!(!partial_summary.coverage_complete);
    assert_eq!(partial_summary.coverage_gap_count, 2);

    // 重复窗口 ID 是结构化错误；重复 span 不同 ID 是报告项。
    let mut duplicate_id = partial_input.clone();
    duplicate_id.windows[0].window_id = "w1".into();
    let error = build_overlap_index(&duplicate_id).expect_err("duplicate window id");
    assert_eq!(error.code, WindowIndexErrorCode::DuplicateWindowId);
    assert_eq!(error.path, "$.windows[1].window_id");

    let duplicate_span = WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: "dup-span".into(),
        duration_ms: 100,
        windows: vec![
            AnalysisWindow {
                window_id: "w2".into(),
                span: SourceSpan::new(0, 100),
                engine: None,
                model: None,
                language: None,
                words: vec![WindowWord {
                    text: "同".into(),
                    span: SourceSpan::new(10, 20),
                    confidence: Some(0.9),
                }],
                segments: Vec::new(),
                events: Vec::new(),
            },
            AnalysisWindow {
                window_id: "w1".into(),
                span: SourceSpan::new(0, 100),
                engine: None,
                model: None,
                language: None,
                words: vec![WindowWord {
                    text: "同".into(),
                    span: SourceSpan::new(10, 20),
                    confidence: Some(0.9),
                }],
                segments: Vec::new(),
                events: Vec::new(),
            },
        ],
    };
    let duplicate_index = build_overlap_index(&duplicate_span).expect("duplicate spans report");
    assert_eq!(duplicate_index.report.duplicate_window_spans.len(), 1);
    assert_eq!(
        duplicate_index.report.duplicate_window_spans[0].span,
        SourceSpan::new(0, 100)
    );
    assert_eq!(
        duplicate_index.report.duplicate_window_spans[0].window_ids,
        vec!["w1", "w2"]
    );
    assert_eq!(duplicate_index.report.overlapping_window_pairs, 1);
    assert_eq!(duplicate_index.words.len(), 1);
    assert_eq!(duplicate_index.words[0].evidence.len(), 2);

    let base = WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: "base".into(),
        duration_ms: 1_000,
        windows: vec![AnalysisWindow {
            window_id: "w1".into(),
            span: SourceSpan::new(0, 500),
            engine: Some("engine".into()),
            model: Some("model".into()),
            language: Some("zh".into()),
            words: vec![WindowWord {
                text: "词".into(),
                span: SourceSpan::new(0, 100),
                confidence: Some(0.9),
            }],
            segments: Vec::new(),
            events: Vec::new(),
        }],
    };
    let base_before = base.clone();

    let mut bad_schema = base.clone();
    bad_schema.schema_version = 2;
    assert_eq!(
        build_overlap_index(&bad_schema).unwrap_err().code,
        WindowIndexErrorCode::UnsupportedSchema
    );
    let long_source = "x".repeat(129);
    for source_id in [
        "",
        "   ",
        " src ",
        "\u{200B}src",
        "a\nb",
        long_source.as_str(),
    ] {
        let mut input = base.clone();
        input.source_id = source_id.into();
        assert_eq!(
            build_overlap_index(&input).unwrap_err().code,
            WindowIndexErrorCode::InvalidSourceId
        );
    }
    let mut zero_duration = base.clone();
    zero_duration.duration_ms = 0;
    assert_eq!(
        build_overlap_index(&zero_duration).unwrap_err().code,
        WindowIndexErrorCode::InvalidDuration
    );
    let long_window_id = "w".repeat(129);
    for window_id in ["", "w\n1", " w1 ", "w1\u{202E}", long_window_id.as_str()] {
        let mut input = base.clone();
        input.windows[0].window_id = window_id.into();
        assert_eq!(
            build_overlap_index(&input).unwrap_err().code,
            WindowIndexErrorCode::InvalidWindowId
        );
    }
    let mut bad_window_span = base.clone();
    bad_window_span.windows[0].span = SourceSpan::new(10, 10);
    assert_eq!(
        build_overlap_index(&bad_window_span).unwrap_err().code,
        WindowIndexErrorCode::InvalidSpan
    );
    let mut out_window = base.clone();
    out_window.windows[0].span = SourceSpan::new(0, 1_001);
    assert_eq!(
        build_overlap_index(&out_window).unwrap_err().code,
        WindowIndexErrorCode::WindowOutOfBounds
    );
    for (field, value) in [
        ("engine", ""),
        ("model", "bad\tmodel"),
        ("language", "x\t"),
        ("model", " model "),
        ("engine", "bad\u{200B}engine"),
    ] {
        let mut input = base.clone();
        match field {
            "engine" => input.windows[0].engine = Some(value.into()),
            "model" => input.windows[0].model = Some(value.into()),
            _ => input.windows[0].language = Some(value.into()),
        }
        assert_eq!(
            build_overlap_index(&input).unwrap_err().code,
            WindowIndexErrorCode::InvalidMetadata
        );
    }

    // 局部事件越界 / 无效区间 / 文本 / 置信度都是结构化错误。
    let mut bad_word_span = base.clone();
    bad_word_span.windows[0].words[0].span = SourceSpan::new(10, 10);
    let error = build_overlap_index(&bad_word_span).unwrap_err();
    assert_eq!(error.code, WindowIndexErrorCode::InvalidSpan);
    assert_eq!(error.path, "$.windows[0].words[0].span");
    let mut out_word = base.clone();
    out_word.windows[0].words[0].span = SourceSpan::new(400, 600);
    let error = build_overlap_index(&out_word).unwrap_err();
    assert_eq!(error.code, WindowIndexErrorCode::EventOutOfBounds);
    assert_eq!(error.path, "$.windows[0].words[0].span");
    let mut out_segment = base.clone();
    out_segment.windows[0].segments.push(WindowSegment {
        text: "句".into(),
        span: SourceSpan::new(499, 501),
        confidence: None,
    });
    assert_eq!(
        build_overlap_index(&out_segment).unwrap_err().code,
        WindowIndexErrorCode::EventOutOfBounds
    );
    let mut out_event = base.clone();
    out_event.windows[0].events.push(WindowEvent {
        kind: EventKind::Speech,
        span: SourceSpan::new(500, 501),
        confidence: None,
    });
    assert_eq!(
        build_overlap_index(&out_event).unwrap_err().code,
        WindowIndexErrorCode::EventOutOfBounds
    );
    for text in [
        "",
        "  ",
        "a\nb",
        "\u{200B}",
        "a\u{200B}b",
        "a\u{202E}b",
        "a\u{2066}b",
        "a\u{200D}b",
        "a\u{FEFF}b",
        "a\u{0600}b",
        "a\u{0605}b",
        "a\u{06DD}b",
        "a\u{070F}b",
        "a\u{0890}b",
        "a\u{0891}b",
        "a\u{08E2}b",
        "👨\u{200D}👩",
    ] {
        let mut input = base.clone();
        input.windows[0].words[0].text = text.into();
        let expected = if text.trim().is_empty() {
            WindowIndexErrorCode::EmptyText
        } else {
            WindowIndexErrorCode::ControlCharacter
        };
        assert_eq!(
            build_overlap_index(&input).unwrap_err().code,
            expected,
            "text {text:?}"
        );
    }
    // Normal Chinese, single-codepoint emoji, VS and skin-tone modifiers stay accepted;
    // composite ZWJ emoji is deliberately rejected via U+200D in 200B..200F.
    let mut unicode_text = base.clone();
    unicode_text.windows[0].words[0].text = "中文😀👍🏽❤️".into();
    let unicode_index = build_overlap_index(&unicode_text).expect("normal Chinese/emoji text");
    assert_eq!(unicode_index.words[0].text, "中文😀👍🏽❤️");
    let mut long_text = base.clone();
    long_text.windows[0].words[0].text = "字".repeat(257);
    assert_eq!(
        build_overlap_index(&long_text).unwrap_err().code,
        WindowIndexErrorCode::TextTooLong
    );
    for confidence in [f32::NAN, f32::INFINITY, -0.1, 1.1] {
        let mut input = base.clone();
        input.windows[0].words[0].confidence = Some(confidence);
        assert_eq!(
            build_overlap_index(&input).unwrap_err().code,
            WindowIndexErrorCode::InvalidConfidence
        );
    }
    assert_eq!(base, base_before, "validation never mutates input");
    assert_eq!(base.schema_version, AUDIO_WINDOWS_SCHEMA_VERSION);
    assert!(build_overlap_index(&base).is_ok());

    // JSON 未知字段/缺字段/负数/格式错误被拒绝。
    let input_json = serde_json::to_value(&base).unwrap();
    let mut unknown = input_json.clone();
    unknown["extra"] = json!(true);
    assert!(serde_json::from_value::<WindowedTranscriptInput>(unknown).is_err());
    let mut missing = input_json.clone();
    missing.as_object_mut().unwrap().remove("duration_ms");
    assert!(serde_json::from_value::<WindowedTranscriptInput>(missing).is_err());
    let mut negative_span = input_json.clone();
    negative_span["windows"][0]["words"][0]["span"]["start_ms"] = json!(-1);
    assert!(serde_json::from_value::<WindowedTranscriptInput>(negative_span).is_err());
    let mut unknown_nested = input_json;
    unknown_nested["windows"][0]["words"][0]["unknown"] = json!(1);
    assert!(serde_json::from_value::<WindowedTranscriptInput>(unknown_nested).is_err());

    // schema_version 缺省为 1，JSON 往返可重建。
    let mut omitted_schema: Value = serde_json::to_value(&base).unwrap();
    omitted_schema
        .as_object_mut()
        .unwrap()
        .remove("schema_version");
    let parsed: WindowedTranscriptInput = serde_json::from_value(omitted_schema).unwrap();
    assert_eq!(parsed.schema_version, AUDIO_WINDOWS_SCHEMA_VERSION);
    let roundtrip: WindowedTranscriptInput =
        serde_json::from_value(serde_json::to_value(&base).unwrap()).unwrap();
    assert_eq!(roundtrip, base);
}

#[test]
fn source_coordinate_merge_records_conflicts_and_boundary_rules() {
    let make_window = |window_id: &str, span: SourceSpan| AnalysisWindow {
        window_id: window_id.into(),
        span,
        engine: Some("fixture".into()),
        model: None,
        language: Some("zh".into()),
        words: Vec::new(),
        segments: Vec::new(),
        events: Vec::new(),
    };
    let mut w1 = make_window("w1", SourceSpan::new(0, 5_000));
    let mut w2 = make_window("w2", SourceSpan::new(0, 10_000));

    // w1 与 w2 重叠 5000ms。
    w1.words.extend([
        WindowWord {
            text: "对".into(),
            span: SourceSpan::new(1_000, 1_200),
            confidence: Some(0.9),
        },
        WindowWord {
            text: "对".into(),
            span: SourceSpan::new(1_300, 1_500),
            confidence: Some(0.9),
        },
        WindowWord {
            text: "边界".into(),
            span: SourceSpan::new(2_000, 2_300),
            confidence: Some(0.9),
        },
        WindowWord {
            text: "置信".into(),
            span: SourceSpan::new(2_600, 2_800),
            confidence: Some(0.95),
        },
        WindowWord {
            text: "过长".into(),
            span: SourceSpan::new(3_000, 3_300),
            confidence: Some(0.9),
        },
        WindowWord {
            text: "原价".into(),
            span: SourceSpan::new(3_800, 4_000),
            confidence: Some(0.9),
        },
        WindowWord {
            text: "跨界".into(),
            span: SourceSpan::new(4_900, 5_000),
            confidence: Some(0.9),
        },
    ]);
    w2.words.extend([
        WindowWord {
            text: "对".into(),
            span: SourceSpan::new(1_000, 1_200),
            confidence: Some(0.9),
        },
        WindowWord {
            text: "边界".into(),
            span: SourceSpan::new(2_010, 2_310),
            confidence: Some(0.9),
        },
        WindowWord {
            text: "置信".into(),
            span: SourceSpan::new(2_600, 2_800),
            confidence: Some(0.4),
        },
        WindowWord {
            text: "过长".into(),
            span: SourceSpan::new(3_000, 3_600),
            confidence: Some(0.9),
        },
        WindowWord {
            text: "原价是".into(),
            span: SourceSpan::new(3_800, 4_000),
            confidence: Some(0.9),
        },
        WindowWord {
            text: "跨界".into(),
            span: SourceSpan::new(4_900, 5_300),
            confidence: Some(0.9),
        },
    ]);
    w1.events.push(WindowEvent {
        kind: EventKind::Speech,
        span: SourceSpan::new(4_200, 4_400),
        confidence: Some(0.8),
    });
    w2.events.push(WindowEvent {
        kind: EventKind::Silence,
        span: SourceSpan::new(4_200, 4_400),
        confidence: Some(0.8),
    });

    let input = WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: "merge-rules".into(),
        duration_ms: 10_000,
        windows: vec![w1, w2],
    };
    let before = input.clone();
    let index = build_overlap_index(&input).expect("merge fixture");
    assert_eq!(input, before);

    // 同位置同文本合并，不同位置相同文本保持独立。
    assert_eq!(windows_overlapping(&index, "对").len(), 2);
    let duplicate = windows_overlapping(&index, "对")
        .into_iter()
        .find(|word| word.span == SourceSpan::new(1_000, 1_200))
        .unwrap();
    assert_eq!(duplicate.evidence.len(), 2);
    assert_eq!(duplicate.source_window_ids, vec!["w1", "w2"]);
    assert!(!duplicate.needs_review);
    let separate = windows_overlapping(&index, "对")
        .into_iter()
        .find(|word| word.span == SourceSpan::new(1_300, 1_500))
        .unwrap();
    assert_eq!(separate.source_window_ids, vec!["w1"]);

    // 容差内边界差合并，跨窗口截断片段合并。
    let boundary = windows_overlapping(&index, "边界");
    assert_eq!(boundary.len(), 1);
    assert_eq!(boundary[0].span, SourceSpan::new(2_000, 2_310));
    let clipped = windows_overlapping(&index, "跨界");
    assert_eq!(clipped.len(), 1);
    assert_eq!(clipped[0].span, SourceSpan::new(4_900, 5_300));
    assert_eq!(clipped[0].evidence.len(), 2);
    assert!(!clipped[0].needs_review);

    // 超容差同文本冲突保留双方并标记复核。
    let long_words = windows_overlapping(&index, "过长");
    assert_eq!(long_words.len(), 2);
    assert!(long_words.iter().all(|word| word.needs_review));
    let boundary_conflict = index
        .conflicts
        .iter()
        .find(|conflict| conflict.kind == IndexConflictKind::BoundaryMismatch)
        .expect("boundary conflict");
    assert_eq!(boundary_conflict.layer, IndexLayer::Word);
    assert_eq!(boundary_conflict.item_ids.len(), 2);
    assert!(
        long_words
            .iter()
            .all(|word| boundary_conflict.item_ids.contains(&word.id))
    );
    assert_eq!(
        boundary_conflict.spans,
        vec![SourceSpan::new(3_000, 3_300), SourceSpan::new(3_000, 3_600)]
    );

    // 不同文本冲突保留两条。
    let old = windows_overlapping(&index, "原价");
    let corrected = windows_overlapping(&index, "原价是");
    assert_eq!(old.len(), 1);
    assert_eq!(corrected.len(), 1);
    assert!(old[0].needs_review && corrected[0].needs_review);
    let text_conflict = index
        .conflicts
        .iter()
        .find(|conflict| conflict.kind == IndexConflictKind::TextMismatch)
        .expect("text conflict");
    assert_eq!(text_conflict.item_ids.len(), 2);
    assert!(text_conflict.item_ids.contains(&old[0].id));
    assert!(text_conflict.item_ids.contains(&corrected[0].id));

    // 置信度差异不静默覆盖，保留合并项、最大置信度并记录冲突。
    let confident = windows_overlapping(&index, "置信");
    assert_eq!(confident.len(), 1);
    assert_eq!(confident[0].confidence, Some(0.95));
    assert_eq!(confident[0].evidence.len(), 2);
    assert!(confident[0].needs_review);
    let confidence_conflict = index
        .conflicts
        .iter()
        .find(|conflict| conflict.kind == IndexConflictKind::ConfidenceMismatch)
        .expect("confidence conflict");
    assert_eq!(confidence_conflict.item_ids, vec![confident[0].id.clone()]);
    assert_eq!(confidence_conflict.spans.len(), 2);

    // 不同事件类型重叠保留双方并记录 kind_mismatch。
    assert_eq!(index.events.len(), 2);
    assert!(index.events.iter().all(|event| event.needs_review));
    let kind_conflict = index
        .conflicts
        .iter()
        .find(|conflict| conflict.kind == IndexConflictKind::KindMismatch)
        .expect("kind conflict");
    assert_eq!(kind_conflict.layer, IndexLayer::Event);
    assert_eq!(kind_conflict.item_ids.len(), 2);

    assert_eq!(index.conflicts.len(), 4);
    let kinds: BTreeSet<IndexConflictKind> = index
        .conflicts
        .iter()
        .map(|conflict| conflict.kind)
        .collect();
    assert_eq!(kinds.len(), 4);
    assert!(kinds.contains(&IndexConflictKind::TextMismatch));
    assert!(kinds.contains(&IndexConflictKind::BoundaryMismatch));
    assert!(kinds.contains(&IndexConflictKind::ConfidenceMismatch));
    assert!(kinds.contains(&IndexConflictKind::KindMismatch));
    assert_eq!(index.report.conflict_count, 4);
}

#[test]
fn adjacent_windows_merge_split_pieces_without_merging_same_window_neighbors() {
    let make_window = |window_id: &str, span: SourceSpan| AnalysisWindow {
        window_id: window_id.into(),
        span,
        engine: Some("fixture".into()),
        model: None,
        language: Some("zh".into()),
        words: Vec::new(),
        segments: Vec::new(),
        events: Vec::new(),
    };
    let mut w1 = make_window("w1", SourceSpan::new(0, 5_000));
    let mut w2 = make_window("w2", SourceSpan::new(5_000, 10_000));
    w1.words.extend([
        WindowWord {
            text: "分裂词".into(),
            span: SourceSpan::new(4_900, 5_000),
            confidence: None,
        },
        WindowWord {
            text: "相邻词".into(),
            span: SourceSpan::new(1_000, 1_200),
            confidence: None,
        },
        WindowWord {
            text: "相邻词".into(),
            span: SourceSpan::new(1_200, 1_400),
            confidence: None,
        },
    ]);
    w2.words.push(WindowWord {
        text: "分裂词".into(),
        span: SourceSpan::new(5_000, 5_300),
        confidence: None,
    });
    w1.events.push(WindowEvent {
        kind: EventKind::Pause,
        span: SourceSpan::new(4_800, 5_000),
        confidence: None,
    });
    w2.events.push(WindowEvent {
        kind: EventKind::Pause,
        span: SourceSpan::new(5_000, 5_200),
        confidence: None,
    });

    let input = WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: "adjacent".into(),
        duration_ms: 10_000,
        windows: vec![w1, w2],
    };
    let index = build_overlap_index(&input).expect("adjacent windows");
    assert!(index.report.coverage_complete);
    assert!(index.report.gaps.is_empty());
    assert_eq!(index.report.overlapping_window_pairs, 0);

    let split = windows_overlapping(&index, "分裂词");
    assert_eq!(split.len(), 1);
    assert_eq!(split[0].span, SourceSpan::new(4_900, 5_300));
    assert_eq!(split[0].source_window_ids, vec!["w1", "w2"]);
    assert_eq!(split[0].evidence.len(), 2);
    assert!(
        split[0].needs_review,
        "zero-overlap shared-boundary merge must require review"
    );

    let neighbors = windows_overlapping(&index, "相邻词");
    assert_eq!(neighbors.len(), 2);
    assert_eq!(neighbors[0].span, SourceSpan::new(1_000, 1_200));
    assert_eq!(neighbors[1].span, SourceSpan::new(1_200, 1_400));
    assert_eq!(neighbors[0].evidence.len(), 1);
    assert_eq!(neighbors[1].evidence.len(), 1);
    assert!(!neighbors[0].needs_review);
    assert!(!neighbors[1].needs_review);

    let pauses = index.pauses();
    assert_eq!(pauses.len(), 1);
    assert_eq!(pauses[0].span, SourceSpan::new(4_800, 5_200));
    assert_eq!(pauses[0].source_window_ids, vec!["w1", "w2"]);
    assert!(pauses[0].needs_review);

    // Zero-overlap shared-boundary merges must surface explicit boundary
    // review conflicts instead of merging silently.
    assert_eq!(index.conflicts.len(), 2);
    assert_eq!(index.report.conflict_count, 2);
    assert!(
        index
            .conflicts
            .iter()
            .all(|conflict| conflict.kind == IndexConflictKind::BoundaryReview)
    );
    assert!(index.conflicts.iter().any(|conflict| {
        conflict.layer == IndexLayer::Word && conflict.item_ids == vec![split[0].id.clone()]
    }));
    assert!(index.conflicts.iter().any(|conflict| {
        conflict.layer == IndexLayer::Event && conflict.item_ids == vec![pauses[0].id.clone()]
    }));
}

#[test]
fn false_split_long_event_clipped_by_both_overlapping_windows() {
    let make_window = |window_id: &str, span: SourceSpan| AnalysisWindow {
        window_id: window_id.into(),
        span,
        engine: Some("fixture".into()),
        model: Some("zh-align-v1".into()),
        language: Some("zh".into()),
        words: Vec::new(),
        segments: Vec::new(),
        events: Vec::new(),
    };
    let mut w1 = make_window("w1", SourceSpan::new(0, 10_000));
    let mut w2 = make_window("w2", SourceSpan::new(9_900, 20_000));
    let mut w3 = make_window("w3", SourceSpan::new(19_900, 30_000));

    // Same long word clipped at w1 right edge and w2 left edge -> [9400, 10500].
    // Different confidence triggers the existing confidence review rule, not a
    // boundary mismatch or false split.
    w1.words.push(WindowWord {
        text: "长词".into(),
        span: SourceSpan::new(9_400, 10_000),
        confidence: Some(0.95),
    });
    w2.words.push(WindowWord {
        text: "长词".into(),
        span: SourceSpan::new(9_900, 10_500),
        confidence: Some(0.40),
    });
    // Same text at genuinely different positions must remain separate.
    w1.words.push(WindowWord {
        text: "分散".into(),
        span: SourceSpan::new(1_000, 1_200),
        confidence: Some(0.90),
    });
    w2.words.push(WindowWord {
        text: "分散".into(),
        span: SourceSpan::new(11_000, 11_200),
        confidence: Some(0.90),
    });

    // Long sentence clipped on both sides -> [8000, 12000], no review.
    w1.segments.push(WindowSegment {
        text: "长句".into(),
        span: SourceSpan::new(8_000, 10_000),
        confidence: Some(0.93),
    });
    w2.segments.push(WindowSegment {
        text: "长句".into(),
        span: SourceSpan::new(9_900, 12_000),
        confidence: Some(0.93),
    });

    // Long pause clipped on both sides -> [9500, 10100], no review.
    w1.events.push(WindowEvent {
        kind: EventKind::Pause,
        span: SourceSpan::new(9_500, 10_000),
        confidence: Some(0.88),
    });
    w2.events.push(WindowEvent {
        kind: EventKind::Pause,
        span: SourceSpan::new(9_900, 10_100),
        confidence: Some(0.88),
    });

    // Long speech event at the second overlapping boundary -> [19500, 20200].
    w2.events.push(WindowEvent {
        kind: EventKind::Speech,
        span: SourceSpan::new(19_500, 20_000),
        confidence: Some(0.91),
    });
    w3.events.push(WindowEvent {
        kind: EventKind::Speech,
        span: SourceSpan::new(19_900, 20_200),
        confidence: Some(0.91),
    });

    let input = WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: "both-clipped".into(),
        duration_ms: 30_000,
        windows: vec![w1, w2, w3],
    };
    let before = input.clone();
    let index = build_overlap_index(&input).expect("both-clipped fixture");
    assert_eq!(input, before);
    assert!(index.report.coverage_complete);
    assert_eq!(index.report.overlapping_window_pairs, 2);

    let words = windows_overlapping(&index, "长词");
    assert_eq!(words.len(), 1, "both-clipped word must merge once");
    assert_eq!(words[0].span, SourceSpan::new(9_400, 10_500));
    assert_eq!(words[0].source_window_ids, vec!["w1", "w2"]);
    assert_eq!(words[0].evidence.len(), 2);
    assert_eq!(words[0].confidence, Some(0.95));
    assert!(words[0].needs_review);
    assert_eq!(
        words[0]
            .evidence
            .iter()
            .map(|evidence| evidence.span)
            .collect::<Vec<_>>(),
        vec![
            SourceSpan::new(9_400, 10_000),
            SourceSpan::new(9_900, 10_500)
        ]
    );

    let separate = windows_overlapping(&index, "分散");
    assert_eq!(separate.len(), 2);
    assert_eq!(separate[0].span, SourceSpan::new(1_000, 1_200));
    assert_eq!(separate[1].span, SourceSpan::new(11_000, 11_200));
    assert!(separate.iter().all(|word| !word.needs_review));

    let long_segment = index
        .segments
        .iter()
        .find(|segment| segment.text == "长句")
        .expect("both-clipped segment");
    assert_eq!(long_segment.span, SourceSpan::new(8_000, 12_000));
    assert_eq!(long_segment.source_window_ids, vec!["w1", "w2"]);
    assert_eq!(long_segment.evidence.len(), 2);
    assert!(!long_segment.needs_review);

    let pauses = index.pauses();
    assert_eq!(pauses.len(), 1);
    assert_eq!(pauses[0].span, SourceSpan::new(9_500, 10_100));
    assert_eq!(pauses[0].source_window_ids, vec!["w1", "w2"]);
    assert_eq!(pauses[0].evidence.len(), 2);
    assert!(!pauses[0].needs_review);

    let speech = index.speech_events();
    assert_eq!(speech.len(), 1);
    assert_eq!(speech[0].span, SourceSpan::new(19_500, 20_200));
    assert_eq!(speech[0].source_window_ids, vec!["w2", "w3"]);
    assert_eq!(speech[0].evidence.len(), 2);
    assert!(!speech[0].needs_review);

    // Only the intentional confidence spread conflict exists; no BoundaryMismatch
    // or false split may be reported for the both-clipped merges.
    assert_eq!(index.conflicts.len(), 1);
    assert_eq!(index.report.conflict_count, 1);
    let conflict = &index.conflicts[0];
    assert_eq!(conflict.kind, IndexConflictKind::ConfidenceMismatch);
    assert_eq!(conflict.layer, IndexLayer::Word);
    assert_eq!(conflict.item_ids, vec![words[0].id.clone()]);
    assert!(
        index
            .conflicts
            .iter()
            .all(|conflict| conflict.kind != IndexConflictKind::BoundaryMismatch)
    );
    assert_eq!(index.report.merged_duplicate_sources, 4);
}

#[test]
fn same_window_overlaps_and_duplicates_stay_separate_with_conflicts_and_review() {
    let window = AnalysisWindow {
        window_id: "w1".into(),
        span: SourceSpan::new(0, 5_000),
        engine: Some("fixture".into()),
        model: None,
        language: Some("zh".into()),
        words: vec![
            WindowWord {
                text: "同窗".into(),
                span: SourceSpan::new(1_000, 1_200),
                confidence: Some(0.9),
            },
            WindowWord {
                text: "同窗".into(),
                span: SourceSpan::new(1_080, 1_280),
                confidence: Some(0.9),
            },
            WindowWord {
                text: "完全".into(),
                span: SourceSpan::new(2_000, 2_200),
                confidence: Some(0.9),
            },
            WindowWord {
                text: "完全".into(),
                span: SourceSpan::new(2_000, 2_200),
                confidence: Some(0.9),
            },
            WindowWord {
                text: "异文".into(),
                span: SourceSpan::new(3_000, 3_200),
                confidence: Some(0.9),
            },
            WindowWord {
                text: "异文二".into(),
                span: SourceSpan::new(3_000, 3_200),
                confidence: Some(0.9),
            },
        ],
        segments: Vec::new(),
        events: vec![
            WindowEvent {
                kind: EventKind::Pause,
                span: SourceSpan::new(4_000, 4_200),
                confidence: Some(0.85),
            },
            WindowEvent {
                kind: EventKind::Pause,
                span: SourceSpan::new(4_100, 4_300),
                confidence: Some(0.85),
            },
        ],
    };
    let input = WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: "same-window".into(),
        duration_ms: 5_000,
        windows: vec![window],
    };
    let before = input.clone();
    let index = build_overlap_index(&input).expect("same window entries");
    assert_eq!(input, before);

    // No same-window entry is silently merged; all raw entries remain.
    assert_eq!(index.words.len(), 6);
    assert_eq!(index.events.len(), 2);
    assert_eq!(index.report.word_count, 6);
    assert_eq!(index.report.event_count, 2);
    assert_eq!(
        index.report.merged_duplicate_sources, 0,
        "no source was merged, so duplicate-source count must stay accurate"
    );
    assert!(
        index
            .words
            .iter()
            .all(|word| word.evidence.len() == 1 && word.source_window_ids == vec!["w1"])
    );
    assert!(
        index
            .events
            .iter()
            .all(|event| event.evidence.len() == 1 && event.source_window_ids == vec!["w1"])
    );

    let same_words = windows_overlapping(&index, "同窗");
    assert_eq!(same_words.len(), 2);
    assert_eq!(same_words[0].span, SourceSpan::new(1_000, 1_200));
    assert_eq!(same_words[1].span, SourceSpan::new(1_080, 1_280));
    assert!(same_words.iter().all(|word| word.needs_review));

    let duplicates = windows_overlapping(&index, "完全");
    assert_eq!(duplicates.len(), 2);
    assert_eq!(duplicates[0].span, duplicates[1].span);
    assert!(duplicates.iter().all(|word| word.needs_review));

    let different = windows_overlapping(&index, "异文");
    let different_two = windows_overlapping(&index, "异文二");
    assert_eq!(different.len(), 1);
    assert_eq!(different_two.len(), 1);
    assert!(different[0].needs_review && different_two[0].needs_review);

    assert_eq!(index.events.len(), 2);
    assert!(index.events.iter().all(|event| event.needs_review));

    let same_window_conflicts: Vec<_> = index
        .conflicts
        .iter()
        .filter(|conflict| conflict.kind == IndexConflictKind::SameWindowOverlap)
        .collect();
    assert_eq!(same_window_conflicts.len(), 3);
    assert!(same_window_conflicts.iter().any(|conflict| {
        conflict.layer == IndexLayer::Word
            && conflict.item_ids.contains(&same_words[0].id)
            && conflict.item_ids.contains(&same_words[1].id)
    }));
    assert!(same_window_conflicts.iter().any(|conflict| {
        conflict.layer == IndexLayer::Word
            && conflict.item_ids.contains(&duplicates[0].id)
            && conflict.item_ids.contains(&duplicates[1].id)
    }));
    assert!(same_window_conflicts.iter().any(|conflict| {
        conflict.layer == IndexLayer::Event
            && conflict.item_ids.contains(&index.events[0].id)
            && conflict.item_ids.contains(&index.events[1].id)
    }));
    let text_conflict = index
        .conflicts
        .iter()
        .find(|conflict| conflict.kind == IndexConflictKind::TextMismatch)
        .expect("different texts same window");
    assert!(text_conflict.item_ids.contains(&different[0].id));
    assert!(text_conflict.item_ids.contains(&different_two[0].id));
    assert_eq!(index.conflicts.len(), 4);
    assert_eq!(index.report.conflict_count, 4);

    // Invalid/empty query spans must return empty, never match an event spanning the point.
    let empty_query = SourceSpan::new(150, 150);
    let reversed_query = SourceSpan::new(250, 150);
    for span in [empty_query, reversed_query] {
        assert!(index.events_overlapping(span).is_empty());
        assert!(index.words_overlapping(span).is_empty());
        assert!(index.segments_overlapping(span).is_empty());
    }
    assert!(
        !index
            .words_overlapping(SourceSpan::new(1_050, 1_051))
            .is_empty()
    );
}

#[test]
fn audio_and_transcript_helpers_convert_ms_and_support_boundaries() {
    // SourceSpan 左闭右开语义。
    let span = SourceSpan::new(10, 20);
    assert!(span.contains_ms(10));
    assert!(span.contains_ms(19));
    assert!(!span.contains_ms(20));
    assert!(!span.contains_ms(9));
    assert!(!span.overlaps(SourceSpan::new(20, 30)));
    assert!(!span.overlaps(SourceSpan::new(0, 10)));
    assert!(span.overlaps(SourceSpan::new(15, 25)));
    assert_eq!(span.duration_ms(), 10);
    assert_eq!(
        span.union_bounds(SourceSpan::new(15, 25)),
        SourceSpan::new(10, 25)
    );

    // 不调用 analyze：直接构造与 Analysis 同单位的 quiet_ms。
    let mut quiet_ms = vec![(0u32, 250u32)];
    for i in 1..=18u32 {
        let start = 10_000 + i * 30_000;
        quiet_ms.push((start, start + 400));
    }
    quiet_ms.push((601_000, 601_500));
    let analysis = Analysis {
        duration_ms: 601_500,
        lufs: None,
        true_peak_db: None,
        strongest_ms: 0,
        rms_bin_ms: 10,
        attacks_ms: Vec::new(),
        quiet_ms: quiet_ms.clone(),
        rms_db: Vec::new(),
    };
    let events_from_analysis =
        quiet_events_from_analysis(&analysis).expect("analysis quiet_ms conversion");
    let events_from_ranges =
        quiet_events_from_ranges(601_500, &quiet_ms).expect("range conversion");
    assert_eq!(events_from_analysis, events_from_ranges);
    assert_eq!(events_from_analysis.len(), 20);
    assert!(events_from_analysis.len() >= 17);
    assert!(
        events_from_analysis
            .iter()
            .all(|event| { event.kind == EventKind::Quiet && event.confidence.is_none() })
    );
    assert_eq!(events_from_analysis[0].span, SourceSpan::new(0, 250));
    assert_eq!(
        events_from_analysis[19].span,
        SourceSpan::new(601_000, 601_500)
    );
    assert!(
        events_from_analysis
            .windows(2)
            .all(|pair| { pair[0].span.start_ms <= pair[1].span.start_ms })
    );

    assert_eq!(
        quiet_events_from_ranges(0, &[]).unwrap_err().code,
        WindowIndexErrorCode::InvalidDuration
    );
    let error = quiet_events_from_ranges(1_000, &[(100, 100)]).unwrap_err();
    assert_eq!(error.code, WindowIndexErrorCode::InvalidSpan);
    assert_eq!(error.path, "$.quiet_ms[0]");
    let error = quiet_events_from_ranges(1_000, &[(900, 1_001)]).unwrap_err();
    assert_eq!(error.code, WindowIndexErrorCode::EventOutOfBounds);
    assert_eq!(error.path, "$.quiet_ms[0]");
    let bad_analysis = Analysis {
        duration_ms: 1_000,
        quiet_ms: vec![(0, 1_001)],
        ..analysis.clone()
    };
    let error = quiet_events_from_analysis(&bad_analysis).unwrap_err();
    assert_eq!(error.code, WindowIndexErrorCode::EventOutOfBounds);
    assert_eq!(error.path, "$.analysis.quiet_ms[0]");

    // 既有转写词/句（毫秒）转成窗口局部事件；帧字段不参与推算。
    let transcript_words = vec![
        TranscriptWord {
            word: "开头".into(),
            start_ms: 0,
            end_ms: 400,
            start_frame: 0,
            end_frame: 10,
        },
        TranscriptWord {
            word: "末尾台词".into(),
            start_ms: 601_000,
            end_ms: 601_350,
            start_frame: 15_025_000,
            end_frame: 15_033_750,
        },
    ];
    let window_words = words_from_transcript_words(&transcript_words).expect("word helper");
    assert_eq!(window_words.len(), 2);
    assert_eq!(window_words[0].text, "开头");
    assert_eq!(window_words[1].text, "末尾台词");
    assert_eq!(window_words[1].span, SourceSpan::new(601_000, 601_350));
    assert!(window_words[1].confidence.is_none());

    let transcript_segments = vec![TranscriptSegment {
        id: 1,
        start_ms: 601_000,
        end_ms: 601_400,
        start_frame: 15_025_000,
        end_frame: 15_035_000,
        text: "最后一句".into(),
        words: Vec::new(),
    }];
    let window_segments =
        segments_from_transcript_segments(&transcript_segments).expect("segment helper");
    assert_eq!(window_segments.len(), 1);
    assert_eq!(window_segments[0].text, "最后一句");
    assert_eq!(window_segments[0].span, SourceSpan::new(601_000, 601_400));

    let bad_word = [TranscriptWord {
        word: "坏".into(),
        start_ms: 10,
        end_ms: 10,
        start_frame: 0,
        end_frame: 1,
    }];
    let error = words_from_transcript_words(&bad_word).unwrap_err();
    assert_eq!(error.code, WindowIndexErrorCode::InvalidSpan);
    assert_eq!(error.path, "$.transcript.words[0]");
    let empty_word = [TranscriptWord {
        word: "   ".into(),
        start_ms: 0,
        end_ms: 1,
        start_frame: 0,
        end_frame: 1,
    }];
    assert_eq!(
        words_from_transcript_words(&empty_word).unwrap_err().code,
        WindowIndexErrorCode::EmptyText
    );
    let control_word = [TranscriptWord {
        word: "a\nb".into(),
        start_ms: 0,
        end_ms: 1,
        start_frame: 0,
        end_frame: 1,
    }];
    assert_eq!(
        words_from_transcript_words(&control_word).unwrap_err().code,
        WindowIndexErrorCode::ControlCharacter
    );
    for bad_text in [
        "a\u{200B}b",
        "a\u{202E}b",
        "a\u{2066}b",
        "a\u{0600}b",
        "a\u{06DD}b",
        "a\u{070F}b",
        "a\u{0890}b",
        "a\u{08E2}b",
        "👨\u{200D}👩",
    ] {
        let format_word = [TranscriptWord {
            word: bad_text.into(),
            start_ms: 0,
            end_ms: 1,
            start_frame: 0,
            end_frame: 1,
        }];
        assert_eq!(
            words_from_transcript_words(&format_word).unwrap_err().code,
            WindowIndexErrorCode::ControlCharacter,
            "format char in {bad_text:?}"
        );
    }
    let bad_segment = [TranscriptSegment {
        id: 1,
        start_ms: 5,
        end_ms: 5,
        start_frame: 0,
        end_frame: 1,
        text: "句".into(),
        words: Vec::new(),
    }];
    assert_eq!(
        segments_from_transcript_segments(&bad_segment)
            .unwrap_err()
            .code,
        WindowIndexErrorCode::InvalidSpan
    );

    // 用 helper 输出组装 601 秒单窗口，验证 20 个停顿和 601s 末尾词共存。
    let input = WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: "helper-601s".into(),
        duration_ms: 601_500,
        windows: vec![AnalysisWindow {
            window_id: "wfull".into(),
            span: SourceSpan::new(0, 601_500),
            engine: Some("fixture-asr".into()),
            model: Some("zh-align-v1".into()),
            language: Some("zh".into()),
            words: window_words,
            segments: window_segments,
            events: events_from_analysis,
        }],
    };
    let index = build_overlap_index(&input).expect("helper-built index");
    assert_eq!(index.pauses().len(), 20);
    assert!(index.pauses().len() >= 17);
    assert_eq!(index.words.len(), 2);
    assert_eq!(index.words.last().unwrap().text, "末尾台词");
    assert_eq!(
        index.words.last().unwrap().span,
        SourceSpan::new(601_000, 601_350)
    );
    assert_eq!(index.segments[0].text, "最后一句");
    assert_eq!(index.report.pause_count, 20);
    assert_eq!(index.report.word_count, 2);
}

#[test]
fn summary_keeps_required_hints_with_gap_conflict_and_max_source_id() {
    let (mut input, _) = long_601s_fixture();
    input.source_id = "源".repeat(128);
    input.windows.retain(|window| window.window_id != "w13");
    let before = input.clone();
    let index = build_overlap_index(&input).expect("gap + conflict + max source id");
    assert_eq!(input, before);
    assert_eq!(index.source_id.chars().count(), 128);
    assert_eq!(index.report.gaps, vec![SourceSpan::new(305_000, 325_000)]);
    assert!(!index.report.coverage_complete);
    assert_eq!(index.conflicts.len(), 1);
    assert_eq!(index.pauses().len(), 20);
    assert_eq!(index.report.word_count, 9);
    assert_eq!(index.report.segment_count, 4);

    let summary = summarize_index(&index, TranscriptSummaryLimits::default());
    assert_eq!(summary.coverage_gap_count, 1);
    assert_eq!(summary.total_conflicts, 1);
    assert_eq!(summary.total_pauses, 20);
    assert!(summary.lines.len() <= DEFAULT_SUMMARY_LINE_LIMIT);
    assert!(summary.summary_chars <= DEFAULT_SUMMARY_CHAR_LIMIT);
    assert_eq!(
        summary.summary_chars,
        summary.lines.join("\n").chars().count()
    );
    let header = &summary.lines[0];
    assert!(header.chars().count() <= 96);
    assert!(
        header.starts_with("词9/句4/停顿20/事件23 冲突1 覆盖缺1 601500ms 源:"),
        "header must keep stats before clipped source: {header}"
    );
    assert!(
        header.contains('…'),
        "long source id must be clipped: {header}"
    );
    assert!(
        header.chars().count() < 70,
        "header must stay compact: {header}"
    );
    assert!(!header.contains(&"源".repeat(16)));
    let joined = summary.lines.join("\n");
    for expected in [
        "末转写 word-9 末尾台词 601000-601350",
        "末停顿 event-22 598000-598600",
        "末事件 event-23 speech 601000-601450",
        "首转写 word-1 开头 0-400",
        "首停顿 event-3 29200-30400",
        "缺口1段",
        "冲突1 text_mismatch",
    ] {
        assert!(
            joined.contains(expected),
            "missing {expected:?} in summary:\n{joined}"
        );
    }
    let status_line = summary
        .lines
        .iter()
        .find(|line| line.contains("缺口1段"))
        .expect("gap status line");
    assert!(
        status_line.contains("冲突1 text_mismatch"),
        "gap and conflict must share a required line: {status_line}"
    );
    assert_eq!(summary.lines.len(), 7);

    // Max legal source + 200-char transcript text still keeps all required hints.
    let mut long_text = before.clone();
    for window in &mut long_text.windows {
        for word in &mut window.words {
            if word.text == "末尾台词" {
                word.text = "长".repeat(200);
            }
            if word.text == "开头" {
                word.text = "首".repeat(200);
            }
        }
    }
    let long_index = build_overlap_index(&long_text).expect("long text fixture");
    let long_summary = summarize_index(&long_index, TranscriptSummaryLimits::default());
    assert!(long_summary.lines.len() <= DEFAULT_SUMMARY_LINE_LIMIT);
    assert!(long_summary.summary_chars <= DEFAULT_SUMMARY_CHAR_LIMIT);
    let long_joined = long_summary.lines.join("\n");
    for expected in [
        "末转写 word-9",
        "首转写 word-1",
        "末停顿",
        "末事件",
        "首停顿",
        "缺口1段",
        "冲突1 text_mismatch",
    ] {
        assert!(
            long_joined.contains(expected),
            "missing {expected:?} in long-text summary:\n{long_joined}"
        );
    }
    assert!(long_joined.contains(&"长".repeat(15)));
    assert!(!long_joined.contains(&"长".repeat(16)));
}

#[test]
fn opposite_boundary_clipped_rejects_interior_pairs_and_keeps_three_window_chain() {
    let make_window = |window_id: &str, span: SourceSpan| AnalysisWindow {
        window_id: window_id.into(),
        span,
        engine: Some("fixture".into()),
        model: Some("zh-align-v1".into()),
        language: Some("zh".into()),
        words: Vec::new(),
        segments: Vec::new(),
        events: Vec::new(),
    };

    #[derive(Clone, Copy, Debug)]
    enum Case {
        Word,
        Segment,
        Pause,
        Speech,
    }
    let label = |case: Case| match case {
        Case::Word => "词",
        Case::Segment => "句",
        Case::Pause => "停顿",
        Case::Speech => "语音",
    };
    let add =
        |window: &mut AnalysisWindow, case: Case, text: &str, span: SourceSpan, confidence: f32| {
            match case {
                Case::Word => window.words.push(WindowWord {
                    text: text.into(),
                    span,
                    confidence: Some(confidence),
                }),
                Case::Segment => window.segments.push(WindowSegment {
                    text: text.into(),
                    span,
                    confidence: Some(confidence),
                }),
                Case::Pause => window.events.push(WindowEvent {
                    kind: EventKind::Pause,
                    span,
                    confidence: Some(confidence),
                }),
                Case::Speech => window.events.push(WindowEvent {
                    kind: EventKind::Speech,
                    span,
                    confidence: Some(confidence),
                }),
            }
        };
    let items = |index: &cutline::audio::windows::OverlapTranscriptIndex, case: Case| match case {
        Case::Word => index
            .words
            .iter()
            .map(|item| (item.span, item.evidence.len(), item.needs_review))
            .collect::<Vec<_>>(),
        Case::Segment => index
            .segments
            .iter()
            .map(|item| (item.span, item.evidence.len(), item.needs_review))
            .collect::<Vec<_>>(),
        Case::Pause | Case::Speech => index
            .events
            .iter()
            .map(|item| (item.span, item.evidence.len(), item.needs_review))
            .collect::<Vec<_>>(),
    };

    // Reviewer counterexample + mirrored geometry + inconsistent offset:
    // overlapping spans are wholly inside the other window, so neither is a
    // two-sided clipped long event. Must stay two items with BoundaryMismatch.
    let false_cases: [(&str, SourceSpan, SourceSpan, SourceSpan, SourceSpan); 3] = [
        (
            "forward-interior",
            SourceSpan::new(0, 10_000),
            SourceSpan::new(9_000, 20_000),
            SourceSpan::new(9_900, 10_000),
            SourceSpan::new(9_000, 9_950),
        ),
        (
            "mirror-interior",
            SourceSpan::new(0, 10_000),
            SourceSpan::new(9_000, 20_000),
            SourceSpan::new(0, 9_950),
            SourceSpan::new(9_900, 20_000),
        ),
        (
            "inconsistent-offset",
            SourceSpan::new(0, 10_000),
            SourceSpan::new(9_000, 20_000),
            SourceSpan::new(9_500, 10_000),
            SourceSpan::new(9_000, 10_100),
        ),
    ];
    for case in [Case::Word, Case::Segment, Case::Pause, Case::Speech] {
        for (name, span1, span2, item1, item2) in false_cases {
            let mut w1 = make_window("w1", span1);
            let mut w2 = make_window("w2", span2);
            add(&mut w1, case, "误合", item1, 0.9);
            add(&mut w2, case, "误合", item2, 0.9);
            let input = WindowedTranscriptInput {
                schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
                source_id: format!("false-{name}-{}", label(case)),
                duration_ms: 20_000,
                windows: vec![w1, w2],
            };
            let index = build_overlap_index(&input)
                .unwrap_or_else(|error| panic!("{name}/{:?}: {error:?}", case));
            let entries = items(&index, case);
            assert_eq!(
                entries.len(),
                2,
                "{name}/{} must stay unmerged: {entries:?}",
                label(case)
            );
            let expected = if (item1.start_ms, item1.end_ms) <= (item2.start_ms, item2.end_ms) {
                (item1, item2)
            } else {
                (item2, item1)
            };
            assert_eq!(entries[0].0, expected.0);
            assert_eq!(entries[1].0, expected.1);
            assert!(entries.iter().all(|entry| entry.1 == 1));
            assert!(entries.iter().all(|entry| entry.2), "review required");
            assert_eq!(index.conflicts.len(), 1, "{name}/{}", label(case));
            assert_eq!(index.report.conflict_count, 1);
            assert_eq!(index.conflicts[0].kind, IndexConflictKind::BoundaryMismatch);
            assert_eq!(index.conflicts[0].item_ids.len(), 2);
            assert_eq!(index.report.merged_duplicate_sources, 0);
        }
    }

    // Legitimate three-window shared long event still merges once per layer.
    for case in [Case::Word, Case::Segment, Case::Pause, Case::Speech] {
        let mut w1 = make_window("w1", SourceSpan::new(0, 10_000));
        let mut w2 = make_window("w2", SourceSpan::new(9_000, 20_000));
        let mut w3 = make_window("w3", SourceSpan::new(19_000, 30_000));
        add(&mut w1, case, "三窗", SourceSpan::new(8_500, 10_000), 0.80);
        add(&mut w2, case, "三窗", SourceSpan::new(9_000, 20_000), 0.90);
        add(&mut w3, case, "三窗", SourceSpan::new(19_000, 20_500), 0.85);
        let input = WindowedTranscriptInput {
            schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
            source_id: format!("three-chain-{}", label(case)),
            duration_ms: 30_000,
            windows: vec![w1, w2, w3],
        };
        let index = build_overlap_index(&input).expect("three-window chain");
        let entries = items(&index, case);
        assert_eq!(entries.len(), 1, "{}: {entries:?}", label(case));
        assert_eq!(entries[0].0, SourceSpan::new(8_500, 20_500));
        assert_eq!(entries[0].1, 3);
        assert!(!entries[0].2);
        assert!(index.conflicts.is_empty(), "{:?}", index.conflicts);
        match case {
            Case::Word => assert_eq!(index.words[0].confidence, Some(0.90)),
            Case::Segment => assert_eq!(index.segments[0].confidence, Some(0.90)),
            _ => assert_eq!(index.events[0].confidence, Some(0.90)),
        }
    }

    // Non-overlapping windows with a gap: never merge, report gap, no conflict.
    let mut gap_w1 = make_window("w1", SourceSpan::new(0, 5_000));
    let mut gap_w2 = make_window("w2", SourceSpan::new(6_000, 10_000));
    gap_w1.words.push(WindowWord {
        text: "间隔".into(),
        span: SourceSpan::new(4_900, 5_000),
        confidence: None,
    });
    gap_w2.words.push(WindowWord {
        text: "间隔".into(),
        span: SourceSpan::new(6_000, 6_300),
        confidence: None,
    });
    let gap_input = WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: "gap-no-merge".into(),
        duration_ms: 10_000,
        windows: vec![gap_w1, gap_w2],
    };
    let gap_index = build_overlap_index(&gap_input).expect("gap windows");
    assert_eq!(gap_index.words.len(), 2);
    assert!(gap_index.conflicts.is_empty());
    assert_eq!(gap_index.report.gaps, vec![SourceSpan::new(5_000, 6_000)]);

    // Cluster transitivity must not absorb a later distinct same-text event.
    let mut chain_w1 = make_window("w1", SourceSpan::new(0, 10_000));
    let mut chain_w2 = make_window("w2", SourceSpan::new(9_900, 20_000));
    let mut chain_w3 = make_window("w3", SourceSpan::new(11_400, 20_000));
    chain_w1.words.push(WindowWord {
        text: "链".into(),
        span: SourceSpan::new(8_000, 10_000),
        confidence: Some(0.9),
    });
    chain_w2.words.push(WindowWord {
        text: "链".into(),
        span: SourceSpan::new(9_900, 12_000),
        confidence: Some(0.9),
    });
    chain_w3.words.push(WindowWord {
        text: "链".into(),
        span: SourceSpan::new(11_500, 11_600),
        confidence: Some(0.9),
    });
    let chain_input = WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: "cluster-chain".into(),
        duration_ms: 20_000,
        windows: vec![chain_w1, chain_w2, chain_w3],
    };
    let chain_index = build_overlap_index(&chain_input).expect("cluster chain input");
    assert_eq!(chain_index.words.len(), 2);
    assert_eq!(chain_index.words[0].span, SourceSpan::new(8_000, 12_000));
    assert_eq!(chain_index.words[0].evidence.len(), 2);
    assert_eq!(chain_index.words[1].span, SourceSpan::new(11_500, 11_600));
    assert_eq!(chain_index.words[1].evidence.len(), 1);
    assert!(chain_index.words.iter().all(|word| word.needs_review));
    assert_eq!(chain_index.conflicts.len(), 1);
    assert_eq!(
        chain_index.conflicts[0].kind,
        IndexConflictKind::BoundaryMismatch
    );
    assert_eq!(chain_index.conflicts[0].item_ids.len(), 2);
    assert_eq!(chain_index.report.merged_duplicate_sources, 1);
}

#[test]
fn summary_default_keeps_status_with_10000_item_legal_input() {
    let mut w1 = AnalysisWindow {
        window_id: "w1".into(),
        span: SourceSpan::new(0, 300_000),
        engine: Some("fixture".into()),
        model: Some("zh-align-v1".into()),
        language: Some("zh".into()),
        words: Vec::with_capacity(10_000),
        segments: Vec::new(),
        events: Vec::with_capacity(10_000),
    };
    for i in 0..10_000u32 {
        let start = i * 20;
        w1.words.push(WindowWord {
            text: "词".into(),
            span: SourceSpan::new(start, start + 9),
            confidence: Some(0.9),
        });
        w1.events.push(WindowEvent {
            kind: EventKind::Pause,
            span: SourceSpan::new(start + 10, start + 19),
            confidence: Some(0.9),
        });
    }
    let mut w2 = AnalysisWindow {
        window_id: "w2".into(),
        span: SourceSpan::new(300_001, 601_500),
        engine: Some("fixture".into()),
        model: Some("zh-align-v1".into()),
        language: Some("zh".into()),
        words: vec![
            WindowWord {
                text: "冲突甲".into(),
                span: SourceSpan::new(300_100, 300_200),
                confidence: Some(0.9),
            },
            WindowWord {
                text: "冲突乙".into(),
                span: SourceSpan::new(300_100, 300_200),
                confidence: Some(0.9),
            },
            WindowWord {
                text: "末".repeat(200),
                span: SourceSpan::new(601_000, 601_300),
                confidence: Some(0.99),
            },
        ],
        segments: Vec::new(),
        events: vec![WindowEvent {
            kind: EventKind::Pause,
            span: SourceSpan::new(598_000, 598_600),
            confidence: Some(0.9),
        }],
    };
    let _ = &mut w2;
    let input = WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: "源".repeat(128),
        duration_ms: 601_500,
        windows: vec![w1, w2],
    };
    let index = build_overlap_index(&input).expect("10000-item legal input");
    assert_eq!(index.report.word_count, 10_003);
    assert_eq!(index.report.event_count, 10_001);
    assert_eq!(index.report.pause_count, 10_001);
    assert_eq!(index.report.conflict_count, 1);
    assert_eq!(index.report.gaps, vec![SourceSpan::new(300_000, 300_001)]);

    let summary = summarize_index(&index, TranscriptSummaryLimits::default());
    assert!(summary.lines.len() <= DEFAULT_SUMMARY_LINE_LIMIT);
    assert!(summary.summary_chars <= DEFAULT_SUMMARY_CHAR_LIMIT);
    assert!(
        summary.summary_chars >= 200,
        "expected near-boundary summary: {}",
        summary.summary_chars
    );
    assert_eq!(
        summary.summary_chars,
        summary.lines.join("\n").chars().count()
    );
    assert!(summary.lines[0].starts_with("词10003/句0/停顿10001/事件10001 冲突1 覆盖缺1 "));
    let joined = summary.lines.join("\n");
    for marker in ["末转写", "末停顿", "末事件", "首转写", "首停顿"] {
        assert!(joined.contains(marker), "missing {marker} in:\n{joined}");
    }
    let status = summary
        .lines
        .iter()
        .find(|line| line.contains("缺口1段"))
        .expect("gap status line must survive");
    assert!(status.contains("冲突1 text_mismatch"), "status={status}");
    assert!(!joined.contains(&"末".repeat(200)));
}

#[test]
fn clipped_duplicate_non_clipped_edge_jitter_stays_conservative_review() {
    // Conservative trade-off documented on clipped_duplicate/module docs:
    // short [4000,5000] is clipped at w1.end=5000 and contained in long
    // [3900,5200], but the non-clipped start has 100ms jitter and the end
    // mismatch is 200ms > tolerance. Keep both items with BoundaryMismatch
    // and needs_review instead of silently moving the boundary.
    let make_window = |window_id: &str, span: SourceSpan| AnalysisWindow {
        window_id: window_id.into(),
        span,
        engine: Some("fixture".into()),
        model: None,
        language: Some("zh".into()),
        words: Vec::new(),
        segments: Vec::new(),
        events: Vec::new(),
    };
    let mut w1 = make_window("w1", SourceSpan::new(0, 5_000));
    let mut w2 = make_window("w2", SourceSpan::new(3_500, 10_000));
    w1.words.push(WindowWord {
        text: "抖动".into(),
        span: SourceSpan::new(4_000, 5_000),
        confidence: Some(0.9),
    });
    w2.words.push(WindowWord {
        text: "抖动".into(),
        span: SourceSpan::new(3_900, 5_200),
        confidence: Some(0.9),
    });
    let input = WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: "jitter".into(),
        duration_ms: 10_000,
        windows: vec![w1, w2],
    };
    let index = build_overlap_index(&input).expect("jitter fixture");
    assert_eq!(index.words.len(), 2);
    assert_eq!(index.words[0].span, SourceSpan::new(3_900, 5_200));
    assert_eq!(index.words[1].span, SourceSpan::new(4_000, 5_000));
    assert!(index.words.iter().all(|word| word.evidence.len() == 1));
    assert!(index.words.iter().all(|word| word.needs_review));
    assert_eq!(index.report.merged_duplicate_sources, 0);
    assert_eq!(index.conflicts.len(), 1);
    assert_eq!(index.conflicts[0].kind, IndexConflictKind::BoundaryMismatch);
    assert_eq!(index.conflicts[0].item_ids.len(), 2);
    assert!(index.conflicts[0].item_ids.contains(&index.words[0].id));
    assert!(index.conflicts[0].item_ids.contains(&index.words[1].id));
}

#[test]
fn summary_extreme_u32_max_compact_fallback_keeps_all_required_lines() {
    let mut words = Vec::with_capacity(10_000);
    let mut pauses = Vec::with_capacity(10_000);
    for i in 0..10_000u32 {
        let start = 3_990_000_000u64 + u64::from(i) * 20;
        let start = u32::try_from(start).expect("within source duration");
        words.push(WindowWord {
            text: "词".into(),
            span: SourceSpan::new(start, start + 9),
            confidence: Some(0.9),
        });
        pauses.push(WindowEvent {
            kind: EventKind::Pause,
            span: SourceSpan::new(start + 10, start + 19),
            confidence: Some(0.9),
        });
    }
    let w1 = AnalysisWindow {
        window_id: "w1".into(),
        span: SourceSpan::new(0, 4_000_000_000),
        engine: Some("fixture".into()),
        model: Some("zh-align-v1".into()),
        language: Some("zh".into()),
        words,
        segments: vec![WindowSegment {
            text: "长".repeat(200),
            span: SourceSpan::new(3_999_000_000, 4_000_000_000),
            confidence: Some(0.95),
        }],
        events: pauses,
    };
    let tail_word = SourceSpan::new(4_294_966_000, 4_294_966_200);
    let tail_pause = SourceSpan::new(4_294_966_300, 4_294_966_900);
    let w2 = AnalysisWindow {
        window_id: "w2".into(),
        span: SourceSpan::new(4_000_000_001, u32::MAX),
        engine: Some("fixture".into()),
        model: Some("zh-align-v1".into()),
        language: Some("zh".into()),
        words: vec![WindowWord {
            text: "末".repeat(200),
            span: tail_word,
            confidence: Some(0.9),
        }],
        segments: Vec::new(),
        events: vec![WindowEvent {
            kind: EventKind::Pause,
            span: tail_pause,
            confidence: Some(0.9),
        }],
    };
    let w3 = AnalysisWindow {
        window_id: "w3".into(),
        span: SourceSpan::new(4_294_000_000, u32::MAX),
        engine: Some("fixture".into()),
        model: Some("zh-align-v1".into()),
        language: Some("zh".into()),
        words: vec![WindowWord {
            text: "末".repeat(200),
            span: tail_word,
            confidence: Some(0.4),
        }],
        segments: Vec::new(),
        events: vec![WindowEvent {
            kind: EventKind::Pause,
            span: tail_pause,
            confidence: Some(0.9),
        }],
    };
    let input = WindowedTranscriptInput {
        schema_version: AUDIO_WINDOWS_SCHEMA_VERSION,
        source_id: "源".repeat(128),
        duration_ms: u32::MAX,
        windows: vec![w1, w2, w3],
    };
    let before = input.clone();
    let index = build_overlap_index(&input).expect("u32::MAX extreme fixture");
    assert_eq!(input, before);
    assert_eq!(index.words.len(), 10_001);
    assert_eq!(index.segments.len(), 1);
    assert_eq!(index.events.len(), 10_001);
    assert_eq!(index.conflicts.len(), 1);
    assert_eq!(
        index.conflicts[0].kind,
        IndexConflictKind::ConfidenceMismatch
    );
    assert_eq!(
        index.report.gaps,
        vec![SourceSpan::new(4_000_000_000, 4_000_000_001)]
    );
    let tail = index.words.last().expect("tail word");
    assert_eq!(tail.id, "word-10001");
    assert_eq!(tail.span, tail_word);
    assert_eq!(tail.confidence, Some(0.9));
    assert_eq!(tail.evidence.len(), 2);
    assert!(tail.needs_review);
    let tail_event = index.events.last().expect("tail pause");
    assert_eq!(tail_event.id, "event-10001");
    assert_eq!(tail_event.span, tail_pause);
    assert_eq!(tail_event.evidence.len(), 2);

    let summary = summarize_index(&index, TranscriptSummaryLimits::default());
    assert!(summary.lines.len() <= DEFAULT_SUMMARY_LINE_LIMIT);
    assert!(summary.summary_chars <= DEFAULT_SUMMARY_CHAR_LIMIT);
    assert_eq!(
        summary.summary_chars,
        summary.lines.join("\n").chars().count()
    );
    assert_eq!(summary.lines.len(), 7);
    assert!(
        summary.summary_chars >= 220,
        "compact fallback should stay near the 240 cap: {}",
        summary.summary_chars
    );
    let header = &summary.lines[0];
    assert!(header.chars().count() <= 96);
    assert!(
        header.starts_with("词10001/句1/停顿10001/事件10001 冲突1 覆盖缺1 4294967295ms"),
        "header={header}"
    );
    let joined = summary.lines.join("\n");
    for marker in ["末转写", "末停顿", "末事件", "首转写", "首停顿"] {
        assert!(joined.contains(marker), "missing {marker} in:\n{joined}");
    }
    let status = summary
        .lines
        .iter()
        .find(|line| line.contains("缺口1段"))
        .expect("gap status line");
    assert!(
        status.contains("冲突1 confidence_mismatch"),
        "status={status}"
    );
    // Compact fallback uses short IDs and a+b spans, and keeps all 7 lines.
    assert!(joined.contains("w10001"), "compact ID missing:\n{joined}");
    assert!(
        joined.contains("e10001"),
        "compact event ID missing:\n{joined}"
    );
    assert!(
        joined.contains("4294966000+200"),
        "compact span missing:\n{joined}"
    );
    assert!(!joined.contains(&"末".repeat(200)));
    let restored: cutline::audio::windows::TranscriptIndexSummary =
        serde_json::from_value(serde_json::to_value(&summary).unwrap()).unwrap();
    assert_eq!(restored, summary);

    // Custom smaller limits still truncate by documented priority, never exceed bounds.
    let tiny = summarize_index(&index, TranscriptSummaryLimits::new(2, 80));
    assert!(tiny.lines.len() <= 2);
    assert!(tiny.summary_chars <= 80);
    assert_eq!(tiny.summary_chars, tiny.lines.join("\n").chars().count());
    assert!(tiny.truncated);
}
