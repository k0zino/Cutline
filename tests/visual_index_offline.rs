//! T30-A offline retrieval fixture and contract tests.
//!
//! All OCR observations, shot intervals and IDs are fixed in memory. The tests
//! never call OCR, FFmpeg, the product API or Pi tools.

use cutline::visual_index::{
    FrameInterval, MAX_SCORE_STABILITY, MAX_SCORE_TEMPORAL_COVERAGE, OcrKind, OcrObservation,
    OcrRegion, OcrSource, SCORE_ACTION_COMPLETE, SCORE_ORDER, VisualIndexSnapshot,
    VisualSearchOptions, VisualSearchResult, VisualShot, search_visual_index,
    search_visual_index_with_limit,
};
use serde_json::Value;
use uuid::Uuid;

const QUERY: &str = "打开设置，选择导出";

fn observation(
    text: &str,
    frame: i64,
    start: i64,
    end: i64,
    confidence: u8,
    kind: OcrKind,
    keyframe: bool,
) -> OcrObservation {
    OcrObservation {
        text: text.to_owned(),
        region: OcrRegion { x: 10, y: 20, width: 30, height: 8 },
        frame,
        interval: FrameInterval::new(start, end),
        confidence,
        keyframe,
        kind,
        repeated: false,
        source: OcrSource::Fixture,
    }
}

fn with_region(mut item: OcrObservation, x: u16, y: u16, width: u16, height: u16) -> OcrObservation {
    item.region = OcrRegion { x, y, width, height };
    item
}

fn repeated(mut item: OcrObservation) -> OcrObservation {
    item.repeated = true;
    item
}

fn shot(
    shot_id: &str,
    start: i64,
    end: i64,
    stable: bool,
    ocr: Vec<OcrObservation>,
) -> VisualShot {
    VisualShot { shot_id: shot_id.to_owned(), interval: FrameInterval::new(start, end), stable, ocr }
}

/// Fixed offline fixture covering complete actions, reversed actions, repeated
/// buttons, single-frame titles, boundary cases, scattered text and OCR spacing.
fn offline_snapshot() -> VisualIndexSnapshot {
    let mut snapshot = VisualIndexSnapshot::new("snap-t30a-offline").with_rate(25, 1);
    snapshot.asset_id = Some(Uuid::from_u128(0xA300_0001));
    snapshot.revision_id = Some(Uuid::from_u128(0xA300_0002));
    snapshot.shots = vec![
        // Complete action with before/after OCR, adjacent intervals and
        // observations ending at shot start / starting at shot end.
        shot(
            "shot-open-export",
            100,
            300,
            true,
            vec![
                // Ends exactly at shot.start_frame: right-open, so excluded.
                observation("图层", 90, 80, 100, 99, OcrKind::ActionText, true),
                observation("首页", 110, 100, 120, 99, OcrKind::ActionText, true),
                observation("打开设置", 150, 120, 180, 96, OcrKind::ActionText, true),
                observation("选择导出", 210, 180, 240, 94, OcrKind::Button, false),
                observation("导出完成", 270, 240, 300, 90, OcrKind::ActionText, true),
                // Starts exactly at shot.end_frame: right-open, so excluded.
                observation("完成窗口", 310, 300, 340, 99, OcrKind::ActionText, true),
            ],
        ),
        // Reversed temporal order: not a complete action.
        shot(
            "shot-reverse-order",
            400,
            600,
            true,
            vec![
                observation("选择导出", 430, 420, 470, 98, OcrKind::Button, true),
                observation("打开设置", 510, 480, 540, 98, OcrKind::ActionText, true),
            ],
        ),
        // Repeated button label at different regions/times: neither duplicate
        // may prove the action window even though "打开设置" is present.
        shot(
            "shot-repeat-buttons",
            700,
            900,
            true,
            vec![
                observation("打开设置", 730, 710, 750, 99, OcrKind::ActionText, true),
                with_region(
                    observation("选择导出", 780, 760, 800, 99, OcrKind::Button, true),
                    10,
                    80,
                    20,
                    8,
                ),
                with_region(
                    observation("选择导出", 830, 810, 850, 99, OcrKind::Button, true),
                    60,
                    80,
                    20,
                    8,
                ),
            ],
        ),
        // Explicit repeated-button metadata excludes even a single occurrence.
        shot(
            "shot-explicit-repeat",
            1000,
            1200,
            true,
            vec![
                observation("打开设置", 1030, 1010, 1050, 99, OcrKind::ActionText, true),
                repeated(observation("选择导出", 1080, 1060, 1100, 99, OcrKind::Button, true)),
            ],
        ),
        // Single-frame/cover titles with only a fragment of the query.
        shot(
            "shot-title-export-only",
            1300,
            1400,
            false,
            vec![observation("导出", 1350, 1350, 1351, 100, OcrKind::SingleFrameTitle, true)],
        ),
        shot(
            "shot-title-settings-only",
            1500,
            1600,
            false,
            vec![observation("打开设置", 1550, 1550, 1551, 100, OcrKind::SingleFrameTitle, true)],
        ),
        // Even two single-frame titles cannot form an action sequence.
        shot(
            "shot-titles-both",
            1700,
            1800,
            false,
            vec![
                observation("打开设置", 1710, 1710, 1711, 100, OcrKind::SingleFrameTitle, true),
                observation("选择导出", 1750, 1750, 1751, 100, OcrKind::SingleFrameTitle, true),
            ],
        ),
        // Both observations lie outside [1900, 2000): zero overlap.
        shot(
            "shot-boundary-outside",
            1900,
            2000,
            true,
            vec![
                observation("打开设置", 1880, 1850, 1900, 99, OcrKind::ActionText, true),
                observation("选择导出", 2020, 2000, 2050, 99, OcrKind::ActionText, true),
            ],
        ),
        // First starts at shot.start_frame, second starts where first ends and
        // ends exactly at shot.end_frame: all allowed by left-closed/right-open.
        shot(
            "shot-boundary-inside",
            2100,
            2200,
            true,
            vec![
                observation("打开设置", 2120, 2100, 2150, 96, OcrKind::ActionText, true),
                observation("选择导出", 2180, 2150, 2200, 95, OcrKind::Button, false),
            ],
        ),
        // Query text scattered across different shots must not be combined.
        shot(
            "shot-scattered-first",
            2300,
            2400,
            true,
            vec![observation("打开设置", 2350, 2310, 2350, 99, OcrKind::ActionText, true)],
        ),
        shot(
            "shot-scattered-second",
            2500,
            2600,
            true,
            vec![observation("选择导出", 2550, 2510, 2550, 99, OcrKind::ActionText, true)],
        ),
        // OCR spacing/fullwidth/middle-dot normalization.
        shot(
            "shot-spaced-ocr",
            2700,
            2900,
            true,
            vec![
                observation("打 开　设 置", 2730, 2710, 2750, 85, OcrKind::ActionText, true),
                observation("选 择·导 出", 2810, 2760, 2800, 85, OcrKind::ActionText, true),
            ],
        ),
    ];
    snapshot
}

fn repeated_buttons_snapshot() -> VisualIndexSnapshot {
    let mut snapshot = VisualIndexSnapshot::new("snap-t30a-repeated").with_rate(30, 1);
    snapshot.shots = vec![shot(
        "shot-export-buttons",
        0,
        600,
        true,
        vec![
            with_region(
                observation("导出", 40, 10, 80, 98, OcrKind::Button, true),
                5,
                70,
                15,
                8,
            ),
            with_region(
                observation("导出", 230, 200, 280, 98, OcrKind::Button, true),
                40,
                70,
                15,
                8,
            ),
            with_region(
                observation("导出", 430, 400, 480, 98, OcrKind::Button, true),
                80,
                70,
                15,
                8,
            ),
        ],
    )];
    snapshot
}

fn title_only_snapshot() -> VisualIndexSnapshot {
    let mut snapshot = VisualIndexSnapshot::new("snap-t30a-titles").with_rate(30, 1);
    snapshot.shots = vec![
        shot(
            "shot-cover-title",
            0,
            100,
            false,
            vec![observation("导出", 50, 50, 51, 100, OcrKind::SingleFrameTitle, true)],
        ),
        shot(
            "shot-dialog-title",
            100,
            200,
            false,
            vec![observation("打开设置", 150, 150, 151, 100, OcrKind::SingleFrameTitle, true)],
        ),
    ];
    snapshot
}

fn mixed_language_snapshot() -> VisualIndexSnapshot {
    let mut snapshot = VisualIndexSnapshot::new("snap-t30a-mixed").with_rate(30, 1);
    snapshot.shots = vec![shot(
        "shot-mixed-case",
        100,
        300,
        true,
        vec![
            observation("打开  Settings", 130, 110, 170, 95, OcrKind::ActionText, true),
            observation("选择　Ｅｘｐｏｒｔ", 210, 180, 240, 95, OcrKind::ActionText, true),
        ],
    )];
    snapshot
}

fn many_matches_snapshot() -> VisualIndexSnapshot {
    let mut snapshot = VisualIndexSnapshot::new("snap-t30a-many").with_rate(30, 1);
    for i in 0..5i64 {
        let start = 100 + i * 200;
        let id = format!("shot-many-{}", i + 1);
        snapshot.shots.push(shot(
            &id,
            start,
            start + 100,
            true,
            vec![
                observation(
                    "打开设置",
                    start + 10,
                    start + 10,
                    start + 30,
                    90,
                    OcrKind::ActionText,
                    true,
                ),
                observation(
                    "选择导出",
                    start + 50,
                    start + 40,
                    start + 60,
                    90,
                    OcrKind::ActionText,
                    true,
                ),
            ],
        ));
    }
    snapshot
}

fn tie_snapshot() -> VisualIndexSnapshot {
    let mut snapshot = VisualIndexSnapshot::new("snap-t30a-ties").with_rate(25, 1);
    let make = |id: &str, start: i64| {
        shot(
            id,
            start,
            start + 100,
            true,
            vec![
                observation(
                    "打开设置",
                    start + 10,
                    start + 10,
                    start + 30,
                    90,
                    OcrKind::ActionText,
                    true,
                ),
                observation(
                    "选择导出",
                    start + 40,
                    start + 40,
                    start + 60,
                    90,
                    OcrKind::ActionText,
                    true,
                ),
            ],
        )
    };
    snapshot.shots = vec![
        make("shot-b", 100),
        make("shot-a", 100),
        make("shot-z-early", 20),
    ];
    snapshot
}

fn ranking_snapshot() -> VisualIndexSnapshot {
    let mut snapshot = VisualIndexSnapshot::new("snap-t30a-ranking").with_rate(30, 1);
    snapshot.shots = vec![
        shot(
            "shot-short",
            100,
            300,
            true,
            vec![
                observation("打开设置", 110, 110, 120, 90, OcrKind::ActionText, true),
                observation("选择导出", 140, 140, 150, 90, OcrKind::Button, false),
            ],
        ),
        shot(
            "shot-long",
            400,
            600,
            true,
            vec![
                observation("打开设置", 450, 420, 480, 90, OcrKind::ActionText, true),
                observation("选择导出", 540, 510, 570, 90, OcrKind::Button, false),
            ],
        ),
        shot(
            "shot-unstable",
            700,
            900,
            false,
            vec![
                observation("打开设置", 720, 720, 770, 90, OcrKind::ActionText, true),
                observation("选择导出", 810, 810, 860, 90, OcrKind::Button, false),
            ],
        ),
        shot(
            "shot-low-conf",
            1000,
            1200,
            true,
            vec![
                observation("打开设置", 1020, 1020, 1070, 30, OcrKind::ActionText, true),
                observation("选择导出", 1110, 1110, 1160, 30, OcrKind::Button, false),
            ],
        ),
    ];
    snapshot
}

#[test]
fn complete_action_ranks_first_with_explainable_evidence() {
    let snapshot = offline_snapshot();
    let result = search_visual_index(&snapshot, QUERY);

    assert_eq!(result.snapshot_id, "snap-t30a-offline");
    assert_eq!(result.query, QUERY);
    assert_eq!(result.total_matches, 3);
    assert!(!result.truncated);
    assert_eq!(result.candidates.len(), 3);

    let top = &result.candidates[0];
    assert_eq!(top.shot_id, "shot-open-export");
    assert_eq!((top.start_frame, top.end_frame, top.duration_frames), (100, 300, 200));
    assert_eq!(top.start_ms, Some(4_000));
    assert_eq!(top.end_ms, Some(12_000));
    assert_eq!(top.matched_steps, 2);
    assert_eq!(top.total_steps, 2);
    assert_eq!(top.score, 1_790);
    assert_eq!(top.score_breakdown.action_complete, SCORE_ACTION_COMPLETE);
    assert_eq!(top.score_breakdown.order, SCORE_ORDER);
    assert_eq!(top.score_breakdown.temporal_coverage, MAX_SCORE_TEMPORAL_COVERAGE);
    assert_eq!(top.score_breakdown.confidence, 190);
    assert_eq!(top.score_breakdown.stability, MAX_SCORE_STABILITY);

    assert_eq!(top.evidence.len(), 2);
    assert_eq!(top.evidence[0].step_index, 0);
    assert_eq!(top.evidence[0].text, "打开设置");
    assert_eq!(top.evidence[0].normalized_text, "打开设置");
    assert_eq!((top.evidence[0].start_frame, top.evidence[0].end_frame), (120, 180));
    assert_eq!(top.evidence[0].kind, OcrKind::ActionText);
    assert!(top.evidence[0].keyframe);
    assert_eq!(top.evidence[0].source, OcrSource::Fixture);
    assert_eq!(top.evidence[1].step_index, 1);
    assert_eq!(top.evidence[1].text, "选择导出");
    assert_eq!((top.evidence[1].start_frame, top.evidence[1].end_frame), (180, 240));
    assert_eq!(top.evidence[1].kind, OcrKind::Button);
    assert_eq!(top.evidence[1].region, OcrRegion { x: 10, y: 20, width: 30, height: 8 });

    for marker in ["完整动作", "动作顺序", "时间覆盖", "置信度", "稳定画面"] {
        assert!(
            top.reasons.iter().any(|reason| reason.contains(marker)),
            "missing reason marker {marker}: {:?}",
            top.reasons
        );
    }

    let ids: Vec<&str> = result.candidates.iter().map(|c| c.shot_id.as_str()).collect();
    assert_eq!(ids, ["shot-open-export", "shot-boundary-inside", "shot-spaced-ocr"]);
    assert!(result.candidates.windows(2).all(|pair| pair[0].score >= pair[1].score));

    for bad in [
        "shot-reverse-order",
        "shot-repeat-buttons",
        "shot-explicit-repeat",
        "shot-title-export-only",
        "shot-title-settings-only",
        "shot-titles-both",
        "shot-boundary-outside",
        "shot-scattered-first",
        "shot-scattered-second",
    ] {
        assert!(
            result.candidates.iter().all(|candidate| candidate.shot_id != bad),
            "unexpected candidate {bad}"
        );
    }
}

#[test]
fn before_after_ocr_and_closed_open_intervals_are_respected() {
    let snapshot = offline_snapshot();
    let result = search_visual_index(&snapshot, QUERY);
    let top = &result.candidates[0];
    let evidence_texts: Vec<&str> =
        top.evidence.iter().map(|evidence| evidence.text.as_str()).collect();
    assert_eq!(evidence_texts, ["打开设置", "选择导出"]);
    // Before/after and boundary-outside OCR noise must not become evidence.
    for noise in ["首页", "导出完成", "图层", "完成窗口"] {
        assert!(!evidence_texts.contains(&noise));
    }
    assert!(top.evidence.iter().all(|evidence| {
        evidence.start_frame >= 100 && evidence.end_frame <= 300
    }));

    // Left-closed/right-open interval semantics.
    let interval = FrameInterval::new(10, 20);
    assert!(interval.contains_frame(10));
    assert!(interval.contains_frame(19));
    assert!(!interval.contains_frame(20));
    assert!(!interval.contains_frame(9));
    assert_eq!(interval.overlap(FrameInterval::new(0, 10)), None);
    assert_eq!(interval.overlap(FrameInterval::new(20, 30)), None);
    assert_eq!(interval.overlap(FrameInterval::new(15, 25)), Some(FrameInterval::new(15, 20)));

    // The adjacent inside-boundary shot is a valid match covering its full shot.
    let inside = result
        .candidates
        .iter()
        .find(|candidate| candidate.shot_id == "shot-boundary-inside")
        .expect("boundary-inside candidate");
    assert_eq!(inside.evidence[0].start_frame, 2100);
    assert_eq!(inside.evidence[0].end_frame, 2150);
    assert_eq!(inside.evidence[1].start_frame, 2150);
    assert_eq!(inside.evidence[1].end_frame, 2200);
    assert_eq!(inside.evidence[1].end_frame, inside.end_frame);

    // The outside-boundary shot has no overlapping observation at all.
    assert!(
        result.candidates.iter().all(|candidate| candidate.shot_id != "shot-boundary-outside")
    );
}

#[test]
fn repeated_buttons_and_single_frame_titles_are_never_misused() {
    let repeated_snapshot = repeated_buttons_snapshot();
    assert!(search_visual_index(&repeated_snapshot, "导出").is_empty());
    assert!(search_visual_index(&repeated_snapshot, QUERY).is_empty());
    assert_eq!(search_visual_index(&repeated_snapshot, "导出").total_matches, 0);

    let titles = title_only_snapshot();
    assert!(search_visual_index(&titles, "导出").is_empty());
    assert!(search_visual_index(&titles, "打开设置").is_empty());
    assert!(search_visual_index(&titles, QUERY).is_empty());
    assert_eq!(search_visual_index(&titles, QUERY).total_matches, 0);

    // The tracked fixture also keeps duplicate/partial/title shots out.
    let snapshot = offline_snapshot();
    let result = search_visual_index(&snapshot, QUERY);
    for bad in [
        "shot-repeat-buttons",
        "shot-explicit-repeat",
        "shot-title-export-only",
        "shot-title-settings-only",
        "shot-titles-both",
    ] {
        assert!(result.candidates.iter().all(|candidate| candidate.shot_id != bad));
    }
}

#[test]
fn no_match_empty_and_whitespace_queries_return_empty() {
    let snapshot = offline_snapshot();
    for query in [
        "",
        "   \n\t  ",
        "，。；！？",
        ",,,",
        "关闭设置，选择导出",
        "打开设置，删除项目",
        "打开设置，选择导出，额外步骤",
    ] {
        let result = search_visual_index(&snapshot, query);
        assert!(result.is_empty(), "query {query:?} returned {:?}", result.candidates);
        assert_eq!(result.total_matches, 0, "query {query:?}");
        assert!(!result.truncated, "query {query:?}");
        assert_eq!(result.len(), 0);
    }
}

#[test]
fn normalization_handles_spaces_punctuation_case_and_repeated_terms() {
    let snapshot = offline_snapshot();
    for query in [
        " 打开 设置 ， 选择 导出 ",
        "打开设置,选择导出",
        "打开设置；选择导出",
        "打开设置 选择导出",
        "打开设置、选择导出！",
        "打开设置，打开设置，选择导出",
        "打开设置，选择导出，导出",
        "打开设置，选择导出？",
    ] {
        let result = search_visual_index(&snapshot, query);
        let top = result.candidates.first().unwrap_or_else(|| panic!("no match for {query:?}"));
        assert_eq!(top.shot_id, "shot-open-export", "query {query:?}");
        assert_eq!(top.total_steps, 2, "query {query:?}");
        assert_eq!(top.matched_steps, 2, "query {query:?}");
    }

    let mixed = mixed_language_snapshot();
    for query in [
        "打开settings，选择export",
        " 打开 SETTINGS , 选择 EXPORT ",
        "打开Settings;选择Export",
        "打开 settings 选择 export",
        "打开settings，打开settings，选择export",
    ] {
        let result = search_visual_index(&mixed, query);
        let top = result.candidates.first().unwrap_or_else(|| panic!("no match for {query:?}"));
        assert_eq!(top.shot_id, "shot-mixed-case", "query {query:?}");
        assert_eq!(top.total_steps, 2, "query {query:?}");
        assert_eq!(top.evidence[0].normalized_text, "打开settings");
        assert_eq!(top.evidence[1].normalized_text, "选择export");
    }
}

#[test]
fn default_limit_is_three_and_configurable_downward() {
    let snapshot = many_matches_snapshot();
    let result = search_visual_index(&snapshot, QUERY);
    assert_eq!(result.total_matches, 5);
    assert_eq!(result.candidates.len(), 3);
    assert!(result.truncated);
    let ids: Vec<&str> = result.candidates.iter().map(|c| c.shot_id.as_str()).collect();
    assert_eq!(ids, ["shot-many-1", "shot-many-2", "shot-many-3"]);

    let two = search_visual_index_with_limit(&snapshot, QUERY, 2);
    assert_eq!(two.total_matches, 5);
    assert_eq!(two.candidates.len(), 2);
    assert!(two.truncated);
    let ids: Vec<&str> = two.candidates.iter().map(|c| c.shot_id.as_str()).collect();
    assert_eq!(ids, ["shot-many-1", "shot-many-2"]);

    // Caller limits above three are capped at three.
    let capped = search_visual_index_with_limit(&snapshot, QUERY, 99);
    assert_eq!(capped.candidates.len(), 3);
    assert_eq!(capped.total_matches, 5);

    let zero = search_visual_index_with_limit(&snapshot, QUERY, 0);
    assert!(zero.is_empty());
    assert_eq!(zero.total_matches, 5);
    assert!(zero.truncated);

    assert_eq!(VisualSearchOptions::default().effective_limit(), 3);
    assert_eq!(VisualSearchOptions::new(99).effective_limit(), 3);
    assert_eq!(VisualSearchOptions::new(2).effective_limit(), 2);
}

#[test]
fn equal_scores_sort_deterministically_by_time_then_shot_id() {
    let snapshot = tie_snapshot();
    let first = search_visual_index(&snapshot, QUERY);
    assert_eq!(first.candidates.len(), 3);
    assert_eq!(first.candidates[0].score, first.candidates[1].score);
    assert_eq!(first.candidates[1].score, first.candidates[2].score);
    let ids: Vec<&str> = first.candidates.iter().map(|c| c.shot_id.as_str()).collect();
    assert_eq!(ids, ["shot-z-early", "shot-a", "shot-b"]);

    let second = search_visual_index(&snapshot, QUERY);
    assert_eq!(first, second);
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap()
    );
}

#[test]
fn ranking_rewards_visible_duration_confidence_and_stability() {
    let snapshot = ranking_snapshot();
    let result = search_visual_index(&snapshot, QUERY);
    assert_eq!(result.total_matches, 4);
    assert_eq!(result.candidates.len(), 3);
    assert!(result.truncated);
    let ids: Vec<&str> = result.candidates.iter().map(|c| c.shot_id.as_str()).collect();
    assert_eq!(ids, ["shot-long", "shot-unstable", "shot-low-conf"]);

    let long = &result.candidates[0];
    let unstable = &result.candidates[1];
    let low_conf = &result.candidates[2];
    assert_eq!(long.score_breakdown.temporal_coverage, MAX_SCORE_TEMPORAL_COVERAGE);
    assert_eq!(long.score_breakdown.confidence, 180);
    assert_eq!(long.score_breakdown.stability, MAX_SCORE_STABILITY);
    assert!(long.score > unstable.score);
    assert!(unstable.score > low_conf.score);
    assert_eq!(unstable.score_breakdown.stability, 0);
    assert!(
        unstable.reasons.iter().any(|reason| reason.contains("未标记稳定")),
        "{:?}",
        unstable.reasons
    );
    assert_eq!(low_conf.score_breakdown.confidence, 60);
    assert!(long.score_breakdown.temporal_coverage > 50);

    // The short shot is a valid complete match but is fourth, truncated by the cap.
    let all = search_visual_index_with_limit(&snapshot, QUERY, 3);
    assert_eq!(all.total_matches, 4);
    assert!(all.candidates.iter().all(|candidate| candidate.shot_id != "shot-short"));
}

#[test]
fn candidate_output_is_compact_serializable_and_decoupled() {
    let snapshot = offline_snapshot();
    let result = search_visual_index(&snapshot, QUERY);
    let serialized = serde_json::to_string(&result).unwrap();
    let value: Value = serde_json::from_str(&serialized).unwrap();
    assert!(value.get("shots").is_none());
    assert!(value["candidates"][0].get("ocr").is_none());
    // Only matched evidence text is returned, not the whole shot OCR list.
    for unrelated in ["首页", "导出完成", "图层", "完成窗口", "shard"] {
        assert!(
            !serialized.contains(unrelated),
            "candidate leaked unrelated OCR text {unrelated:?}"
        );
    }
    assert_eq!(value["candidates"][0]["evidence"].as_array().unwrap().len(), 2);
    let restored: VisualSearchResult = serde_json::from_str(&serialized).unwrap();
    assert_eq!(restored, result);

    // The snapshot itself is plain serializable data and searches identically.
    let snapshot_json = serde_json::to_string(&snapshot).unwrap();
    let restored_snapshot: VisualIndexSnapshot = serde_json::from_str(&snapshot_json).unwrap();
    assert_eq!(restored_snapshot, snapshot);
    assert_eq!(search_visual_index(&restored_snapshot, QUERY), result);
}

#[test]
fn frame_conversion_and_large_spans_do_not_scan_frames() {
    let snapshot = offline_snapshot();
    assert_eq!(snapshot.frame_to_ms(0), Some(0));
    assert_eq!(snapshot.frame_to_ms(100), Some(4_000));
    assert_eq!(snapshot.frame_to_ms(-1), None);
    assert_eq!(VisualIndexSnapshot::new("bad-rate").with_rate(0, 1).frame_to_ms(10), None);
    assert_eq!(VisualIndexSnapshot::new("bad-rate").with_rate(25, 0).frame_to_ms(10), None);

    let mut huge = VisualIndexSnapshot::new("snap-t30a-huge").with_rate(30, 1);
    huge.shots = vec![shot(
        "shot-huge-span",
        0,
        10_000_000_000,
        true,
        vec![
            observation("打开设置", 100, 100, 200, 95, OcrKind::ActionText, true),
            observation(
                "选择导出",
                9_999_999_000,
                9_999_999_000,
                9_999_999_100,
                95,
                OcrKind::ActionText,
                true,
            ),
        ],
    )];
    let result = search_visual_index(&huge, QUERY);
    assert_eq!(result.candidates.len(), 1);
    let candidate = &result.candidates[0];
    assert_eq!(candidate.shot_id, "shot-huge-span");
    assert_eq!(candidate.duration_frames, 10_000_000_000);
    assert_eq!(candidate.evidence[0].start_frame, 100);
    assert_eq!(candidate.evidence[1].end_frame, 9_999_999_100);
}
