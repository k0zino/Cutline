//! T29-B：口播语义请求编译为区间操作、接缝记录与纯时间线投影的集成测试。
//!
//! 仅验证纯编译/记录层；不修改也不假装已接入 Project 持久化、API 或 Pi 流程。

use std::collections::BTreeMap;

use cutline::{
    project::{
        self, Asset, Clip, OverlayOp, OverlaySourceInput, Project, Revision, Turn,
    },
    speech::{
        CompiledSpeechPlan, RestorePauseAmount, SPEECH_COMPILE_SCHEMA_V1, SPEECH_EDIT_SCHEMA_V1,
        SpeechCompileInput, SpeechCompileLedger, SpeechEditError, SpeechEditErrorCode,
        SpeechFrameRange, SpeechSeamReason, SpeechSnapshot, SpeechSpanMap,
        SpeechTimelineProjection, SpeechTimingSnapshot, compile_speech_request,
        compile_speech_request_value, parse_speech_request_json, parse_speech_request_value,
    },
    time::Rate,
};
use serde_json::{Value, json};
use uuid::Uuid;

fn word_json(id: &str, source_start: i64, source_end: i64, timeline_start: i64, timeline_end: i64) -> Value {
    json!({
        "id": id,
        "source_start_frame": source_start,
        "source_end_frame": source_end,
        "timeline_start_frame": timeline_start,
        "timeline_end_frame": timeline_end,
    })
}

fn base_snapshot_value() -> Value {
    let s12_ids: Vec<String> = (31..=39).map(|i| format!("w{i}")).collect();
    let s51_ids: Vec<String> = (101..=109).map(|i| format!("w{i}")).collect();
    json!({
        "snapshot_id": "idx8",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {
                "id": "c4",
                "sentences": [
                    {
                        "id": "s12",
                        "words": s12_ids.iter().map(|id| json!({"id": id})).collect::<Vec<_>>()
                    },
                    {
                        "id": "s13",
                        "words": [{"id": "w40"}, {"id": "w41"}]
                    }
                ]
            },
            {
                "id": "c9",
                "sentences": [
                    {
                        "id": "s51",
                        "words": s51_ids.iter().map(|id| json!({"id": id})).collect::<Vec<_>>()
                    }
                ]
            }
        ],
        "joins": [
            {"id": "j2", "left_source": "assetA", "right_source": "assetA", "breath_available": true},
            {"id": "j3", "left_source": "assetA", "right_source": "assetB", "breath_available": true},
            {"id": "j4", "left_source": "assetA", "right_source": "assetA", "breath_available": false},
            {"id": "j5", "left_source": "assetA", "right_source": "assetA", "breath_available": true, "state": "disappeared"}
        ],
        "shots": [{"id": "shot7"}]
    })
}

fn base_snapshot() -> SpeechSnapshot {
    serde_json::from_value(base_snapshot_value()).expect("valid base snapshot")
}

fn snapshot_with(mutate: impl FnOnce(&mut Value)) -> SpeechSnapshot {
    let mut value = base_snapshot_value();
    mutate(&mut value);
    serde_json::from_value(value).expect("valid mutated snapshot")
}

fn base_timing_value() -> Value {
    let s12_words: Vec<Value> = (0..9)
        .map(|i| {
            word_json(
                &format!("w{}", 31 + i),
                120 + 5 * i,
                125 + 5 * i,
                20 + 5 * i,
                25 + 5 * i,
            )
        })
        .collect();
    let s51_words: Vec<Value> = (0..9)
        .map(|i| {
            word_json(
                &format!("w{}", 101 + i),
                120 + 5 * i,
                125 + 5 * i,
                180 + 5 * i,
                185 + 5 * i,
            )
        })
        .collect();
    json!({
        "snapshot_id": "idx8",
        "project_id": "p1",
        "revision_id": "v4",
        "current_revision_id": "v4",
        "rate": {"num": 25, "den": 1},
        "clips": [
            {
                "id": "c4",
                "source_id": "assetA",
                "source_in_frame": 100,
                "source_out_frame": 260,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": 160,
                "sentences": [
                    {"id": "s12", "words": s12_words},
                    {
                        "id": "s13",
                        "words": [
                            word_json("w40", 200, 205, 100, 105),
                            word_json("w41", 205, 210, 105, 110)
                        ]
                    }
                ]
            },
            {
                "id": "c9",
                "source_id": "assetA",
                "source_in_frame": 100,
                "source_out_frame": 260,
                "speed": 1.0,
                "timeline_start_frame": 160,
                "timeline_end_frame": 320,
                "sentences": [
                    {"id": "s51", "words": s51_words}
                ]
            }
        ],
        "joins": [],
        "shots": [
            {
                "id": "shot7",
                "asset_id": "assetShot",
                "source_in_frame": 0,
                "source_out_frame": 100,
                "speed": 1.0,
                "track": 1
            }
        ]
    })
}

fn base_timing() -> SpeechTimingSnapshot {
    serde_json::from_value(base_timing_value()).expect("valid base timing")
}

fn timing_with(mutate: impl FnOnce(&mut Value)) -> SpeechTimingSnapshot {
    let mut value = base_timing_value();
    mutate(&mut value);
    serde_json::from_value(value).expect("valid mutated timing")
}

fn request_json(snapshot_id: &str, request_id: &str, edits: Value) -> Value {
    json!({
        "schema": SPEECH_EDIT_SCHEMA_V1,
        "project_id": "p1",
        "expected_revision": "v4",
        "index_snapshot": snapshot_id,
        "request_id": request_id,
        "edits": edits
    })
}

fn base_request(edits: Value) -> Value {
    request_json("idx8", "edit-42", edits)
}

fn compile_ok(
    request: &Value,
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
) -> CompiledSpeechPlan {
    let before_request = request.clone();
    let before_snapshot = snapshot.clone();
    let before_timing = timing.clone();
    let mut ledger = SpeechCompileLedger::new();
    let outcome = compile_speech_request_value(
        request,
        &SpeechCompileInput::new(snapshot, timing),
        &mut ledger,
    )
    .expect("compile must succeed");
    assert!(!outcome.replayed, "fresh request must not be a replay");
    assert_eq!(ledger.submission_count(), 1);
    assert_eq!(request, &before_request, "compile must not mutate request value");
    assert_eq!(snapshot, &before_snapshot, "compile must not mutate snapshot");
    assert_eq!(timing, &before_timing, "compile must not mutate timing");
    outcome.plan
}

fn assert_compile_error(
    request: &Value,
    snapshot: &SpeechSnapshot,
    timing: &SpeechTimingSnapshot,
    code: SpeechEditErrorCode,
    path: &str,
) -> SpeechEditError {
    let before_request = request.clone();
    let before_snapshot = snapshot.clone();
    let before_timing = timing.clone();
    let mut ledger = SpeechCompileLedger::new();
    let error = compile_speech_request_value(
        request,
        &SpeechCompileInput::new(snapshot, timing),
        &mut ledger,
    )
    .expect_err("compile must reject");
    assert_eq!(request, &before_request);
    assert_eq!(snapshot, &before_snapshot);
    assert_eq!(timing, &before_timing);
    assert_eq!(ledger.submission_count(), 0, "invalid batch must record nothing");
    assert_eq!(
        error.code, code,
        "unexpected error for {request}: {error:?}"
    );
    assert_eq!(error.path, path, "unexpected path for {request}: {error:?}");
    assert!(!error.message.trim().is_empty());
    assert!(error.context.is_object());
    let serialized = serde_json::to_value(&error).expect("error serializes");
    assert_eq!(serialized["code"], code.as_str());
    assert_eq!(serialized["path"], path);
    error
}

fn base_remove_request() -> Value {
    base_request(json!([
        {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w38"}
    ]))
}

#[test]
fn t01_c4_remove_words_deletes_only_target_occurrence_and_projects_timeline() {
    let snapshot = base_snapshot();
    let timing = base_timing();
    let request = base_remove_request();
    let plan = compile_ok(&request, &snapshot, &timing);

    assert_eq!(plan.schema, SPEECH_COMPILE_SCHEMA_V1);
    assert_eq!(plan.project_id, "p1");
    assert_eq!(plan.request_id, "edit-42");
    assert_eq!(plan.parent_revision, "v4");
    assert_eq!(plan.index_snapshot, "idx8");
    assert_eq!(plan.timing_revision, "v4");
    assert_eq!(plan.parent_total_frames, 320);
    assert_eq!(plan.result_total_frames, 290);
    assert_eq!(plan.removed_timeline_ranges, vec![SpeechFrameRange::new(30, 60)]);

    assert_eq!(plan.remove_words.len(), 1);
    let removed = &plan.remove_words[0];
    assert_eq!(removed.edit_index, 0);
    assert_eq!(removed.clip_id, "c4");
    assert_eq!(removed.sentence_id, "s12");
    assert_eq!(removed.first_word_id, "w33");
    assert_eq!(removed.last_word_id, "w38");
    assert_eq!(removed.source_id, "assetA");
    assert_eq!(removed.speed, 1.0);
    assert_eq!(removed.source_range, SpeechFrameRange::new(130, 160));
    assert_eq!(removed.parent_timeline_range, SpeechFrameRange::new(30, 60));
    assert_eq!(removed.removed_timeline_frames, 30);
    assert_eq!(removed.remaining_source_frames, 130);

    assert_eq!(plan.seam_records.len(), 1);
    let seam = &plan.seam_records[0];
    assert_eq!(seam.parent_revision, "v4");
    assert_eq!(seam.reason, SpeechSeamReason::RemoveWords);
    assert_eq!(seam.clip_id, "c4");
    assert_eq!(seam.left_source, "assetA");
    assert_eq!(seam.right_source, "assetA");
    assert_eq!(seam.removed_source_range, SpeechFrameRange::new(130, 160));
    assert_eq!(seam.recoverable_source_range, SpeechFrameRange::new(130, 160));
    assert_eq!(seam.removed_timeline_range, SpeechFrameRange::new(30, 60));
    assert_eq!(seam.resulting_seam_timeline_frame, 30);

    // Only c4 is cut; the duplicate phrase source range and c9 are untouched.
    assert_eq!(plan.timeline_projection.clips.len(), 2);
    let c4 = &plan.timeline_projection.clips[0];
    assert_eq!(c4.clip_id, "c4");
    assert_eq!(c4.parent_timeline_range, SpeechFrameRange::new(0, 160));
    assert_eq!(c4.parent_source_range, SpeechFrameRange::new(100, 260));
    assert_eq!(c4.segments.len(), 2);
    assert_eq!(c4.segments[0].source_range, SpeechFrameRange::new(100, 130));
    assert_eq!(c4.segments[0].result_timeline_range, SpeechFrameRange::new(0, 30));
    assert_eq!(c4.segments[1].source_range, SpeechFrameRange::new(160, 260));
    assert_eq!(c4.segments[1].result_timeline_range, SpeechFrameRange::new(30, 130));
    let c9 = &plan.timeline_projection.clips[1];
    assert_eq!(c9.clip_id, "c9");
    assert_eq!(c9.parent_source_range, SpeechFrameRange::new(100, 260));
    assert_eq!(c9.segments.len(), 1);
    assert_eq!(
        c9.segments[0].source_range,
        SpeechFrameRange::new(100, 260),
        "other occurrence source must stay unchanged"
    );
    assert_eq!(
        c9.segments[0].result_timeline_range,
        SpeechFrameRange::new(130, 290),
        "later clip shifts by actual deleted duration"
    );

    // Existing operation mapping.
    let operations = plan.project_range_operations();
    assert_eq!(operations.len(), 1);
    match &operations[0] {
        project::Operation::RemoveRanges { ranges } => {
            assert_eq!(ranges.len(), 1);
            assert_eq!(ranges[0].start_frame, 30);
            assert_eq!(ranges[0].end_frame, 60);
        }
        _ => panic!("unexpected operation variant"),
    }
    let edit = plan.to_project_edit().expect("no restore -> project Edit");
    assert_eq!(edit.expected_revision.as_deref(), Some("v4"));
    assert_eq!(edit.operations.len(), 1);
    assert!(edit.overlay_ops.is_empty());

    // Pure projection of captions/overlays/audio anchors.
    let projection = &plan.timeline_projection;
    assert_eq!(
        projection.project_range(SpeechFrameRange::new(10, 20)),
        Some(SpeechFrameRange::new(10, 20))
    );
    assert_eq!(
        projection.project_range(SpeechFrameRange::new(100, 120)),
        Some(SpeechFrameRange::new(70, 90))
    );
    assert_eq!(
        projection.project_range(SpeechFrameRange::new(170, 200)),
        Some(SpeechFrameRange::new(140, 170))
    );
    assert_eq!(
        projection.project_range(SpeechFrameRange::new(40, 50)),
        None,
        "range fully inside a removed gap disappears"
    );
    assert_eq!(projection.project_point(100), Some(70));
    assert_eq!(projection.project_point(45), None);
    let rate = Rate { num: 25, den: 1 };
    assert_eq!(projection.project_ms(rate, 4000), Some(2800));
}

#[test]
fn duplicate_phrase_occurrence_in_c9_targets_only_c9_and_leaves_c4_untouched() {
    let snapshot = base_snapshot();
    let timing = base_timing();
    let request = base_request(json!([
        {"op": "remove_words", "clip": "c9", "first": "w103", "last_inclusive": "w105"}
    ]));
    let plan = compile_ok(&request, &snapshot, &timing);

    assert_eq!(plan.parent_total_frames, 320);
    assert_eq!(plan.result_total_frames, 305);
    assert_eq!(plan.removed_timeline_ranges, vec![SpeechFrameRange::new(190, 205)]);
    assert_eq!(plan.remove_words[0].clip_id, "c9");
    assert_eq!(plan.remove_words[0].source_range, SpeechFrameRange::new(130, 145));
    assert_eq!(plan.remove_words[0].sentence_id, "s51");

    let c4 = &plan.timeline_projection.clips[0];
    assert_eq!(c4.clip_id, "c4");
    assert_eq!(c4.segments.len(), 1);
    assert_eq!(c4.segments[0].source_range, SpeechFrameRange::new(100, 260));
    assert_eq!(c4.segments[0].result_timeline_range, SpeechFrameRange::new(0, 160));
    let c9 = &plan.timeline_projection.clips[1];
    assert_eq!(c9.segments.len(), 2);
    assert_eq!(c9.segments[0].source_range, SpeechFrameRange::new(100, 130));
    assert_eq!(c9.segments[0].result_timeline_range, SpeechFrameRange::new(160, 190));
    assert_eq!(c9.segments[1].source_range, SpeechFrameRange::new(145, 260));
    assert_eq!(c9.segments[1].result_timeline_range, SpeechFrameRange::new(190, 305));
}

#[test]
fn speed_two_clip_projects_with_real_duration_and_fractional_boundaries_are_checked() {
    let snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxSp",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {"id": "c1", "sentences": [{"id": "s1", "words": [{"id": "w1"}, {"id": "w2"}, {"id": "w3"}]}]}
        ]
    }))
    .expect("speed snapshot");

    let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxSp",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 100,
                "source_out_frame": 140,
                "speed": 2.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": 20,
                "sentences": [
                    {
                        "id": "s1",
                        "words": [
                            word_json("w1", 104, 110, 2, 5),
                            word_json("w2", 110, 118, 5, 9),
                            word_json("w3", 118, 126, 9, 13)
                        ]
                    }
                ]
            }
        ]
    }))
    .expect("speed timing");

    let request = request_json(
        "idxSp",
        "speed-1",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w2"}]),
    );
    let plan = compile_ok(&request, &snapshot, &timing);
    assert_eq!(plan.parent_total_frames, 20);
    assert_eq!(plan.removed_timeline_ranges, vec![SpeechFrameRange::new(2, 9)]);
    assert_eq!(plan.result_total_frames, 13);
    assert_eq!(plan.remove_words[0].source_range, SpeechFrameRange::new(104, 118));
    assert_eq!(plan.remove_words[0].parent_timeline_range, SpeechFrameRange::new(2, 9));
    assert_eq!(plan.remove_words[0].removed_timeline_frames, 7);
    assert_eq!(plan.remove_words[0].remaining_source_frames, 26);
    let segments = &plan.timeline_projection.clips[0].segments;
    assert_eq!(segments.len(), 2);
    assert_eq!(segments[0].source_range, SpeechFrameRange::new(100, 104));
    assert_eq!(segments[0].result_timeline_range, SpeechFrameRange::new(0, 2));
    assert_eq!(segments[1].source_range, SpeechFrameRange::new(118, 140));
    assert_eq!(segments[1].result_timeline_range, SpeechFrameRange::new(2, 13));

    // Fractional speed 1.5 with exact boundaries still compiles.
    let frac_snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxFrac",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [{"id": "c1", "sentences": [{"id": "s1", "words": [{"id": "w1"}]}]}]
    }))
    .unwrap();
    let frac_timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxFrac",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [{
            "id": "c1",
            "source_id": "assetA",
            "source_in_frame": 100,
            "source_out_frame": 130,
            "speed": 1.5,
            "timeline_start_frame": 0,
            "timeline_end_frame": 20,
            "sentences": [{"id": "s1", "words": [word_json("w1", 100, 106, 0, 4)]}]
        }]
    }))
    .unwrap();
    let frac_request = request_json(
        "idxFrac",
        "frac-ok",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let frac_plan = compile_ok(&frac_request, &frac_snapshot, &frac_timing);
    assert_eq!(frac_plan.removed_timeline_ranges, vec![SpeechFrameRange::new(0, 4)]);
    assert_eq!(frac_plan.result_total_frames, 16);

    // Fractional speed 1.5 falling between frames: source 4 -> timeline 3 -> back to source 5 != 4.
    let bad_timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxFrac",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [{
            "id": "c1",
            "source_id": "assetA",
            "source_in_frame": 100,
            "source_out_frame": 130,
            "speed": 1.5,
            "timeline_start_frame": 0,
            "timeline_end_frame": 20,
            "sentences": [{"id": "s1", "words": [word_json("w1", 104, 108, 3, 5)]}]
        }]
    }))
    .unwrap();
    let bad_request = request_json(
        "idxFrac",
        "frac-bad",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let error = assert_compile_error(
        &bad_request,
        &frac_snapshot,
        &bad_timing,
        SpeechEditErrorCode::NonIntegralFrame,
        "$.edits[0].first",
    );
    assert_eq!(error.context["boundary"], "start");
    assert_eq!(error.context["speed"], 1.5);
    assert_eq!(error.context["source_frame"], 104);
    assert_eq!(error.context["timeline_frame"], 3);
    assert_eq!(error.context["roundtrip_source_frame"], 105);
}

#[test]
fn rejects_invalid_speeds_and_non_integral_restore_duration_atomically() {
    let snapshot = base_snapshot();
    let request = base_remove_request();
    for bad_speed in [0.0_f32, 0.1, 5.0] {
        let timing = timing_with(|value| value["clips"][0]["speed"] = json!(bad_speed));
        let error = assert_compile_error(
            &request,
            &snapshot,
            &timing,
            SpeechEditErrorCode::InvalidSpeed,
            "timing.clips[0].speed",
        );
        assert_eq!(error.context["speed"], bad_speed);
    }

    let restore_snapshot = restore_snapshot();
    let restore_timing = restore_timing();
    let restore_request = restore_request("restore-speed-bad");
    let invalid_speed_timing =
        timing_with_restore(|value| value["joins"][0]["restore_speed"] = json!(0.0));
    let error = assert_compile_error(
        &restore_request,
        &restore_snapshot,
        &invalid_speed_timing,
        SpeechEditErrorCode::InvalidSpeed,
        "$.edits[0].join",
    );
    assert_eq!(error.context["kind"], "join");
    assert_eq!(error.context["id"], "j2");

    let non_integral_timing =
        timing_with_restore(|value| value["joins"][0]["restore_speed"] = json!(2.5));
    let error = assert_compile_error(
        &restore_request,
        &restore_snapshot,
        &non_integral_timing,
        SpeechEditErrorCode::NonIntegralFrame,
        "$.edits[0].join",
    );
    assert_eq!(error.context["boundary"], "restore_duration");
    assert_eq!(error.context["source_frames"], 12);
    assert_eq!(error.context["speed"], 2.5);
    let _ = restore_timing;
}

#[test]
fn rejects_removal_without_source_margin_and_missing_word_or_join_timing() {
    let snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxM",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [{"id": "c1", "sentences": [{"id": "s1", "words": [{"id": "w1"}]}]}]
    }))
    .unwrap();
    let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxM",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [{
            "id": "c1",
            "source_id": "assetA",
            "source_in_frame": 0,
            "source_out_frame": 10,
            "speed": 1.0,
            "timeline_start_frame": 0,
            "timeline_end_frame": 10,
            "sentences": [{"id": "s1", "words": [word_json("w1", 0, 10, 0, 10)]}]
        }]
    }))
    .unwrap();
    let request = request_json(
        "idxM",
        "no-margin",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let error = assert_compile_error(
        &request,
        &snapshot,
        &timing,
        SpeechEditErrorCode::NoSourceMargin,
        "$.edits[0].clip",
    );
    assert_eq!(error.context["reason"], "no_source_frames_remaining");
    assert_eq!(error.context["remaining_source_frames"], 0);

    // Missing word timing for referenced word.
    let base_snapshot = base_snapshot();
    let base_timing = base_timing();
    let base_request_value = base_remove_request();
    let missing_word_timing = timing_with(|value| {
        value["clips"][0]["sentences"][0]["words"]
            .as_array_mut()
            .unwrap()
            .retain(|word| word["id"] != "w33");
    });
    let error = assert_compile_error(
        &base_request_value,
        &base_snapshot,
        &missing_word_timing,
        SpeechEditErrorCode::MissingTiming,
        "$.edits[0].first",
    );
    assert_eq!(error.context["kind"], "word");
    assert_eq!(error.context["id"], "w33");

    // Base timing has no join timing entry: restore must report missing timing.
    let restore_request_value = base_request(json!([
        {"op": "restore_pause", "join": "j2", "amount": "one_breath"}
    ]));
    let error = assert_compile_error(
        &restore_request_value,
        &base_snapshot,
        &base_timing,
        SpeechEditErrorCode::MissingTiming,
        "$.edits[0].join",
    );
    assert_eq!(error.context["kind"], "join");
    assert_eq!(error.context["id"], "j2");
}

#[test]
fn rejects_stale_snapshot_revision_project_and_case_mismatched_timing() {
    let snapshot = base_snapshot();
    let request = base_remove_request();

    let timing = timing_with(|value| value["revision_id"] = json!("v3"));
    let error = assert_compile_error(
        &request,
        &snapshot,
        &timing,
        SpeechEditErrorCode::StaleSnapshot,
        "timing.revision_id",
    );
    assert_eq!(error.context["timing_revision"], "v3");

    let timing = timing_with(|value| value["current_revision_id"] = json!("v5"));
    let error = assert_compile_error(
        &request,
        &snapshot,
        &timing,
        SpeechEditErrorCode::StaleSnapshot,
        "timing.current_revision_id",
    );
    assert_eq!(error.context["reason"], "snapshot_expired");
    assert_eq!(error.context["current_revision"], "v5");

    let timing = timing_with(|value| value["snapshot_id"] = json!("idx9"));
    assert_compile_error(
        &request,
        &snapshot,
        &timing,
        SpeechEditErrorCode::StaleSnapshot,
        "timing.snapshot_id",
    );

    let timing = timing_with(|value| value["project_id"] = json!("p2"));
    assert_compile_error(
        &request,
        &snapshot,
        &timing,
        SpeechEditErrorCode::ProjectMismatch,
        "timing.project_id",
    );

    let base_timing = base_timing();
    let mut stale_request = base_remove_request();
    stale_request["expected_revision"] = json!("v3");
    assert_compile_error(
        &stale_request,
        &snapshot,
        &base_timing,
        SpeechEditErrorCode::RevisionMismatch,
        "$.expected_revision",
    );

    let mut stale_snapshot_request = base_remove_request();
    stale_snapshot_request["index_snapshot"] = json!("idx9");
    assert_compile_error(
        &stale_snapshot_request,
        &snapshot,
        &base_timing,
        SpeechEditErrorCode::UnknownSnapshot,
        "$.index_snapshot",
    );

    // Case must be preserved; timing ID "C4" is not silently lowercased to "c4".
    let case_timing = timing_with(|value| value["clips"][0]["id"] = json!("C4"));
    let error = assert_compile_error(
        &request,
        &snapshot,
        &case_timing,
        SpeechEditErrorCode::TimingMismatch,
        "timing.clips[0].id",
    );
    assert_eq!(error.context["timing_clip_id"], "C4");
    assert_eq!(error.context["snapshot_clip_id"], "c4");

    // Failed compile does not poison the ledger; same request ID can succeed later.
    let mut ledger = SpeechCompileLedger::new();
    let stale = compile_speech_request_value(
        &request,
        &SpeechCompileInput::new(&snapshot, &case_timing),
        &mut ledger,
    )
    .expect_err("stale timing rejects");
    assert_eq!(stale.code, SpeechEditErrorCode::TimingMismatch);
    assert_eq!(ledger.submission_count(), 0);
    let ok = compile_speech_request_value(
        &request,
        &SpeechCompileInput::new(&snapshot, &base_timing),
        &mut ledger,
    )
    .expect("valid retry succeeds");
    assert!(!ok.replayed);
    assert_eq!(ledger.submission_count(), 1);
}

#[test]
fn locked_and_protected_regions_reject_whole_batch_through_t29a_rules() {
    let timing = base_timing();
    let request = base_request(json!([
        {"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot7"},
        {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w38"}
    ]));

    let locked_clip = snapshot_with(|value| value["clips"][0]["locked"] = json!(true));
    let error = assert_compile_error(
        &request,
        &locked_clip,
        &timing,
        SpeechEditErrorCode::LockedRegion,
        "$.edits[1].clip",
    );
    assert_eq!(error.context["kind"], "clip");
    assert_eq!(error.context["id"], "c4");
    assert_eq!(error.context["reason"], "locked");

    let protected_word = snapshot_with(|value| {
        value["clips"][0]["sentences"][0]["words"][3]["protected"] = json!(true)
    });
    let error = assert_compile_error(
        &request,
        &protected_word,
        &timing,
        SpeechEditErrorCode::LockedRegion,
        "$.edits[1].first",
    );
    assert_eq!(error.context["kind"], "word");
    assert_eq!(error.context["id"], "w34");
    assert_eq!(error.context["reason"], "protected");

    let locked_shot = snapshot_with(|value| value["shots"][0]["locked"] = json!(true));
    let error = assert_compile_error(
        &request,
        &locked_shot,
        &timing,
        SpeechEditErrorCode::LockedRegion,
        "$.edits[0].shot",
    );
    assert_eq!(error.context["kind"], "shot");
    assert_eq!(error.context["id"], "shot7");

    // Whole batch rejected by A: no ledger entry, no timing mutation stored.
    let mut ledger = SpeechCompileLedger::new();
    let err = compile_speech_request_value(
        &request,
        &SpeechCompileInput::new(&locked_clip, &timing),
        &mut ledger,
    )
    .unwrap_err();
    assert_eq!(err.code, SpeechEditErrorCode::LockedRegion);
    assert_eq!(ledger.submission_count(), 0);
}

#[test]
fn covers_compile_to_overlay_ops_with_projected_timing_and_structured_errors() {
    let snapshot = base_snapshot();
    let timing = base_timing();
    let request = base_request(json!([
        {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w38"},
        {"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot7"}
    ]));
    let plan = compile_ok(&request, &snapshot, &timing);
    assert_eq!(plan.result_total_frames, 290);
    assert_eq!(plan.covers.len(), 1);
    let cover = &plan.covers[0];
    assert_eq!(cover.edit_index, 1);
    assert_eq!(cover.clip_id, "c9");
    assert_eq!(cover.sentence_id, "s51");
    assert_eq!(cover.shot_id, "shot7");
    assert_eq!(cover.parent_timeline_range, SpeechFrameRange::new(180, 225));
    assert_eq!(cover.result_timeline_range, SpeechFrameRange::new(150, 195));
    assert_eq!(cover.track, 1);
    assert_eq!(cover.asset_id, "assetShot");
    assert_eq!(cover.in_frame, 0);
    assert_eq!(cover.speed, 1.0);
    assert_eq!(cover.gain_db, -96.0);

    let overlay_ops = plan.project_overlay_ops();
    assert_eq!(overlay_ops.len(), 1);
    match &overlay_ops[0] {
        OverlayOp::Add {
            track,
            source,
            start_frame,
            end_frame,
            fade_frames,
            scale,
            focus_x,
            focus_y,
            speed,
            gain_db,
            ..
        } => {
            assert_eq!(*track, 1);
            assert!(matches!(source, OverlaySourceInput::Asset { id, in_frame } if id == "assetShot" && *in_frame == 0));
            assert_eq!((*start_frame, *end_frame), (150, 195));
            assert_eq!(*fade_frames, 0);
            assert_eq!(*scale, 1.0);
            assert_eq!((*focus_x, *focus_y), (50, 50));
            assert_eq!(*speed, 1.0);
            assert_eq!(*gain_db, -96.0);
        }
        other => panic!("unexpected overlay op: {other:?}"),
    }
    let edit = plan.to_project_edit().expect("cover maps to project Edit");
    assert_eq!(edit.overlay_ops.len(), 1);
    assert_eq!(edit.operations.len(), 1);

    // Missing shot timing.
    let missing_shot_timing = timing_with(|value| {
        value["shots"].as_array_mut().unwrap().clear();
    });
    let cover_only = base_request(json!([
        {"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot7"}
    ]));
    let error = assert_compile_error(
        &cover_only,
        &snapshot,
        &missing_shot_timing,
        SpeechEditErrorCode::MissingTiming,
        "$.edits[0].shot",
    );
    assert_eq!(error.context["kind"], "shot");
    assert_eq!(error.context["id"], "shot7");

    // Missing word timing in target sentence.
    let missing_word_timing = timing_with(|value| {
        value["clips"][1]["sentences"][0]["words"]
            .as_array_mut()
            .unwrap()
            .retain(|word| word["id"] != "w105");
    });
    let error = assert_compile_error(
        &cover_only,
        &snapshot,
        &missing_word_timing,
        SpeechEditErrorCode::MissingTiming,
        "$.edits[0].sentence",
    );
    assert_eq!(error.context["kind"], "word");
    assert_eq!(error.context["id"], "w105");

    // Wrong clip instance / wrong sentence instance are rejected by T29-A.
    let wrong_sentence_clip = base_request(json!([
        {"op": "cover_speech", "clip": "c4", "sentence": "s51", "shot": "shot7"}
    ]));
    let error = assert_compile_error(
        &wrong_sentence_clip,
        &snapshot,
        &timing,
        SpeechEditErrorCode::CrossInstanceReference,
        "$.edits[0].sentence",
    );
    assert_eq!(error.context["expected_clip"], "c4");
    assert_eq!(error.context["actual_clip"], "c9");

    let wrong_clip = base_request(json!([
        {"op": "cover_speech", "clip": "c9", "sentence": "s12", "shot": "shot7"}
    ]));
    assert_compile_error(
        &wrong_clip,
        &snapshot,
        &timing,
        SpeechEditErrorCode::CrossInstanceReference,
        "$.edits[0].sentence",
    );

    // Shot source insufficient for the 45-frame sentence.
    let short_shot = timing_with(|value| value["shots"][0]["source_out_frame"] = json!(30));
    let error = assert_compile_error(
        &cover_only,
        &snapshot,
        &short_shot,
        SpeechEditErrorCode::NoSourceMargin,
        "$.edits[0].shot",
    );
    assert_eq!(error.context["kind"], "shot");
    assert_eq!(error.context["required_source_frames"], 45);
    assert_eq!(error.context["available_source_frames"], 30);
}

// ---------------------------------------------------------------------------
// Restore-pause fixture
// ---------------------------------------------------------------------------

fn restore_snapshot_value() -> Value {
    json!({
        "snapshot_id": "idxR",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {"id": "c1", "sentences": []},
            {"id": "c2", "sentences": []}
        ],
        "joins": [
            {"id": "j2", "left_source": "assetA", "right_source": "assetA", "breath_available": true, "state": "available"}
        ],
        "shots": []
    })
}

fn restore_snapshot() -> SpeechSnapshot {
    serde_json::from_value(restore_snapshot_value()).expect("valid restore snapshot")
}

fn restore_timing_value() -> Value {
    json!({
        "snapshot_id": "idxR",
        "project_id": "p1",
        "revision_id": "v4",
        "current_revision_id": "v4",
        "rate": {"num": 25, "den": 1},
        "clips": [
            {
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": 60,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": 60,
                "sentences": []
            },
            {
                "id": "c2",
                "source_id": "assetA",
                "source_in_frame": 72,
                "source_out_frame": 120,
                "speed": 1.0,
                "timeline_start_frame": 60,
                "timeline_end_frame": 108,
                "sentences": []
            }
        ],
        "joins": [
            {
                "id": "j2",
                "timeline_frame": 60,
                "left_source_frame": 60,
                "right_source_frame": 72,
                "recoverable_source_start_frame": 60,
                "recoverable_source_end_frame": 72,
                "restore_speed": 1.0
            }
        ],
        "shots": []
    })
}

fn restore_timing() -> SpeechTimingSnapshot {
    serde_json::from_value(restore_timing_value()).expect("valid restore timing")
}

fn timing_with_restore(mutate: impl FnOnce(&mut Value)) -> SpeechTimingSnapshot {
    let mut value = restore_timing_value();
    mutate(&mut value);
    serde_json::from_value(value).expect("valid mutated restore timing")
}

fn restore_request(request_id: &str) -> Value {
    request_json(
        "idxR",
        request_id,
        json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath"}]),
    )
}

#[test]
fn restore_pause_records_join_mapping_restores_source_and_projects_other_layers() {
    let snapshot = restore_snapshot();
    let timing = restore_timing();
    let request = restore_request("restore-1");
    let plan = compile_ok(&request, &snapshot, &timing);

    assert_eq!(plan.parent_total_frames, 108);
    assert_eq!(plan.result_total_frames, 120);
    assert!(plan.remove_words.is_empty());
    assert!(plan.removed_timeline_ranges.is_empty());
    assert!(plan.project_range_operations().is_empty());

    assert_eq!(plan.join_records.len(), 1);
    let record = &plan.join_records[0];
    assert_eq!(record.parent_revision, "v4");
    assert_eq!(record.edit_index, 0);
    assert_eq!(record.join_id, "j2");
    assert_eq!(record.amount, RestorePauseAmount::OneBreath);
    assert_eq!(record.reason, SpeechSeamReason::RestorePause);
    assert_eq!(record.left_source, "assetA");
    assert_eq!(record.right_source, "assetA");
    assert_eq!(record.parent_timeline_frame, 60);
    assert_eq!(record.timeline_insert_frame, 60);
    assert_eq!(record.recoverable_source_range, SpeechFrameRange::new(60, 72));
    assert_eq!(record.restored_source_range, SpeechFrameRange::new(60, 72));
    assert_eq!(record.restored_timeline_range, SpeechFrameRange::new(60, 72));
    assert_eq!(record.restore_speed, 1.0);
    assert_eq!(record.restored_mapping.source_range, SpeechFrameRange::new(60, 72));
    assert_eq!(record.restored_mapping.timeline_range, SpeechFrameRange::new(60, 72));
    assert_eq!(record.restored_mapping.speed, 1.0);
    assert_eq!(record.new_seams.len(), 2);
    assert_eq!(record.new_seams[0].left_source, "assetA");
    assert_eq!(record.new_seams[0].right_source, "assetA");
    assert_eq!(record.new_seams[0].left_source_frame, 60);
    assert_eq!(record.new_seams[0].right_source_frame, 60);
    assert_eq!(record.new_seams[0].timeline_frame, 60);
    assert_eq!(record.new_seams[1].left_source, "assetA");
    assert_eq!(record.new_seams[1].right_source, "assetA");
    assert_eq!(record.new_seams[1].left_source_frame, 72);
    assert_eq!(record.new_seams[1].right_source_frame, 72);
    assert_eq!(record.new_seams[1].timeline_frame, 72);

    let projection = &plan.timeline_projection;
    assert_eq!(projection.parent_removed_ranges, Vec::new());
    assert_eq!(projection.inserted_segments.len(), 1);
    let inserted = &projection.inserted_segments[0];
    assert_eq!(inserted.edit_index, 0);
    assert_eq!(inserted.join_id, "j2");
    assert_eq!(inserted.source_id, "assetA");
    assert_eq!(inserted.source_range, SpeechFrameRange::new(60, 72));
    assert_eq!(inserted.parent_anchor_frame, 60);
    assert_eq!(inserted.result_timeline_range, SpeechFrameRange::new(60, 72));

    // Restored source [60,72) fills the gap between c1 end 60 and c2 start 72;
    // c1/c2 source ranges are not re-cut, only c2 shifts by real 12-frame duration.
    let c1 = &projection.clips[0];
    assert_eq!(c1.segments.len(), 1);
    assert_eq!(c1.segments[0].source_range, SpeechFrameRange::new(0, 60));
    assert_eq!(c1.segments[0].result_timeline_range, SpeechFrameRange::new(0, 60));
    let c2 = &projection.clips[1];
    assert_eq!(c2.segments.len(), 1);
    assert_eq!(c2.segments[0].source_range, SpeechFrameRange::new(72, 120));
    assert_eq!(c2.segments[0].result_timeline_range, SpeechFrameRange::new(72, 120));

    // Captions / overlays / music anchor shift after the restored seam.
    assert_eq!(
        projection.project_range(SpeechFrameRange::new(10, 20)),
        Some(SpeechFrameRange::new(10, 20))
    );
    assert_eq!(
        projection.project_range(SpeechFrameRange::new(70, 80)),
        Some(SpeechFrameRange::new(82, 92))
    );
    assert_eq!(
        projection.project_range(SpeechFrameRange::new(70, 90)),
        Some(SpeechFrameRange::new(82, 102))
    );
    assert_eq!(
        projection.project_range(SpeechFrameRange::new(50, 70)),
        Some(SpeechFrameRange::new(50, 82)),
        "interval spanning the restored seam expands by 12 frames"
    );
    assert_eq!(projection.project_point(70), Some(82));
    assert_eq!(projection.project_point(60), Some(72));
    let rate = Rate { num: 25, den: 1 };
    assert_eq!(projection.project_ms(rate, 2800), Some(3280));

    // Existing Project Edit cannot express restoration: explicit model gap error.
    let error = match plan.to_project_edit() {
        Err(error) => error,
        Ok(_) => panic!("project Edit must reject restore gap explicitly"),
    };
    assert_eq!(error.code, SpeechEditErrorCode::UnsupportedCompile);
    assert_eq!(error.path, "join_records");
    assert_eq!(error.context["join_records"], 1);
}

#[test]
fn restore_pause_rejects_missing_or_insufficient_recoverable_range() {
    let snapshot = restore_snapshot();
    let request = restore_request("restore-bad");

    let empty_range = timing_with_restore(|value| {
        value["joins"][0]["recoverable_source_start_frame"] = json!(72);
        value["joins"][0]["recoverable_source_end_frame"] = json!(72);
    });
    let error = assert_compile_error(
        &request,
        &snapshot,
        &empty_range,
        SpeechEditErrorCode::NoRecoverableRange,
        "$.edits[0].join",
    );
    assert_eq!(error.context["reason"], "empty_recoverable_range");

    let not_covering_right = timing_with_restore(|value| {
        value["joins"][0]["recoverable_source_end_frame"] = json!(70);
    });
    let error = assert_compile_error(
        &request,
        &snapshot,
        &not_covering_right,
        SpeechEditErrorCode::NoRecoverableRange,
        "$.edits[0].join",
    );
    assert_eq!(error.context["reason"], "recoverable_range_does_not_cover_gap");

    let not_covering_left = timing_with_restore(|value| {
        value["joins"][0]["recoverable_source_start_frame"] = json!(62);
    });
    assert_compile_error(
        &request,
        &snapshot,
        &not_covering_left,
        SpeechEditErrorCode::NoRecoverableRange,
        "$.edits[0].join",
    );

    let missing_join_timing = {
        let mut value = restore_timing_value();
        value["joins"].as_array_mut().unwrap().clear();
        serde_json::from_value(value).unwrap()
    };
    let error = assert_compile_error(
        &request,
        &snapshot,
        &missing_join_timing,
        SpeechEditErrorCode::MissingTiming,
        "$.edits[0].join",
    );
    assert_eq!(error.context["id"], "j2");

    // A snapshot whose join state disappeared or has no breath still fails via T29-A.
    let disappeared = {
        let mut value = restore_snapshot_value();
        value["joins"][0]["state"] = json!("disappeared");
        serde_json::from_value::<SpeechSnapshot>(value).unwrap()
    };
    assert_compile_error(
        &request,
        &disappeared,
        &restore_timing(),
        SpeechEditErrorCode::JoinDisappeared,
        "$.edits[0].join",
    );
    let no_breath = {
        let mut value = restore_snapshot_value();
        value["joins"][0]["breath_available"] = json!(false);
        serde_json::from_value::<SpeechSnapshot>(value).unwrap()
    };
    let error = assert_compile_error(
        &request,
        &no_breath,
        &restore_timing(),
        SpeechEditErrorCode::JoinNoBreath,
        "$.edits[0].join",
    );
    assert_eq!(error.context["breath_available"], false);
}

#[test]
fn restore_after_compiled_cut_recovers_exact_removed_source_without_recutting_other_clips() {
    // 1. Compile the T01-like cut that removes source [130,160) from c4.
    let base_snapshot = base_snapshot();
    let base_timing = base_timing();
    let cut_plan = compile_ok(&base_remove_request(), &base_snapshot, &base_timing);
    let seam = &cut_plan.seam_records[0];
    assert_eq!(seam.removed_source_range, SpeechFrameRange::new(130, 160));
    assert_eq!(seam.recoverable_source_range, SpeechFrameRange::new(130, 160));
    assert_eq!(seam.removed_timeline_range, SpeechFrameRange::new(30, 60));
    assert_eq!(seam.resulting_seam_timeline_frame, 30);

    // 2. Explicit post-cut snapshot/timing at v5 with the seam j_cut at timeline 30.
    let post_snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idx8-post",
        "project_id": "p1",
        "revision_id": "v5",
        "clips": [
            {"id": "c4", "sentences": []},
            {"id": "c4b", "sentences": []},
            {"id": "c9", "sentences": []}
        ],
        "joins": [
            {"id": "j_cut", "left_source": "assetA", "right_source": "assetA", "breath_available": true}
        ],
        "shots": []
    }))
    .unwrap();
    let post_timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idx8-post",
        "project_id": "p1",
        "revision_id": "v5",
        "current_revision_id": "v5",
        "clips": [
            {
                "id": "c4",
                "source_id": "assetA",
                "source_in_frame": 100,
                "source_out_frame": 130,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": 30,
                "sentences": []
            },
            {
                "id": "c4b",
                "source_id": "assetA",
                "source_in_frame": 160,
                "source_out_frame": 260,
                "speed": 1.0,
                "timeline_start_frame": 30,
                "timeline_end_frame": 130,
                "sentences": []
            },
            {
                "id": "c9",
                "source_id": "assetA",
                "source_in_frame": 100,
                "source_out_frame": 260,
                "speed": 1.0,
                "timeline_start_frame": 130,
                "timeline_end_frame": 290,
                "sentences": []
            }
        ],
        "joins": [{
            "id": "j_cut",
            "timeline_frame": seam.resulting_seam_timeline_frame,
            "left_source_frame": seam.removed_source_range.start_frame,
            "right_source_frame": seam.removed_source_range.end_frame,
            "recoverable_source_start_frame": seam.recoverable_source_range.start_frame,
            "recoverable_source_end_frame": seam.recoverable_source_range.end_frame,
            "restore_speed": cut_plan.remove_words[0].speed
        }],
        "shots": []
    }))
    .unwrap();
    let post_request = request_json(
        "idx8-post",
        "restore-cut",
        json!([{"op": "restore_pause", "join": "j_cut", "amount": "one_breath"}]),
    );
    // request_json fixes expected_revision v4; point it at v5 explicitly.
    let mut post_request = post_request;
    post_request["expected_revision"] = json!("v5");
    let restore_plan = compile_ok(&post_request, &post_snapshot, &post_timing);

    // 3. Exact source segment is restored; result timeline returns to 320 frames.
    assert_eq!(restore_plan.parent_total_frames, 290);
    assert_eq!(restore_plan.result_total_frames, 320);
    let record = &restore_plan.join_records[0];
    assert_eq!(
        record.restored_source_range,
        seam.recoverable_source_range,
        "restore must recover the exact source range removed by the compiled cut"
    );
    assert_eq!(record.restored_timeline_range, seam.removed_timeline_range);
    let projection = &restore_plan.timeline_projection;
    assert_eq!(projection.inserted_segments.len(), 1);
    assert_eq!(
        projection.inserted_segments[0].source_range,
        SpeechFrameRange::new(130, 160)
    );
    assert_eq!(
        projection.inserted_segments[0].result_timeline_range,
        SpeechFrameRange::new(30, 60)
    );
    // c4b and c9 source ranges are unchanged (no re-cut), only shifted back by 30.
    assert_eq!(
        projection.clips[1].segments[0].source_range,
        SpeechFrameRange::new(160, 260)
    );
    assert_eq!(
        projection.clips[1].segments[0].result_timeline_range,
        SpeechFrameRange::new(60, 160)
    );
    assert_eq!(
        projection.clips[2].segments[0].source_range,
        SpeechFrameRange::new(100, 260)
    );
    assert_eq!(
        projection.clips[2].segments[0].result_timeline_range,
        SpeechFrameRange::new(160, 320),
        "later clip returns to its original timeline position"
    );
}

#[test]
fn request_id_ledger_is_idempotent_replays_and_rejects_same_id_different_content() {
    let snapshot = base_snapshot();
    let timing = base_timing();
    let request = base_remove_request();
    let input = SpeechCompileInput::new(&snapshot, &timing);
    let mut ledger = SpeechCompileLedger::new();

    let first = compile_speech_request_value(&request, &input, &mut ledger)
        .expect("first submission succeeds");
    assert!(!first.replayed);
    assert_eq!(first.plan.request_id, "edit-42");
    assert_eq!(ledger.submission_count(), 1);
    let stored_plan = ledger.plan_for("edit-42").cloned().expect("plan recorded");
    assert_eq!(stored_plan, first.plan);

    // Same request_id + same content -> replay, no second submission.
    let replay = compile_speech_request_value(&request, &input, &mut ledger)
        .expect("replay succeeds");
    assert!(replay.replayed);
    assert_eq!(replay.plan, first.plan);
    assert_eq!(ledger.submission_count(), 1);

    // Reordered JSON object keys still canonicalize to the same request content.
    let reordered = json!({
        "edits": request["edits"].clone(),
        "request_id": "edit-42",
        "index_snapshot": "idx8",
        "expected_revision": "v4",
        "project_id": "p1",
        "schema": SPEECH_EDIT_SCHEMA_V1
    });
    let reordered_replay = compile_speech_request_value(&reordered, &input, &mut ledger)
        .expect("reordered same content replays");
    assert!(reordered_replay.replayed);
    assert_eq!(reordered_replay.plan, first.plan);
    assert_eq!(ledger.submission_count(), 1);

    // Same request_id + different content -> structured conflict, no mutation.
    let mut different = base_remove_request();
    different["edits"] = json!([
        {"op": "remove_words", "clip": "c4", "first": "w31", "last_inclusive": "w32"}
    ]);
    let before = different.clone();
    let error = compile_speech_request_value(&different, &input, &mut ledger)
        .expect_err("same request_id with different content must reject");
    assert_eq!(error.code, SpeechEditErrorCode::RequestIdConflict);
    assert_eq!(error.path, "$.request_id");
    assert_eq!(error.context["request_id"], "edit-42");
    assert_eq!(different, before);
    assert_eq!(ledger.submission_count(), 1);
    assert_eq!(ledger.plan_for("edit-42"), Some(&first.plan));

    // Replay after project advances (timing now stale) returns recorded result once.
    let stale_after_advance = timing_with(|value| value["current_revision_id"] = json!("v5"));
    let replay_after_advance = compile_speech_request_value(
        &request,
        &SpeechCompileInput::new(&snapshot, &stale_after_advance),
        &mut ledger,
    )
    .expect("recorded request replay must not fail on newer project head");
    assert!(replay_after_advance.replayed);
    assert_eq!(replay_after_advance.plan, first.plan);
    assert_eq!(ledger.submission_count(), 1);

    // A fresh request ID with stale timing must still reject and add no entry.
    let mut fresh = base_remove_request();
    fresh["request_id"] = json!("edit-43");
    let error = compile_speech_request_value(
        &fresh,
        &SpeechCompileInput::new(&snapshot, &stale_after_advance),
        &mut ledger,
    )
    .expect_err("new request with stale timing rejects");
    assert_eq!(error.code, SpeechEditErrorCode::StaleSnapshot);
    assert_eq!(ledger.submission_count(), 1);
    assert_eq!(ledger.plan_for("edit-42"), Some(&first.plan));
}

#[test]
fn invalid_batch_is_atomic_and_preserves_previously_recorded_plan() {
    let snapshot = base_snapshot();
    let timing = base_timing();
    let good_request = base_remove_request();
    let input = SpeechCompileInput::new(&snapshot, &timing);
    let mut ledger = SpeechCompileLedger::new();
    let recorded = compile_speech_request_value(&good_request, &input, &mut ledger)
        .expect("initial valid plan");
    let stored = ledger.plan_for("edit-42").cloned().unwrap();

    // First edit is valid, second edit fails timing/lock validation: whole batch rejected.
    let mut batch = base_request(json!([
        {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w38"},
        {"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot7"}
    ]));
    batch["request_id"] = json!("edit-44");
    let timing_missing_shot = timing_with(|value| value["shots"].as_array_mut().unwrap().clear());
    let before_batch = batch.clone();
    let before_timing = timing_missing_shot.clone();
    let error = compile_speech_request_value(
        &batch,
        &SpeechCompileInput::new(&snapshot, &timing_missing_shot),
        &mut ledger,
    )
    .expect_err("second edit invalid rejects whole batch");
    assert_eq!(error.code, SpeechEditErrorCode::MissingTiming);
    assert_eq!(error.path, "$.edits[1].shot");
    assert_eq!(batch, before_batch);
    assert_eq!(timing_missing_shot, before_timing);
    assert_eq!(ledger.submission_count(), 1, "invalid batch records nothing");
    assert_eq!(ledger.plan_for("edit-42"), Some(&stored));
    assert_eq!(ledger.plan_for("edit-44"), None);
    assert_eq!(recorded.plan, stored);

    // Parse-level/unknown-field rejection also leaves ledger unchanged.
    let mut low_level = base_remove_request();
    low_level["request_id"] = json!("edit-45");
    low_level["start_frame"] = json!(10);
    let error = compile_speech_request_value(&low_level, &input, &mut ledger)
        .expect_err("manual frame field rejected");
    assert_eq!(error.code, SpeechEditErrorCode::UnknownField);
    assert_eq!(error.path, "$.start_frame");
    assert_eq!(ledger.submission_count(), 1);
    assert_eq!(ledger.plan_for("edit-45"), None);

    // Direct pure compile agrees with ledger compile and rejects without output.
    let parsed = parse_speech_request_value(&good_request).expect("parsed");
    let pure_plan = compile_speech_request(&parsed, &input).expect("pure compile");
    assert_eq!(pure_plan, stored);
}

// ---------------------------------------------------------------------------
// T29-B rework regression tests (review findings)
// ---------------------------------------------------------------------------

fn single_clip_margin_fixture(
    snapshot_id: &str,
    clip_len: i64,
    words: &[(&str, i64, i64)],
) -> (SpeechSnapshot, SpeechTimingSnapshot) {
    let snapshot_words: Vec<Value> = words
        .iter()
        .map(|(id, _, _)| json!({"id": id}))
        .collect();
    let timing_words: Vec<Value> = words
        .iter()
        .map(|(id, source_start, source_end)| {
            word_json(
                id,
                *source_start,
                *source_end,
                *source_start,
                *source_end,
            )
        })
        .collect();
    let snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": snapshot_id,
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [{
            "id": "c1",
            "sentences": [{"id": "s1", "words": snapshot_words}]
        }],
        "shots": []
    }))
    .expect("valid margin snapshot");
    let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": snapshot_id,
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [{
            "id": "c1",
            "source_id": "assetA",
            "source_in_frame": 0,
            "source_out_frame": clip_len,
            "speed": 1.0,
            "timeline_start_frame": 0,
            "timeline_end_frame": clip_len,
            "sentences": [{"id": "s1", "words": timing_words}]
        }],
        "shots": []
    }))
    .expect("valid margin timing");
    (snapshot, timing)
}

fn restore_gap_fixture(gap: i64, speed: f32) -> (SpeechSnapshot, SpeechTimingSnapshot) {
    let snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxSpeedR",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {"id": "c1", "sentences": []},
            {"id": "c2", "sentences": []}
        ],
        "joins": [{
            "id": "j2",
            "left_source": "assetA",
            "right_source": "assetA",
            "breath_available": true,
            "state": "available"
        }],
        "shots": []
    }))
    .expect("valid speed snapshot");
    let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxSpeedR",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": 30,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": 30,
                "sentences": []
            },
            {
                "id": "c2",
                "source_id": "assetA",
                "source_in_frame": 30 + gap,
                "source_out_frame": 60 + gap,
                "speed": 1.0,
                "timeline_start_frame": 30,
                "timeline_end_frame": 60,
                "sentences": []
            }
        ],
        "joins": [{
            "id": "j2",
            "timeline_frame": 30,
            "left_source_frame": 30,
            "right_source_frame": 30 + gap,
            "recoverable_source_start_frame": 30,
            "recoverable_source_end_frame": 30 + gap,
            "restore_speed": speed
        }],
        "shots": []
    }))
    .expect("valid speed timing");
    (snapshot, timing)
}

fn projection_from_spans(span_maps: Vec<SpeechSpanMap>) -> SpeechTimelineProjection {
    let parent_total_frames = span_maps
        .iter()
        .map(|span| span.parent_range.end_frame)
        .max()
        .unwrap_or(0);
    let result_total_frames = span_maps
        .iter()
        .map(|span| span.result_range.end_frame)
        .max()
        .unwrap_or(0);
    SpeechTimelineProjection {
        parent_total_frames,
        result_total_frames,
        parent_removed_ranges: Vec::new(),
        span_maps,
        inserted_segments: Vec::new(),
        clips: Vec::new(),
    }
}

fn project_plan_fixture(revision_id: Uuid) -> (Project, Revision) {
    let rate = Rate { num: 25, den: 1 };
    let asset_id = Uuid::new_v4();
    let asset = Asset {
        id: asset_id,
        name: "a1".into(),
        extension: "mov".into(),
        width: 1920,
        height: 1080,
        frames: 10_000,
        has_audio: false,
        cuts: Vec::new(),
        samples: Vec::new(),
        external_path: None,
        workspace_rel: None,
    };
    let clip = Clip {
        id: Uuid::new_v4(),
        asset_id,
        in_frame: 0,
        out_frame: 320,
        start_frame: 0,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: 0.0,
        transition_in: None,
    };
    let revision = Revision {
        id: revision_id,
        number: 1,
        parent: None,
        actor: "test".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![clip],
        rate,
        width: 1920,
        height: 1080,
        frames: 320,
        focus_frame: 0,
        mix: Default::default(),
        overlays: Vec::new(),
        captions: Vec::new(),
    };
    let project = Project {
        id: Uuid::new_v4(),
        name: "speech-compile".into(),
        created_at: 0,
        rate: Some(rate),
        assets: vec![asset],
        revisions: vec![revision.clone()],
        current: Some(revision.id),
        previews: BTreeMap::new(),
        preview_tasks: BTreeMap::new(),
        timings: BTreeMap::new(),
        turns: Vec::new(),
        artwork: Vec::new(),
        covers: Vec::new(),
        sounds: Vec::new(),
        workspace_dir: None,
        workspace_files: Vec::new(),
        workspace_issues: Vec::new(),
    };
    (project, revision)
}

#[test]
fn extreme_restore_gap_and_projection_overflow_are_structured_without_panic() {
    // Geometry-valid restore gap of i64::MAX - 2 source frames: duration
    // conversion overflows and must reject as InvalidTiming, not panic.
    let gap_snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxOverflow",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {"id": "c1", "sentences": []},
            {"id": "c2", "sentences": []}
        ],
        "joins": [{
            "id": "j2",
            "left_source": "assetA",
            "right_source": "assetA",
            "breath_available": true,
            "state": "available"
        }],
        "shots": []
    }))
    .unwrap();
    let gap_timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxOverflow",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": 1,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": 1,
                "sentences": []
            },
            {
                "id": "c2",
                "source_id": "assetA",
                "source_in_frame": i64::MAX - 1,
                "source_out_frame": i64::MAX,
                "speed": 1.0,
                "timeline_start_frame": 1,
                "timeline_end_frame": 2,
                "sentences": []
            }
        ],
        "joins": [{
            "id": "j2",
            "timeline_frame": 1,
            "left_source_frame": 1,
            "right_source_frame": i64::MAX - 1,
            "recoverable_source_start_frame": 1,
            "recoverable_source_end_frame": i64::MAX - 1,
            "restore_speed": 1.0
        }],
        "shots": []
    }))
    .unwrap();
    let gap_request = request_json(
        "idxOverflow",
        "overflow-gap",
        json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath"}]),
    );
    let error = assert_compile_error(
        &gap_request,
        &gap_snapshot,
        &gap_timing,
        SpeechEditErrorCode::InvalidTiming,
        "$.edits[0].join",
    );
    assert_eq!(error.context["reason"], "restore_duration_overflow");

    // Geometry-valid insertion into a timeline already at i64::MAX: result span
    // arithmetic overflows in projection and must fail checked.
    let projection_snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxProjOverflow",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {"id": "c1", "sentences": []},
            {"id": "c2", "sentences": []}
        ],
        "joins": [{
            "id": "j2",
            "left_source": "assetA",
            "right_source": "assetA",
            "breath_available": true,
            "state": "available"
        }],
        "shots": []
    }))
    .unwrap();
    let projection_timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxProjOverflow",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": i64::MAX - 2,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": i64::MAX - 2,
                "sentences": []
            },
            {
                "id": "c2",
                "source_id": "assetA",
                "source_in_frame": i64::MAX - 1,
                "source_out_frame": i64::MAX,
                "speed": 0.5,
                "timeline_start_frame": i64::MAX - 2,
                "timeline_end_frame": i64::MAX,
                "sentences": []
            }
        ],
        "joins": [{
            "id": "j2",
            "timeline_frame": i64::MAX - 2,
            "left_source_frame": i64::MAX - 2,
            "right_source_frame": i64::MAX - 1,
            "recoverable_source_start_frame": i64::MAX - 2,
            "recoverable_source_end_frame": i64::MAX - 1,
            "restore_speed": 1.0
        }],
        "shots": []
    }))
    .unwrap();
    let projection_request = request_json(
        "idxProjOverflow",
        "overflow-projection",
        json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath"}]),
    );
    let error = assert_compile_error(
        &projection_request,
        &projection_snapshot,
        &projection_timing,
        SpeechEditErrorCode::InvalidTiming,
        "timing.joins",
    );
    assert_eq!(error.context["reason"], "result_timeline_overflow");

    // Extreme clip source/speed, word coordinate and join coordinate all reject
    // atomically without panicking.
    let extreme_clip = timing_with(|value| {
        value["clips"][0]["source_out_frame"] = json!(i64::MAX);
        value["clips"][0]["speed"] = json!(0.5);
    });
    let error = assert_compile_error(
        &base_remove_request(),
        &base_snapshot(),
        &extreme_clip,
        SpeechEditErrorCode::InvalidTiming,
        "timing.clips[0].timeline_end_frame",
    );
    assert_eq!(error.context["reason"], "clip_duration_overflow");

    let extreme_word = timing_with(|value| {
        value["clips"][0]["sentences"][0]["words"][0]["source_start_frame"] = json!(i64::MIN);
    });
    assert_compile_error(
        &base_remove_request(),
        &base_snapshot(),
        &extreme_word,
        SpeechEditErrorCode::InvalidTiming,
        "timing.clips[0].sentences[0].words[0].source_start_frame",
    );

    let extreme_join =
        timing_with_restore(|value| value["joins"][0]["timeline_frame"] = json!(i64::MAX));
    let error = assert_compile_error(
        &restore_request("extreme-join-coordinate"),
        &restore_snapshot(),
        &extreme_join,
        SpeechEditErrorCode::InvalidTiming,
        "$.edits[0].join",
    );
    assert_eq!(error.context["reason"], "join_timeline_out_of_range");

    // Public projection helpers accept extreme query ranges without panicking
    // or producing out-of-bounds/wrapped mappings.
    let extreme_range = SpeechFrameRange::new(i64::MIN, i64::MAX);
    assert_eq!(extreme_range.checked_len(), None);
    assert_eq!(extreme_range.len(), i64::MAX);
    let plan = compile_ok(&base_remove_request(), &base_snapshot(), &base_timing());
    let projection = &plan.timeline_projection;
    let pieces = projection.project_ranges(extreme_range);
    assert!(!pieces.is_empty());
    for piece in pieces {
        assert!(piece.start_frame >= 0);
        assert!(piece.end_frame <= plan.result_total_frames);
        assert!(piece.start_frame < piece.end_frame);
    }
    assert!(projection.project_range(extreme_range).is_some());
    assert_eq!(projection.project_point(i64::MAX), None);
    assert_eq!(
        projection.project_ms(Rate { num: 25, den: 1 }, u32::MAX),
        None
    );
}

#[test]
fn adjacent_and_cross_clip_merges_that_erase_last_margin_reject_atomically() {
    let (snapshot, timing) =
        single_clip_margin_fixture("idxAdjFull", 10, &[("w1", 0, 5), ("w2", 5, 10)]);
    let full_request = request_json(
        "idxAdjFull",
        "adj-full",
        json!([
            {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"},
            {"op": "remove_words", "clip": "c1", "first": "w2", "last_inclusive": "w2"}
        ]),
    );
    let error = assert_compile_error(
        &full_request,
        &snapshot,
        &timing,
        SpeechEditErrorCode::NoSourceMargin,
        "$.edits[1].clip",
    );
    assert_eq!(error.context["reason"], "no_source_frames_remaining");
    assert_eq!(error.context["remaining_source_frames"], 0);
    assert_eq!(error.context["remaining_total_frames"], 0);
    assert_eq!(error.context["triggering_edit"], 1);
    assert_eq!(error.context["whole_timeline_removed"], true);

    // Partial adjacent deletion leaving a positive margin compiles and projects.
    let (partial_snapshot, partial_timing) =
        single_clip_margin_fixture("idxAdjPartial", 10, &[("w1", 0, 2), ("w2", 2, 4)]);
    let partial_request = request_json(
        "idxAdjPartial",
        "adj-partial",
        json!([
            {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"},
            {"op": "remove_words", "clip": "c1", "first": "w2", "last_inclusive": "w2"}
        ]),
    );
    let plan = compile_ok(&partial_request, &partial_snapshot, &partial_timing);
    assert_eq!(
        plan.removed_timeline_ranges,
        vec![SpeechFrameRange::new(0, 4)]
    );
    assert_eq!(plan.result_total_frames, 6);
    let segments = &plan.timeline_projection.clips[0].segments;
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0].source_range, SpeechFrameRange::new(4, 10));
    assert_eq!(
        segments[0].result_timeline_range,
        SpeechFrameRange::new(0, 6)
    );
    assert!(plan.to_project_edit().is_ok());

    // Cross-clip fixture: two 10-frame clips, each with two 5-frame words.
    let cross_snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxCross",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {"id": "c1", "sentences": [{"id": "s1", "words": [{"id": "w1"}, {"id": "w2"}]}]},
            {"id": "c2", "sentences": [{"id": "s2", "words": [{"id": "w3"}, {"id": "w4"}]}]}
        ],
        "shots": []
    }))
    .unwrap();
    let cross_timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxCross",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": 10,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": 10,
                "sentences": [{"id": "s1", "words": [
                    word_json("w1", 0, 5, 0, 5),
                    word_json("w2", 5, 10, 5, 10)
                ]}]
            },
            {
                "id": "c2",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": 10,
                "speed": 1.0,
                "timeline_start_frame": 10,
                "timeline_end_frame": 20,
                "sentences": [{"id": "s2", "words": [
                    word_json("w3", 0, 5, 10, 15),
                    word_json("w4", 5, 10, 15, 20)
                ]}]
            }
        ],
        "shots": []
    }))
    .unwrap();
    let cross_all_request = request_json(
        "idxCross",
        "cross-all",
        json!([
            {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"},
            {"op": "remove_words", "clip": "c1", "first": "w2", "last_inclusive": "w2"},
            {"op": "remove_words", "clip": "c2", "first": "w3", "last_inclusive": "w3"},
            {"op": "remove_words", "clip": "c2", "first": "w4", "last_inclusive": "w4"}
        ]),
    );
    let error = assert_compile_error(
        &cross_all_request,
        &cross_snapshot,
        &cross_timing,
        SpeechEditErrorCode::NoSourceMargin,
        "$.edits[3].clip",
    );
    assert_eq!(error.context["clip"], "c2");
    assert_eq!(error.context["whole_timeline_removed"], true);
    assert_eq!(error.context["remaining_total_frames"], 0);

    // Emptying only one clip while another survives also fails, pointing at that clip's last edit.
    let cross_one_request = request_json(
        "idxCross",
        "cross-one",
        json!([
            {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"},
            {"op": "remove_words", "clip": "c1", "first": "w2", "last_inclusive": "w2"},
            {"op": "remove_words", "clip": "c2", "first": "w3", "last_inclusive": "w3"}
        ]),
    );
    let error = assert_compile_error(
        &cross_one_request,
        &cross_snapshot,
        &cross_timing,
        SpeechEditErrorCode::NoSourceMargin,
        "$.edits[1].clip",
    );
    assert_eq!(error.context["clip"], "c1");
    assert_eq!(error.context["whole_timeline_removed"], false);
    assert_eq!(error.context["remaining_total_frames"], 5);

    // A previously recorded ledger entry is untouched by the rejected batch.
    let input = SpeechCompileInput::new(&snapshot, &timing);
    let mut ledger = SpeechCompileLedger::new();
    let good_request = request_json(
        "idxAdjFull",
        "adj-good",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let good_value = parse_speech_request_value(&good_request).expect("parsed good request");
    let good = ledger
        .compile_and_record(&good_value, &input)
        .expect("single half-clip removal still valid");
    let stored = ledger.plan_for("adj-good").cloned().expect("stored plan");
    let bad_value = parse_speech_request_value(&full_request).expect("parsed bad request");
    let error = ledger
        .compile_and_record(&bad_value, &input)
        .expect_err("merged full deletion must reject");
    assert_eq!(error.code, SpeechEditErrorCode::NoSourceMargin);
    assert_eq!(error.path, "$.edits[1].clip");
    assert_eq!(ledger.submission_count(), 1);
    assert_eq!(ledger.plan_for("adj-good"), Some(&stored));
    assert_eq!(ledger.plan_for("adj-full"), None);
    assert_eq!(good.plan, stored);
}

#[test]
fn restore_pause_speed_uses_project_rounding_for_fractional_speeds() {
    // 1.1x f32 with 11 source frames rounds to 10 timeline frames and back to 11.
    let (snapshot, timing) = restore_gap_fixture(11, 1.1);
    let request = request_json(
        "idxSpeedR",
        "restore-speed-1.1",
        json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath"}]),
    );
    let plan = compile_ok(&request, &snapshot, &timing);
    let record = &plan.join_records[0];
    assert_eq!(record.restored_source_range, SpeechFrameRange::new(30, 41));
    assert_eq!(record.restored_timeline_range, SpeechFrameRange::new(30, 40));
    assert_eq!(record.restored_timeline_range.len(), 10);
    assert_eq!(plan.parent_total_frames, 60);
    assert_eq!(plan.result_total_frames, 70);
    let duration = record.restored_timeline_range.len();
    assert_eq!(
        ((duration as f64) * f64::from(1.1_f32)).round() as i64,
        11,
        "project required_source_frames reverse mapping must recover 11 source frames"
    );

    // Valid round-trip combinations across min/max speed, fractional speeds,
    // even and odd source gap lengths.
    for (gap, speed, expected_duration) in [
        (3i64, 0.25f32, 12i64),
        (12, 4.0, 3),
        (11, 1.1, 10),
        (6, 1.2, 5),
        (13, 1.3, 10),
        (9, 0.9, 10),
        (10, 2.0, 5),
    ] {
        let (snapshot, timing) = restore_gap_fixture(gap, speed);
        let request = request_json(
            "idxSpeedR",
            "restore-speed-valid",
            json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath"}]),
        );
        let plan = compile_ok(&request, &snapshot, &timing);
        let record = &plan.join_records[0];
        assert_eq!(
            record.restored_source_range,
            SpeechFrameRange::new(30, 30 + gap),
            "gap={gap} speed={speed}"
        );
        assert_eq!(
            record.restored_timeline_range,
            SpeechFrameRange::new(30, 30 + expected_duration),
            "gap={gap} speed={speed}"
        );
        assert_eq!(record.restored_timeline_range.len(), expected_duration);
        assert_eq!(plan.result_total_frames, 60 + expected_duration);
        assert_eq!(
            ((expected_duration as f64) * f64::from(speed)).round() as i64,
            gap,
            "reverse project mapping must equal source frames for gap={gap} speed={speed}"
        );
    }

    // Non-integral round trips under fractional speeds reject.
    for (gap, speed) in [(1i64, 1.5f32), (12, 2.5), (9, 2.0), (1, 4.0)] {
        let (snapshot, timing) = restore_gap_fixture(gap, speed);
        let request = request_json(
            "idxSpeedR",
            "restore-speed-reject",
            json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath"}]),
        );
        let error = assert_compile_error(
            &request,
            &snapshot,
            &timing,
            SpeechEditErrorCode::NonIntegralFrame,
            "$.edits[0].join",
        );
        assert_eq!(error.context["boundary"], "restore_duration");
        assert_eq!(error.context["source_frames"], gap);
        assert_eq!(error.context["speed"], speed as f64);
    }

    // Boundary/edge invalid speeds remain InvalidSpeed (including NaN/inf).
    let (snapshot, mut timing) = restore_gap_fixture(11, 1.0);
    let request_value = request_json(
        "idxSpeedR",
        "restore-speed-edge",
        json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath"}]),
    );
    let parsed = parse_speech_request_value(&request_value).expect("parsed edge request");
    for bad_speed in [
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        0.2499,
        4.0001,
    ] {
        timing.joins[0].restore_speed = bad_speed;
        let mut ledger = SpeechCompileLedger::new();
        let error = ledger
            .compile_and_record(&parsed, &SpeechCompileInput::new(&snapshot, &timing))
            .expect_err("invalid restore speed must reject");
        assert_eq!(
            error.code,
            SpeechEditErrorCode::InvalidSpeed,
            "speed={bad_speed}"
        );
        assert_eq!(error.path, "$.edits[0].join");
        assert_eq!(error.context["kind"], "join");
        assert_eq!(error.context["id"], "j2");
        assert_eq!(error.context["reason"], "invalid_restore_speed");
        assert_eq!(ledger.submission_count(), 0);
    }
}

#[test]
fn restore_pause_join_geometry_must_match_adjacent_main_track_clips() {
    let snapshot = restore_snapshot();

    // Join in the middle of c1 (timeline 30) — previously accepted and duplicated source.
    let middle = timing_with_restore(|value| {
        value["joins"][0]["timeline_frame"] = json!(30);
        value["joins"][0]["left_source_frame"] = json!(30);
        value["joins"][0]["right_source_frame"] = json!(40);
        value["joins"][0]["recoverable_source_start_frame"] = json!(0);
        value["joins"][0]["recoverable_source_end_frame"] = json!(60);
    });
    let error = assert_compile_error(
        &restore_request("join-middle"),
        &snapshot,
        &middle,
        SpeechEditErrorCode::InvalidTiming,
        "$.edits[0].join",
    );
    assert_eq!(error.context["reason"], "join_not_at_clip_boundary");

    // Left source boundary disagreeing with c1.source_out_frame = 60.
    let left_boundary = timing_with_restore(|value| {
        value["joins"][0]["left_source_frame"] = json!(59);
        value["joins"][0]["recoverable_source_start_frame"] = json!(59);
    });
    let error = assert_compile_error(
        &restore_request("join-left-boundary"),
        &snapshot,
        &left_boundary,
        SpeechEditErrorCode::InvalidTiming,
        "$.edits[0].join",
    );
    assert_eq!(error.context["reason"], "join_left_source_boundary_mismatch");
    assert_eq!(error.context["clip"], "c1");
    assert_eq!(error.context["join_left_source_frame"], 59);
    assert_eq!(error.context["clip_source_out_frame"], 60);

    // Right source boundary disagreeing with c2.source_in_frame = 72.
    let right_boundary = timing_with_restore(|value| {
        value["joins"][0]["right_source_frame"] = json!(73);
        value["joins"][0]["recoverable_source_end_frame"] = json!(73);
    });
    let error = assert_compile_error(
        &restore_request("join-right-boundary"),
        &snapshot,
        &right_boundary,
        SpeechEditErrorCode::InvalidTiming,
        "$.edits[0].join",
    );
    assert_eq!(error.context["reason"], "join_right_source_boundary_mismatch");
    assert_eq!(error.context["clip"], "c2");
    assert_eq!(error.context["join_right_source_frame"], 73);
    assert_eq!(error.context["clip_source_in_frame"], 72);

    // Source ID mismatch on either side.
    let left_source = timing_with_restore(|value| {
        value["clips"][0]["source_id"] = json!("assetB");
    });
    let error = assert_compile_error(
        &restore_request("join-left-source"),
        &snapshot,
        &left_source,
        SpeechEditErrorCode::JoinSourceMismatch,
        "$.edits[0].join",
    );
    assert_eq!(error.context["reason"], "join_left_source_id_mismatch");
    assert_eq!(error.context["clip"], "c1");
    assert_eq!(error.context["expected_source"], "assetA");
    assert_eq!(error.context["actual_source"], "assetB");

    let right_source = timing_with_restore(|value| {
        value["clips"][1]["source_id"] = json!("assetB");
    });
    let error = assert_compile_error(
        &restore_request("join-right-source"),
        &snapshot,
        &right_source,
        SpeechEditErrorCode::JoinSourceMismatch,
        "$.edits[0].join",
    );
    assert_eq!(error.context["reason"], "join_right_source_id_mismatch");
    assert_eq!(error.context["clip"], "c2");
    assert_eq!(error.context["expected_source"], "assetA");
    assert_eq!(error.context["actual_source"], "assetB");

    // Timeline start (no left clip) and end (no right clip) are rejected.
    let at_start =
        timing_with_restore(|value| value["joins"][0]["timeline_frame"] = json!(0));
    let error = assert_compile_error(
        &restore_request("join-start"),
        &snapshot,
        &at_start,
        SpeechEditErrorCode::InvalidTiming,
        "$.edits[0].join",
    );
    assert_eq!(error.context["reason"], "join_missing_left_clip");
    assert_eq!(error.context["has_left_clip"], false);
    assert_eq!(error.context["has_right_clip"], true);

    let at_end =
        timing_with_restore(|value| value["joins"][0]["timeline_frame"] = json!(108));
    let error = assert_compile_error(
        &restore_request("join-end"),
        &snapshot,
        &at_end,
        SpeechEditErrorCode::InvalidTiming,
        "$.edits[0].join",
    );
    assert_eq!(error.context["reason"], "join_missing_right_clip");
    assert_eq!(error.context["has_left_clip"], true);
    assert_eq!(error.context["has_right_clip"], false);
}

#[test]
fn multiple_joins_and_remove_in_one_batch_validate_parent_geometry_and_project() {
    let snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxMulti",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {"id": "c1", "sentences": [{"id": "s1", "words": [{"id": "w1"}]}]},
            {"id": "c2", "sentences": []},
            {"id": "c3", "sentences": []}
        ],
        "joins": [
            {"id": "j1", "left_source": "assetA", "right_source": "assetA", "breath_available": true},
            {"id": "j2", "left_source": "assetA", "right_source": "assetA", "breath_available": true}
        ],
        "shots": []
    }))
    .unwrap();
    let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxMulti",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": 20,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": 20,
                "sentences": [{"id": "s1", "words": [word_json("w1", 5, 10, 5, 10)]}]
            },
            {
                "id": "c2",
                "source_id": "assetA",
                "source_in_frame": 30,
                "source_out_frame": 50,
                "speed": 1.0,
                "timeline_start_frame": 20,
                "timeline_end_frame": 40,
                "sentences": []
            },
            {
                "id": "c3",
                "source_id": "assetA",
                "source_in_frame": 60,
                "source_out_frame": 80,
                "speed": 1.0,
                "timeline_start_frame": 40,
                "timeline_end_frame": 60,
                "sentences": []
            }
        ],
        "joins": [
            {
                "id": "j1",
                "timeline_frame": 20,
                "left_source_frame": 20,
                "right_source_frame": 30,
                "recoverable_source_start_frame": 20,
                "recoverable_source_end_frame": 30,
                "restore_speed": 1.0
            },
            {
                "id": "j2",
                "timeline_frame": 40,
                "left_source_frame": 50,
                "right_source_frame": 60,
                "recoverable_source_start_frame": 50,
                "recoverable_source_end_frame": 60,
                "restore_speed": 1.0
            }
        ],
        "shots": []
    }))
    .unwrap();
    let request = request_json(
        "idxMulti",
        "multi-join-remove",
        json!([
            {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"},
            {"op": "restore_pause", "join": "j1", "amount": "one_breath"},
            {"op": "restore_pause", "join": "j2", "amount": "one_breath"}
        ]),
    );
    let plan = compile_ok(&request, &snapshot, &timing);
    assert_eq!(plan.parent_total_frames, 60);
    assert_eq!(plan.result_total_frames, 75);
    assert_eq!(
        plan.removed_timeline_ranges,
        vec![SpeechFrameRange::new(5, 10)]
    );
    assert_eq!(plan.join_records.len(), 2);
    assert_eq!(plan.join_records[0].join_id, "j1");
    assert_eq!(plan.join_records[0].parent_timeline_frame, 20);
    assert_eq!(
        plan.join_records[0].restored_timeline_range,
        SpeechFrameRange::new(15, 25)
    );
    assert_eq!(plan.join_records[1].join_id, "j2");
    assert_eq!(plan.join_records[1].parent_timeline_frame, 40);
    assert_eq!(
        plan.join_records[1].restored_timeline_range,
        SpeechFrameRange::new(45, 55)
    );
    assert_eq!(plan.timeline_projection.inserted_segments.len(), 2);

    // Invalid geometry on the second join reports that edit's path and writes nothing.
    let mut bad_timing = timing.clone();
    bad_timing.joins[1].left_source_frame = 49;
    bad_timing.joins[1].recoverable_source_start_frame = 49;
    let error = assert_compile_error(
        &request,
        &snapshot,
        &bad_timing,
        SpeechEditErrorCode::InvalidTiming,
        "$.edits[2].join",
    );
    assert_eq!(error.context["reason"], "join_left_source_boundary_mismatch");
    assert_eq!(error.context["clip"], "c2");
}

#[test]
fn project_ms_preserves_intra_frame_remainder_and_handles_extremes() {
    let rate25 = Rate { num: 25, den: 1 };
    let ntsc = Rate {
        num: 30000,
        den: 1001,
    };

    // 30-frame insertion at parent 0: 1000ms at 30000/1001 must become 2001,
    // preserving the 32ms remainder within parent frame 29 (previously 1969).
    let shifted = projection_from_spans(vec![SpeechSpanMap {
        parent_range: SpeechFrameRange::new(0, 1000),
        result_range: SpeechFrameRange::new(30, 1030),
    }]);
    assert_eq!(shifted.project_ms(ntsc, 1000), Some(2001));

    // Identity projection preserves at_ms for representable values at 25fps and NTSC.
    let identity = projection_from_spans(vec![SpeechSpanMap {
        parent_range: SpeechFrameRange::new(0, 1_000_000),
        result_range: SpeechFrameRange::new(0, 1_000_000),
    }]);
    for at_ms in [0u32, 1, 39, 40, 41, 999, 1000, 1234, 4000] {
        assert_eq!(
            identity.project_ms(rate25, at_ms),
            Some(at_ms),
            "25fps identity at {at_ms}ms"
        );
        assert_eq!(
            identity.project_ms(ntsc, at_ms),
            Some(at_ms),
            "NTSC identity at {at_ms}ms"
        );
    }

    // Removed anchors return None, while surviving neighbours still project.
    let with_gap = projection_from_spans(vec![
        SpeechSpanMap {
            parent_range: SpeechFrameRange::new(0, 30),
            result_range: SpeechFrameRange::new(0, 30),
        },
        SpeechSpanMap {
            parent_range: SpeechFrameRange::new(60, 100),
            result_range: SpeechFrameRange::new(30, 70),
        },
    ]);
    assert_eq!(with_gap.project_ms(rate25, 45 * 40), None);
    assert_eq!(with_gap.project_ms(rate25, 30 * 40), None);
    assert_eq!(with_gap.project_ms(rate25, 29 * 40), Some(1160));

    // Huge result frame and u32::MAX / i64::MAX timeline do not wrap or panic.
    let huge_result = projection_from_spans(vec![SpeechSpanMap {
        parent_range: SpeechFrameRange::new(0, 10),
        result_range: SpeechFrameRange::new(i64::MAX - 10, i64::MAX),
    }]);
    assert_eq!(huge_result.project_ms(rate25, 0), None);
    let extreme_timeline = projection_from_spans(vec![SpeechSpanMap {
        parent_range: SpeechFrameRange::new(0, i64::MAX),
        result_range: SpeechFrameRange::new(0, i64::MAX),
    }]);
    assert_eq!(extreme_timeline.project_ms(rate25, 0), Some(0));
    assert_eq!(extreme_timeline.project_ms(rate25, u32::MAX), None);

    // Invalid/unrepresentable rates return None rather than panic or wrap.
    for invalid in [
        Rate { num: 0, den: 1 },
        Rate { num: 1, den: 0 },
        Rate {
            num: u32::MAX,
            den: 1,
        },
        Rate {
            num: 1,
            den: u32::MAX,
        },
    ] {
        assert_eq!(identity.project_ms(invalid, 1000), None);
    }
}

#[test]
fn cover_track_and_overlay_count_limits_match_project() {
    let (project, revision) = project_plan_fixture(Uuid::new_v4());
    let revision_id = revision.id.to_string();

    let mut snapshot_value = base_snapshot_value();
    snapshot_value["revision_id"] = json!(revision_id);
    let track32_snapshot: SpeechSnapshot = serde_json::from_value(snapshot_value).unwrap();
    let mut timing_value = base_timing_value();
    timing_value["revision_id"] = json!(revision_id);
    timing_value["current_revision_id"] = json!(revision_id);
    timing_value["shots"][0]["asset_id"] = json!("a1");
    timing_value["shots"][0]["track"] = json!(32);
    let track32_timing: SpeechTimingSnapshot = serde_json::from_value(timing_value).unwrap();
    let mut track32_request = request_json(
        "idx8",
        "track-32",
        json!([{"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot7"}]),
    );
    track32_request["expected_revision"] = json!(revision_id);
    let plan = compile_ok(&track32_request, &track32_snapshot, &track32_timing);
    assert_eq!(plan.covers[0].track, 32);
    let edit = plan.to_project_edit().expect("cover edit conversion");
    let turn = Turn::new("speech track32".into(), None, None);
    let planned = project::plan(&project, &turn, edit).expect("project::plan accepts track 32");
    assert_eq!(planned.overlays.len(), 1);
    assert_eq!(planned.overlays[0].track, 32);

    let snapshot = base_snapshot();
    for bad_track in [0usize, 33] {
        let timing = timing_with(|value| value["shots"][0]["track"] = json!(bad_track));
        let error = assert_compile_error(
            &base_request(json!([
                {"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot7"}
            ])),
            &snapshot,
            &timing,
            SpeechEditErrorCode::InvalidTiming,
            "timing.shots[0].track",
        );
        assert_eq!(error.context["reason"], "invalid_track");
        assert_eq!(error.context["track"], bad_track as u64);
        assert_eq!(error.context["min_track"], 1);
        assert_eq!(error.context["max_track"], project::MAX_TRACKS as u64);
    }

    // 128 covers accepted; 129th cover rejected before producing any output.
    let make_cover_limit_fixture = |cover_count: usize| -> (SpeechSnapshot, SpeechTimingSnapshot, Value) {
        let snapshot_sentences: Vec<Value> = (0..cover_count)
            .map(|index| json!({"id": format!("s{index}"), "words": [{"id": format!("w{index}")}]}))
            .collect();
        let timing_sentences: Vec<Value> = (0..cover_count)
            .map(|index| {
                json!({
                    "id": format!("s{index}"),
                    "words": [word_json(
                        &format!("w{index}"),
                        index as i64,
                        index as i64 + 1,
                        index as i64,
                        index as i64 + 1
                    )]
                })
            })
            .collect();
        let snapshot: SpeechSnapshot = serde_json::from_value(json!({
            "snapshot_id": "idxCoverLimit",
            "project_id": "p1",
            "revision_id": "v4",
            "clips": [{"id": "c1", "sentences": snapshot_sentences}],
            "shots": [{"id": "shot7"}]
        }))
        .unwrap();
        let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
            "snapshot_id": "idxCoverLimit",
            "project_id": "p1",
            "revision_id": "v4",
            "clips": [{
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": cover_count as i64,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": cover_count as i64,
                "sentences": timing_sentences
            }],
            "shots": [{
                "id": "shot7",
                "asset_id": "assetShot",
                "source_in_frame": 0,
                "source_out_frame": 1000,
                "speed": 1.0,
                "track": 1
            }]
        }))
        .unwrap();
        let edits: Vec<Value> = (0..cover_count)
            .map(|index| {
                json!({
                    "op": "cover_speech",
                    "clip": "c1",
                    "sentence": format!("s{index}"),
                    "shot": "shot7"
                })
            })
            .collect();
        let request = request_json("idxCoverLimit", "cover-limit", json!(edits));
        (snapshot, timing, request)
    };

    let (snapshot128, timing128, request128) = make_cover_limit_fixture(128);
    let plan128 = compile_ok(&request128, &snapshot128, &timing128);
    assert_eq!(plan128.covers.len(), 128);
    let (snapshot129, timing129, request129) = make_cover_limit_fixture(129);
    let error = assert_compile_error(
        &request129,
        &snapshot129,
        &timing129,
        SpeechEditErrorCode::InvalidTiming,
        "$.edits[128].shot",
    );
    assert_eq!(error.context["reason"], "too_many_overlays");
    assert_eq!(error.context["max_overlays"], project::MAX_OVERLAYS as u64);
    assert_eq!(error.context["attempted"], 129);
}

#[test]
fn timing_clip_duration_and_projected_segment_limits_are_checked() {
    let snapshot = base_snapshot();
    let request = base_remove_request();

    // Empty clip timing rejects in the compile layer with InvalidTiming.
    let empty_clips = timing_with(|value| value["clips"] = json!([]));
    let error = assert_compile_error(
        &request,
        &snapshot,
        &empty_clips,
        SpeechEditErrorCode::InvalidTiming,
        "timing.clips",
    );
    assert_eq!(error.context["reason"], "no_main_track_clips");

    // 257 clips exceeds MAX_CLIPS even before ID alignment validation.
    let too_many_clips = timing_with(|value| {
        let clip = value["clips"][0].clone();
        value["clips"] = json!(vec![clip; 257]);
    });
    let error = assert_compile_error(
        &request,
        &snapshot,
        &too_many_clips,
        SpeechEditErrorCode::InvalidTiming,
        "timing.clips",
    );
    assert_eq!(error.context["reason"], "too_many_clips");
    assert_eq!(error.context["clip_count"], 257);
    assert_eq!(error.context["max_clips"], project::MAX_CLIPS as u64);

    // 1799s accepted; 1801s rejected at 1fps (MAX_SECONDS = 1800).
    let make_duration_fixture = |frames: i64| -> (SpeechSnapshot, SpeechTimingSnapshot, Value) {
        let snapshot: SpeechSnapshot = serde_json::from_value(json!({
            "snapshot_id": "idxDur",
            "project_id": "p1",
            "revision_id": "v4",
            "clips": [{
                "id": "c1",
                "sentences": [{"id": "s1", "words": [{"id": "w1"}]}]
            }],
            "shots": []
        }))
        .unwrap();
        let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
            "snapshot_id": "idxDur",
            "project_id": "p1",
            "revision_id": "v4",
            "rate": {"num": 1, "den": 1},
            "clips": [{
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": frames,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": frames,
                "sentences": [{
                    "id": "s1",
                    "words": [word_json("w1", 0, 1, 0, 1)]
                }]
            }],
            "shots": []
        }))
        .unwrap();
        let request = request_json(
            "idxDur",
            "duration-limit",
            json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
        );
        (snapshot, timing, request)
    };
    let (snap_ok, timing_ok, request_ok) = make_duration_fixture(1799);
    let plan_ok = compile_ok(&request_ok, &snap_ok, &timing_ok);
    assert_eq!(plan_ok.parent_total_frames, 1799);
    assert_eq!(plan_ok.result_total_frames, 1798);
    let (snap_long, timing_long, request_long) = make_duration_fixture(1801);
    let error = assert_compile_error(
        &request_long,
        &snap_long,
        &timing_long,
        SpeechEditErrorCode::InvalidTiming,
        "timing.clips",
    );
    assert_eq!(error.context["reason"], "timeline_too_long");
    assert_eq!(error.context["parent_total_frames"], 1801);
    assert_eq!(error.context["max_frames"], 1800);
    assert_eq!(error.context["max_seconds"], project::MAX_SECONDS as u64);

    // Parent 1799s within limit but restore insertion pushes result to 1809s -> reject.
    let restore_snapshot_long: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxResDur",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [{"id": "c1", "sentences": []}, {"id": "c2", "sentences": []}],
        "joins": [{
            "id": "j2",
            "left_source": "assetA",
            "right_source": "assetA",
            "breath_available": true
        }],
        "shots": []
    }))
    .unwrap();
    let restore_timing_long: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxResDur",
        "project_id": "p1",
        "revision_id": "v4",
        "rate": {"num": 1, "den": 1},
        "clips": [
            {
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": 900,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": 900,
                "sentences": []
            },
            {
                "id": "c2",
                "source_id": "assetA",
                "source_in_frame": 910,
                "source_out_frame": 1809,
                "speed": 1.0,
                "timeline_start_frame": 900,
                "timeline_end_frame": 1799,
                "sentences": []
            }
        ],
        "joins": [{
            "id": "j2",
            "timeline_frame": 900,
            "left_source_frame": 900,
            "right_source_frame": 910,
            "recoverable_source_start_frame": 900,
            "recoverable_source_end_frame": 910,
            "restore_speed": 1.0
        }],
        "shots": []
    }))
    .unwrap();
    let restore_request_long = request_json(
        "idxResDur",
        "result-duration-limit",
        json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath"}]),
    );
    let error = assert_compile_error(
        &restore_request_long,
        &restore_snapshot_long,
        &restore_timing_long,
        SpeechEditErrorCode::InvalidTiming,
        "$.edits",
    );
    assert_eq!(error.context["reason"], "result_timeline_too_long");
    assert_eq!(error.context["result_total_frames"], 1809);
    assert_eq!(error.context["max_frames"], 1800);

    // 129 clips each split into 2 segments = 258 projected segments > 256.
    let clip_count = 129usize;
    let mut snapshot_clips = Vec::with_capacity(clip_count);
    let mut timing_clips = Vec::with_capacity(clip_count);
    let mut edits = Vec::with_capacity(clip_count);
    for index in 0..clip_count {
        let start = 4 * index as i64;
        snapshot_clips.push(json!({
            "id": format!("c{index}"),
            "sentences": [{
                "id": format!("s{index}"),
                "words": [{"id": format!("w{index}")}]
            }]
        }));
        timing_clips.push(json!({
            "id": format!("c{index}"),
            "source_id": "assetA",
            "source_in_frame": 0,
            "source_out_frame": 4,
            "speed": 1.0,
            "timeline_start_frame": start,
            "timeline_end_frame": start + 4,
            "sentences": [{
                "id": format!("s{index}"),
                "words": [word_json(
                    &format!("w{index}"),
                    1,
                    2,
                    start + 1,
                    start + 2
                )]
            }]
        }));
        edits.push(json!({
            "op": "remove_words",
            "clip": format!("c{index}"),
            "first": format!("w{index}"),
            "last_inclusive": format!("w{index}")
        }));
    }
    let split_snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxSplitLimit",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": snapshot_clips,
        "shots": []
    }))
    .unwrap();
    let split_timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxSplitLimit",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": timing_clips,
        "shots": []
    }))
    .unwrap();
    let split_request = request_json("idxSplitLimit", "split-limit", json!(edits));
    let error = assert_compile_error(
        &split_request,
        &split_snapshot,
        &split_timing,
        SpeechEditErrorCode::InvalidTiming,
        "$.edits",
    );
    assert_eq!(error.context["reason"], "too_many_projected_segments");
    assert_eq!(error.context["segment_count"], 258);
    assert_eq!(error.context["max_clips"], project::MAX_CLIPS as u64);
}

#[test]
fn timing_rate_extremes_reject_at_compile_stage() {
    let snapshot = base_snapshot();
    let request = base_remove_request();
    for (num, den) in [
        (u32::MAX, 1u32),
        (0, 1),
        (1, 0),
        (1, u32::MAX),
        (0, 0),
    ] {
        let timing = timing_with(|value| value["rate"] = json!({"num": num, "den": den}));
        let error = assert_compile_error(
            &request,
            &snapshot,
            &timing,
            SpeechEditErrorCode::InvalidTiming,
            "timing.rate",
        );
        assert_eq!(error.context["reason"], "invalid_rate");
        assert_eq!(error.context["num"], num as u64);
        assert_eq!(error.context["den"], den as u64);
    }

    // Valid NTSC rate passes compile and project_ms stays safe/remainder-correct.
    let ntsc = Rate {
        num: 30000,
        den: 1001,
    };
    let timing = timing_with(|value| value["rate"] = json!({"num": ntsc.num, "den": ntsc.den}));
    let plan = compile_ok(&request, &snapshot, &timing);
    assert_eq!(plan.timeline_projection.project_ms(ntsc, 1000), Some(1000));
}

#[test]
fn ledger_fingerprint_is_edit_order_sensitive_but_key_and_whitespace_insensitive() {
    let snapshot = base_snapshot();
    let timing = base_timing();
    let input = SpeechCompileInput::new(&snapshot, &timing);
    let edits_forward = r#"[{"op":"remove_words","clip":"c4","first":"w31","last_inclusive":"w32"},{"op":"remove_words","clip":"c4","first":"w33","last_inclusive":"w38"}]"#;
    let edits_reversed = r#"[{"op":"remove_words","clip":"c4","first":"w33","last_inclusive":"w38"},{"op":"remove_words","clip":"c4","first":"w31","last_inclusive":"w32"}]"#;
    let text_a = format!(
        r#"{{"schema":"{SPEECH_EDIT_SCHEMA_V1}","project_id":"p1","expected_revision":"v4","index_snapshot":"idx8","request_id":"order-1","edits":{edits_forward}}}"#
    );
    let text_b = format!(
        r#"{{
          "edits": {edits_forward},
          "request_id": "order-1",
          "index_snapshot": "idx8",
          "expected_revision": "v4",
          "project_id": "p1",
          "schema": "{SPEECH_EDIT_SCHEMA_V1}"
        }}"#
    );
    let parsed_a = parse_speech_request_json(&text_a, &snapshot).expect("parse text_a");
    let parsed_b = parse_speech_request_json(&text_b, &snapshot).expect("parse text_b whitespace/keys");
    let mut ledger = SpeechCompileLedger::new();
    let first = ledger
        .compile_and_record(&parsed_a, &input)
        .expect("first submission");
    assert!(!first.replayed);
    let replay = ledger
        .compile_and_record(&parsed_b, &input)
        .expect("whitespace/key reordered replay");
    assert!(replay.replayed);
    assert_eq!(replay.plan, first.plan);
    assert_eq!(ledger.submission_count(), 1);

    // Same edits in reversed array order produce a different fingerprint: same
    // request_id must conflict (documented order sensitivity).
    let text_reversed = format!(
        r#"{{"schema":"{SPEECH_EDIT_SCHEMA_V1}","project_id":"p1","expected_revision":"v4","index_snapshot":"idx8","request_id":"order-1","edits":{edits_reversed}}}"#
    );
    let parsed_reversed =
        parse_speech_request_json(&text_reversed, &snapshot).expect("parse reversed edits");
    let error = ledger
        .compile_and_record(&parsed_reversed, &input)
        .expect_err("reordered edits must conflict on same request_id");
    assert_eq!(error.code, SpeechEditErrorCode::RequestIdConflict);
    assert_eq!(error.path, "$.request_id");
    assert_eq!(error.context["request_id"], "order-1");
    assert_eq!(ledger.submission_count(), 1);
    assert_eq!(ledger.plan_for("order-1"), Some(&first.plan));

    // A fresh valid request ID still records normally after the conflict.
    let text_new = format!(
        r#"{{"schema":"{SPEECH_EDIT_SCHEMA_V1}","project_id":"p1","expected_revision":"v4","index_snapshot":"idx8","request_id":"order-2","edits":{edits_forward}}}"#
    );
    let parsed_new = parse_speech_request_json(&text_new, &snapshot).expect("parse new request");
    let second = ledger
        .compile_and_record(&parsed_new, &input)
        .expect("fresh ID succeeds");
    assert!(!second.replayed);
    assert_eq!(ledger.submission_count(), 2);
}

#[test]
fn timing_rate_accepts_project_rate_domain_and_unreduced_equivalents() {
    let snapshot = base_snapshot();
    let request = base_remove_request();

    // Canonical project rates, including integer rates whose ticks(1) is not
    // divisible (23, 29, 119) and all NTSC rates.
    for (num, den) in [
        (25u32, 1u32),
        (1, 1),
        (23, 1),
        (29, 1),
        (119, 1),
        (120, 1),
        (30000, 1001),
        (24000, 1001),
        (60000, 1001),
        (120000, 1001),
    ] {
        let timing = timing_with(|value| value["rate"] = json!({"num": num, "den": den}));
        let plan = compile_ok(&request, &snapshot, &timing);
        assert_eq!(plan.removed_timeline_ranges, vec![SpeechFrameRange::new(30, 60)]);
    }

    // Unreduced equivalent fractions are accepted after gcd normalization and
    // project_ms uses the original num/den formula with identical results.
    let timing25 =
        timing_with(|value| value["rate"] = json!({"num": 25, "den": 1}));
    let plan25 = compile_ok(&request, &snapshot, &timing25);
    let timing50_2 =
        timing_with(|value| value["rate"] = json!({"num": 50, "den": 2}));
    let plan50_2 = compile_ok(&request, &snapshot, &timing50_2);
    assert_eq!(plan50_2, plan25);
    let rate25 = Rate { num: 25, den: 1 };
    let rate50_2 = Rate { num: 50, den: 2 };
    for at_ms in [0u32, 39, 40, 1000, 2800, 4000] {
        assert_eq!(
            plan50_2.timeline_projection.project_ms(rate50_2, at_ms),
            plan25.timeline_projection.project_ms(rate25, at_ms),
            "50/2 vs 25/1 at {at_ms}ms"
        );
    }
    assert_eq!(
        plan50_2.timeline_projection.project_ms(rate50_2, 4000),
        Some(2800)
    );

    let timing30 =
        timing_with(|value| value["rate"] = json!({"num": 30, "den": 1}));
    let plan30 = compile_ok(&request, &snapshot, &timing30);
    let timing30000_1000 =
        timing_with(|value| value["rate"] = json!({"num": 30000, "den": 1000}));
    let plan30000_1000 = compile_ok(&request, &snapshot, &timing30000_1000);
    assert_eq!(plan30000_1000, plan30);
    let rate30 = Rate { num: 30, den: 1 };
    let rate30000_1000 = Rate {
        num: 30000,
        den: 1000,
    };
    for at_ms in [0u32, 1, 1000, 2800, 4000] {
        assert_eq!(
            plan30000_1000
                .timeline_projection
                .project_ms(rate30000_1000, at_ms),
            plan30.timeline_projection.project_ms(rate30, at_ms),
            "30000/1000 vs 30/1 at {at_ms}ms"
        );
    }

    let timing_ntsc =
        timing_with(|value| value["rate"] = json!({"num": 30000, "den": 1001}));
    let plan_ntsc = compile_ok(&request, &snapshot, &timing_ntsc);
    let timing_ntsc_unreduced =
        timing_with(|value| value["rate"] = json!({"num": 60000, "den": 2002}));
    let plan_ntsc_unreduced = compile_ok(&request, &snapshot, &timing_ntsc_unreduced);
    assert_eq!(plan_ntsc_unreduced, plan_ntsc);
    let rate_ntsc = Rate {
        num: 30000,
        den: 1001,
    };
    let rate_ntsc_unreduced = Rate {
        num: 60000,
        den: 2002,
    };
    for at_ms in [0u32, 1, 39, 40, 999, 1000, 2800, 4000, 12345] {
        assert_eq!(
            plan_ntsc_unreduced
                .timeline_projection
                .project_ms(rate_ntsc_unreduced, at_ms),
            plan_ntsc.timeline_projection.project_ms(rate_ntsc, at_ms),
            "60000/2002 vs 30000/1001 at {at_ms}ms"
        );
    }
    assert_eq!(
        plan_ntsc_unreduced
            .timeline_projection
            .project_ms(rate_ntsc_unreduced, 1000),
        Some(1000)
    );

    // Non-project rates are rejected at compile time with InvalidTiming/timing.rate.
    for (num, den) in [
        (1u32, 1001u32),
        (1, 2),
        (3, 2),
        (2_540_160_000, 1),
        (0, 1),
        (1, 0),
        (u32::MAX, 1),
        (0, 0),
    ] {
        let timing = timing_with(|value| value["rate"] = json!({"num": num, "den": den}));
        let error = assert_compile_error(
            &request,
            &snapshot,
            &timing,
            SpeechEditErrorCode::InvalidTiming,
            "timing.rate",
        );
        assert_eq!(error.context["reason"], "invalid_rate");
        assert_eq!(error.context["num"], num as u64);
        assert_eq!(error.context["den"], den as u64);
    }
}

#[test]
fn duplicate_restore_across_different_join_ids_rejects_but_distinct_joins_pass() {
    let snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxDupR",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {"id": "c1", "sentences": []},
            {"id": "c2", "sentences": []},
            {"id": "c3", "sentences": []}
        ],
        "joins": [
            {"id": "j1", "left_source": "assetA", "right_source": "assetA", "breath_available": true, "state": "available"},
            {"id": "j2", "left_source": "assetA", "right_source": "assetA", "breath_available": true, "state": "available"},
            {"id": "j3", "left_source": "assetA", "right_source": "assetA", "breath_available": true, "state": "available"}
        ],
        "shots": []
    }))
    .unwrap();
    let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxDupR",
        "project_id": "p1",
        "revision_id": "v4",
        "clips": [
            {
                "id": "c1",
                "source_id": "assetA",
                "source_in_frame": 0,
                "source_out_frame": 60,
                "speed": 1.0,
                "timeline_start_frame": 0,
                "timeline_end_frame": 60,
                "sentences": []
            },
            {
                "id": "c2",
                "source_id": "assetA",
                "source_in_frame": 72,
                "source_out_frame": 120,
                "speed": 1.0,
                "timeline_start_frame": 60,
                "timeline_end_frame": 108,
                "sentences": []
            },
            {
                "id": "c3",
                "source_id": "assetA",
                "source_in_frame": 134,
                "source_out_frame": 174,
                "speed": 1.0,
                "timeline_start_frame": 108,
                "timeline_end_frame": 148,
                "sentences": []
            }
        ],
        "joins": [
            {
                "id": "j1",
                "timeline_frame": 60,
                "left_source_frame": 60,
                "right_source_frame": 72,
                "recoverable_source_start_frame": 60,
                "recoverable_source_end_frame": 72,
                "restore_speed": 1.0
            },
            {
                "id": "j2",
                "timeline_frame": 60,
                "left_source_frame": 60,
                "right_source_frame": 72,
                "recoverable_source_start_frame": 60,
                "recoverable_source_end_frame": 72,
                "restore_speed": 1.0
            },
            {
                "id": "j3",
                "timeline_frame": 108,
                "left_source_frame": 120,
                "right_source_frame": 134,
                "recoverable_source_start_frame": 120,
                "recoverable_source_end_frame": 134,
                "restore_speed": 1.0
            }
        ],
        "shots": []
    }))
    .unwrap();

    // Different join IDs with identical geometry/source range must not insert twice.
    let duplicate_request = request_json(
        "idxDupR",
        "dup-restore",
        json!([
            {"op": "restore_pause", "join": "j1", "amount": "one_breath"},
            {"op": "restore_pause", "join": "j2", "amount": "one_breath"}
        ]),
    );
    let error = assert_compile_error(
        &duplicate_request,
        &snapshot,
        &timing,
        SpeechEditErrorCode::OverlappingIntent,
        "$.edits[1]",
    );
    assert_eq!(error.context["intent"], "restore_pause");
    assert_eq!(error.context["join"], "j2");
    assert_eq!(error.context["previous_join"], "j1");
    assert_eq!(error.context["previous_index"], 0);
    assert_eq!(error.context["previous_operation"], "restore_pause");
    assert_eq!(error.context["timeline_frame"], 60);
    assert_eq!(error.context["restored_source_range"], json!([60, 72]));
    assert_eq!(
        error.context["previous_restored_source_range"],
        json!([60, 72])
    );
    assert_eq!(error.context["reason"], "overlapping_restore_insertion");

    // Different join IDs at distinct boundaries/source ranges still compile.
    let legal_request = request_json(
        "idxDupR",
        "distinct-restores",
        json!([
            {"op": "restore_pause", "join": "j1", "amount": "one_breath"},
            {"op": "restore_pause", "join": "j3", "amount": "one_breath"}
        ]),
    );
    let plan = compile_ok(&legal_request, &snapshot, &timing);
    assert_eq!(plan.parent_total_frames, 148);
    assert_eq!(plan.result_total_frames, 174);
    assert_eq!(plan.join_records.len(), 2);
    assert_eq!(plan.join_records[0].join_id, "j1");
    assert_eq!(
        plan.join_records[0].restored_timeline_range,
        SpeechFrameRange::new(60, 72)
    );
    assert_eq!(plan.join_records[1].join_id, "j3");
    assert_eq!(
        plan.join_records[1].restored_timeline_range,
        SpeechFrameRange::new(120, 134)
    );
}
