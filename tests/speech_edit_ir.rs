//! T29-A：`cutline.speech.v1` 口播 Edit IR 纯契约解析与语义校验测试。
//!
//! 只验证请求解析、引用完整性和结构化拒绝；不涉及 T29-B 的区间编译、持久化或
//! 产品入口接入。

use cutline::speech::{
    RestorePauseAmount, SPEECH_EDIT_SCHEMA_V1, SpeechEdit, SpeechEditError,
    SpeechEditErrorCode, SpeechEditRequest, SpeechSnapshot, parse_speech_request_json,
    validate_speech_request_value,
};
use serde_json::{Value, json};

fn base_snapshot_value() -> Value {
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
                        "words": [
                            {"id": "w31"}, {"id": "w32"}, {"id": "w33"},
                            {"id": "w34"}, {"id": "w35"}, {"id": "w36"},
                            {"id": "w37"}, {"id": "w38"}, {"id": "w39"}
                        ]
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
                        "words": [{"id": "w101"}, {"id": "w102"}, {"id": "w103"}]
                    }
                ]
            }
        ],
        "joins": [
            {
                "id": "j2",
                "left_source": "assetA",
                "right_source": "assetA",
                "breath_available": true
            },
            {
                "id": "j3",
                "left_source": "assetA",
                "right_source": "assetB",
                "breath_available": true
            },
            {
                "id": "j4",
                "left_source": "assetA",
                "right_source": "assetA",
                "breath_available": false
            },
            {
                "id": "j5",
                "left_source": "assetA",
                "right_source": "assetA",
                "breath_available": true,
                "state": "disappeared"
            }
        ],
        "shots": [{"id": "shot7"}]
    })
}

fn base_snapshot() -> SpeechSnapshot {
    serde_json::from_value(base_snapshot_value()).expect("valid snapshot fixture")
}

fn snapshot_after(mutate: impl FnOnce(&mut Value)) -> SpeechSnapshot {
    let mut value = base_snapshot_value();
    mutate(&mut value);
    serde_json::from_value(value).expect("valid mutated snapshot fixture")
}

fn base_request() -> Value {
    json!({
        "schema": SPEECH_EDIT_SCHEMA_V1,
        "project_id": "p1",
        "expected_revision": "v4",
        "index_snapshot": "idx8",
        "request_id": "edit-42",
        "edits": [
            {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w38"},
            {"op": "restore_pause", "join": "j2", "amount": "one_breath"},
            {"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot7"}
        ]
    })
}

fn request_with_edits(edits: Value) -> Value {
    let mut request = base_request();
    request["edits"] = edits;
    request
}

fn assert_error(
    request: &Value,
    snapshot: &SpeechSnapshot,
    code: SpeechEditErrorCode,
    path: &str,
) -> SpeechEditError {
    let before_request = request.clone();
    let before_snapshot = snapshot.clone();
    let error = validate_speech_request_value(request, snapshot)
        .expect_err("request must be rejected");
    assert_eq!(request, &before_request, "validator must not mutate request input");
    assert_eq!(snapshot, &before_snapshot, "validator must not mutate snapshot input");
    assert_eq!(error.code, code, "unexpected error code for {request}: {error:?}");
    assert_eq!(error.path, path, "unexpected error path for {request}: {error:?}");
    assert!(!error.message.trim().is_empty());
    assert!(error.context.is_object(), "context must be a structured object");
    let serialized = serde_json::to_value(&error).expect("error must serialize");
    assert_eq!(serialized["code"], code.as_str());
    assert_eq!(serialized["path"], path);
    assert!(serialized["message"].is_string());
    assert!(serialized["context"].is_object());
    error
}

#[test]
fn accepts_section_04_example_and_preserves_input() {
    let snapshot = base_snapshot();
    let request = base_request();
    let before = request.clone();

    let parsed = validate_speech_request_value(&request, &snapshot)
        .expect("section 04 example must validate");
    assert_eq!(request, before, "input JSON value must stay unchanged");
    assert_eq!(parsed.schema, SPEECH_EDIT_SCHEMA_V1);
    assert_eq!(parsed.project_id, "p1");
    assert_eq!(parsed.expected_revision, "v4");
    assert_eq!(parsed.index_snapshot, "idx8");
    assert_eq!(parsed.request_id, "edit-42");
    assert_eq!(
        parsed.edits,
        vec![
            SpeechEdit::RemoveWords {
                clip: "c4".into(),
                first: "w33".into(),
                last_inclusive: "w38".into(),
            },
            SpeechEdit::RestorePause {
                join: "j2".into(),
                amount: RestorePauseAmount::OneBreath,
            },
            SpeechEdit::CoverSpeech {
                clip: "c9".into(),
                sentence: "s51".into(),
                shot: "shot7".into(),
            },
        ]
    );

    // Deterministic repeated validation plus JSON-text entry point.
    let again = validate_speech_request_value(&request, &snapshot).expect("same request is idempotent");
    assert_eq!(again, parsed);
    let from_text = parse_speech_request_json(&request.to_string(), &snapshot)
        .expect("JSON text entry point must agree");
    assert_eq!(from_text, parsed);

    // The public DTO itself also enforces deny_unknown_fields and roundtrips.
    let serialized = serde_json::to_value(&parsed).expect("request DTO serializes");
    let roundtrip: SpeechEditRequest =
        serde_json::from_value(serialized.clone()).expect("DTO roundtrip");
    assert_eq!(roundtrip, parsed);
    let mut with_operations = serialized;
    with_operations["operations"] = json!([]);
    assert!(
        serde_json::from_value::<SpeechEditRequest>(with_operations).is_err(),
        "typed DTO must deny unknown fields"
    );
}

#[test]
fn accepts_multiple_operations_and_adjacent_or_single_word_ranges() {
    let snapshot = base_snapshot();
    let request = request_with_edits(json!([
        // Single-word deletion is legal.
        {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w33"},
        // Adjacent disjoint ranges in the same sentence do not overlap.
        {"op": "remove_words", "clip": "c4", "first": "w34", "last_inclusive": "w35"},
        {"op": "remove_words", "clip": "c4", "first": "w36", "last_inclusive": "w37"},
        // A different sentence and a different clip instance can be edited together.
        {"op": "remove_words", "clip": "c4", "first": "w40", "last_inclusive": "w41"},
        {"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot7"},
        {"op": "restore_pause", "join": "j2", "amount": "one_breath"}
    ]));
    let before = request.clone();
    let parsed =
        validate_speech_request_value(&request, &snapshot).expect("valid multi-edit batch");
    assert_eq!(parsed.edits.len(), 6);
    assert_eq!(request, before, "input JSON value must stay unchanged");
}

#[test]
fn rejects_schema_envelope_snapshot_project_and_revision_mismatches() {
    let snapshot = base_snapshot();

    let mut request = base_request();
    request["schema"] = json!("cutline.speech.v2");
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::UnsupportedSchema,
        "$.schema",
    );
    assert_eq!(error.context["expected"], SPEECH_EDIT_SCHEMA_V1);
    assert_eq!(error.context["actual"], "cutline.speech.v2");

    request = base_request();
    request["project_id"] = json!("p2");
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::ProjectMismatch,
        "$.project_id",
    );
    assert_eq!(error.context["request_project_id"], "p2");
    assert_eq!(error.context["snapshot_project_id"], "p1");

    request = base_request();
    request["index_snapshot"] = json!("idx9");
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::UnknownSnapshot,
        "$.index_snapshot",
    );
    assert_eq!(error.context["requested"], "idx9");
    assert_eq!(error.context["known"], "idx8");

    request = base_request();
    request["expected_revision"] = json!("v3");
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::RevisionMismatch,
        "$.expected_revision",
    );
    assert_eq!(error.context["expected_revision"], "v3");
    assert_eq!(error.context["snapshot_revision"], "v4");
}

#[test]
fn rejects_missing_required_envelope_fields() {
    let snapshot = base_snapshot();
    for field in [
        "schema",
        "project_id",
        "expected_revision",
        "index_snapshot",
        "request_id",
        "edits",
    ] {
        let mut request = base_request();
        request.as_object_mut().expect("object").remove(field);
        let error = assert_error(
            &request,
            &snapshot,
            SpeechEditErrorCode::MissingField,
            &format!("$.{field}"),
        );
        assert!(error.message.contains(&format!("$.{field}")));
    }
}

#[test]
fn rejects_empty_edits_and_empty_identifiers() {
    let snapshot = base_snapshot();

    let request = request_with_edits(json!([]));
    assert_error(&request, &snapshot, SpeechEditErrorCode::EmptyEdits, "$.edits");

    let mut request = base_request();
    request["request_id"] = json!("   ");
    assert_error(&request, &snapshot, SpeechEditErrorCode::InvalidValue, "$.request_id");
}

#[test]
fn rejects_bad_types_with_structured_paths() {
    let snapshot = base_snapshot();

    let mut request = base_request();
    request = json!([request]);
    assert_error(&request, &snapshot, SpeechEditErrorCode::InvalidType, "$");

    let mut request = base_request();
    request["project_id"] = json!(42);
    assert_error(&request, &snapshot, SpeechEditErrorCode::InvalidType, "$.project_id");

    let mut request = base_request();
    request["edits"] = json!({"op": "remove_words"});
    assert_error(&request, &snapshot, SpeechEditErrorCode::InvalidType, "$.edits");

    let mut request = request_with_edits(json!(["remove_words"]));
    assert_error(&request, &snapshot, SpeechEditErrorCode::InvalidType, "$.edits[0]");

    request = request_with_edits(json!([
        {"op": 7, "clip": "c4", "first": "w33", "last_inclusive": "w38"}
    ]));
    assert_error(&request, &snapshot, SpeechEditErrorCode::InvalidType, "$.edits[0].op");

    request = request_with_edits(json!([
        {"op": "remove_words", "clip": 4, "first": "w33", "last_inclusive": "w38"}
    ]));
    assert_error(&request, &snapshot, SpeechEditErrorCode::InvalidType, "$.edits[0].clip");

    request = request_with_edits(json!([
        {"op": "restore_pause", "join": "j2", "amount": 48000}
    ]));
    assert_error(&request, &snapshot, SpeechEditErrorCode::InvalidType, "$.edits[0].amount");

    request = request_with_edits(json!([
        {"op": "remove_words", "clip": null, "first": "w33", "last_inclusive": "w38"}
    ]));
    assert_error(&request, &snapshot, SpeechEditErrorCode::InvalidType, "$.edits[0].clip");
}

#[test]
fn rejects_manual_time_low_level_and_unknown_fields() {
    let snapshot = base_snapshot();
    for field in [
        "start_frame",
        "end_frame",
        "frame",
        "ms",
        "source",
        "timeline",
        "operations",
        "keep_segments",
        "overlay_ops",
    ] {
        let mut request = base_request();
        request[field] = json!(0);
        let error = assert_error(
            &request,
            &snapshot,
            SpeechEditErrorCode::UnknownField,
            &format!("$.{field}"),
        );
        assert_eq!(error.context["field"], field);
        assert_eq!(error.context["manual_or_low_level"], true);
    }

    let cases = [
        (
            json!([{"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w38", "start_frame": 10}]),
            "$.edits[0].start_frame",
            true,
        ),
        (
            json!([{"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w38", "frames": 10}]),
            "$.edits[0].frames",
            true,
        ),
        (
            json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath", "ms": 320}]),
            "$.edits[0].ms",
            true,
        ),
        (
            json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath", "offset": 4}]),
            "$.edits[0].offset",
            true,
        ),
        (
            json!([{"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot7", "source": "assetA"}]),
            "$.edits[0].source",
            true,
        ),
        (
            json!([{"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot7", "note": "free"}]),
            "$.edits[0].note",
            false,
        ),
    ];
    for (edits, path, manual) in cases {
        let request = request_with_edits(edits);
        let error = assert_error(&request, &snapshot, SpeechEditErrorCode::UnknownField, path);
        assert_eq!(error.context["manual_or_low_level"], manual);
    }

    let request = request_with_edits(json!([
        {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w38", "operations": []}
    ]));
    assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::UnknownField,
        "$.edits[0].operations",
    );
}

#[test]
fn rejects_unsupported_operation_and_invalid_amount_enum() {
    let snapshot = base_snapshot();

    let request = request_with_edits(json!([
        {"op": "remove_range", "start_frame": 1, "end_frame": 2}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::UnsupportedOperation,
        "$.edits[0].op",
    );
    assert_eq!(error.context["actual"], "remove_range");

    let request = request_with_edits(json!([
        {"op": "restore_pause", "join": "j2", "amount": "two_breaths"}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::InvalidAmount,
        "$.edits[0].amount",
    );
    assert_eq!(error.context["allowed"], json!(["one_breath"]));
    assert_eq!(error.context["actual"], "two_breaths");

    let request = request_with_edits(json!([
        {"op": "restore_pause", "join": "j2", "amount": 500}
    ]));
    assert_error(&request, &snapshot, SpeechEditErrorCode::InvalidType, "$.edits[0].amount");
}

#[test]
fn rejects_unknown_and_cross_instance_clip_word_sentence_shot_references() {
    let snapshot = base_snapshot();

    let request = request_with_edits(json!([
        {"op": "remove_words", "clip": "c404", "first": "w33", "last_inclusive": "w38"}
    ]));
    assert_error(&request, &snapshot, SpeechEditErrorCode::UnknownClip, "$.edits[0].clip");

    let request = request_with_edits(json!([
        {"op": "remove_words", "clip": "c4", "first": "w404", "last_inclusive": "w38"}
    ]));
    assert_error(&request, &snapshot, SpeechEditErrorCode::UnknownWord, "$.edits[0].first");

    let request = request_with_edits(json!([
        {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w404"}
    ]));
    assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::UnknownWord,
        "$.edits[0].last_inclusive",
    );

    let request = request_with_edits(json!([
        {"op": "remove_words", "clip": "c4", "first": "w101", "last_inclusive": "w33"}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::CrossInstanceReference,
        "$.edits[0].first",
    );
    assert_eq!(error.context["kind"], "word");
    assert_eq!(error.context["expected_clip"], "c4");
    assert_eq!(error.context["actual_clip"], "c9");

    let request = request_with_edits(json!([
        {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w101"}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::CrossInstanceReference,
        "$.edits[0].last_inclusive",
    );
    assert_eq!(error.context["actual_clip"], "c9");

    let request = request_with_edits(json!([
        {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w40"}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::WordsNotSameSentence,
        "$.edits[0].last_inclusive",
    );
    assert_eq!(error.context["first_sentence"], "s12");
    assert_eq!(error.context["last_sentence"], "s13");

    let request = request_with_edits(json!([
        {"op": "remove_words", "clip": "c4", "first": "w38", "last_inclusive": "w33"}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::WordOrderReversed,
        "$.edits[0].last_inclusive",
    );
    assert_eq!(error.context["first_index"], 7);
    assert_eq!(error.context["last_index"], 2);

    let request = request_with_edits(json!([
        {"op": "cover_speech", "clip": "c404", "sentence": "s51", "shot": "shot7"}
    ]));
    assert_error(&request, &snapshot, SpeechEditErrorCode::UnknownClip, "$.edits[0].clip");

    let request = request_with_edits(json!([
        {"op": "cover_speech", "clip": "c9", "sentence": "s404", "shot": "shot7"}
    ]));
    assert_error(&request, &snapshot, SpeechEditErrorCode::UnknownSentence, "$.edits[0].sentence");

    let request = request_with_edits(json!([
        {"op": "cover_speech", "clip": "c4", "sentence": "s51", "shot": "shot7"}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::CrossInstanceReference,
        "$.edits[0].sentence",
    );
    assert_eq!(error.context["kind"], "sentence");
    assert_eq!(error.context["expected_clip"], "c4");
    assert_eq!(error.context["actual_clip"], "c9");

    let request = request_with_edits(json!([
        {"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot404"}
    ]));
    assert_error(&request, &snapshot, SpeechEditErrorCode::UnknownShot, "$.edits[0].shot");

    let request = request_with_edits(json!([
        {"op": "restore_pause", "join": "j404", "amount": "one_breath"}
    ]));
    assert_error(&request, &snapshot, SpeechEditErrorCode::UnknownJoin, "$.edits[0].join");
}

#[test]
fn rejects_unavailable_disappeared_or_mismatched_joins() {
    let snapshot = base_snapshot();

    let request = request_with_edits(json!([
        {"op": "restore_pause", "join": "j4", "amount": "one_breath"}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::JoinNoBreath,
        "$.edits[0].join",
    );
    assert_eq!(error.context["breath_available"], false);

    let request = request_with_edits(json!([
        {"op": "restore_pause", "join": "j5", "amount": "one_breath"}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::JoinDisappeared,
        "$.edits[0].join",
    );
    assert_eq!(error.context["state"], "disappeared");

    let request = request_with_edits(json!([
        {"op": "restore_pause", "join": "j3", "amount": "one_breath"}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::JoinSourceMismatch,
        "$.edits[0].join",
    );
    assert_eq!(error.context["left_source"], "assetA");
    assert_eq!(error.context["right_source"], "assetB");
}

#[test]
fn rejects_overlapping_or_duplicate_intents() {
    let snapshot = base_snapshot();

    let request = request_with_edits(json!([
        {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w38"},
        {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w38"}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::OverlappingIntent,
        "$.edits[1]",
    );
    assert_eq!(error.context["previous_index"], 0);
    assert_eq!(error.context["previous_operation"], "remove_words");
    assert_eq!(error.context["intent"], "remove_words");

    let request = request_with_edits(json!([
        {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w36"},
        {"op": "remove_words", "clip": "c4", "first": "w35", "last_inclusive": "w38"}
    ]));
    assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::OverlappingIntent,
        "$.edits[1]",
    );

    let request = request_with_edits(json!([
        {"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot7"},
        {"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot7"}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::OverlappingIntent,
        "$.edits[1]",
    );
    assert_eq!(error.context["previous_operation"], "cover_speech");
    assert_eq!(error.context["intent"], "cover_speech");

    let request = request_with_edits(json!([
        {"op": "remove_words", "clip": "c9", "first": "w101", "last_inclusive": "w102"},
        {"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot7"}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::OverlappingIntent,
        "$.edits[1]",
    );
    assert_eq!(error.context["conflicts_with"], "remove_words");

    let request = request_with_edits(json!([
        {"op": "cover_speech", "clip": "c9", "sentence": "s51", "shot": "shot7"},
        {"op": "remove_words", "clip": "c9", "first": "w101", "last_inclusive": "w102"}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::OverlappingIntent,
        "$.edits[1]",
    );
    assert_eq!(error.context["conflicts_with"], "cover_speech");

    let request = request_with_edits(json!([
        {"op": "restore_pause", "join": "j2", "amount": "one_breath"},
        {"op": "restore_pause", "join": "j2", "amount": "one_breath"}
    ]));
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::OverlappingIntent,
        "$.edits[1]",
    );
    assert_eq!(error.context["previous_operation"], "restore_pause");
    assert_eq!(error.context["intent"], "restore_pause");
}

#[test]
fn rejects_edits_in_locked_or_protected_regions_atomically() {
    let base = base_snapshot();

    let locked_clip = snapshot_after(|value| value["clips"][0]["locked"] = json!(true));
    let request = request_with_edits(json!([
        {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w38"}
    ]));
    let error = assert_error(
        &request,
        &locked_clip,
        SpeechEditErrorCode::LockedRegion,
        "$.edits[0].clip",
    );
    assert_eq!(error.context["kind"], "clip");
    assert_eq!(error.context["id"], "c4");
    assert_eq!(error.context["reason"], "locked");

    let protected_clip = snapshot_after(|value| value["clips"][0]["protected"] = json!(true));
    let error = assert_error(
        &request,
        &protected_clip,
        SpeechEditErrorCode::LockedRegion,
        "$.edits[0].clip",
    );
    assert_eq!(error.context["reason"], "protected");

    let locked_sentence = snapshot_after(|value| value["clips"][0]["sentences"][0]["locked"] = json!(true));
    let error = assert_error(
        &request,
        &locked_sentence,
        SpeechEditErrorCode::LockedRegion,
        "$.edits[0].first",
    );
    assert_eq!(error.context["kind"], "sentence");
    assert_eq!(error.context["id"], "s12");

    let locked_last_word = snapshot_after(|value| value["clips"][0]["sentences"][0]["words"][7]["locked"] = json!(true));
    let error = assert_error(
        &request,
        &locked_last_word,
        SpeechEditErrorCode::LockedRegion,
        "$.edits[0].last_inclusive",
    );
    assert_eq!(error.context["kind"], "word");
    assert_eq!(error.context["id"], "w38");

    let locked_sentence_cover =
        snapshot_after(|value| value["clips"][0]["sentences"][0]["locked"] = json!(true));
    let request = request_with_edits(json!([
        {"op": "cover_speech", "clip": "c4", "sentence": "s12", "shot": "shot7"}
    ]));
    let error = assert_error(
        &request,
        &locked_sentence_cover,
        SpeechEditErrorCode::LockedRegion,
        "$.edits[0].sentence",
    );
    assert_eq!(error.context["kind"], "sentence");

    let protected_word_in_cover = snapshot_after(|value| {
        value["clips"][0]["sentences"][0]["words"][3]["protected"] = json!(true)
    });
    let error = assert_error(
        &request,
        &protected_word_in_cover,
        SpeechEditErrorCode::LockedRegion,
        "$.edits[0].sentence",
    );
    assert_eq!(error.context["kind"], "word");
    assert_eq!(error.context["id"], "w34");
    assert_eq!(error.context["reason"], "protected");

    let locked_shot = snapshot_after(|value| value["shots"][0]["locked"] = json!(true));
    let error = assert_error(
        &request,
        &locked_shot,
        SpeechEditErrorCode::LockedRegion,
        "$.edits[0].shot",
    );
    assert_eq!(error.context["kind"], "shot");
    assert_eq!(error.context["id"], "shot7");

    let locked_join = snapshot_after(|value| value["joins"][0]["locked"] = json!(true));
    let request = request_with_edits(json!([
        {"op": "restore_pause", "join": "j2", "amount": "one_breath"}
    ]));
    let error = assert_error(
        &request,
        &locked_join,
        SpeechEditErrorCode::LockedRegion,
        "$.edits[0].join",
    );
    assert_eq!(error.context["kind"], "join");
    assert_eq!(error.context["id"], "j2");

    // Whole batch is rejected: a valid earlier edit does not let a later edit slip through.
    let request = request_with_edits(json!([
        {"op": "restore_pause", "join": "j2", "amount": "one_breath"},
        {"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w38"}
    ]));
    assert_error(
        &request,
        &locked_clip,
        SpeechEditErrorCode::LockedRegion,
        "$.edits[1].clip",
    );
    // Sanity check that the snapshot itself is valid before locking.
    let request = base_request();
    assert!(validate_speech_request_value(&request, &base).is_ok());
}

#[test]
fn rejects_malformed_json_and_invalid_snapshot_without_panicking() {
    let snapshot = base_snapshot();
    let error = parse_speech_request_json("{not json", &snapshot).expect_err("malformed JSON");
    assert_eq!(error.code, SpeechEditErrorCode::InvalidJson);
    assert_eq!(error.path, "$");
    assert!(error.context["line"].is_number());

    let duplicate_snapshot = snapshot_after(|value| {
        value["clips"][1]["sentences"][0]["words"][0]["id"] = json!("w33");
    });
    let request = base_request();
    let error = assert_error(
        &request,
        &duplicate_snapshot,
        SpeechEditErrorCode::InvalidSnapshot,
        "snapshot",
    );
    assert_eq!(error.context["kind"], "word");
    assert_eq!(error.context["id"], "w33");
    assert_eq!(error.context["reason"], "duplicate_id");
}

#[test]
fn rejects_cross_category_snapshot_id_collisions() {
    let request = base_request();

    // Word ID collides with sentence ID.
    let snapshot = snapshot_after(|value| {
        value["clips"][0]["sentences"][0]["words"][2]["id"] = json!("s12");
    });
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::InvalidSnapshot,
        "snapshot",
    );
    assert_eq!(error.context["kind"], "word");
    assert_eq!(error.context["id"], "s12");
    assert_eq!(error.context["conflicting_kind"], "sentence");
    assert_eq!(error.context["reason"], "duplicate_id");

    // Shot ID collides with clip ID.
    let snapshot = snapshot_after(|value| {
        value["shots"][0]["id"] = json!("c4");
    });
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::InvalidSnapshot,
        "snapshot",
    );
    assert_eq!(error.context["kind"], "shot");
    assert_eq!(error.context["id"], "c4");
    assert_eq!(error.context["conflicting_kind"], "clip");

    // Join ID collides with clip ID.
    let snapshot = snapshot_after(|value| {
        value["joins"][0]["id"] = json!("c4");
    });
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::InvalidSnapshot,
        "snapshot",
    );
    assert_eq!(error.context["kind"], "join");
    assert_eq!(error.context["id"], "c4");
    assert_eq!(error.context["conflicting_kind"], "clip");
}

#[test]
fn rejects_blank_or_padded_join_sources_and_padded_identifiers() {
    let request = base_request();

    for (left, right, field) in [
        ("", "", "left_source"),
        ("   ", "   ", "left_source"),
        ("assetA", "", "right_source"),
        ("assetA", " \t ", "right_source"),
    ] {
        let snapshot = snapshot_after(|value| {
            value["joins"][0]["left_source"] = json!(left);
            value["joins"][0]["right_source"] = json!(right);
        });
        let error = assert_error(
            &request,
            &snapshot,
            SpeechEditErrorCode::InvalidSnapshot,
            "snapshot",
        );
        assert_eq!(error.context["kind"], "join");
        assert_eq!(error.context["id"], "j2");
        assert_eq!(error.context["field"], field);
        assert_eq!(error.context["reason"], "empty_source");
    }

    let snapshot = snapshot_after(|value| {
        value["joins"][0]["left_source"] = json!(" assetA");
    });
    let error = assert_error(
        &request,
        &snapshot,
        SpeechEditErrorCode::InvalidSnapshot,
        "snapshot",
    );
    assert_eq!(error.context["field"], "left_source");
    assert_eq!(error.context["reason"], "padded_source");

    let padded_snapshot = snapshot_after(|value| {
        value["clips"][0]["id"] = json!(" c4 ");
    });
    let error = assert_error(
        &request,
        &padded_snapshot,
        SpeechEditErrorCode::InvalidSnapshot,
        "snapshot",
    );
    assert_eq!(error.context["reason"], "padded_id");

    let mut padded_request_id = request.clone();
    padded_request_id["request_id"] = json!(" edit-42 ");
    let error = assert_error(
        &padded_request_id,
        &base_snapshot(),
        SpeechEditErrorCode::InvalidValue,
        "$.request_id",
    );
    assert_eq!(error.context["reason"], "must not have surrounding whitespace");

    let mut padded_clip_ref = request.clone();
    padded_clip_ref["edits"] = json!([
        {"op": "remove_words", "clip": " c4 ", "first": "w33", "last_inclusive": "w38"}
    ]);
    let error = assert_error(
        &padded_clip_ref,
        &base_snapshot(),
        SpeechEditErrorCode::InvalidValue,
        "$.edits[0].clip",
    );
    assert_eq!(error.context["reason"], "must not have surrounding whitespace");
}

#[test]
fn classifies_additional_manual_fields_and_rejects_mixed_low_level_aliases() {
    let snapshot = base_snapshot();
    for field in ["at_ms", "speed", "trim_silences"] {
        let mut request = base_request();
        request[field] = json!(1);
        let error = assert_error(
            &request,
            &snapshot,
            SpeechEditErrorCode::UnknownField,
            &format!("$.{field}"),
        );
        assert_eq!(error.context["manual_or_low_level"], true, "field {field}");
    }
}

#[test]
fn legacy_manual_project_edit_json_still_parses_and_speech_rejects_low_level_mix() {
    let legacy = json!({
        "expected_revision": "v3",
        "operations": [
            {"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 120},
            {"op": "remove_ranges", "ranges": [{"start_frame": 10, "end_frame": 20}]},
            {"op": "trim_start", "clip_id": "c1", "frames": 5},
            {"op": "set_clip", "clip_id": "c1", "speed": 1.25}
        ],
        "overlay_ops": [
            {"op": "add", "source": {"kind": "asset", "id": "a1"}, "start_frame": 0, "end_frame": 60}
        ],
        "caption_ops": [
            {"op": "add", "start_frame": 0, "end_frame": 20, "text": "字幕"}
        ],
        "cue_ops": [
            {"op": "add", "sound_id": "s1", "role": "effect", "at_ms": 0, "duration_ms": 100, "gain_db": 0}
        ]
    });
    let edit: cutline::project::Edit =
        serde_json::from_value(legacy.clone()).expect("legacy manual Edit JSON must keep parsing");
    assert_eq!(edit.expected_revision.as_deref(), Some("v3"));
    assert_eq!(edit.operations.len(), 4);
    assert!(matches!(
        &edit.operations[0],
        cutline::project::Operation::Append { asset_id, in_frame, out_frame, .. }
            if asset_id == "a1" && *in_frame == 0 && *out_frame == 120
    ));
    assert!(matches!(
        &edit.operations[1],
        cutline::project::Operation::RemoveRanges { ranges }
            if ranges.len() == 1 && ranges[0].start_frame == 10 && ranges[0].end_frame == 20
    ));
    assert_eq!(edit.overlay_ops.len(), 1);
    assert_eq!(edit.caption_ops.len(), 1);
    assert_eq!(edit.cue_ops.len(), 1);

    // The speech v1 request must not accept the same low-level fields mixed in.
    let mut speech_request = base_request();
    speech_request["keep_segments"] = json!({"segments": [1]});
    let snapshot = base_snapshot();
    let error = assert_error(
        &speech_request,
        &snapshot,
        SpeechEditErrorCode::UnknownField,
        "$.keep_segments",
    );
    assert_eq!(error.context["manual_or_low_level"], true);
}
