//! T01-A：与任何导出器无关的工程交接参考样例与校验器。
//!
//! `fixtures/handoff/v1/expected.json` 是固定的 75 秒、25 fps、48 kHz 立体声答案。
//! 本测试只校验参考数据及时间关系，不代表任何剪辑软件已经导入成功。
//!
//! 字段约定：
//! - 帧从 0 起算，区间一律左闭右开 `[start, end)`，单位为整数帧。
//! - `sequence.sample_rate` / `channels`：序列音频采样率（48 kHz）与声道数（2 为立体声）。
//! - `assets[].duration_frames`：素材可用长度，按序列帧计；`kind` 为 `video` 或 `audio`，
//!   `has_audio` 表示是否带原声音轨，`description` 是不含本机路径的简短说明。
//! - `clips[]`：主轨实例；`source` 与 `timeline` 分别为源素材区间和序列区间，
//!   `linked_audio` 表示原声与主轨画面联动。
//! - `overlays[]`：上层画面；`track` 为视频轨号（主轨是 1，画中画在第 2 轨），
//!   `muted` 表示静音，`mode` 记录合成方式（`picture_in_picture` 画中画）。
//! - `captions[]`：可改文本字幕；`timeline` 为显示区间，`editable` 表示文字可编辑。
//! - `audio[]`：独立音轨；`gain_db` 为增益（分贝），`independent` 表示可单独调整，
//!   `role` 区分音轨用途（`music` 配乐）。
//! - `markers[]`：同步标记；`frame` 是时间线帧，`source_frame` 是标记在源素材中的帧，
//!   `sample` 是同一时间线位置的采样点（48 kHz 下每帧 1920 个采样点）。

use std::collections::HashMap;
use std::fmt;

use serde::Deserialize;
use serde_json::Value;

const EXPECTED_JSON: &str = include_str!("fixtures/handoff/v1/expected.json");

const ROOT_FIELDS: &[&str] = &[
    "schema_version",
    "sequence",
    "assets",
    "clips",
    "overlays",
    "captions",
    "audio",
    "markers",
];

#[derive(Clone, Copy)]
enum FieldKind {
    Int,
    Bool,
    Str,
    Interval,
}

const SEQUENCE_FIELDS: &[(&str, FieldKind)] = &[
    ("width", FieldKind::Int),
    ("height", FieldKind::Int),
    ("fps_num", FieldKind::Int),
    ("fps_den", FieldKind::Int),
    ("sample_rate", FieldKind::Int),
    ("channels", FieldKind::Int),
    ("frames", FieldKind::Int),
];

const ASSET_FIELDS: &[(&str, FieldKind)] = &[
    ("id", FieldKind::Str),
    ("kind", FieldKind::Str),
    ("duration_frames", FieldKind::Int),
    ("has_audio", FieldKind::Bool),
    ("description", FieldKind::Str),
];

const CLIP_FIELDS: &[(&str, FieldKind)] = &[
    ("id", FieldKind::Str),
    ("asset_id", FieldKind::Str),
    ("source", FieldKind::Interval),
    ("timeline", FieldKind::Interval),
    ("linked_audio", FieldKind::Bool),
];

const OVERLAY_FIELDS: &[(&str, FieldKind)] = &[
    ("id", FieldKind::Str),
    ("asset_id", FieldKind::Str),
    ("source", FieldKind::Interval),
    ("timeline", FieldKind::Interval),
    ("track", FieldKind::Int),
    ("muted", FieldKind::Bool),
    ("mode", FieldKind::Str),
];

const CAPTION_FIELDS: &[(&str, FieldKind)] = &[
    ("id", FieldKind::Str),
    ("timeline", FieldKind::Interval),
    ("text", FieldKind::Str),
    ("editable", FieldKind::Bool),
];

const AUDIO_FIELDS: &[(&str, FieldKind)] = &[
    ("id", FieldKind::Str),
    ("asset_id", FieldKind::Str),
    ("source", FieldKind::Interval),
    ("timeline", FieldKind::Interval),
    ("gain_db", FieldKind::Int),
    ("independent", FieldKind::Bool),
    ("role", FieldKind::Str),
];

const MARKER_FIELDS: &[(&str, FieldKind)] = &[
    ("id", FieldKind::Str),
    ("frame", FieldKind::Int),
    ("asset_id", FieldKind::Str),
    ("source_frame", FieldKind::Int),
    ("sample", FieldKind::Int),
];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct HandoffFixture {
    schema_version: i64,
    sequence: Sequence,
    assets: Vec<Asset>,
    clips: Vec<Clip>,
    overlays: Vec<Overlay>,
    captions: Vec<Caption>,
    audio: Vec<AudioTrack>,
    markers: Vec<Marker>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sequence {
    width: i64,
    height: i64,
    fps_num: i64,
    fps_den: i64,
    sample_rate: i64,
    channels: i64,
    frames: i64,
}

impl Sequence {
    fn samples_per_frame(&self) -> Option<i64> {
        if self.fps_num <= 0 || self.fps_den <= 0 || self.sample_rate <= 0 {
            return None;
        }
        let numerator = self.sample_rate as i128 * self.fps_den as i128;
        let denominator = self.fps_num as i128;
        if numerator % denominator != 0 {
            return None;
        }
        i64::try_from(numerator / denominator).ok()
    }

    fn total_seconds(&self) -> Option<i64> {
        if self.frames < 0 || self.fps_num <= 0 || self.fps_den <= 0 {
            return None;
        }
        let numerator = self.frames as i128 * self.fps_den as i128;
        let denominator = self.fps_num as i128;
        if numerator % denominator != 0 {
            return None;
        }
        i64::try_from(numerator / denominator).ok()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Asset {
    id: String,
    kind: String,
    duration_frames: i64,
    has_audio: bool,
    description: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Clip {
    id: String,
    asset_id: String,
    source: [i64; 2],
    timeline: [i64; 2],
    linked_audio: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Overlay {
    id: String,
    asset_id: String,
    source: [i64; 2],
    timeline: [i64; 2],
    track: i64,
    muted: bool,
    mode: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Caption {
    id: String,
    timeline: [i64; 2],
    text: String,
    editable: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct AudioTrack {
    id: String,
    asset_id: String,
    source: [i64; 2],
    timeline: [i64; 2],
    gain_db: i64,
    independent: bool,
    role: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    id: String,
    frame: i64,
    asset_id: String,
    source_frame: i64,
    sample: i64,
}

impl HandoffFixture {
    fn cuts(&self) -> Vec<i64> {
        self.clips
            .iter()
            .take(self.clips.len().saturating_sub(1))
            .map(|clip| clip.timeline[1])
            .collect()
    }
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
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

fn join_path(path: &str, key: &str) -> String {
    if path.is_empty() { key.to_string() } else { format!("{path}.{key}") }
}

#[derive(Default)]
struct StructureChecker {
    errors: Vec<ValidationError>,
}

impl StructureChecker {
    fn error(&mut self, path: impl Into<String>, message: impl Into<String>) {
        self.errors.push(ValidationError::new(path, message));
    }

    fn root(&mut self, value: &Value) {
        let Some(object) = self.object(value, "$") else { return };
        self.exact_keys(object, "", ROOT_FIELDS);

        if let Some(value) = object.get("schema_version") {
            self.int(value, "schema_version");
        }
        if let Some(value) = object.get("sequence") {
            self.fixed_fields(value, "sequence", SEQUENCE_FIELDS);
        }
        if let Some(value) = object.get("assets") {
            self.object_array(value, "assets", ASSET_FIELDS);
        }
        if let Some(value) = object.get("clips") {
            self.object_array(value, "clips", CLIP_FIELDS);
        }
        if let Some(value) = object.get("overlays") {
            self.object_array(value, "overlays", OVERLAY_FIELDS);
        }
        if let Some(value) = object.get("captions") {
            self.object_array(value, "captions", CAPTION_FIELDS);
        }
        if let Some(value) = object.get("audio") {
            self.object_array(value, "audio", AUDIO_FIELDS);
        }
        if let Some(value) = object.get("markers") {
            self.object_array(value, "markers", MARKER_FIELDS);
        }
    }

    fn object<'a>(&mut self, value: &'a Value, path: &str) -> Option<&'a serde_json::Map<String, Value>> {
        match value {
            Value::Object(object) => Some(object),
            _ => {
                self.error(path, "expected object");
                None
            }
        }
    }

    fn array<'a>(&mut self, value: &'a Value, path: &str) -> Option<&'a Vec<Value>> {
        match value {
            Value::Array(array) => Some(array),
            _ => {
                self.error(path, "expected array");
                None
            }
        }
    }

    fn int(&mut self, value: &Value, path: &str) -> Option<i64> {
        if value.as_i64().is_some() {
            value.as_i64()
        } else {
            self.error(path, "expected integer");
            None
        }
    }

    fn boolean(&mut self, value: &Value, path: &str) -> Option<bool> {
        match value.as_bool() {
            Some(flag) => Some(flag),
            None => {
                self.error(path, "expected boolean");
                None
            }
        }
    }

    fn string<'a>(&mut self, value: &'a Value, path: &str) -> Option<&'a str> {
        match value.as_str() {
            Some(text) => Some(text),
            None => {
                self.error(path, "expected string");
                None
            }
        }
    }

    fn interval(&mut self, value: &Value, path: &str) -> Option<[i64; 2]> {
        let array = self.array(value, path)?;
        if array.len() != 2 {
            self.error(path, format!("expected 2-element interval, got {} elements", array.len()));
            return None;
        }
        let start = self.int(&array[0], &format!("{path}[0]"))?;
        let end = self.int(&array[1], &format!("{path}[1]"))?;
        Some([start, end])
    }

    fn exact_keys(&mut self, object: &serde_json::Map<String, Value>, path: &str, expected: &[&str]) {
        for key in expected {
            if !object.contains_key(*key) {
                self.error(join_path(path, key), "missing field");
            }
        }
        for key in object.keys() {
            if !expected.contains(&key.as_str()) {
                self.error(join_path(path, key), "unknown field");
            }
        }
    }

    fn fixed_fields(&mut self, value: &Value, path: &str, fields: &[(&str, FieldKind)]) {
        let Some(object) = self.object(value, path) else { return };
        let expected: Vec<&str> = fields.iter().map(|(key, _)| *key).collect();
        self.exact_keys(object, path, &expected);
        for (key, kind) in fields {
            let Some(value) = object.get(*key) else { continue };
            let field_path = join_path(path, key);
            match kind {
                FieldKind::Int => {
                    self.int(value, &field_path);
                }
                FieldKind::Bool => {
                    self.boolean(value, &field_path);
                }
                FieldKind::Str => {
                    self.string(value, &field_path);
                }
                FieldKind::Interval => {
                    self.interval(value, &field_path);
                }
            }
        }
    }

    fn object_array(&mut self, value: &Value, path: &str, fields: &[(&str, FieldKind)]) {
        let Some(array) = self.array(value, path) else { return };
        for (index, item) in array.iter().enumerate() {
            self.fixed_fields(item, &format!("{path}[{index}]"), fields);
        }
    }
}

fn validate_handoff(value: &Value) -> Result<HandoffFixture, Vec<ValidationError>> {
    let mut checker = StructureChecker::default();
    checker.root(value);
    let mut errors = checker.errors;
    if errors.is_empty() {
        match serde_json::from_value::<HandoffFixture>(value.clone()) {
            Ok(fixture) => {
                errors.extend(semantic_errors(&fixture));
                if errors.is_empty() {
                    return Ok(fixture);
                }
            }
            Err(error) => {
                errors.push(ValidationError::new("$", format!("failed to deserialize fixture: {error}")));
            }
        }
    }
    Err(errors)
}

fn expect_i64(errors: &mut Vec<ValidationError>, path: &str, actual: i64, expected: i64, label: &str) {
    if actual != expected {
        errors.push(ValidationError::new(path, format!("{label}: expected {expected}, got {actual}")));
    }
}

fn expect_str(errors: &mut Vec<ValidationError>, path: &str, actual: &str, expected: &str, label: &str) {
    if actual != expected {
        errors.push(ValidationError::new(path, format!("{label}: expected `{expected}`, got `{actual}`")));
    }
}

fn expect_bool(errors: &mut Vec<ValidationError>, path: &str, actual: bool, expected: bool, label: &str) {
    if actual != expected {
        errors.push(ValidationError::new(path, format!("{label}: expected {expected}, got {actual}")));
    }
}

fn expect_interval(errors: &mut Vec<ValidationError>, path: &str, actual: [i64; 2], expected: [i64; 2], label: &str) {
    if actual != expected {
        errors.push(ValidationError::new(
            path,
            format!("{label}: expected [{}, {}), got [{}, {})", expected[0], expected[1], actual[0], actual[1]),
        ));
    }
}

fn check_ids(errors: &mut Vec<ValidationError>, path: &str, actual: &[&str], expected: &[&str]) {
    if actual.len() != expected.len() {
        errors.push(ValidationError::new(
            path,
            format!("expected {} items ({}), got {}", expected.len(), expected.join(", "), actual.len()),
        ));
    }
    for (index, expected_id) in expected.iter().enumerate() {
        match actual.get(index) {
            Some(actual_id) if actual_id == expected_id => {}
            Some(actual_id) => {
                errors.push(ValidationError::new(
                    format!("{path}[{index}].id"),
                    format!("expected id `{expected_id}`, got `{actual_id}`"),
                ));
            }
            None => {
                errors.push(ValidationError::new(
                    format!("{path}[{index}].id"),
                    format!("missing item with id `{expected_id}`"),
                ));
            }
        }
    }
    for (index, actual_id) in actual.iter().enumerate().skip(expected.len()) {
        errors.push(ValidationError::new(
            format!("{path}[{index}].id"),
            format!("unexpected extra item with id `{actual_id}`"),
        ));
    }
}

fn check_unique_ids<'a>(errors: &mut Vec<ValidationError>, entries: impl IntoIterator<Item = (String, &'a str)>) {
    let mut seen: HashMap<&'a str, String> = HashMap::new();
    for (path, id) in entries {
        if id.is_empty() {
            errors.push(ValidationError::new(path, "id must not be empty"));
            continue;
        }
        if let Some(first_path) = seen.get(id) {
            errors.push(ValidationError::new(path, format!("duplicate id `{id}` (first used at {first_path})")));
        } else {
            seen.insert(id, path);
        }
    }
}

fn check_interval_shape(errors: &mut Vec<ValidationError>, path: &str, interval: [i64; 2], label: &str) {
    if interval[0] < 0 {
        errors.push(ValidationError::new(path, format!("{label} start must be non-negative, got {}", interval[0])));
    }
    if interval[1] <= interval[0] {
        errors.push(ValidationError::new(
            path,
            format!("{label} must be a non-empty half-open interval, got [{}, {})", interval[0], interval[1]),
        ));
    }
}

fn semantic_errors(fixture: &HandoffFixture) -> Vec<ValidationError> {
    let mut errors = Vec::new();

    if fixture.schema_version != 1 {
        errors.push(ValidationError::new(
            "schema_version",
            format!("unsupported schema_version: expected 1, got {}", fixture.schema_version),
        ));
    }

    validate_sequence(&fixture.sequence, &mut errors);
    validate_unique_ids(fixture, &mut errors);
    validate_assets(fixture, &mut errors);
    validate_clips(fixture, &mut errors);
    validate_overlays(fixture, &mut errors);
    validate_captions(fixture, &mut errors);
    validate_audio(fixture, &mut errors);
    validate_markers(fixture, &mut errors);

    errors
}

fn validate_sequence(sequence: &Sequence, errors: &mut Vec<ValidationError>) {
    expect_i64(errors, "sequence.width", sequence.width, 1920, "width");
    expect_i64(errors, "sequence.height", sequence.height, 1080, "height");
    expect_i64(errors, "sequence.fps_num", sequence.fps_num, 25, "frame rate numerator");
    expect_i64(errors, "sequence.fps_den", sequence.fps_den, 1, "frame rate denominator");
    expect_i64(errors, "sequence.sample_rate", sequence.sample_rate, 48_000, "sample rate");
    expect_i64(errors, "sequence.channels", sequence.channels, 2, "audio channels");
    expect_i64(errors, "sequence.frames", sequence.frames, 1875, "frame count");

    match sequence.total_seconds() {
        Some(seconds) if seconds == 75 => {}
        Some(seconds) => errors.push(ValidationError::new(
            "sequence.frames",
            format!("expected exactly 75 seconds at 25/1 fps, got {seconds} seconds"),
        )),
        None => errors.push(ValidationError::new(
            "sequence.frames",
            "frame count, fps_num and fps_den must describe a whole number of seconds",
        )),
    }

    match sequence.samples_per_frame() {
        Some(1920) => {}
        Some(samples) => errors.push(ValidationError::new(
            "sequence.sample_rate",
            format!("expected 1920 samples per frame at 25/1 fps and 48000 Hz, got {samples}"),
        )),
        None => errors.push(ValidationError::new(
            "sequence.sample_rate",
            "sample rate, fps_num and fps_den must describe a whole number of samples per frame",
        )),
    }
}

fn validate_unique_ids(fixture: &HandoffFixture, errors: &mut Vec<ValidationError>) {
    let entries = fixture
        .assets
        .iter()
        .enumerate()
        .map(|(index, item)| (format!("assets[{index}].id"), item.id.as_str()))
        .chain(
            fixture
                .clips
                .iter()
                .enumerate()
                .map(|(index, item)| (format!("clips[{index}].id"), item.id.as_str())),
        )
        .chain(
            fixture
                .overlays
                .iter()
                .enumerate()
                .map(|(index, item)| (format!("overlays[{index}].id"), item.id.as_str())),
        )
        .chain(
            fixture
                .captions
                .iter()
                .enumerate()
                .map(|(index, item)| (format!("captions[{index}].id"), item.id.as_str())),
        )
        .chain(
            fixture
                .audio
                .iter()
                .enumerate()
                .map(|(index, item)| (format!("audio[{index}].id"), item.id.as_str())),
        )
        .chain(
            fixture
                .markers
                .iter()
                .enumerate()
                .map(|(index, item)| (format!("markers[{index}].id"), item.id.as_str())),
        );
    check_unique_ids(errors, entries);
}

fn validate_assets(fixture: &HandoffFixture, errors: &mut Vec<ValidationError>) {
    let ids: Vec<&str> = fixture.assets.iter().map(|asset| asset.id.as_str()).collect();
    check_ids(errors, "assets", &ids, &["A", "B", "M"]);

    for (index, asset) in fixture.assets.iter().enumerate() {
        let base = format!("assets[{index}]");
        if asset.duration_frames <= 0 {
            errors.push(ValidationError::new(
                format!("{base}.duration_frames"),
                format!("duration_frames must be positive, got {}", asset.duration_frames),
            ));
        }
        if asset.description.trim().is_empty() {
            errors.push(ValidationError::new(format!("{base}.description"), "description must not be empty"));
        }
        match index {
            0 => {
                expect_str(errors, &format!("{base}.kind"), &asset.kind, "video", "asset A kind");
                expect_i64(errors, &format!("{base}.duration_frames"), asset.duration_frames, 1500, "asset A duration");
                expect_bool(errors, &format!("{base}.has_audio"), asset.has_audio, true, "asset A has_audio");
            }
            1 => {
                expect_str(errors, &format!("{base}.kind"), &asset.kind, "video", "asset B kind");
                expect_i64(errors, &format!("{base}.duration_frames"), asset.duration_frames, 1500, "asset B duration");
                expect_bool(errors, &format!("{base}.has_audio"), asset.has_audio, true, "asset B has_audio");
            }
            2 => {
                expect_str(errors, &format!("{base}.kind"), &asset.kind, "audio", "asset M kind");
                if asset.duration_frames < 1500 {
                    errors.push(ValidationError::new(
                        format!("{base}.duration_frames"),
                        format!("music asset M must provide at least 1500 frames, got {}", asset.duration_frames),
                    ));
                }
                expect_bool(errors, &format!("{base}.has_audio"), asset.has_audio, true, "asset M has_audio");
            }
            _ => {}
        }
    }
}

fn asset_map(fixture: &HandoffFixture) -> HashMap<&str, &Asset> {
    fixture.assets.iter().map(|asset| (asset.id.as_str(), asset)).collect()
}

fn validate_clips(fixture: &HandoffFixture, errors: &mut Vec<ValidationError>) {
    let ids: Vec<&str> = fixture.clips.iter().map(|clip| clip.id.as_str()).collect();
    check_ids(errors, "clips", &ids, &["c1", "c2", "c3", "c4"]);

    let expected_clips: [(&str, &str, [i64; 2], [i64; 2]); 4] = [
        ("c1", "A", [50, 550], [0, 500]),
        ("c2", "B", [100, 475], [500, 875]),
        ("c3", "A", [650, 1150], [875, 1375]),
        ("c4", "B", [600, 1100], [1375, 1875]),
    ];
    let assets = asset_map(fixture);

    for (index, clip) in fixture.clips.iter().enumerate() {
        let base = format!("clips[{index}]");
        check_interval_shape(errors, &format!("{base}.source"), clip.source, "source range");
        check_interval_shape(errors, &format!("{base}.timeline"), clip.timeline, "timeline range");

        if clip.timeline[0] >= 0 && clip.timeline[1] > clip.timeline[0] && clip.timeline[1] > fixture.sequence.frames {
            errors.push(ValidationError::new(
                format!("{base}.timeline"),
                format!(
                    "timeline range [{}, {}) exceeds sequence frame count {}",
                    clip.timeline[0], clip.timeline[1], fixture.sequence.frames
                ),
            ));
        }

        if clip.source[1] > clip.source[0] && clip.timeline[1] > clip.timeline[0] {
            let source_len = clip.source[1] - clip.source[0];
            let timeline_len = clip.timeline[1] - clip.timeline[0];
            if source_len != timeline_len {
                errors.push(ValidationError::new(
                    format!("{base}.source"),
                    format!("source length {source_len} must equal timeline length {timeline_len}"),
                ));
            }
        }

        if !clip.linked_audio {
            errors.push(ValidationError::new(
                format!("{base}.linked_audio"),
                "original audio must stay linked to the main track clip",
            ));
        }

        match assets.get(clip.asset_id.as_str()) {
            None => errors.push(ValidationError::new(
                format!("{base}.asset_id"),
                format!("references unknown asset `{}`", clip.asset_id),
            )),
            Some(asset) => {
                if clip.source[0] < 0 || clip.source[1] > asset.duration_frames {
                    errors.push(ValidationError::new(
                        format!("{base}.source"),
                        format!(
                            "source range [{}, {}) outside asset {} duration {}",
                            clip.source[0], clip.source[1], asset.id, asset.duration_frames
                        ),
                    ));
                } else if clip.source[1] > clip.source[0]
                    && (clip.source[0] == 0 || clip.source[1] == asset.duration_frames)
                {
                    errors.push(ValidationError::new(
                        format!("{base}.source"),
                        format!(
                            "source range [{}, {}) must leave expandable handles on both sides of asset {} ({} frames)",
                            clip.source[0], clip.source[1], asset.id, asset.duration_frames
                        ),
                    ));
                }
            }
        }

        if let Some((_, expected_asset, expected_source, expected_timeline)) = expected_clips.get(index) {
            expect_str(errors, &format!("{base}.asset_id"), &clip.asset_id, expected_asset, "asset_id");
            expect_interval(errors, &format!("{base}.source"), clip.source, *expected_source, "source range");
            expect_interval(errors, &format!("{base}.timeline"), clip.timeline, *expected_timeline, "timeline range");
        }
    }

    if let Some(first) = fixture.clips.first()
        && first.timeline[0] != 0
    {
        errors.push(ValidationError::new("clips[0].timeline", "main track must start at frame 0"));
    }
    for index in 1..fixture.clips.len() {
        let previous_end = fixture.clips[index - 1].timeline[1];
        let current_start = fixture.clips[index].timeline[0];
        if current_start != previous_end {
            errors.push(ValidationError::new(
                format!("clips[{index}].timeline"),
                format!("main track must be contiguous: expected start {previous_end}, got {current_start}"),
            ));
        }
    }
    if let Some(last) = fixture.clips.last()
        && last.timeline[1] != fixture.sequence.frames
    {
        errors.push(ValidationError::new(
            format!("clips[{}].timeline", fixture.clips.len() - 1),
            format!(
                "main track must end at sequence frame {}, got {}",
                fixture.sequence.frames, last.timeline[1]
            ),
        ));
    }

    let cuts = fixture.cuts();
    let expected_cuts = [500i64, 875, 1375];
    for (index, expected_cut) in expected_cuts.iter().enumerate() {
        if let Some(actual_cut) = cuts.get(index)
            && actual_cut != expected_cut
        {
            errors.push(ValidationError::new(
                format!("clips[{index}].timeline"),
                format!("hard cut point must be {expected_cut}, got {actual_cut}"),
            ));
        }
    }
    for (index, window) in cuts.windows(2).enumerate() {
        if window[0] >= window[1] {
            errors.push(ValidationError::new(
                format!("clips[{}].timeline", index + 1),
                format!("hard cut points must be strictly increasing, got {} then {}", window[0], window[1]),
            ));
        }
    }
}

fn validate_overlays(fixture: &HandoffFixture, errors: &mut Vec<ValidationError>) {
    let ids: Vec<&str> = fixture.overlays.iter().map(|overlay| overlay.id.as_str()).collect();
    check_ids(errors, "overlays", &ids, &["ov1"]);
    let assets = asset_map(fixture);

    for (index, overlay) in fixture.overlays.iter().enumerate() {
        let base = format!("overlays[{index}]");
        check_interval_shape(errors, &format!("{base}.source"), overlay.source, "source range");
        check_interval_shape(errors, &format!("{base}.timeline"), overlay.timeline, "timeline range");

        if overlay.timeline[0] >= 0
            && overlay.timeline[1] > overlay.timeline[0]
            && overlay.timeline[1] > fixture.sequence.frames
        {
            errors.push(ValidationError::new(
                format!("{base}.timeline"),
                format!(
                    "timeline range [{}, {}) exceeds sequence frame count {}",
                    overlay.timeline[0], overlay.timeline[1], fixture.sequence.frames
                ),
            ));
        }

        if overlay.source[1] > overlay.source[0] && overlay.timeline[1] > overlay.timeline[0] {
            let source_len = overlay.source[1] - overlay.source[0];
            let timeline_len = overlay.timeline[1] - overlay.timeline[0];
            if source_len != timeline_len {
                errors.push(ValidationError::new(
                    format!("{base}.source"),
                    format!("source length {source_len} must equal timeline length {timeline_len}"),
                ));
            }
        }

        if overlay.track != 2 {
            errors.push(ValidationError::new(
                format!("{base}.track"),
                format!("picture-in-picture overlay must sit on video track 2, got {}", overlay.track),
            ));
        }
        if !overlay.muted {
            errors.push(ValidationError::new(format!("{base}.muted"), "overlay must be muted"));
        }
        expect_str(errors, &format!("{base}.mode"), &overlay.mode, "picture_in_picture", "overlay mode");

        match assets.get(overlay.asset_id.as_str()) {
            None => errors.push(ValidationError::new(
                format!("{base}.asset_id"),
                format!("references unknown asset `{}`", overlay.asset_id),
            )),
            Some(asset) => {
                if overlay.source[0] < 0 || overlay.source[1] > asset.duration_frames {
                    errors.push(ValidationError::new(
                        format!("{base}.source"),
                        format!(
                            "source range [{}, {}) outside asset {} duration {}",
                            overlay.source[0], overlay.source[1], asset.id, asset.duration_frames
                        ),
                    ));
                }
            }
        }

        if index == 0 {
            expect_str(errors, &format!("{base}.asset_id"), &overlay.asset_id, "B", "overlay asset_id");
            expect_interval(errors, &format!("{base}.source"), overlay.source, [1125, 1275], "overlay source range");
            expect_interval(errors, &format!("{base}.timeline"), overlay.timeline, [800, 950], "overlay timeline range");
        }

        if overlay.timeline[0] >= 875 || overlay.timeline[1] <= 875 {
            errors.push(ValidationError::new(
                format!("{base}.timeline"),
                format!(
                    "overlay timeline [{}, {}) must cross the hard cut at frame 875",
                    overlay.timeline[0], overlay.timeline[1]
                ),
            ));
        }
    }
}

fn validate_captions(fixture: &HandoffFixture, errors: &mut Vec<ValidationError>) {
    let ids: Vec<&str> = fixture.captions.iter().map(|caption| caption.id.as_str()).collect();
    check_ids(errors, "captions", &ids, &["cap1", "cap2"]);

    for (index, caption) in fixture.captions.iter().enumerate() {
        let base = format!("captions[{index}]");
        check_interval_shape(errors, &format!("{base}.timeline"), caption.timeline, "caption timeline");
        if caption.timeline[0] >= 0
            && caption.timeline[1] > caption.timeline[0]
            && caption.timeline[1] > fixture.sequence.frames
        {
            errors.push(ValidationError::new(
                format!("{base}.timeline"),
                format!(
                    "caption timeline [{}, {}) exceeds sequence frame count {}",
                    caption.timeline[0], caption.timeline[1], fixture.sequence.frames
                ),
            ));
        }
        if caption.text.trim().is_empty() {
            errors.push(ValidationError::new(format!("{base}.text"), "caption text must not be empty"));
        }
        if !caption.editable {
            errors.push(ValidationError::new(format!("{base}.editable"), "caption text must be editable"));
        }

        match index {
            0 => {
                expect_interval(errors, &format!("{base}.timeline"), caption.timeline, [100, 175], "caption timeline");
                expect_str(errors, &format!("{base}.text"), &caption.text, "今天讲三个问题", "caption text");
            }
            1 => {
                expect_interval(errors, &format!("{base}.timeline"), caption.timeline, [850, 925], "caption timeline");
                expect_str(errors, &format!("{base}.text"), &caption.text, "打开设置，选择导出", "caption text");
            }
            _ => {}
        }
    }

    for (left_index, left) in fixture.captions.iter().enumerate() {
        for (right_index, right) in fixture.captions.iter().enumerate().skip(left_index + 1) {
            let overlaps = left.timeline[0] < right.timeline[1] && right.timeline[0] < left.timeline[1];
            if overlaps {
                errors.push(ValidationError::new(
                    format!("captions[{right_index}].timeline"),
                    format!("caption overlaps captions[{left_index}]"),
                ));
            }
        }
    }
}

fn validate_audio(fixture: &HandoffFixture, errors: &mut Vec<ValidationError>) {
    let ids: Vec<&str> = fixture.audio.iter().map(|track| track.id.as_str()).collect();
    check_ids(errors, "audio", &ids, &["music1"]);
    let assets = asset_map(fixture);

    for (index, track) in fixture.audio.iter().enumerate() {
        let base = format!("audio[{index}]");
        check_interval_shape(errors, &format!("{base}.source"), track.source, "source range");
        check_interval_shape(errors, &format!("{base}.timeline"), track.timeline, "timeline range");

        if track.timeline[0] >= 0
            && track.timeline[1] > track.timeline[0]
            && track.timeline[1] > fixture.sequence.frames
        {
            errors.push(ValidationError::new(
                format!("{base}.timeline"),
                format!(
                    "timeline range [{}, {}) exceeds sequence frame count {}",
                    track.timeline[0], track.timeline[1], fixture.sequence.frames
                ),
            ));
        }

        if track.source[1] > track.source[0] && track.timeline[1] > track.timeline[0] {
            let source_len = track.source[1] - track.source[0];
            let timeline_len = track.timeline[1] - track.timeline[0];
            if source_len != timeline_len {
                errors.push(ValidationError::new(
                    format!("{base}.source"),
                    format!("source length {source_len} must equal timeline length {timeline_len}"),
                ));
            }
        }

        match assets.get(track.asset_id.as_str()) {
            None => errors.push(ValidationError::new(
                format!("{base}.asset_id"),
                format!("references unknown asset `{}`", track.asset_id),
            )),
            Some(asset) => {
                if track.source[0] < 0 || track.source[1] > asset.duration_frames {
                    errors.push(ValidationError::new(
                        format!("{base}.source"),
                        format!(
                            "source range [{}, {}) outside asset {} duration {}",
                            track.source[0], track.source[1], asset.id, asset.duration_frames
                        ),
                    ));
                }
            }
        }

        if !track.independent {
            errors.push(ValidationError::new(
                format!("{base}.independent"),
                "music track must remain independently adjustable",
            ));
        }
        expect_str(errors, &format!("{base}.role"), &track.role, "music", "audio role");
        expect_i64(errors, &format!("{base}.gain_db"), track.gain_db, -12, "music gain_db");

        if index == 0 {
            expect_str(errors, &format!("{base}.asset_id"), &track.asset_id, "M", "music asset_id");
            expect_interval(errors, &format!("{base}.source"), track.source, [0, 1500], "music source range");
            expect_interval(errors, &format!("{base}.timeline"), track.timeline, [250, 1750], "music timeline range");
        }
    }
}

fn validate_markers(fixture: &HandoffFixture, errors: &mut Vec<ValidationError>) {
    let ids: Vec<&str> = fixture.markers.iter().map(|marker| marker.id.as_str()).collect();
    check_ids(errors, "markers", &ids, &["m1", "m2", "m3"]);
    let assets = asset_map(fixture);
    let expected_markers: [(&str, i64, &str, i64, i64); 3] = [
        ("m1", 25, "A", 75, 48_000),
        ("m2", 1000, "A", 775, 1_920_000),
        ("m3", 1850, "B", 1075, 3_552_000),
    ];

    for (index, marker) in fixture.markers.iter().enumerate() {
        let base = format!("markers[{index}]");
        if marker.frame < 0 || marker.frame >= fixture.sequence.frames {
            errors.push(ValidationError::new(
                format!("{base}.frame"),
                format!(
                    "marker frame {} outside sequence [0, {})",
                    marker.frame, fixture.sequence.frames
                ),
            ));
        }
        if marker.sample < 0 {
            errors.push(ValidationError::new(format!("{base}.sample"), "sample position must be non-negative"));
        }
        if !assets.contains_key(marker.asset_id.as_str()) {
            errors.push(ValidationError::new(
                format!("{base}.asset_id"),
                format!("references unknown asset `{}`", marker.asset_id),
            ));
        }

        if index > 0 && marker.frame <= fixture.markers[index - 1].frame {
            errors.push(ValidationError::new(
                format!("{base}.frame"),
                format!("markers must be strictly ordered by frame, got {} after {}", marker.frame, fixture.markers[index - 1].frame),
            ));
        }

        if let Some((_, expected_frame, expected_asset, expected_source_frame, expected_sample)) = expected_markers.get(index) {
            expect_i64(errors, &format!("{base}.frame"), marker.frame, *expected_frame, "marker frame");
            expect_str(errors, &format!("{base}.asset_id"), &marker.asset_id, expected_asset, "marker asset_id");
            expect_i64(
                errors,
                &format!("{base}.source_frame"),
                marker.source_frame,
                *expected_source_frame,
                "marker source_frame",
            );
            expect_i64(errors, &format!("{base}.sample"), marker.sample, *expected_sample, "marker sample");
        }

        if let Some(samples_per_frame) = fixture.sequence.samples_per_frame()
            && marker.frame >= 0
        {
            let computed_sample = marker.frame as i128 * samples_per_frame as i128;
            if computed_sample > i64::MAX as i128 || marker.sample as i128 != computed_sample {
                errors.push(ValidationError::new(
                    format!("{base}.sample"),
                    format!(
                        "sample position must equal frame {} × {} samples/frame = {}",
                        marker.frame, samples_per_frame, computed_sample
                    ),
                ));
            }
        }

        if marker.frame >= 0 {
            let covering_clip = fixture
                .clips
                .iter()
                .enumerate()
                .find(|(_, clip)| marker.frame >= clip.timeline[0] && marker.frame < clip.timeline[1]);
            match covering_clip {
                None => errors.push(ValidationError::new(
                    format!("{base}.frame"),
                    format!("marker frame {} is not covered by the main track", marker.frame),
                )),
                Some((clip_index, clip)) => {
                    if marker.asset_id != clip.asset_id {
                        errors.push(ValidationError::new(
                            format!("{base}.asset_id"),
                            format!(
                                "at frame {} the main track shows asset {} (clips[{}]), not {}",
                                marker.frame, clip.asset_id, clip_index, marker.asset_id
                            ),
                        ));
                    }
                    let expected_source_frame = clip.source[0] + (marker.frame - clip.timeline[0]);
                    if marker.source_frame != expected_source_frame {
                        errors.push(ValidationError::new(
                            format!("{base}.source_frame"),
                            format!(
                                "frame {} maps to clips[{}] source frame {}, got {}",
                                marker.frame, clip_index, expected_source_frame, marker.source_frame
                            ),
                        ));
                    }
                }
            }
        }
    }
}

#[test]
fn accepts_reference_handoff_fixture() {
    let value = fixture_value();
    let fixture = validate_handoff(&value)
        .unwrap_or_else(|errors| panic!("reference fixture must pass validation: {}", format_errors(&errors)));

    assert_eq!(fixture.schema_version, 1);
    assert_eq!(fixture.sequence.width, 1920);
    assert_eq!(fixture.sequence.height, 1080);
    assert_eq!(fixture.sequence.fps_num, 25);
    assert_eq!(fixture.sequence.fps_den, 1);
    assert_eq!(fixture.sequence.sample_rate, 48_000);
    assert_eq!(fixture.sequence.channels, 2);
    assert_eq!(fixture.sequence.frames, 1875);
    assert_eq!(fixture.sequence.total_seconds(), Some(75));
    assert_eq!(fixture.sequence.frames - 1, 1874);
    assert_eq!(fixture.sequence.samples_per_frame(), Some(1920));

    let expected_clips = [
        ("c1", "A", [50, 550], [0, 500]),
        ("c2", "B", [100, 475], [500, 875]),
        ("c3", "A", [650, 1150], [875, 1375]),
        ("c4", "B", [600, 1100], [1375, 1875]),
    ];
    assert_eq!(fixture.clips.len(), expected_clips.len());
    for (clip, (id, asset_id, source, timeline)) in fixture.clips.iter().zip(expected_clips) {
        assert_eq!(clip.id, id);
        assert_eq!(clip.asset_id, asset_id);
        assert_eq!(clip.source, source);
        assert_eq!(clip.timeline, timeline);
        assert!(clip.linked_audio);
        assert_eq!(clip.source[1] - clip.source[0], clip.timeline[1] - clip.timeline[0]);
        let asset = fixture.assets.iter().find(|asset| asset.id == clip.asset_id).expect("clip asset exists");
        assert!(clip.source[0] > 0, "{id} must have a handle before its source in point");
        assert!(clip.source[1] < asset.duration_frames, "{id} must have a handle after its source out point");
    }

    // Independent time-relation checks: 75 seconds, contiguous main track, three fixed cuts.
    let total_seconds = fixture.sequence.frames as i128 * fixture.sequence.fps_den as i128 / fixture.sequence.fps_num as i128;
    assert_eq!(total_seconds, 75);
    assert_eq!(fixture.clips[0].timeline[0], 0);
    assert_eq!(fixture.clips[3].timeline[1], fixture.sequence.frames);
    for pair in fixture.clips.windows(2) {
        assert_eq!(pair[0].timeline[1], pair[1].timeline[0]);
    }
    let cuts = fixture.cuts();
    assert_eq!(cuts, vec![500, 875, 1375]);

    let overlay = &fixture.overlays[0];
    assert_eq!(fixture.overlays.len(), 1);
    assert_eq!(overlay.id, "ov1");
    assert_eq!(overlay.asset_id, "B");
    assert_eq!(overlay.source, [1125, 1275]);
    assert_eq!(overlay.timeline, [800, 950]);
    assert_eq!(overlay.track, 2);
    assert!(overlay.muted);
    assert_eq!(overlay.mode, "picture_in_picture");
    assert!(overlay.timeline[0] < 875 && overlay.timeline[1] > 875, "ov1 must cross cut 875");
    assert_eq!(overlay.source[1] - overlay.source[0], overlay.timeline[1] - overlay.timeline[0]);

    assert_eq!(fixture.captions.len(), 2);
    assert_eq!(fixture.captions[0].id, "cap1");
    assert_eq!(fixture.captions[0].timeline, [100, 175]);
    assert_eq!(fixture.captions[0].text, "今天讲三个问题");
    assert!(fixture.captions[0].editable);
    assert_eq!(fixture.captions[1].id, "cap2");
    assert_eq!(fixture.captions[1].timeline, [850, 925]);
    assert_eq!(fixture.captions[1].text, "打开设置，选择导出");
    assert!(fixture.captions[1].editable);

    assert_eq!(fixture.audio.len(), 1);
    let music = &fixture.audio[0];
    assert_eq!(music.id, "music1");
    assert_eq!(music.asset_id, "M");
    assert_eq!(music.source, [0, 1500]);
    assert_eq!(music.timeline, [250, 1750]);
    assert_eq!(music.gain_db, -12);
    assert!(music.independent);
    assert_eq!(music.role, "music");

    let expected_markers = [(25, "A", 75, 48_000), (1000, "A", 775, 1_920_000), (1850, "B", 1075, 3_552_000)];
    assert_eq!(fixture.markers.len(), expected_markers.len());
    let samples_per_frame = fixture.sequence.samples_per_frame().expect("whole samples per frame");
    for (marker, (frame, asset_id, source_frame, sample)) in fixture.markers.iter().zip(expected_markers) {
        assert_eq!(marker.frame, frame);
        assert_eq!(marker.asset_id, asset_id);
        assert_eq!(marker.source_frame, source_frame);
        assert_eq!(marker.sample, sample);
        assert_eq!(marker.sample, marker.frame * samples_per_frame);
        let clip = fixture
            .clips
            .iter()
            .find(|clip| marker.frame >= clip.timeline[0] && marker.frame < clip.timeline[1])
            .expect("marker frame is on the main track");
        assert_eq!(clip.asset_id, marker.asset_id);
        assert_eq!(marker.source_frame, clip.source[0] + (marker.frame - clip.timeline[0]));
    }

    println!("总帧数: {}（最后显示帧 {}）", fixture.sequence.frames, fixture.sequence.frames - 1);
    println!("秒数: {total_seconds}");
    println!("主轨实例数量: {}", fixture.clips.len());
    println!("剪点: {:?}", cuts);
    println!(
        "各层数量: assets={}, clips={}, overlays={}, captions={}, audio={}, markers={}",
        fixture.assets.len(),
        fixture.clips.len(),
        fixture.overlays.len(),
        fixture.captions.len(),
        fixture.audio.len(),
        fixture.markers.len()
    );
}

#[test]
fn rejects_unknown_schema_version_and_missing_fields() {
    let base = fixture_value();
    let snapshot = base.clone();

    let mut mutated = base.clone();
    mutated["schema_version"] = serde_json::json!(2);
    let errors = assert_rejected("unknown schema_version", &mutated, &["schema_version"]);
    assert!(errors.iter().any(|error| error.message.contains("unsupported schema_version")));

    for key in ROOT_FIELDS {
        let mut missing = base.clone();
        missing.as_object_mut().expect("root object").remove(*key);
        assert_rejected(&format!("missing top-level field {key}"), &missing, &[key]);
    }

    let mut missing_nested = base.clone();
    missing_nested["sequence"].as_object_mut().expect("sequence object").remove("sample_rate");
    let errors = assert_rejected("missing sequence.sample_rate", &missing_nested, &["sequence.sample_rate"]);
    assert!(errors.iter().any(|error| error.message == "missing field"));

    assert_base_intact(&base, &snapshot);
}

#[test]
fn rejects_main_track_off_by_one_frame() {
    let base = fixture_value();
    let snapshot = base.clone();

    let mut mutated = base.clone();
    mutated["clips"][0]["timeline"] = serde_json::json!([0, 501]);
    let errors = assert_rejected("c1 timeline off by one frame", &mutated, &["clips[0].timeline"]);
    assert!(errors.iter().any(|error| error.path == "clips[0].timeline" && error.message.contains("[0, 500)")));

    assert_base_intact(&base, &snapshot);
}

#[test]
fn rejects_source_range_out_of_bounds() {
    let base = fixture_value();
    let snapshot = base.clone();

    let mut mutated = base.clone();
    mutated["clips"][3]["source"] = serde_json::json!([600, 1600]);
    let errors = assert_rejected("c4 source beyond asset B duration", &mutated, &["clips[3].source"]);
    assert!(
        errors
            .iter()
            .any(|error| error.path == "clips[3].source" && error.message.contains("outside asset B duration 1500")),
        "bounds error should name asset and duration, got {errors:?}"
    );

    assert_base_intact(&base, &snapshot);
}

#[test]
fn rejects_invalid_asset_reference() {
    let base = fixture_value();
    let snapshot = base.clone();

    let mut mutated = base.clone();
    mutated["overlays"][0]["asset_id"] = serde_json::json!("Z");
    let errors = assert_rejected("overlay references missing asset", &mutated, &["overlays[0].asset_id"]);
    assert!(errors.iter().any(|error| error.path == "overlays[0].asset_id" && error.message.contains("unknown asset `Z`")));

    assert_base_intact(&base, &snapshot);
}

#[test]
fn rejects_duplicate_ids() {
    let base = fixture_value();
    let snapshot = base.clone();

    let mut mutated = base.clone();
    mutated["clips"][1]["id"] = serde_json::json!("c1");
    let errors = assert_rejected("duplicate clip id", &mutated, &["clips[1].id"]);
    assert!(errors.iter().any(|error| error.path == "clips[1].id" && error.message.contains("duplicate id `c1`")));

    let mut cross_layer = base.clone();
    cross_layer["captions"][0]["id"] = serde_json::json!("c1");
    let errors = assert_rejected("duplicate id across layers", &cross_layer, &["captions[0].id"]);
    assert!(errors.iter().any(|error| error.path == "captions[0].id" && error.message.contains("duplicate id `c1`")));

    assert_base_intact(&base, &snapshot);
}

#[test]
fn rejects_overlay_that_no_longer_crosses_cut() {
    let base = fixture_value();
    let snapshot = base.clone();

    let mut mutated = base.clone();
    // Same 150-frame length and still inside asset B, but wholly after the cut at 875.
    mutated["overlays"][0]["timeline"] = serde_json::json!([900, 1050]);
    let errors = assert_rejected("overlay moved away from cut 875", &mutated, &["overlays[0].timeline"]);
    assert!(
        errors
            .iter()
            .any(|error| error.path == "overlays[0].timeline" && error.message.contains("cross") && error.message.contains("875")),
        "cut-crossing rule should reject the overlay, got {errors:?}"
    );

    assert_base_intact(&base, &snapshot);
}

#[test]
fn rejects_deleted_caption() {
    let base = fixture_value();
    let snapshot = base.clone();

    let mut mutated = base.clone();
    mutated["captions"].as_array_mut().expect("captions array").pop();
    let errors = assert_rejected("cap2 deleted", &mutated, &["captions"]);
    assert!(errors.iter().any(|error| error.path == "captions" && error.message.contains("cap2")));
    assert!(errors.iter().any(|error| error.path == "captions[1].id" && error.message.contains("cap2")));

    assert_base_intact(&base, &snapshot);
}

#[test]
fn rejects_changed_music_length() {
    let base = fixture_value();
    let snapshot = base.clone();

    let mut mutated = base.clone();
    // Keep source and timeline lengths equal (1499) so only the fixed reference catches the shortened music.
    mutated["audio"][0]["source"] = serde_json::json!([0, 1499]);
    mutated["audio"][0]["timeline"] = serde_json::json!([250, 1749]);
    let errors = assert_rejected("music shortened by one frame", &mutated, &["audio[0].source", "audio[0].timeline"]);
    assert!(errors.iter().any(|error| error.path == "audio[0].source" && error.message.contains("[0, 1500)")));
    assert!(errors.iter().any(|error| error.path == "audio[0].timeline" && error.message.contains("[250, 1750)")));

    assert_base_intact(&base, &snapshot);
}

#[test]
fn rejects_marker_sample_offset() {
    let base = fixture_value();
    let snapshot = base.clone();

    let mut mutated = base.clone();
    mutated["markers"][0]["sample"] = serde_json::json!(48_001);
    let errors = assert_rejected("marker sample off by one", &mutated, &["markers[0].sample"]);
    assert!(errors.iter().any(|error| error.path == "markers[0].sample" && error.message.contains("48000")));

    assert_base_intact(&base, &snapshot);
}

#[test]
fn rejects_self_consistent_but_wrong_clip_source() {
    let base = fixture_value();
    let snapshot = base.clone();

    let mut mutated = base.clone();
    // c2 source shifts by +1 frame at both ends: same 375-frame length, inside B,
    // still leaves handles, still contiguous. Only the fixed reference answer catches it.
    mutated["clips"][1]["source"] = serde_json::json!([101, 476]);
    let errors = assert_rejected("self-consistent c2 source shift", &mutated, &["clips[1].source"]);
    assert!(
        errors.iter().all(|error| error.path == "clips[1].source"),
        "only the fixed source expectation should fail, got {errors:?}"
    );
    assert!(errors.iter().any(|error| error.message.contains("[100, 475)")));

    assert_base_intact(&base, &snapshot);
}

#[test]
fn rejects_malformed_structure_with_field_paths() {
    let base = fixture_value();
    let snapshot = base.clone();

    let mut wrong_type = base.clone();
    wrong_type["sequence"]["width"] = serde_json::json!("1920");
    let errors = assert_rejected("string width", &wrong_type, &["sequence.width"]);
    assert!(errors.iter().any(|error| error.path == "sequence.width" && error.message == "expected integer"));

    let mut float_version = base.clone();
    float_version["schema_version"] = serde_json::json!(1.5);
    assert_rejected("float schema_version", &float_version, &["schema_version"]);

    let mut short_interval = base.clone();
    short_interval["clips"][0]["source"] = serde_json::json!([50]);
    let errors = assert_rejected("one-element interval", &short_interval, &["clips[0].source"]);
    assert!(errors.iter().any(|error| error.path == "clips[0].source" && error.message.contains("2-element interval")));

    let mut unknown_field = base.clone();
    unknown_field["assets"][0]["path"] = serde_json::json!("/Users/demo/A.mov");
    let errors = assert_rejected("absolute path added to asset", &unknown_field, &["assets[0].path"]);
    assert!(errors.iter().any(|error| error.path == "assets[0].path" && error.message == "unknown field"));

    let mut non_object = base.clone();
    non_object["clips"][0] = serde_json::json!([]);
    assert_rejected("clip replaced by array", &non_object, &["clips[0]"]);

    let not_an_object = serde_json::json!([]);
    assert_rejected("root is not an object", &not_an_object, &["$"]);

    assert_base_intact(&base, &snapshot);
}

fn fixture_value() -> Value {
    serde_json::from_str(EXPECTED_JSON).expect("expected.json must be valid JSON")
}

fn format_errors(errors: &[ValidationError]) -> String {
    errors.iter().map(ToString::to_string).collect::<Vec<_>>().join(" | ")
}

fn assert_rejected(label: &str, value: &Value, required_paths: &[&str]) -> Vec<ValidationError> {
    match validate_handoff(value) {
        Ok(_) => panic!("{label}: expected validation to fail, but fixture was accepted"),
        Err(errors) => {
            assert!(!errors.is_empty(), "{label}: error list must not be empty");
            for error in &errors {
                assert!(
                    error.to_string().starts_with(&error.path),
                    "{label}: display text must include field path, got `{error}`"
                );
            }
            for required in required_paths {
                assert!(
                    errors.iter().any(|error| error.path == *required),
                    "{label}: expected error at `{required}`, got {}",
                    format_errors(&errors)
                );
            }
            eprintln!("{label} -> rejected: {}", format_errors(&errors));
            errors
        }
    }
}

fn assert_base_intact(base: &Value, snapshot: &Value) {
    assert_eq!(base, snapshot, "negative cases must clone and never mutate the original answer");
    validate_handoff(base).expect("original reference answer must remain valid");
}
