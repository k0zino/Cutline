//! T05-A：性能、质量与模型费用基线记录模板、示例和校验。
//!
//! 模板和示例位于 `fixtures/baseline/v1/`。本测试只校验记录格式与口径，
//! 不运行真实剪辑、不采集真实用量，也不代表任何 P95 达标结论。
//!
//! 口径：
//! - `null` 表示未知；`0` 表示已测量且为零，两者必须保持区分。
//! - `usage.input_tokens` 已包含 `usage.cache_read_tokens`，`total_tokens` 等于输入 + 输出，
//!   缓存读取不再重复相加（1200 含 800 缓存读取、输出 100 时总量为 1300，不是 2100）。
//! - 缺少宿主用量时四个 `usage` 字段都显式填 `null`。
//! - 次数保留原始整数；样本数不足 30 不得填写或宣称 P95 达标。

use std::fmt;

use serde::Deserialize;
use serde_json::{json, Map, Value};

const TEMPLATE_JSON: &str = include_str!("fixtures/baseline/v1/template.json");
const EXAMPLE_JSON: &str = include_str!("fixtures/baseline/v1/example.json");
const CONTROL_INSTRUCTION: &str = "剪掉口误和重录，保留强调，加中文字幕，完成接缝检查，交付可审片版本。";

const ROOT_FIELDS: &[&str] = &[
    "schema_version",
    "sample_id",
    "asset_id",
    "instruction",
    "model",
    "system",
    "commit",
    "cache_state",
    "first_reviewable_ms",
    "encode_count",
    "peak_memory_mb",
    "tool_turns",
    "tool_calls",
    "retries",
    "manual_corrections",
    "usage",
    "billing",
    "statistics",
];
const USAGE_FIELDS: &[&str] = &[
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "total_tokens",
];
const BILLING_FIELDS: &[&str] = &["source", "amount_usd"];
const STATISTICS_FIELDS: &[&str] = &[
    "sample_count",
    "p95_first_reviewable_ms",
    "p95_target_met",
];
const BILLING_SOURCES: &[&str] = &[
    "host_reported",
    "provider_bill",
    "provider_dashboard",
    "estimated",
    "unknown",
];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct BaselineRecord {
    schema_version: u32,
    sample_id: Option<String>,
    asset_id: Option<String>,
    instruction: Option<String>,
    model: Option<String>,
    system: Option<String>,
    commit: Option<String>,
    cache_state: Option<String>,
    first_reviewable_ms: Option<u64>,
    encode_count: Option<u64>,
    peak_memory_mb: Option<u64>,
    tool_turns: Option<u64>,
    tool_calls: Option<u64>,
    retries: Option<u64>,
    manual_corrections: Option<u64>,
    usage: UsageRecord,
    billing: BillingRecord,
    statistics: StatisticsRecord,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct UsageRecord {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    total_tokens: Option<u64>,
}

impl UsageRecord {
    /// 总量按“输入 + 输出”计算；缓存读取是输入的子集，不再次相加。
    fn input_plus_output(&self) -> Option<u64> {
        self.input_tokens?.checked_add(self.output_tokens?)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct BillingRecord {
    source: Option<String>,
    amount_usd: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct StatisticsRecord {
    sample_count: Option<u64>,
    p95_first_reviewable_ms: Option<u64>,
    p95_target_met: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ValidationError {
    path: String,
    message: String,
}

impl ValidationError {
    fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self { path: path.into(), message: message.into() }
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.path, self.message)
    }
}

fn join_path(base: &str, key: &str) -> String {
    if base == "$" {
        format!("$.{key}")
    } else {
        format!("{base}.{key}")
    }
}

fn check_fields<'a>(
    value: &'a Value,
    path: &str,
    expected: &[&str],
    errors: &mut Vec<ValidationError>,
) -> Option<&'a Map<String, Value>> {
    let Some(object) = value.as_object() else {
        errors.push(ValidationError::new(path, "必须是 JSON 对象"));
        return None;
    };
    for field in expected {
        if !object.contains_key(*field) {
            errors.push(ValidationError::new(
                join_path(path, field),
                "缺少字段（未知请显式填 null）",
            ));
        }
    }
    for field in object.keys() {
        if !expected.contains(&field.as_str()) {
            errors.push(ValidationError::new(join_path(path, field), "未知字段"));
        }
    }
    Some(object)
}

fn parse_record(json_text: &str) -> Result<BaselineRecord, Vec<ValidationError>> {
    let value: Value = serde_json::from_str(json_text)
        .map_err(|error| vec![ValidationError::new("$", format!("JSON 解析失败：{error}"))])?;
    let mut errors = Vec::new();
    if let Some(root) = check_fields(&value, "$", ROOT_FIELDS, &mut errors) {
        for (key, fields) in [
            ("usage", USAGE_FIELDS),
            ("billing", BILLING_FIELDS),
            ("statistics", STATISTICS_FIELDS),
        ] {
            if let Some(child) = root.get(key) {
                check_fields(child, key, fields, &mut errors);
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    serde_json::from_value(value)
        .map_err(|error| vec![ValidationError::new("$", format!("字段类型错误：{error}"))])
}

fn validate_record(json_text: &str) -> Result<BaselineRecord, Vec<ValidationError>> {
    let record = parse_record(json_text)?;
    let errors = semantic_errors(&record);
    if errors.is_empty() {
        Ok(record)
    } else {
        Err(errors)
    }
}

fn require_text(errors: &mut Vec<ValidationError>, path: &str, value: &Option<String>) {
    match value {
        Some(text) if !text.trim().is_empty() => {}
        Some(_) => errors.push(ValidationError::new(path, "不能为空")),
        None => errors.push(ValidationError::new(
            path,
            "必须填写，不能留空或填未知",
        )),
    }
}

fn semantic_errors(record: &BaselineRecord) -> Vec<ValidationError> {
    let mut errors = Vec::new();

    if record.schema_version != 1 {
        errors.push(ValidationError::new(
            "schema_version",
            format!("仅支持 1，收到 {}", record.schema_version),
        ));
    }

    require_text(&mut errors, "$.sample_id", &record.sample_id);
    require_text(&mut errors, "$.asset_id", &record.asset_id);
    require_text(&mut errors, "$.instruction", &record.instruction);
    require_text(&mut errors, "$.model", &record.model);
    require_text(&mut errors, "$.system", &record.system);
    require_text(&mut errors, "$.commit", &record.commit);

    match record.cache_state.as_deref() {
        Some("cold" | "warm") => {}
        Some(other) => errors.push(ValidationError::new(
            "cache_state",
            format!("只允许 cold 或 warm，收到 {other:?}"),
        )),
        None => errors.push(ValidationError::new(
            "cache_state",
            "必须填写 cold 或 warm，不能为未知",
        )),
    }

    match record.billing.source.as_deref() {
        Some(source) if BILLING_SOURCES.contains(&source) => {}
        Some(other) => errors.push(ValidationError::new(
            "billing.source",
            format!(
                "只允许 {}，收到 {other:?}",
                BILLING_SOURCES.join("、")
            ),
        )),
        None => errors.push(ValidationError::new(
            "billing.source",
            "必须填写账单/用量来源，不能为未知",
        )),
    }
    if let Some(amount) = record.billing.amount_usd
        && (!amount.is_finite() || amount < 0.0)
    {
        errors.push(ValidationError::new(
            "billing.amount_usd",
            "必须是有限且非负的美元金额；未知请填 null",
        ));
    }

    let usage = &record.usage;
    if let Some(cache_read) = usage.cache_read_tokens {
        match usage.input_tokens {
            Some(input) if cache_read <= input => {}
            Some(input) => errors.push(ValidationError::new(
                "usage.cache_read_tokens",
                format!("缓存读取 {cache_read} 不能大于输入 {input}（缓存读取是输入的子集）"),
            )),
            None => errors.push(ValidationError::new(
                "usage.cache_read_tokens",
                "输入未知时缓存读取也必须填 null",
            )),
        }
    }
    if let Some(total) = usage.total_tokens {
        match (usage.input_tokens, usage.output_tokens) {
            (Some(input), Some(output)) => match input.checked_add(output) {
                Some(expected) if expected == total => {}
                Some(expected) => {
                    let doubled = input
                        .checked_add(output)
                        .and_then(|value| value.checked_add(usage.cache_read_tokens.unwrap_or(0)));
                    let message = if doubled == Some(total) {
                        format!(
                            "总量应为输入 + 输出 = {expected}；缓存读取已包含在输入中，不应重复相加，当前为 {total}"
                        )
                    } else {
                        format!("总量 {total} 应等于输入 {input} + 输出 {output} = {expected}")
                    };
                    errors.push(ValidationError::new("usage.total_tokens", message));
                }
                None => errors.push(ValidationError::new(
                    "usage.total_tokens",
                    "输入 + 输出超出可记录范围",
                )),
            },
            _ => errors.push(ValidationError::new(
                "usage.total_tokens",
                "输入或输出未知时，总量必须填 null",
            )),
        }
    }

    let statistics = &record.statistics;
    let sample_count = statistics.sample_count;
    match sample_count {
        Some(0) => errors.push(ValidationError::new(
            "statistics.sample_count",
            "样本数必须至少为 1",
        )),
        Some(_) => {}
        None => errors.push(ValidationError::new(
            "statistics.sample_count",
            "必须填写原始样本数，不能为未知",
        )),
    }
    let p95_present = statistics.p95_first_reviewable_ms.is_some();
    let claim_present = statistics.p95_target_met.is_some();
    if p95_present || claim_present {
        let enough = sample_count.is_some_and(|count| count >= 30);
        if !enough {
            let actual = sample_count
                .map(|count| count.to_string())
                .unwrap_or_else(|| "未知".to_owned());
            errors.push(ValidationError::new(
                "statistics",
                format!("样本数 {actual} 不足 30，P95 数值与达标声明必须保持 null"),
            ));
        }
        if claim_present && !p95_present {
            errors.push(ValidationError::new(
                "statistics.p95_target_met",
                "声明 P95 是否达标时必须同时填写 p95_first_reviewable_ms",
            ));
        }
    }

    errors
}

fn example_value() -> Value {
    serde_json::from_str(EXAMPLE_JSON).expect("示例 JSON 应可解析")
}

fn validate_value(value: &Value) -> Result<BaselineRecord, Vec<ValidationError>> {
    validate_record(&serde_json::to_string(value).expect("测试 JSON 应可序列化"))
}

fn error_text(errors: &[ValidationError]) -> String {
    errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_error(
    result: Result<BaselineRecord, Vec<ValidationError>>,
    path_part: &str,
    message_part: &str,
) {
    let errors = result.expect_err("应校验失败");
    let text = error_text(&errors);
    assert!(
        errors.iter().any(|error| error.path.contains(path_part)),
        "未找到路径包含 {path_part:?} 的错误：\n{text}"
    );
    assert!(
        text.contains(message_part),
        "错误信息未包含 {message_part:?}：\n{text}"
    );
}

#[test]
fn template_has_every_field_as_explicit_unknown() {
    let record = parse_record(TEMPLATE_JSON).expect("空白模板应可按键解析");
    assert_eq!(record.schema_version, 1);
    assert_eq!(record.sample_id, None);
    assert_eq!(record.asset_id, None);
    assert_eq!(record.instruction, None);
    assert_eq!(record.model, None);
    assert_eq!(record.system, None);
    assert_eq!(record.commit, None);
    assert_eq!(record.cache_state, None);
    assert_eq!(record.first_reviewable_ms, None);
    assert_eq!(record.encode_count, None);
    assert_eq!(record.peak_memory_mb, None);
    assert_eq!(record.tool_turns, None);
    assert_eq!(record.tool_calls, None);
    assert_eq!(record.retries, None);
    assert_eq!(record.manual_corrections, None);
    assert_eq!(record.usage.input_tokens, None);
    assert_eq!(record.usage.output_tokens, None);
    assert_eq!(record.usage.cache_read_tokens, None);
    assert_eq!(record.usage.total_tokens, None);
    assert_eq!(record.billing.source, None);
    assert_eq!(record.billing.amount_usd, None);
    assert_eq!(record.statistics.sample_count, None);
    assert_eq!(record.statistics.p95_first_reviewable_ms, None);
    assert_eq!(record.statistics.p95_target_met, None);

    let value: Value = serde_json::from_str(TEMPLATE_JSON).expect("模板应为合法 JSON");
    for key in [
        "sample_id",
        "asset_id",
        "instruction",
        "model",
        "system",
        "commit",
        "cache_state",
        "first_reviewable_ms",
        "encode_count",
        "peak_memory_mb",
        "tool_turns",
        "tool_calls",
        "retries",
        "manual_corrections",
    ] {
        assert!(value[key].is_null(), "模板 {key} 应为 null，不能预填 0 或假数据");
    }
    for nested in ["usage", "billing", "statistics"] {
        assert!(
            value[nested]
                .as_object()
                .expect("分组应为对象")
                .values()
                .all(Value::is_null),
            "模板 {nested} 的所有值应为 null"
        );
    }
    assert!(validate_record(TEMPLATE_JSON).is_err(), "空白模板不能当作已完成的测量记录");
}

#[test]
fn example_valid_and_metering_total_is_1300() {
    let record = validate_record(EXAMPLE_JSON).expect("示例应通过校验");
    assert_eq!(record.usage.input_tokens, Some(1200));
    assert_eq!(record.usage.cache_read_tokens, Some(800));
    assert_eq!(record.usage.output_tokens, Some(100));
    assert_eq!(record.usage.total_tokens, Some(1300));
    assert_eq!(record.usage.input_plus_output(), Some(1300));
    assert_ne!(record.usage.total_tokens, Some(1200 + 800 + 100));
    println!(
        "基线示例通过：输入 1200（含缓存读取 800）+ 输出 100 = 总量 1300，缓存读取未重复相加"
    );
}

#[test]
fn zero_and_unknown_are_distinct() {
    let mut zero = example_value();
    zero["first_reviewable_ms"] = json!(0);
    zero["encode_count"] = json!(0);
    zero["peak_memory_mb"] = json!(0);
    zero["tool_turns"] = json!(0);
    zero["tool_calls"] = json!(0);
    zero["retries"] = json!(0);
    zero["manual_corrections"] = json!(0);
    zero["usage"] = json!({
        "input_tokens": 0,
        "output_tokens": 0,
        "cache_read_tokens": 0,
        "total_tokens": 0
    });
    zero["billing"]["amount_usd"] = json!(0.0);
    let zero_record = validate_value(&zero).expect("实测零值应通过校验");
    assert_eq!(zero_record.encode_count, Some(0));
    assert_eq!(zero_record.retries, Some(0));
    assert_eq!(zero_record.usage.total_tokens, Some(0));
    assert_eq!(zero_record.usage.input_plus_output(), Some(0));
    assert_eq!(zero_record.billing.amount_usd, Some(0.0));

    let mut unknown = example_value();
    unknown["first_reviewable_ms"] = Value::Null;
    unknown["encode_count"] = Value::Null;
    unknown["peak_memory_mb"] = Value::Null;
    unknown["tool_turns"] = Value::Null;
    unknown["tool_calls"] = Value::Null;
    unknown["retries"] = Value::Null;
    unknown["manual_corrections"] = Value::Null;
    unknown["usage"] = json!({
        "input_tokens": null,
        "output_tokens": null,
        "cache_read_tokens": null,
        "total_tokens": null
    });
    unknown["billing"] = json!({"source": "unknown", "amount_usd": null});
    let unknown_record = validate_value(&unknown).expect("未知值应通过校验");
    assert_eq!(unknown_record.encode_count, None);
    assert_eq!(unknown_record.retries, None);
    assert_eq!(unknown_record.usage.total_tokens, None);
    assert_eq!(unknown_record.usage.input_plus_output(), None);
    assert_eq!(unknown_record.billing.amount_usd, None);
    assert_ne!(unknown_record.encode_count, Some(0));
    assert_ne!(unknown_record.usage.total_tokens, Some(0));
    assert_ne!(unknown_record.billing.amount_usd, Some(0.0));
    println!("零值与未知值保持区分：0 记为 Some(0)，未知记为 None");
}

#[test]
fn missing_host_usage_is_explicit_unknown_and_never_zero() {
    let mut missing_key = example_value();
    missing_key["usage"] = json!({
        "output_tokens": 100,
        "cache_read_tokens": null,
        "total_tokens": null
    });
    let errors = parse_record(&missing_key.to_string()).expect_err("缺少 usage.input_tokens 键应拒绝");
    let text = error_text(&errors);
    assert!(text.contains("usage.input_tokens"), "{text}");
    assert!(text.contains("null"), "{text}");

    let mut unknown = example_value();
    unknown["usage"] = json!({
        "input_tokens": null,
        "output_tokens": null,
        "cache_read_tokens": null,
        "total_tokens": null
    });
    unknown["billing"] = json!({"source": "unknown", "amount_usd": null});
    let record = validate_value(&unknown).expect("缺宿主用量、显式未知应通过");
    assert_eq!(record.usage.input_tokens, None);
    assert_eq!(record.usage.output_tokens, None);
    assert_eq!(record.usage.cache_read_tokens, None);
    assert_eq!(record.usage.total_tokens, None);
    assert_eq!(record.usage.input_plus_output(), None);
    assert_ne!(record.usage.total_tokens, Some(0));

    let mut partial = example_value();
    partial["usage"]["output_tokens"] = Value::Null;
    assert_error(
        validate_value(&partial),
        "usage.total_tokens",
        "必须填 null",
    );
}

#[test]
fn cache_read_is_subset_of_input_and_not_double_counted() {
    let mut doubled = example_value();
    doubled["usage"]["total_tokens"] = json!(2100);
    assert_error(
        validate_value(&doubled),
        "usage.total_tokens",
        "不应重复相加",
    );

    let mut wrong_total = example_value();
    wrong_total["usage"]["total_tokens"] = json!(1200);
    assert_error(
        validate_value(&wrong_total),
        "usage.total_tokens",
        "应等于输入",
    );

    let mut cache_over_input = example_value();
    cache_over_input["usage"]["cache_read_tokens"] = json!(1300);
    assert_error(
        validate_value(&cache_over_input),
        "usage.cache_read_tokens",
        "不能大于输入",
    );

    let mut cache_without_input = example_value();
    cache_without_input["usage"]["input_tokens"] = Value::Null;
    cache_without_input["usage"]["total_tokens"] = Value::Null;
    assert_error(
        validate_value(&cache_without_input),
        "usage.cache_read_tokens",
        "输入未知",
    );

    let mut cache_unknown = example_value();
    cache_unknown["usage"]["cache_read_tokens"] = Value::Null;
    let record = validate_value(&cache_unknown).expect("缓存读取未知时已知输入输出仍可校验总量");
    assert_eq!(record.usage.total_tokens, Some(1300));
}

#[test]
fn p95_claim_requires_at_least_30_samples() {
    let mut insufficient = example_value();
    insufficient["statistics"] = json!({
        "sample_count": 1,
        "p95_first_reviewable_ms": 120000,
        "p95_target_met": true
    });
    assert_error(validate_value(&insufficient), "statistics", "不足 30");

    let mut almost = example_value();
    almost["statistics"] = json!({
        "sample_count": 29,
        "p95_first_reviewable_ms": 120000,
        "p95_target_met": false
    });
    assert_error(validate_value(&almost), "statistics", "不足 30");

    let mut missing_p95_value = example_value();
    missing_p95_value["statistics"] = json!({
        "sample_count": 30,
        "p95_first_reviewable_ms": null,
        "p95_target_met": true
    });
    assert_error(
        validate_value(&missing_p95_value),
        "statistics.p95_target_met",
        "必须同时填写",
    );

    let mut zero_samples = example_value();
    zero_samples["statistics"] = json!({
        "sample_count": 0,
        "p95_first_reviewable_ms": null,
        "p95_target_met": null
    });
    assert_error(
        validate_value(&zero_samples),
        "statistics.sample_count",
        "至少为 1",
    );

    let mut enough = example_value();
    enough["statistics"] = json!({
        "sample_count": 30,
        "p95_first_reviewable_ms": 120000,
        "p95_target_met": true
    });
    let record = validate_value(&enough).expect("30 个样本且填写 P95 数值时可报告达标");
    assert_eq!(record.statistics.sample_count, Some(30));
    assert_eq!(record.statistics.p95_target_met, Some(true));
    println!("P95 门槛通过：样本不足 30 时拒绝任何 P95 数值或达标声明");
}

#[test]
fn raw_counts_and_control_instruction_are_preserved() {
    let record = validate_record(EXAMPLE_JSON).expect("示例应通过校验");
    assert_eq!(record.instruction.as_deref(), Some(CONTROL_INSTRUCTION));
    assert_eq!(record.cache_state.as_deref(), Some("cold"));
    assert_eq!(record.tool_turns, Some(5));
    assert_eq!(record.tool_calls, Some(7));
    assert_eq!(record.retries, Some(0));
    assert_eq!(record.encode_count, Some(1));
    assert_eq!(record.manual_corrections, Some(0));
    assert_eq!(record.statistics.sample_count, Some(1));
    assert_eq!(record.billing.source.as_deref(), Some("host_reported"));

    let mut blank_instruction = example_value();
    blank_instruction["instruction"] = json!("   ");
    assert_error(
        validate_value(&blank_instruction),
        "instruction",
        "不能为空",
    );

    let mut fractional = example_value();
    fractional["tool_turns"] = json!(5.5);
    let errors = parse_record(&fractional.to_string()).expect_err("次数必须是整数");
    assert!(error_text(&errors).contains("字段类型错误"), "{}", error_text(&errors));

    let mut negative = example_value();
    negative["retries"] = json!(-1);
    assert!(parse_record(&negative.to_string()).is_err(), "负次数必须拒绝");

    let mut extra = example_value();
    extra["unexpected"] = json!(1);
    let errors = parse_record(&extra.to_string()).expect_err("未知字段必须拒绝");
    assert!(error_text(&errors).contains("unexpected"), "{}", error_text(&errors));
}

#[test]
fn invalid_enums_and_billing_amount_are_rejected() {
    let mut bad_cache = example_value();
    bad_cache["cache_state"] = json!("hot");
    assert_error(validate_value(&bad_cache), "cache_state", "cold 或 warm");

    let mut bad_billing = example_value();
    bad_billing["billing"]["source"] = json!("guess");
    assert_error(validate_value(&bad_billing), "billing.source", "host_reported");

    let mut negative_billing = example_value();
    negative_billing["billing"]["amount_usd"] = json!(-0.01);
    assert_error(
        validate_value(&negative_billing),
        "billing.amount_usd",
        "非负",
    );
}
