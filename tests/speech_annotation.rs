//! T11-A：中文口播标注集第一步的纯 JSON 校验。
//!
//! 只读 `fixtures/speech/v1/` 下的 schema、空数据清单、匿名示例与问卷预留。
//! 本测试不读取真实音频/转写，不运行转写或剪辑，也不代表 30 段语料已齐或已有投票结果。
//!
//! 口径：
//! - `schema_version` 固定为 1；v1 内可新增可选字段，破坏性变更须升级版本目录。
//! - 时间为 0 起算的整数绝对源帧，25/1 fps，区间一律左闭右开 `[start, start < end)`。
//! - 原文 `text` 与 `char_range` 使用 Unicode 字符下标，左闭右开。
//! - 保护区间与可删候选冲突时只能标 `forbid`；画面依赖 `must_keep_silence` 区间不得被当静音删除。
//! - manifest 必须保持 `template_only`、0 段、目标 30 段、留出 10 段与防泄漏声明。

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

const MANIFEST_JSON: &str = include_str!("fixtures/speech/v1/manifest.json");
const SCHEMA_JSON: &str = include_str!("fixtures/speech/v1/schema.json");
const TEMPLATE_JSON: &str = include_str!("fixtures/speech/v1/template.json");
const QUESTIONNAIRE_JSON: &str = include_str!("fixtures/speech/v1/questionnaire_schema.json");
const ANNOTATIONS_JSONL: &str = include_str!("fixtures/speech/v1/annotations.jsonl");

const NEG_JSON: &str = include_str!("fixtures/speech/v1/samples/sample-neg-01.json");
const CORR_JSON: &str = include_str!("fixtures/speech/v1/samples/sample-corr-01.json");
const REP_JSON: &str = include_str!("fixtures/speech/v1/samples/sample-rep-01.json");
const DEMO_JSON: &str = include_str!("fixtures/speech/v1/samples/sample-demo-01.json");

const SAMPLE_FPS_NUM: i64 = 25;
const SAMPLE_FPS_DEN: i64 = 1;

const ROOT_FIELDS: &[&str] = &[
    "schema_version",
    "id",
    "asset_code",
    "tag",
    "language",
    "source_type",
    "split",
    "speaker_id_group",
    "source_group",
    "transcript_version",
    "duration_frames",
    "timebase",
    "text",
    "words",
    "protected",
    "deletable_ranges",
    "cut_windows",
    "visual_dependencies",
    "disputes",
    "annotator",
    "notes",
    "confidence",
];
const TIMEBASE_FIELDS: &[&str] = &["fps_num", "fps_den", "unit", "interval"];
const WORD_FIELDS: &[&str] = &["id", "text", "start_frame", "end_frame"];
const PROTECTED_FIELDS: &[&str] = &[
    "id",
    "kind",
    "quote",
    "char_range",
    "word_ids",
    "frame_range",
    "confidence",
    "reason",
    "deletion_policy",
];
const DELETABLE_FIELDS: &[&str] = &[
    "id",
    "quote",
    "char_range",
    "word_ids",
    "frame_range",
    "decision",
    "reason",
];
const CUT_WINDOW_FIELDS: &[&str] = &[
    "id",
    "start_frame",
    "end_frame",
    "fps_num",
    "fps_den",
    "unit",
    "interval",
    "kind",
    "boundary",
    "between_word_ids",
    "related_deletion",
    "note",
];
const VISUAL_FIELDS: &[&str] = &[
    "id",
    "type",
    "action",
    "quote",
    "word_ids",
    "frame_range",
    "reason",
    "must_keep_silence",
];
const DISPUTE_FIELDS: &[&str] = &[
    "id",
    "category",
    "reason",
    "severity",
    "requires_human_review",
    "word_ids",
];
const ANNOTATOR_FIELDS: &[&str] = &[
    "annotator_id",
    "annotation_version",
    "annotated_at",
    "independent_judgment",
    "method",
];
const MANIFEST_FIELDS: &[&str] = &[
    "schema_version",
    "schema_file",
    "status",
    "dataset_count",
    "target_count",
    "reserved_holdout_count",
    "authorized_audio_included",
    "note",
    "reserved_split",
    "fields",
    "questionnaire",
    "examples",
    "empty_annotations",
    "real_audio_or_transcripts_included",
];

const SAMPLE_TAGS: &[&str] = &[
    "negation",
    "correction",
    "repetition_emphasis",
    "demo_pause",
    "other",
];
const PROTECTED_KINDS: &[&str] = &[
    "negation",
    "number",
    "unit",
    "corrected_amount",
    "correction_marker",
    "repetition_emphasis",
    "conclusion",
    "action_instruction",
    "name",
    "causal",
    "quote",
    "locked_region",
    "other",
];
const DELETION_DECISIONS: &[&str] = &["allow", "conditional_allow", "forbid"];
const CUT_WINDOW_KINDS: &[&str] = &["deletion_join", "silence_safe", "entry", "exit"];
const BOUNDARY_TYPES: &[&str] = &["word_boundary", "silence_safe"];
const VISUAL_TYPES: &[&str] = &[
    "screen_action",
    "screen_demo",
    "action_result",
    "action_pause",
    "other",
];
const DISPUTE_CATEGORIES: &[&str] = &["ambiguity", "low_confidence", "human_review", "other"];
const SEVERITIES: &[&str] = &["low", "medium", "high"];

#[derive(Clone)]
struct WordSpan {
    text: String,
    start: i64,
    end: i64,
}

fn parse_json(text: &str, label: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|error| panic!("{label}: JSON 解析失败：{error}"))
}

fn as_object<'a>(value: &'a Value, path: &str) -> &'a Map<String, Value> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("{path}: 必须是 JSON 对象"))
}

fn as_array<'a>(value: &'a Value, path: &str) -> &'a Vec<Value> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("{path}: 必须是 JSON 数组"))
}

fn require_fields(object: &Map<String, Value>, fields: &[&str], path: &str) {
    let missing: Vec<&str> = fields
        .iter()
        .copied()
        .filter(|field| !object.contains_key(*field))
        .collect();
    assert!(
        missing.is_empty(),
        "{path}: 缺少必需字段 {missing:?}（未知请显式填 null 或空数组）"
    );
}

fn string_field<'a>(object: &'a Map<String, Value>, key: &str, path: &str) -> &'a str {
    let value = object
        .get(key)
        .unwrap_or_else(|| panic!("{path}.{key}: 缺少字段"));
    let text = value
        .as_str()
        .unwrap_or_else(|| panic!("{path}.{key}: 必须是字符串"));
    assert!(!text.trim().is_empty(), "{path}.{key}: 不能为空");
    text
}

fn i64_field(object: &Map<String, Value>, key: &str, path: &str) -> i64 {
    let value = object
        .get(key)
        .unwrap_or_else(|| panic!("{path}.{key}: 缺少字段"));
    value
        .as_i64()
        .unwrap_or_else(|| panic!("{path}.{key}: 必须是整数"))
}

fn f64_field(object: &Map<String, Value>, key: &str, path: &str) -> f64 {
    let value = object
        .get(key)
        .unwrap_or_else(|| panic!("{path}.{key}: 缺少字段"));
    value
        .as_f64()
        .unwrap_or_else(|| panic!("{path}.{key}: 必须是数值"))
}

fn bool_field(object: &Map<String, Value>, key: &str, path: &str) -> bool {
    let value = object
        .get(key)
        .unwrap_or_else(|| panic!("{path}.{key}: 缺少字段"));
    value
        .as_bool()
        .unwrap_or_else(|| panic!("{path}.{key}: 必须是布尔值"))
}

fn array_field<'a>(object: &'a Map<String, Value>, key: &str, path: &str) -> &'a Vec<Value> {
    let value = object
        .get(key)
        .unwrap_or_else(|| panic!("{path}.{key}: 缺少字段"));
    as_array(value, &format!("{path}.{key}"))
}

fn object_field<'a>(object: &'a Map<String, Value>, key: &str, path: &str) -> &'a Map<String, Value> {
    let value = object
        .get(key)
        .unwrap_or_else(|| panic!("{path}.{key}: 缺少字段"));
    as_object(value, &format!("{path}.{key}"))
}

fn strings_field(object: &Map<String, Value>, key: &str, path: &str) -> Vec<String> {
    array_field(object, key, path)
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let item_path = format!("{path}.{key}[{index}]");
            let text = value
                .as_str()
                .unwrap_or_else(|| panic!("{item_path}: 必须是字符串"));
            assert!(!text.trim().is_empty(), "{item_path}: 不能为空");
            text.to_owned()
        })
        .collect()
}

fn parse_interval(value: &Value, path: &str) -> (i64, i64) {
    let array = as_array(value, path);
    assert_eq!(array.len(), 2, "{path}: 区间必须为 [start, end]");
    let start = array[0]
        .as_i64()
        .unwrap_or_else(|| panic!("{path}[0]: 必须是整数"));
    let end = array[1]
        .as_i64()
        .unwrap_or_else(|| panic!("{path}[1]: 必须是整数"));
    assert!(start >= 0, "{path}: 起点不能为负，收到 {start}");
    assert!(
        start < end,
        "{path}: 区间必须 start < end（左闭右开），收到 [{start}, {end})"
    );
    (start, end)
}

fn interval_field(object: &Map<String, Value>, key: &str, path: &str) -> (i64, i64) {
    let value = object
        .get(key)
        .unwrap_or_else(|| panic!("{path}.{key}: 缺少字段"));
    parse_interval(value, &format!("{path}.{key}"))
}

fn assert_within_duration(range: (i64, i64), duration: i64, path: &str) {
    assert!(
        range.1 <= duration,
        "{path}: 区间 {:?} 超出 duration_frames={duration}",
        range
    );
}

fn ranges_overlap(a: (i64, i64), b: (i64, i64)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

fn enum_check(value: &str, allowed: &[&str], path: &str) {
    assert!(
        allowed.contains(&value),
        "{path}: 非法值 {value:?}，只允许 {allowed:?}"
    );
}

fn assert_unique(seen: &mut HashSet<String>, value: &str, path: &str) {
    assert!(seen.insert(value.to_owned()), "{path}: 重复 id {value:?}");
}

fn check_char_quote(text: &str, range: (i64, i64), quote: &str, path: &str) {
    let chars: Vec<char> = text.chars().collect();
    assert!(
        range.0 >= 0 && range.1 <= chars.len() as i64,
        "{path}: char_range {:?} 超出原文长度 {}",
        range,
        chars.len()
    );
    let actual: String = chars[range.0 as usize..range.1 as usize].iter().collect();
    assert_eq!(actual, quote, "{path}: char_range 对应原文与 quote 不一致");
}

fn word_span(
    words: &HashMap<String, WordSpan>,
    word_ids: &[String],
    path: &str,
) -> (i64, i64) {
    assert!(!word_ids.is_empty(), "{path}: word_ids 不能为空");
    let mut start = i64::MAX;
    let mut end = i64::MIN;
    for word_id in word_ids {
        let span = words
            .get(word_id)
            .unwrap_or_else(|| panic!("{path}: 引用了不存在的词 ID {word_id:?}"));
        start = start.min(span.start);
        end = end.max(span.end);
    }
    (start, end)
}

fn check_date(value: &str, path: &str) {
    let parts: Vec<&str> = value.split('-').collect();
    assert_eq!(parts.len(), 3, "{path}: 日期需为 YYYY-MM-DD，收到 {value:?}");
    let year: u32 = parts[0]
        .parse()
        .unwrap_or_else(|_| panic!("{path}: 年份非法 {value:?}"));
    let month: u32 = parts[1]
        .parse()
        .unwrap_or_else(|_| panic!("{path}: 月份非法 {value:?}"));
    let day: u32 = parts[2]
        .parse()
        .unwrap_or_else(|_| panic!("{path}: 日期非法 {value:?}"));
    assert!(
        (2000..=2100).contains(&year)
            && (1..=12).contains(&month)
            && (1..=31).contains(&day)
            && parts[0].len() == 4
            && parts[1].len() == 2
            && parts[2].len() == 2,
        "{path}: 日期需为 YYYY-MM-DD，收到 {value:?}"
    );
}

fn validate_timebase(root: &Map<String, Value>, label: &str) {
    let timebase = object_field(root, "timebase", label);
    let path = format!("{label}.timebase");
    require_fields(timebase, TIMEBASE_FIELDS, &path);
    assert_eq!(
        i64_field(timebase, "fps_num", &path),
        SAMPLE_FPS_NUM,
        "{path}.fps_num 应为 {SAMPLE_FPS_NUM}"
    );
    assert_eq!(
        i64_field(timebase, "fps_den", &path),
        SAMPLE_FPS_DEN,
        "{path}.fps_den 应为 {SAMPLE_FPS_DEN}"
    );
    assert_eq!(string_field(timebase, "unit", &path), "frame");
    assert_eq!(string_field(timebase, "interval", &path), "[start,end)");
}

fn validate_sample(
    value: &Value,
    expected_asset: &str,
    expected_tag: &str,
    seen_annotators: &mut HashSet<String>,
) {
    let label = expected_asset;
    let root = as_object(value, label);
    require_fields(root, ROOT_FIELDS, label);
    assert_eq!(
        i64_field(root, "schema_version", label),
        1,
        "{label}: 仅支持 schema_version 1"
    );

    let id = string_field(root, "id", label);
    assert!(id.starts_with("ann-"), "{label}: id 需为匿名标注代号");
    let asset_code = string_field(root, "asset_code", label);
    assert_eq!(asset_code, expected_asset, "{label}: asset_code 不符");
    let tag = string_field(root, "tag", label);
    assert_eq!(tag, expected_tag, "{label}: tag 不符");
    enum_check(tag, SAMPLE_TAGS, &format!("{label}.tag"));
    assert!(
        string_field(root, "language", label).starts_with("zh"),
        "{label}.language 需为中文"
    );
    assert_eq!(
        string_field(root, "source_type", label),
        "synthetic_example_no_audio",
        "{label}: 示例不得声称包含真实音频"
    );
    assert_eq!(
        string_field(root, "split", label),
        "example",
        "{label}: 示例的 split 应为 example，真实数据才用 development/holdout"
    );
    assert!(string_field(root, "speaker_id_group", label).starts_with("anon-"));
    assert!(string_field(root, "source_group", label).starts_with("synthetic-"));
    string_field(root, "transcript_version", label);
    string_field(root, "notes", label);

    let confidence = f64_field(root, "confidence", label);
    assert!(
        (0.0..=1.0).contains(&confidence),
        "{label}.confidence 必须在 0..=1，收到 {confidence}"
    );

    let duration = i64_field(root, "duration_frames", label);
    assert!(duration > 0, "{label}.duration_frames 必须大于 0");
    validate_timebase(root, label);

    let text = string_field(root, "text", label).to_owned();

    let mut word_map: HashMap<String, WordSpan> = HashMap::new();
    let mut word_seen = HashSet::new();
    let mut previous_end = 0_i64;
    for (index, word_value) in array_field(root, "words", label).iter().enumerate() {
        let path = format!("{label}.words[{index}]");
        let word = as_object(word_value, &path);
        require_fields(word, WORD_FIELDS, &path);
        let word_id = string_field(word, "id", &path).to_owned();
        assert_unique(&mut word_seen, &word_id, &path);
        let word_text = string_field(word, "text", &path).to_owned();
        assert!(
            text.contains(&word_text),
            "{path}: 词文本 {word_text:?} 未出现在原文中"
        );
        let start = i64_field(word, "start_frame", &path);
        let end = i64_field(word, "end_frame", &path);
        assert!(start >= 0, "{path}: start_frame 不能为负");
        assert!(start < end, "{path}: 词区间必须 start_frame < end_frame");
        assert!(end <= duration, "{path}: 词区间超出 duration_frames={duration}");
        assert!(
            start >= previous_end,
            "{path}: 词区间必须按帧排序且不重叠（start={start}, prev_end={previous_end}）"
        );
        previous_end = end;
        word_map.insert(
            word_id,
            WordSpan {
                text: word_text,
                start,
                end,
            },
        );
    }
    assert!(!word_map.is_empty(), "{label}.words 不能为空");

    let mut protected_seen = HashSet::new();
    let mut protected_ranges: Vec<((i64, i64), String)> = Vec::new();
    let protected_values = array_field(root, "protected", label);
    assert!(!protected_values.is_empty(), "{label}.protected 不能为空");
    for (index, value) in protected_values.iter().enumerate() {
        let path = format!("{label}.protected[{index}]");
        let entry = as_object(value, &path);
        require_fields(entry, PROTECTED_FIELDS, &path);
        let protected_id = string_field(entry, "id", &path).to_owned();
        assert_unique(&mut protected_seen, &protected_id, &path);
        let kind = string_field(entry, "kind", &path);
        enum_check(kind, PROTECTED_KINDS, &format!("{path}.kind"));
        let quote = string_field(entry, "quote", &path);
        let char_range = interval_field(entry, "char_range", &path);
        check_char_quote(&text, char_range, quote, &path);
        let word_ids = strings_field(entry, "word_ids", &path);
        let frame_range = interval_field(entry, "frame_range", &path);
        assert_within_duration(frame_range, duration, &path);
        assert_eq!(
            frame_range,
            word_span(&word_map, &word_ids, &path),
            "{path}: frame_range 应等于引用词的首尾范围"
        );
        let confidence = f64_field(entry, "confidence", &path);
        assert!(
            (0.0..=1.0).contains(&confidence),
            "{path}.confidence 必须在 0..=1"
        );
        string_field(entry, "reason", &path);
        assert_eq!(
            string_field(entry, "deletion_policy", &path),
            "forbid",
            "{path}: 保护内容只能标为 forbid"
        );
        protected_ranges.push((frame_range, protected_id));
    }

    let mut deletable_seen = HashSet::new();
    let deletable_values = array_field(root, "deletable_ranges", label);
    assert!(
        !deletable_values.is_empty(),
        "{label}.deletable_ranges 不能为空"
    );
    let mut allowed_deletions: Vec<((i64, i64), String)> = Vec::new();
    for (index, value) in deletable_values.iter().enumerate() {
        let path = format!("{label}.deletable_ranges[{index}]");
        let entry = as_object(value, &path);
        require_fields(entry, DELETABLE_FIELDS, &path);
        let deletion_id = string_field(entry, "id", &path).to_owned();
        assert_unique(&mut deletable_seen, &deletion_id, &path);
        let quote = string_field(entry, "quote", &path);
        let char_range = interval_field(entry, "char_range", &path);
        check_char_quote(&text, char_range, quote, &path);
        let word_ids = strings_field(entry, "word_ids", &path);
        let frame_range = interval_field(entry, "frame_range", &path);
        assert_within_duration(frame_range, duration, &path);
        assert_eq!(
            frame_range,
            word_span(&word_map, &word_ids, &path),
            "{path}: frame_range 应等于引用词的首尾范围"
        );
        let decision = string_field(entry, "decision", &path);
        enum_check(decision, DELETION_DECISIONS, &format!("{path}.decision"));
        string_field(entry, "reason", &path);
        for (protected_range, protected_id) in &protected_ranges {
            if ranges_overlap(frame_range, *protected_range) {
                assert_eq!(
                    decision, "forbid",
                    "{path}: 可删候选与保护内容 {protected_id} 重叠时必须标 forbid"
                );
            }
        }
        if decision != "forbid" {
            allowed_deletions.push((frame_range, deletion_id));
        }
    }

    let mut cut_seen = HashSet::new();
    let cut_values = array_field(root, "cut_windows", label);
    assert!(!cut_values.is_empty(), "{label}.cut_windows 不能为空");
    for (index, value) in cut_values.iter().enumerate() {
        let path = format!("{label}.cut_windows[{index}]");
        let entry = as_object(value, &path);
        require_fields(entry, CUT_WINDOW_FIELDS, &path);
        let window_id = string_field(entry, "id", &path).to_owned();
        assert_unique(&mut cut_seen, &window_id, &path);
        let start = i64_field(entry, "start_frame", &path);
        let end = i64_field(entry, "end_frame", &path);
        assert!(start >= 0, "{path}: start_frame 不能为负");
        assert!(start < end, "{path}: 剪点窗口必须 start < end");
        assert!(end <= duration, "{path}: 剪点窗口超出 duration_frames={duration}");
        assert_eq!(
            i64_field(entry, "fps_num", &path),
            SAMPLE_FPS_NUM,
            "{path}: fps_num 需与 timebase 一致"
        );
        assert_eq!(
            i64_field(entry, "fps_den", &path),
            SAMPLE_FPS_DEN,
            "{path}: fps_den 需与 timebase 一致"
        );
        assert_eq!(string_field(entry, "unit", &path), "frame");
        assert_eq!(string_field(entry, "interval", &path), "[start,end)");
        enum_check(
            string_field(entry, "kind", &path),
            CUT_WINDOW_KINDS,
            &format!("{path}.kind"),
        );
        enum_check(
            string_field(entry, "boundary", &path),
            BOUNDARY_TYPES,
            &format!("{path}.boundary"),
        );
        let between = strings_field(entry, "between_word_ids", &path);
        assert_eq!(between.len(), 2, "{path}.between_word_ids 需要两个词 ID");
        let before = word_map
            .get(&between[0])
            .unwrap_or_else(|| panic!("{path}: 不存在词 ID {:?}", between[0]));
        let after = word_map
            .get(&between[1])
            .unwrap_or_else(|| panic!("{path}: 不存在词 ID {:?}", between[1]));
        assert!(
            before.end <= start,
            "{path}: 窗口起点 {start} 早于前词 {:?} 的结束帧 {}",
            before.text,
            before.end
        );
        assert!(
            end <= after.start,
            "{path}: 窗口终点 {end} 晚于后词 {:?} 的开始帧 {}",
            after.text,
            after.start
        );
        let related_deletion = string_field(entry, "related_deletion", &path);
        assert!(
            deletable_seen.contains(related_deletion),
            "{path}: related_deletion 引用不存在的可删条目 {related_deletion:?}"
        );
        string_field(entry, "note", &path);
        for (protected_range, protected_id) in &protected_ranges {
            assert!(
                !ranges_overlap((start, end), *protected_range),
                "{path}: 剪点窗口不得与保护区间 {protected_id} 重叠"
            );
        }
    }

    let mut visual_seen = HashSet::new();
    let mut visual_ranges: Vec<((i64, i64), String, bool)> = Vec::new();
    for (index, value) in array_field(root, "visual_dependencies", label).iter().enumerate() {
        let path = format!("{label}.visual_dependencies[{index}]");
        let entry = as_object(value, &path);
        require_fields(entry, VISUAL_FIELDS, &path);
        let visual_id = string_field(entry, "id", &path).to_owned();
        assert_unique(&mut visual_seen, &visual_id, &path);
        let visual_type = string_field(entry, "type", &path);
        enum_check(visual_type, VISUAL_TYPES, &format!("{path}.type"));
        string_field(entry, "action", &path);
        let quote = string_field(entry, "quote", &path);
        assert!(
            text.contains(quote),
            "{path}: 画面依赖 quote {quote:?} 未出现在原文中"
        );
        let word_ids = strings_field(entry, "word_ids", &path);
        for word_id in &word_ids {
            assert!(
                word_map.contains_key(word_id),
                "{path}: 引用了不存在的词 ID {word_id:?}"
            );
        }
        let frame_range = interval_field(entry, "frame_range", &path);
        assert_within_duration(frame_range, duration, &path);
        string_field(entry, "reason", &path);
        let must_keep_silence = bool_field(entry, "must_keep_silence", &path);
        if must_keep_silence {
            for (deletion_range, deletion_id) in &allowed_deletions {
                assert!(
                    !ranges_overlap(frame_range, *deletion_range),
                    "{path}: must_keep_silence 区间与可删候选 {deletion_id} 重叠，演示停顿不得被当静音删除"
                );
            }
        }
        visual_ranges.push((frame_range, visual_type.to_owned(), must_keep_silence));
    }

    let mut dispute_seen = HashSet::new();
    let dispute_values = array_field(root, "disputes", label);
    assert!(!dispute_values.is_empty(), "{label}.disputes 不能为空");
    let mut any_requires_review = false;
    for (index, value) in dispute_values.iter().enumerate() {
        let path = format!("{label}.disputes[{index}]");
        let entry = as_object(value, &path);
        require_fields(entry, DISPUTE_FIELDS, &path);
        let dispute_id = string_field(entry, "id", &path).to_owned();
        assert_unique(&mut dispute_seen, &dispute_id, &path);
        let category = string_field(entry, "category", &path);
        enum_check(category, DISPUTE_CATEGORIES, &format!("{path}.category"));
        string_field(entry, "reason", &path);
        let severity = string_field(entry, "severity", &path);
        enum_check(severity, SEVERITIES, &format!("{path}.severity"));
        let requires_review = bool_field(entry, "requires_human_review", &path);
        any_requires_review |= requires_review;
        let word_ids = strings_field(entry, "word_ids", &path);
        for word_id in &word_ids {
            assert!(
                word_map.contains_key(word_id),
                "{path}: 引用了不存在的词 ID {word_id:?}"
            );
        }
    }
    assert!(
        any_requires_review,
        "{label}: 示例争议理由至少一条需标记 requires_human_review"
    );

    let annotator = object_field(root, "annotator", label);
    let annotator_path = format!("{label}.annotator");
    require_fields(annotator, ANNOTATOR_FIELDS, &annotator_path);
    let annotator_id = string_field(annotator, "annotator_id", &annotator_path).to_owned();
    assert!(
        annotator_id.starts_with("anon-annotator-"),
        "{annotator_path}.annotator_id 必须是匿名代号"
    );
    assert!(
        seen_annotators.insert(annotator_id.clone()),
        "{annotator_path}: 标注者 {annotator_id} 重复，示例需独立标注者"
    );
    assert_eq!(
        string_field(annotator, "annotation_version", &annotator_path),
        "t11a-v1"
    );
    check_date(
        string_field(annotator, "annotated_at", &annotator_path),
        &format!("{annotator_path}.annotated_at"),
    );
    assert!(
        bool_field(annotator, "independent_judgment", &annotator_path),
        "{annotator_path}.independent_judgment 必须为 true"
    );
    string_field(annotator, "method", &annotator_path);
    assert!(!annotator.contains_key("name"), "{annotator_path}: 不得含真实姓名字段");
    assert!(!annotator.contains_key("email"), "{annotator_path}: 不得含邮箱字段");

    println!(
        "{label}: schema_version=1 tag={tag} words={} protected={} deletable={} cut_windows={} visual={} disputes={} annotator={annotator_id}",
        word_map.len(),
        protected_ranges.len(),
        deletable_seen.len(),
        cut_seen.len(),
        visual_ranges.len(),
        dispute_seen.len()
    );
}

fn string_set<'a>(values: &[&'a str]) -> HashSet<&'a str> {
    values.iter().copied().collect()
}

fn manifest_string_array(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
) -> Vec<String> {
    strings_field(object, key, path)
}

#[test]
fn manifest_declares_template_only_zero_of_thirty_and_split_rules() {
    let manifest_value = parse_json(MANIFEST_JSON, "manifest");
    let manifest = as_object(&manifest_value, "manifest");
    require_fields(manifest, MANIFEST_FIELDS, "manifest");

    assert_eq!(i64_field(manifest, "schema_version", "manifest"), 1);
    assert_eq!(
        string_field(manifest, "schema_file", "manifest"),
        "schema.json"
    );
    assert_eq!(
        string_field(manifest, "status", "manifest"),
        "template_only",
        "缺授权素材必须保持 template_only"
    );
    assert_eq!(
        i64_field(manifest, "dataset_count", "manifest"),
        0,
        "dataset_count 必须为 0（缺授权素材）"
    );
    assert_eq!(
        i64_field(manifest, "target_count", "manifest"),
        30,
        "首批目标必须明确为 30 段"
    );
    assert_eq!(
        i64_field(manifest, "reserved_holdout_count", "manifest"),
        10,
        "必须预留留出 10 段"
    );
    assert!(
        !bool_field(manifest, "authorized_audio_included", "manifest"),
        "不得声称已包含授权音频"
    );
    assert!(
        !bool_field(
            manifest,
            "real_audio_or_transcripts_included",
            "manifest"
        ),
        "不得声称包含真实音频或完整私有转写"
    );
    let note = string_field(manifest, "note", "manifest");
    assert!(
        note.contains("缺少授权") && note.contains("不能称语料已齐"),
        "manifest.note 必须明确缺授权素材、不能称语料已齐"
    );
    assert!(
        !note.contains("语料已齐。") && !note.contains("30 段已完成"),
        "manifest.note 不得宣称语料已齐或 30 段完成"
    );

    let split = object_field(manifest, "reserved_split", "manifest");
    let split_path = "manifest.reserved_split";
    require_fields(
        split,
        &[
            "target_total",
            "development",
            "holdout_not_for_tuning",
            "split_field",
            "allowed_values",
            "example_value",
            "grouping_fields",
            "holdout_rule",
            "leakage_prevention",
            "leakage_checks",
            "per_sample_fields",
        ],
        split_path,
    );
    assert_eq!(i64_field(split, "target_total", split_path), 30);
    assert_eq!(i64_field(split, "development", split_path), 20);
    assert_eq!(i64_field(split, "holdout_not_for_tuning", split_path), 10);
    assert_eq!(string_field(split, "split_field", split_path), "split");
    let allowed_values = strings_field(split, "allowed_values", split_path);
    assert!(allowed_values.iter().any(|value| value == "development"));
    assert!(allowed_values.iter().any(|value| value == "holdout"));
    assert_eq!(string_field(split, "example_value", split_path), "example");
    let grouping_fields = strings_field(split, "grouping_fields", split_path);
    assert!(grouping_fields.iter().any(|f| f == "speaker_id_group"));
    assert!(grouping_fields.iter().any(|f| f == "source_group"));
    let holdout_rule = string_field(split, "holdout_rule", split_path);
    assert!(
        holdout_rule.contains("不参与调参"),
        "留出规则必须写明不参与调参"
    );
    let leakage = string_field(split, "leakage_prevention", split_path);
    assert!(
        leakage.contains("speaker_id_group") && leakage.contains("source_group"),
        "防泄漏规则必须按 speaker_id_group 与 source_group 分组"
    );
    assert!(
        leakage.contains("同一说话人") && leakage.contains("同源片段"),
        "防泄漏规则必须覆盖同一说话人与同源片段"
    );
    assert!(
        !strings_field(split, "leakage_checks", split_path).is_empty(),
        "leakage_checks 不能为空"
    );
    let split_sample_fields = strings_field(split, "per_sample_fields", split_path);
    for expected in ["asset_code", "speaker_id_group", "source_group", "split"] {
        assert!(
            split_sample_fields.iter().any(|field| field == expected),
            "per_sample_fields 缺少 {expected}"
        );
    }

    let schema_value = parse_json(SCHEMA_JSON, "schema");
    let schema = as_object(&schema_value, "schema");
    require_fields(
        schema,
        &[
            "schema_version",
            "name",
            "description",
            "captures_private_media",
            "interval_convention",
            "required_fields",
            "required_nested_fields",
            "enums",
            "protection_rules",
            "anonymous_identifier_rule",
            "examples_dir",
            "empty_annotations",
        ],
        "schema",
    );
    assert_eq!(i64_field(schema, "schema_version", "schema"), 1);
    assert!(!bool_field(schema, "captures_private_media", "schema"));
    let schema_required_values = strings_field(schema, "required_fields", "schema");
    let schema_required: HashSet<&str> = schema_required_values
        .iter()
        .map(String::as_str)
        .collect();
    let expected_required = string_set(ROOT_FIELDS);
    assert_eq!(
        schema_required, expected_required,
        "schema.required_fields 与校验器必需字段不一致"
    );
    let nested = object_field(schema, "required_nested_fields", "schema");
    for key in [
        "timebase",
        "word",
        "protected",
        "deletable_range",
        "cut_window",
        "visual_dependency",
        "dispute",
        "annotator",
    ] {
        assert!(
            nested.contains_key(key),
            "schema.required_nested_fields 缺少 {key}"
        );
    }
    let schema_enums = object_field(schema, "enums", "schema");
    assert_eq!(
        strings_field(schema_enums, "protected_kinds", "schema.enums"),
        PROTECTED_KINDS
    );
    assert_eq!(
        strings_field(schema_enums, "deletion_decisions", "schema.enums"),
        DELETION_DECISIONS
    );
    assert_eq!(
        strings_field(schema_enums, "cut_window_kinds", "schema.enums"),
        CUT_WINDOW_KINDS
    );
    assert_eq!(
        strings_field(schema_enums, "boundary_types", "schema.enums"),
        BOUNDARY_TYPES
    );
    assert_eq!(
        strings_field(schema_enums, "visual_dependency_types", "schema.enums"),
        VISUAL_TYPES
    );
    assert_eq!(
        strings_field(schema_enums, "dispute_categories", "schema.enums"),
        DISPUTE_CATEGORIES
    );
    assert_eq!(
        strings_field(schema_enums, "severities", "schema.enums"),
        SEVERITIES
    );
    assert_eq!(
        strings_field(schema_enums, "sample_tags", "schema.enums"),
        SAMPLE_TAGS
    );
    assert!(
        array_field(schema, "protection_rules", "schema")
            .iter()
            .all(Value::is_string)
    );
    string_field(schema, "anonymous_identifier_rule", "schema");
    assert_eq!(
        string_field(schema, "examples_dir", "schema"),
        "samples"
    );
    assert_eq!(
        string_field(schema, "empty_annotations", "schema"),
        "annotations.jsonl"
    );

    let fields = object_field(manifest, "fields", "manifest");
    let fields_path = "manifest.fields";
    let manifest_required = strings_field(fields, "annotation_required", fields_path);
    let manifest_required_set: HashSet<&str> = manifest_required.iter().map(String::as_str).collect();
    assert_eq!(
        manifest_required_set, expected_required,
        "manifest.fields.annotation_required 与 schema 必需字段不一致"
    );
    assert_eq!(
        manifest_string_array(fields, "sample_tags", fields_path),
        SAMPLE_TAGS
    );
    assert_eq!(
        manifest_string_array(fields, "protected_kinds", fields_path),
        PROTECTED_KINDS
    );
    assert_eq!(
        manifest_string_array(fields, "deletion_decisions", fields_path),
        DELETION_DECISIONS
    );
    assert_eq!(
        manifest_string_array(fields, "cut_window_kinds", fields_path),
        CUT_WINDOW_KINDS
    );
    assert_eq!(
        manifest_string_array(fields, "boundary_types", fields_path),
        BOUNDARY_TYPES
    );
    assert_eq!(
        manifest_string_array(fields, "visual_dependency_types", fields_path),
        VISUAL_TYPES
    );
    assert_eq!(
        manifest_string_array(fields, "dispute_categories", fields_path),
        DISPUTE_CATEGORIES
    );
    assert_eq!(
        manifest_string_array(fields, "severities", fields_path),
        SEVERITIES
    );
    let manifest_timebase = object_field(fields, "timebase", fields_path);
    assert_eq!(
        i64_field(manifest_timebase, "fps_num", &format!("{fields_path}.timebase")),
        SAMPLE_FPS_NUM
    );
    assert_eq!(
        i64_field(manifest_timebase, "fps_den", &format!("{fields_path}.timebase")),
        SAMPLE_FPS_DEN
    );
    assert_eq!(
        string_field(manifest_timebase, "unit", &format!("{fields_path}.timebase")),
        "frame"
    );
    assert_eq!(
        string_field(
            manifest_timebase,
            "interval",
            &format!("{fields_path}.timebase")
        ),
        "[start,end)"
    );

    let questionnaire_ref = object_field(manifest, "questionnaire", "manifest");
    let qref_path = "manifest.questionnaire";
    require_fields(
        questionnaire_ref,
        &["schema_file", "status", "recorded_votes"],
        qref_path,
    );
    assert_eq!(
        string_field(questionnaire_ref, "schema_file", qref_path),
        "questionnaire_schema.json"
    );
    assert_eq!(
        string_field(questionnaire_ref, "status", qref_path),
        "reserved_for_t11_b"
    );
    assert_eq!(i64_field(questionnaire_ref, "recorded_votes", qref_path), 0);

    let examples = array_field(manifest, "examples", "manifest");
    assert_eq!(examples.len(), 4, "应有否定、纠错、重复强调、演示停顿 4 条示例");
    let expected_examples = [
        ("sample-neg-01", "negation_protection"),
        ("sample-corr-01", "correction_protection"),
        ("sample-rep-01", "repetition_emphasis_protection"),
        ("sample-demo-01", "demo_pause_visual_dependency"),
    ];
    for (index, (asset, focus)) in expected_examples.iter().enumerate() {
        let path = format!("manifest.examples[{index}]");
        let entry = as_object(&examples[index], &path);
        require_fields(entry, &["asset_code", "path", "focus"], &path);
        assert_eq!(string_field(entry, "asset_code", &path), *asset);
        assert_eq!(
            string_field(entry, "path", &path),
            format!("samples/{asset}.json")
        );
        assert_eq!(string_field(entry, "focus", &path), *focus);
    }

    assert_eq!(
        string_field(manifest, "empty_annotations", "manifest"),
        "annotations.jsonl"
    );
    assert!(
        ANNOTATIONS_JSONL.trim().is_empty(),
        "缺授权素材时 annotations.jsonl 必须为空文件（0 行）"
    );

    let template_value = parse_json(TEMPLATE_JSON, "template");
    let template = as_object(&template_value, "template");
    require_fields(template, ROOT_FIELDS, "template");
    assert_eq!(i64_field(template, "schema_version", "template"), 1);
    for field in [
        "id",
        "asset_code",
        "tag",
        "language",
        "source_type",
        "split",
        "speaker_id_group",
        "source_group",
        "transcript_version",
        "duration_frames",
        "text",
        "notes",
        "confidence",
    ] {
        assert!(
            template.get(field).is_some_and(Value::is_null),
            "template.{field} 应为 null 占位"
        );
    }
    for field in [
        "words",
        "protected",
        "deletable_ranges",
        "cut_windows",
        "visual_dependencies",
        "disputes",
    ] {
        assert!(
            array_field(template, field, "template").is_empty(),
            "template.{field} 应为空数组"
        );
    }
    let template_timebase = object_field(template, "timebase", "template");
    require_fields(template_timebase, TIMEBASE_FIELDS, "template.timebase");
    assert_eq!(
        i64_field(template_timebase, "fps_num", "template.timebase"),
        SAMPLE_FPS_NUM
    );
    let template_annotator = object_field(template, "annotator", "template");
    require_fields(template_annotator, ANNOTATOR_FIELDS, "template.annotator");
    assert!(template_annotator
        .get("annotator_id")
        .is_some_and(Value::is_null));
    assert_eq!(
        string_field(template_annotator, "annotation_version", "template.annotator"),
        "t11a-v1"
    );

    let questionnaire_value = parse_json(QUESTIONNAIRE_JSON, "questionnaire");
    let questionnaire = as_object(&questionnaire_value, "questionnaire");
    require_fields(
        questionnaire,
        &[
            "schema_version",
            "status",
            "note",
            "independent_judgment",
            "randomized_pairwise",
            "vote_record_required_fields",
            "recorded_votes",
        ],
        "questionnaire",
    );
    assert_eq!(
        i64_field(questionnaire, "schema_version", "questionnaire"),
        1
    );
    assert_eq!(
        string_field(questionnaire, "status", "questionnaire"),
        "reserved_for_t11_b"
    );
    string_field(questionnaire, "note", "questionnaire");

    let independent = object_field(questionnaire, "independent_judgment", "questionnaire");
    let ind_path = "questionnaire.independent_judgment";
    require_fields(
        independent,
        &[
            "enabled",
            "description",
            "holdout_segments",
            "voters_per_segment",
            "native_speaker_required",
            "blind_versions",
            "choices",
            "reason_required_if_rather_reselect",
            "human_reference_mixins",
            "recommended_threshold",
        ],
        ind_path,
    );
    assert!(!bool_field(independent, "enabled", ind_path));
    string_field(independent, "description", ind_path);
    assert_eq!(i64_field(independent, "holdout_segments", ind_path), 10);
    assert_eq!(i64_field(independent, "voters_per_segment", ind_path), 3);
    assert!(bool_field(independent, "native_speaker_required", ind_path));
    assert!(bool_field(independent, "blind_versions", ind_path));
    let choices = strings_field(independent, "choices", ind_path);
    assert!(choices.iter().any(|c| c == "continue_refining"));
    assert!(choices.iter().any(|c| c == "rather_reselect"));
    assert!(bool_field(
        independent,
        "reason_required_if_rather_reselect",
        ind_path
    ));
    assert_eq!(
        string_field(independent, "human_reference_mixins", ind_path),
        "separate_statistics"
    );
    let threshold = object_field(independent, "recommended_threshold", ind_path);
    let threshold_path = format!("{ind_path}.recommended_threshold");
    assert_eq!(
        i64_field(
            threshold,
            "segments_with_at_least_2_continue_refining",
            &threshold_path
        ),
        8
    );
    assert_eq!(
        i64_field(threshold, "total_holdout_segments", &threshold_path),
        10
    );

    let pairwise = object_field(questionnaire, "randomized_pairwise", "questionnaire");
    let pair_path = "questionnaire.randomized_pairwise";
    require_fields(
        pairwise,
        &[
            "enabled",
            "description",
            "randomize_order",
            "order_options",
            "outcomes",
            "target_candidate_win_rate",
            "win_rate_denominator",
            "ties_reported_separately",
            "keep_raw_votes",
            "semantic_error_blocks_release",
        ],
        pair_path,
    );
    assert!(!bool_field(pairwise, "enabled", pair_path));
    string_field(pairwise, "description", pair_path);
    assert!(bool_field(pairwise, "randomize_order", pair_path));
    let order_options = strings_field(pairwise, "order_options", pair_path);
    assert!(order_options.iter().any(|o| o == "current_first"));
    assert!(order_options.iter().any(|o| o == "candidate_first"));
    let outcomes = strings_field(pairwise, "outcomes", pair_path);
    assert!(outcomes.iter().any(|o| o == "candidate_better"));
    assert!(outcomes.iter().any(|o| o == "current_better"));
    assert!(outcomes.iter().any(|o| o == "tie"));
    assert_eq!(
        f64_field(pairwise, "target_candidate_win_rate", pair_path),
        0.7
    );
    string_field(pairwise, "win_rate_denominator", pair_path);
    assert!(bool_field(pairwise, "ties_reported_separately", pair_path));
    assert!(bool_field(pairwise, "keep_raw_votes", pair_path));
    assert!(bool_field(
        pairwise,
        "semantic_error_blocks_release",
        pair_path
    ));
    assert!(
        !strings_field(questionnaire, "vote_record_required_fields", "questionnaire").is_empty(),
        "问卷需预留投票字段"
    );
    assert!(
        array_field(questionnaire, "recorded_votes", "questionnaire").is_empty(),
        "未投票前 recorded_votes 必须为空数组"
    );

    println!(
        "manifest: status=template_only dataset_count=0 target=30 holdout=10 authorized_audio=false; questionnaire reserved, recorded_votes=0; template/empty annotations ok"
    );
}

#[test]
fn samples_follow_v1_schema_time_rules_and_anonymous_rules() {
    let mut annotators = HashSet::new();
    let cases = [
        (NEG_JSON, "sample-neg-01", "negation"),
        (CORR_JSON, "sample-corr-01", "correction"),
        (REP_JSON, "sample-rep-01", "repetition_emphasis"),
        (DEMO_JSON, "sample-demo-01", "demo_pause"),
    ];
    for (json, asset, tag) in cases {
        let value = parse_json(json, asset);
        validate_sample(&value, asset, tag, &mut annotators);
    }
    assert_eq!(annotators.len(), 4, "4 条示例应有 4 个独立匿名标注者");
    println!("samples: 4/4 通过字段、区间、保护冲突、匿名标注校验");
}

fn sample_protected<'a>(root: &'a Map<String, Value>, label: &str) -> Vec<&'a Map<String, Value>> {
    array_field(root, "protected", label)
        .iter()
        .map(|value| as_object(value, label))
        .collect()
}

fn sample_deletable<'a>(root: &'a Map<String, Value>, label: &str) -> Vec<&'a Map<String, Value>> {
    array_field(root, "deletable_ranges", label)
        .iter()
        .map(|value| as_object(value, label))
        .collect()
}

fn has_protected(root: &Map<String, Value>, label: &str, kind: &str, needle: &str) -> bool {
    sample_protected(root, label).iter().any(|entry| {
        entry.get("kind").and_then(Value::as_str) == Some(kind)
            && entry
                .get("quote")
                .and_then(Value::as_str)
                .is_some_and(|quote| quote.contains(needle))
    })
}

#[test]
fn examples_cover_negation_correction_repetition_and_demo_pauses() {
    // 1. 否定保护：否定词与金额都有保护内容，且可删候选不覆盖它们。
    let neg_value = parse_json(NEG_JSON, "sample-neg-01");
    let neg = as_object(&neg_value, "sample-neg-01");
    assert!(has_protected(neg, "sample-neg-01", "negation", "不"));
    assert!(has_protected(neg, "sample-neg-01", "number", "三百"));
    assert!(has_protected(neg, "sample-neg-01", "number", "元"));
    assert!(
        sample_deletable(neg, "sample-neg-01")
            .iter()
            .any(|entry| matches!(
                entry.get("decision").and_then(Value::as_str),
                Some("allow" | "conditional_allow")
            ))
    );
    assert!(!array_field(neg, "cut_windows", "sample-neg-01").is_empty());
    assert!(!array_field(neg, "disputes", "sample-neg-01").is_empty());
    assert!(array_field(neg, "visual_dependencies", "sample-neg-01").is_empty());

    // 2. 纠错保护：保留修正后金额与“不对”，旧段为可删候选，争议点明确要求人工确认边界。
    let corr_value = parse_json(CORR_JSON, "sample-corr-01");
    let corr = as_object(&corr_value, "sample-corr-01");
    assert!(has_protected(corr, "sample-corr-01", "corrected_amount", "三百五十元"));
    assert!(has_protected(corr, "sample-corr-01", "correction_marker", "不对"));
    assert!(sample_deletable(corr, "sample-corr-01").iter().any(|entry| {
        let old_words = entry
            .get("word_ids")
            .and_then(Value::as_array)
            .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some("w03")));
        old_words
            && matches!(
                entry.get("decision").and_then(Value::as_str),
                Some("allow" | "conditional_allow")
            )
    }));
    let corr_disputes = array_field(corr, "disputes", "sample-corr-01");
    assert!(corr_disputes.iter().any(|value| {
        value
            .get("reason")
            .and_then(Value::as_str)
            .is_some_and(|reason| reason.contains("修正边界需人工确认"))
    }));
    assert!(!array_field(corr, "cut_windows", "sample-corr-01").is_empty());

    // 3. 重复强调保护：保护含两次“真的”，不可作为口吃删除；仅有独立填充词可删。
    let rep_value = parse_json(REP_JSON, "sample-rep-01");
    let rep = as_object(&rep_value, "sample-rep-01");
    let rep_protected = sample_protected(rep, "sample-rep-01");
    let emphasis = rep_protected
        .iter()
        .find(|entry| entry.get("kind").and_then(Value::as_str) == Some("repetition_emphasis"))
        .expect("重复强调示例缺少 repetition_emphasis 保护");
    let quote = emphasis
        .get("quote")
        .and_then(Value::as_str)
        .expect("repetition_emphasis 缺少 quote");
    assert!(
        quote.contains("真的、真的") && quote.matches("真的").count() >= 2,
        "重复强调示例需保护两次“真的”，实际 quote={quote:?}"
    );
    let word_texts: HashMap<String, String> = array_field(rep, "words", "sample-rep-01")
        .iter()
        .filter_map(|value| {
            let object = value.as_object()?;
            Some((
                object.get("id")?.as_str()?.to_owned(),
                object.get("text")?.as_str()?.to_owned(),
            ))
        })
        .collect();
    let emphasis_words = emphasis
        .get("word_ids")
        .and_then(Value::as_array)
        .expect("repetition_emphasis 缺少 word_ids");
    let repeated_count = emphasis_words
        .iter()
        .filter(|id| {
            id.as_str()
                .and_then(|id| word_texts.get(id))
                .is_some_and(|text| text == "真的")
        })
        .count();
    assert_eq!(repeated_count, 2, "重复强调应引用两个“真的”词");
    assert!(array_field(rep, "disputes", "sample-rep-01")
        .iter()
        .any(|value| value
            .get("reason")
            .and_then(Value::as_str)
            .is_some_and(|reason| reason.contains("强调"))));

    // 4. 演示停顿/画面依赖：动作与演示区间在停顿处，必须保留静音，不得被可删候选覆盖。
    let demo_value = parse_json(DEMO_JSON, "sample-demo-01");
    let demo = as_object(&demo_value, "sample-demo-01");
    let dependencies = array_field(demo, "visual_dependencies", "sample-demo-01");
    assert!(dependencies.len() >= 2, "演示示例需标注动作/演示区间");
    let mut has_demo_type = false;
    let mut has_screen_action = false;
    let mut visual_ranges: Vec<(i64, i64)> = Vec::new();
    for value in dependencies {
        let dependency = as_object(value, "demo.visual_dependencies[]");
        let visual_type = dependency
            .get("type")
            .and_then(Value::as_str)
            .expect("visual dependency 缺少 type");
        has_demo_type |= visual_type == "screen_demo";
        has_screen_action |= visual_type == "screen_action";
        assert!(
            dependency
                .get("must_keep_silence")
                .and_then(Value::as_bool)
                == Some(true),
            "演示停顿/动作区间必须标记 must_keep_silence=true"
        );
        let range = dependency
            .get("frame_range")
            .and_then(Value::as_array)
            .expect("visual dependency 缺少 frame_range");
        let start = range[0].as_i64().expect("frame_range 起点需为整数");
        let end = range[1].as_i64().expect("frame_range 终点需为整数");
        assert!(start < end, "画面依赖区间必须 start < end");
        assert!(end - start >= 16, "演示停顿区间应覆盖可感知的停顿时长");
        visual_ranges.push((start, end));
    }
    assert!(has_demo_type, "缺少 screen_demo 演示区间");
    assert!(has_screen_action, "缺少 screen_action 操作区间");
    let words = array_field(demo, "words", "sample-demo-01");
    for (index, value) in words.iter().enumerate() {
        let word = as_object(value, &format!("demo.words[{index}]"));
        let word_range = (
            i64_field(word, "start_frame", "demo.word"),
            i64_field(word, "end_frame", "demo.word"),
        );
        for visual_range in &visual_ranges {
            assert!(
                !ranges_overlap(word_range, *visual_range),
                "画面依赖区间 {visual_range:?} 应位于演示停顿，不与语音词 {word_range:?} 重叠"
            );
        }
    }
    for entry in sample_deletable(demo, "sample-demo-01") {
        let decision = entry
            .get("decision")
            .and_then(Value::as_str)
            .expect("deletable 缺少 decision");
        if decision != "forbid" {
            let range = entry
                .get("frame_range")
                .and_then(Value::as_array)
                .expect("deletable 缺少 frame_range");
            let deletion_range = (
                range[0].as_i64().unwrap(),
                range[1].as_i64().unwrap(),
            );
            for visual_range in &visual_ranges {
                assert!(
                    !ranges_overlap(deletion_range, *visual_range),
                    "演示停顿不得被当作静音删除"
                );
            }
        }
    }
    assert!(array_field(demo, "disputes", "sample-demo-01")
        .iter()
        .any(|value| {
            value
                .get("requires_human_review")
                .and_then(Value::as_bool)
                == Some(true)
                && value
                    .get("reason")
                    .and_then(Value::as_str)
                    .is_some_and(|reason| reason.contains("静音") || reason.contains("画面"))
        }));

    println!(
        "coverage: 否定={} 纠错={} 重复强调={} 演示依赖={} 条",
        sample_protected(neg, "sample-neg-01").len(),
        sample_protected(corr, "sample-corr-01").len(),
        rep_protected.len(),
        visual_ranges.len()
    );
}

fn scan_private_patterns(value: &Value, path: &str, errors: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                let lower_key = key.to_ascii_lowercase();
                for forbidden in [
                    "email", "e_mail", "real_name", "legal_name", "phone", "mobile", "wechat",
                    "id_card",
                ] {
                    if lower_key == forbidden {
                        errors.push(format!("{path}.{key}: 出现禁止的隐私字段名 {forbidden}"));
                    }
                }
                scan_private_patterns(child, &format!("{path}.{key}"), errors);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                scan_private_patterns(child, &format!("{path}[{index}]"), errors);
            }
        }
        Value::String(text) => {
            let lower = text.to_ascii_lowercase();
            for pattern in [
                "/users/",
                "/volumes/",
                "/private/",
                "file://",
                "http://",
                "https://",
                "c:\\",
                "@",
                ".mp3",
                ".wav",
                ".mov",
                ".mp4",
                ".m4a",
                ".flac",
                ".aac",
                ".mkv",
                ".webm",
            ] {
                if lower.contains(pattern) {
                    errors.push(format!(
                        "{path}: 字符串命中隐私/媒体模式 {pattern:?}: {text:?}"
                    ));
                }
            }
        }
        _ => {}
    }
}

#[test]
fn fixtures_are_anonymous_and_free_of_private_paths_or_media_names() {
    let mut errors = Vec::new();
    let mut scan = |label: &str, json: &str| {
        let value = parse_json(json, label);
        scan_private_patterns(&value, label, &mut errors);
    };
    scan("manifest", MANIFEST_JSON);
    scan("schema", SCHEMA_JSON);
    scan("template", TEMPLATE_JSON);
    scan("questionnaire", QUESTIONNAIRE_JSON);
    scan("sample-neg-01", NEG_JSON);
    scan("sample-corr-01", CORR_JSON);
    scan("sample-rep-01", REP_JSON);
    scan("sample-demo-01", DEMO_JSON);
    assert!(
        ANNOTATIONS_JSONL.trim().is_empty(),
        "annotations.jsonl 必须为空"
    );
    assert!(
        errors.is_empty(),
        "匿名/隐私模式检查失败（{} 项）：\n{}",
        errors.len(),
        errors.join("\n")
    );
    println!("privacy: 8 个 JSON 文件与空 annotations.jsonl 未命中真实路径、邮箱或媒体文件名模式");
}
